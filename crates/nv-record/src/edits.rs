//! The non-destructive cut list, `edits.toml` (D17.16, research 05, 6.3 and 6.4).
//!
//! The raw files are never touched. Every position is a frame number in the raw files, the same
//! for all tracks. The file holds the current state (cuts, silences, nudges, parts) and the undo
//! history (`[[step]]`, at most [`MAX_STEPS`]), so undo and redo survive a restart.
//!
//! * One call to [`EditList::apply`] is one history step, however many [`Op`]s it holds
//!   (`edit_batch` is one step, D17.17).
//! * [`EditList::out`] is `out(t) = t - (cut time before t)`; [`EditList::source_at`] is its inverse.
//! * [`EditList::plan_take`] and [`EditList::plan_parts`] give the source ranges to read per
//!   track, for the exporter.
//! * [`Op::Gain`] lowers (or raises) the level of a stretch with soft edges, without touching the
//!   raw files; [`EditState::apply_gains`] is what playback and export call on the samples they
//!   read (F1: "Reduce breaths" and "Fix pops").
//! * `expect_version` makes a change fail with [`Error::VersionMismatch`] when somebody else
//!   changed the list in between.

use crate::caller::Caller;
use crate::error::{Error, Result};
use crate::journal::MarkerKind;
use crate::time::CivilTime;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// File name inside the take folder.
pub const EDITS_FILE: &str = "edits.toml";
/// Temporary file used during atomic edit-list writes.
pub(crate) const EDITS_TMP_FILE: &str = "edits.toml.tmp";
/// Value of `schema`.
pub const EDITS_SCHEMA: u32 = 1;
/// Undo steps kept per take; older ones are folded into the state (they cannot be undone).
pub const MAX_STEPS: usize = 500;

/// What fills a silenced stretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SilenceFill {
    /// Captured room tone (research 05, 5.6), with a 50 ms crossfade.
    RoomTone,
    /// Digital silence.
    Digital,
}

/// Time taken out of the result, in all tracks. `[from, to)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    /// `c12`
    pub id: String,
    pub from: u64,
    pub to: u64,
    /// `you`, `pace`, `retake`, `handle`, `silence-agent`, ...
    pub why: String,
    pub by: Caller,
    /// The history step that made it.
    pub step: u64,
}

/// Silence in one track, without changing the time. `[from, to)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilenceEntry {
    /// `s3`
    pub id: String,
    pub track: String,
    pub from: u64,
    pub to: u64,
    pub fill: SilenceFill,
}

/// A track shifted against the others by `samples` (positive: later).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nudge {
    pub track: String,
    pub samples: i64,
}

/// A part boundary (a chapter). The first part always starts at 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub at: u64,
    pub name: String,
    /// A chapter read again later in the take ("Retake chapter"): this part plays where the part
    /// that starts at `plays_at` plays, right after it, and belongs to that chapter. `None`: it
    /// plays where it was recorded. The raw files are never moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays_at: Option<u64>,
}

/// One stretch of the take between two part boundaries, `[from, to)` in raw time, and the
/// chapter it plays in (`key`: the raw start of that chapter's first reading).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartWindow {
    pub from: u64,
    pub to: u64,
    pub key: u64,
    pub name: String,
}

/// A chapter in play order: its first reading and every retake of it ([`Part::plays_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChapterSpan {
    /// The raw start of the first reading (the chapter's key).
    pub key: u64,
    /// The name of the first reading's part (may be empty).
    pub name: String,
    /// The readings, `[from, to)` in raw time, first reading first.
    pub readings: Vec<Range<u64>>,
}

/// `Cut::why` of a chapter reading that another reading of the same chapter was chosen over.
pub const CHAPTER_RETAKE_WHY: &str = "chapter-retake";

/// A marker added after recording via the edit list (undoable/redoable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditMarker {
    /// `em1`, `em2`, ...
    pub id: String,
    pub frame: u64,
    #[serde(rename = "marker_kind")]
    pub kind: MarkerKind,
    pub label: String,
    pub by: Caller,
}

/// Lowest and highest level change one [`Op::Gain`] may ask for, in millidecibels.
pub const GAIN_MDB_RANGE: std::ops::RangeInclusive<i32> = -60_000..=12_000;
/// Longest soft edge of one [`Op::Gain`], in milliseconds.
pub const GAIN_MAX_FADE_MS: u32 = 1_000;

/// A level change on a stretch, `[from, to)` in the common take time (the same frames as the
/// cuts). Non-destructive: the raw files are never touched; playback and export multiply what
/// they read by [`GainEntry::factor_at`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GainEntry {
    /// `g4`
    pub id: String,
    /// The track it applies to; `None` (the default) means every track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    pub from: u64,
    pub to: u64,
    /// The level change in millidecibels (`-10000` is -10 dB), so the list stays exact.
    pub gain_mdb: i32,
    /// Length of the raised-cosine edge at each end, in milliseconds (at most half the stretch).
    pub fade_ms: u32,
    /// `breath`, `pop`, ...
    pub why: String,
    pub by: Caller,
    /// The history step that made it.
    pub step: u64,
}

impl GainEntry {
    /// The level change in dB.
    pub fn gain_db(&self) -> f32 {
        self.gain_mdb as f32 / 1000.0
    }

    /// True when it applies to `track`.
    pub fn applies_to(&self, track: &str) -> bool {
        self.track.as_deref().is_none_or(|t| t == track)
    }

    /// The linear factor at common frame `t` for a take at `rate` Hz: 1.0 outside `[from, to)`,
    /// the full gain in the middle, and a raised-cosine ramp over the edges so there is no click.
    pub fn factor_at(&self, t: u64, rate: u32) -> f32 {
        if t < self.from || t >= self.to {
            return 1.0;
        }
        // Clamped again here (F10): a hand-edited `edits.toml` must never put inf or NaN in the
        // audio path, even through a history step that is redone.
        let mdb = self
            .gain_mdb
            .clamp(*GAIN_MDB_RANGE.start(), *GAIN_MDB_RANGE.end());
        let target = 10f64.powf(f64::from(mdb) / 20_000.0);
        let len = self.to - self.from;
        let fade_ms = self.fade_ms.min(GAIN_MAX_FADE_MS);
        let fade = ((f64::from(fade_ms) * f64::from(rate) / 1000.0).round() as u64).min(len / 2);
        let idx = t - self.from;
        let w = if fade == 0 {
            1.0
        } else if idx < fade {
            0.5 * (1.0 - (std::f64::consts::PI * (idx as f64 + 0.5) / fade as f64).cos())
        } else if idx >= len - fade {
            let k = len - 1 - idx;
            0.5 * (1.0 - (std::f64::consts::PI * (k as f64 + 0.5) / fade as f64).cos())
        } else {
            1.0
        };
        let f = (1.0 + (target - 1.0) * w) as f32;
        if f.is_finite() { f } else { 1.0 }
    }

    /// Makes a level change read from disk safe (F10): an empty or reversed stretch is refused
    /// (`None`), a level outside [`GAIN_MDB_RANGE`] and an edge longer than [`GAIN_MAX_FADE_MS`]
    /// are clamped. What was wrong is pushed to `notes`, in words a person can act on.
    fn sanitized(mut self, notes: &mut Vec<String>) -> Option<GainEntry> {
        if self.from >= self.to {
            notes.push(format!(
                "{EDITS_FILE}: level change {} ends before it starts and was left out",
                self.id
            ));
            return None;
        }
        if !GAIN_MDB_RANGE.contains(&self.gain_mdb) {
            let clamped = self
                .gain_mdb
                .clamp(*GAIN_MDB_RANGE.start(), *GAIN_MDB_RANGE.end());
            notes.push(format!(
                "{EDITS_FILE}: level change {} asked for {} dB and was limited to {} dB",
                self.id,
                f64::from(self.gain_mdb) / 1000.0,
                f64::from(clamped) / 1000.0
            ));
            self.gain_mdb = clamped;
        }
        if self.fade_ms > GAIN_MAX_FADE_MS {
            notes.push(format!(
                "{EDITS_FILE}: level change {} had a {} ms edge and was limited to {GAIN_MAX_FADE_MS} ms",
                self.id, self.fade_ms
            ));
            self.fade_ms = GAIN_MAX_FADE_MS;
        }
        Some(self)
    }
}

/// The editable state: what the exporter and the timeline read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditState {
    /// Sorted by id number.
    pub cuts: Vec<Cut>,
    /// Sorted by id number.
    pub silences: Vec<SilenceEntry>,
    /// Sorted by track.
    pub nudges: Vec<Nudge>,
    /// Sorted by position.
    pub parts: Vec<Part>,
    /// Post-recording markers added via `EditList`, sorted by id number.
    pub markers: Vec<EditMarker>,
    /// Level changes (breaths, pops), sorted by id number.
    pub gains: Vec<GainEntry>,
}

/// One edit asked for. Several [`Op`]s in one [`EditList::apply`] make one history step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Takes `[from, to)` out of every track.
    Cut {
        from: u64,
        to: u64,
        why: String,
    },
    /// Removes a cut by id: the whole cut comes back.
    Restore {
        id: String,
    },
    /// Brings `[from, to)` back, shortening or splitting the cuts that cover it.
    RestoreRange {
        from: u64,
        to: u64,
    },
    /// Starts a new part at `at` (0 names the first part).
    Split {
        at: u64,
        name: String,
    },
    RemovePart {
        at: u64,
    },
    /// Starts a new part at `at` that plays where the part starting at `plays_at` plays (a chapter
    /// read again later in the take, [`Part::plays_at`]).
    SplitRetake {
        at: u64,
        name: String,
        plays_at: u64,
    },
    /// Silences one track in `[from, to)`.
    Silence {
        track: String,
        from: u64,
        to: u64,
        fill: SilenceFill,
    },
    RemoveSilence {
        id: String,
    },
    /// Sets the offset of one track; 0 removes it.
    Nudge {
        track: String,
        samples: i64,
    },
    /// Adds a marker to the take at `frame`.
    AddMarker {
        frame: u64,
        kind: MarkerKind,
        label: String,
    },
    /// Removes an edit-list marker by id.
    RemoveMarker {
        id: String,
    },
    /// Changes the level of `[from, to)` by `gain_mdb` millidecibels, with raised-cosine edges of
    /// `fade_ms`. `track: None` applies to every track. See [`Op::gain`]. An earlier level change
    /// with the same `why` on the same `track` that overlaps `[from, to)` is replaced in the same
    /// step, so running a tool twice does not stack its reduction.
    Gain {
        track: Option<String>,
        from: u64,
        to: u64,
        gain_mdb: i32,
        fade_ms: u32,
        why: String,
    },
    /// Removes a level change by id.
    RemoveGain {
        id: String,
    },
}

impl Op {
    /// An [`Op::Gain`] from a level in dB and an edge length in ms (rounded to 0.001 dB and 1 ms).
    pub fn gain(
        track: Option<String>,
        from: u64,
        to: u64,
        gain_db: f32,
        fade_ms: f32,
        why: &str,
    ) -> Op {
        let mdb = if gain_db.is_finite() {
            (f64::from(gain_db) * 1000.0).round().clamp(-1e9, 1e9) as i32
        } else {
            i32::MIN
        };
        let fade = if fade_ms.is_finite() && fade_ms > 0.0 {
            f64::from(fade_ms).round().min(f64::from(u32::MAX)) as u32
        } else {
            0
        };
        Op::Gain {
            track,
            from,
            to,
            gain_mdb: mdb,
            fade_ms: fade,
            why: why.to_owned(),
        }
    }
}

/// The smallest change that can be undone by flipping it. A step is a list of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    CutAdded(Cut),
    CutRemoved(Cut),
    SilenceAdded(SilenceEntry),
    SilenceRemoved(SilenceEntry),
    PartAdded(Part),
    PartRemoved(Part),
    NudgeSet { track: String, from: i64, to: i64 },
    MarkerAdded(EditMarker),
    MarkerRemoved(EditMarker),
    GainAdded(GainEntry),
    GainRemoved(GainEntry),
}

impl Change {
    fn inverse(&self) -> Change {
        match self.clone() {
            Change::CutAdded(c) => Change::CutRemoved(c),
            Change::CutRemoved(c) => Change::CutAdded(c),
            Change::SilenceAdded(s) => Change::SilenceRemoved(s),
            Change::SilenceRemoved(s) => Change::SilenceAdded(s),
            Change::PartAdded(p) => Change::PartRemoved(p),
            Change::PartRemoved(p) => Change::PartAdded(p),
            Change::NudgeSet { track, from, to } => Change::NudgeSet {
                track,
                from: to,
                to: from,
            },
            Change::MarkerAdded(m) => Change::MarkerRemoved(m),
            Change::MarkerRemoved(m) => Change::MarkerAdded(m),
            Change::GainAdded(g) => Change::GainRemoved(g),
            Change::GainRemoved(g) => Change::GainAdded(g),
        }
    }
}

/// One undo step: who, what to show, when, and the diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub id: u64,
    pub by: Caller,
    /// "Cut 12:31-12:34", "Removed pauses".
    pub label: String,
    /// `YYYY-MM-DDTHH:MM:SS`
    pub time: String,
    /// Optional Clean up or editing tool id (`"tighten-pauses"`, `"reduce-breaths"`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// True when this assistant step was reverted via [`EditList::revert_agent_since`].
    #[serde(default)]
    pub reverted: bool,
    /// Assistant step ids marked `reverted = true` by this revert step (for undo/redo).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverted_steps: Vec<u64>,
    #[serde(rename = "change")]
    pub changes: Vec<Change>,
}

fn default_one() -> u64 {
    1
}

/// The on-disk form.
#[derive(Serialize, Deserialize)]
struct EditsFile {
    schema: u32,
    version: u64,
    rate: u32,
    next_cut: u64,
    next_silence: u64,
    #[serde(default = "default_one")]
    next_marker: u64,
    #[serde(default = "default_one")]
    next_gain: u64,
    next_step: u64,
    /// How many of the steps are applied; the rest can be redone.
    cursor: usize,
    #[serde(default, rename = "cut")]
    cuts: Vec<Cut>,
    #[serde(default, rename = "silence")]
    silences: Vec<SilenceEntry>,
    #[serde(default, rename = "nudge")]
    nudges: Vec<Nudge>,
    #[serde(default, rename = "part")]
    parts: Vec<Part>,
    #[serde(default, rename = "marker")]
    markers: Vec<EditMarker>,
    #[serde(default, rename = "gain", skip_serializing_if = "Vec::is_empty")]
    gains: Vec<GainEntry>,
    #[serde(default, rename = "step")]
    steps: Vec<Step>,
}

/// The result of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// The version after the change.
    pub version: u64,
    /// The history step (for [`EditList::apply`]); for undo and redo the step that was
    /// reverted or redone.
    pub step: u64,
    pub by: Caller,
    pub label: String,
}

/// What [`EditList::plan_take`] says about one stretch of one track's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece {
    /// Read `frames` frames of the raw file from `from`.
    Source { out_at: u64, from: u64, frames: u64 },
    /// Write `frames` frames of silence (a silenced stretch, or a nudge that leaves a gap).
    Silence {
        out_at: u64,
        frames: u64,
        fill: SilenceFill,
    },
}

impl Piece {
    pub fn out_at(&self) -> u64 {
        match self {
            Piece::Source { out_at, .. } | Piece::Silence { out_at, .. } => *out_at,
        }
    }
    pub fn frames(&self) -> u64 {
        match self {
            Piece::Source { frames, .. } | Piece::Silence { frames, .. } => *frames,
        }
    }
}

/// The pieces of one track, back to back from output frame 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackPlan {
    pub track: String,
    pub pieces: Vec<Piece>,
}

/// One output file (a whole take, or one part between markers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartPlan {
    /// The part name; empty for a whole take or an unnamed part.
    pub name: String,
    /// Where it starts in the raw time.
    pub src_from: u64,
    /// Length in output frames (equal for every track).
    pub frames: u64,
    pub tracks: Vec<TrackPlan>,
}

/// The cut list of one take.
#[derive(Clone, Debug)]
pub struct EditList {
    dir: PathBuf,
    rate: u32,
    version: u64,
    next_cut: u64,
    next_silence: u64,
    next_marker: u64,
    next_gain: u64,
    next_step: u64,
    cursor: usize,
    state: EditState,
    steps: Vec<Step>,
    /// What [`EditList::open`] found wrong in `edits.toml` and repaired in memory (F10).
    load_notes: Vec<String>,
}

fn id_num(id: &str) -> u64 {
    id.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .unwrap_or(0)
}

/// Merges ranges into a sorted, non-overlapping, non-touching list. Empty ranges are dropped.
pub fn union_ranges(mut v: Vec<Range<u64>>) -> Vec<Range<u64>> {
    v.retain(|r| r.start < r.end);
    v.sort_by_key(|r| (r.start, r.end));
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

impl EditState {
    fn apply_change(&mut self, c: &Change) {
        match c {
            Change::CutAdded(c) => {
                let at = self.cuts.partition_point(|x| id_num(&x.id) < id_num(&c.id));
                self.cuts.insert(at, c.clone());
            }
            Change::CutRemoved(c) => self.cuts.retain(|x| x.id != c.id),
            Change::SilenceAdded(s) => {
                let at = self
                    .silences
                    .partition_point(|x| id_num(&x.id) < id_num(&s.id));
                self.silences.insert(at, s.clone());
            }
            Change::SilenceRemoved(s) => self.silences.retain(|x| x.id != s.id),
            Change::PartAdded(p) => {
                let at = self.parts.partition_point(|x| x.at < p.at);
                self.parts.insert(at, p.clone());
            }
            Change::PartRemoved(p) => self.parts.retain(|x| x.at != p.at),
            Change::NudgeSet { track, to, .. } => {
                self.nudges.retain(|n| &n.track != track);
                if *to != 0 {
                    let at = self.nudges.partition_point(|n| n.track < *track);
                    self.nudges.insert(
                        at,
                        Nudge {
                            track: track.clone(),
                            samples: *to,
                        },
                    );
                }
            }
            Change::MarkerAdded(m) => {
                let at = self
                    .markers
                    .partition_point(|x| id_num(&x.id) < id_num(&m.id));
                self.markers.insert(at, m.clone());
            }
            Change::MarkerRemoved(m) => self.markers.retain(|x| x.id != m.id),
            Change::GainAdded(g) => {
                let at = self
                    .gains
                    .partition_point(|x| id_num(&x.id) < id_num(&g.id));
                self.gains.insert(at, g.clone());
            }
            Change::GainRemoved(g) => self.gains.retain(|x| x.id != g.id),
        }
    }

    /// The level changes that apply to `track`.
    pub fn gains_for<'a>(&'a self, track: &'a str) -> impl Iterator<Item = &'a GainEntry> + 'a {
        self.gains.iter().filter(move |g| g.applies_to(track))
    }

    /// Multiplies interleaved `samples` (`channels` per frame) that hold raw frames
    /// `[raw_from, ..)` of `track`'s file by the level changes ([`Op::Gain`]) that cover them.
    /// Playback and export call this on every stretch they read from a raw file
    /// ([`Piece::Source`]); a take without level changes is left as it is.
    pub fn apply_gains(
        &self,
        track: &str,
        raw_from: u64,
        samples: &mut [f32],
        channels: usize,
        rate: u32,
    ) {
        let ch = channels.max(1);
        let frames = (samples.len() / ch) as u64;
        if frames == 0 || self.gains.is_empty() {
            return;
        }
        // The track's file frame f plays at common time f + nudge.
        let nudge = self.nudge_of(track);
        let common_from = i128::from(raw_from) + i128::from(nudge);
        let common_to = common_from + i128::from(frames);
        for g in self.gains_for(track) {
            let lo = i128::from(g.from).max(common_from);
            let hi = i128::from(g.to).min(common_to);
            if lo >= hi {
                continue;
            }
            for t in lo..hi {
                let f = g.factor_at(t as u64, rate);
                let i = (t - common_from) as usize * ch;
                for s in &mut samples[i..i + ch] {
                    *s *= f;
                }
            }
        }
    }

    /// The cut time as merged ranges.
    pub fn cut_union(&self) -> Vec<Range<u64>> {
        union_ranges(self.cuts.iter().map(|c| c.from..c.to).collect())
    }

    fn nudge_of(&self, track: &str) -> i64 {
        self.nudges
            .iter()
            .find(|n| n.track == track)
            .map_or(0, |n| n.samples)
    }

    /// Output (edited) time of source time `t`. Inside a cut it is where the cut sits.
    pub fn out(&self, t: u64) -> u64 {
        out_of(&self.cut_union(), t)
    }

    /// The source time of edited time `o`: the first source frame whose output position is `o`
    /// and which is not cut. Inverse of [`EditState::out`] on kept time.
    pub fn source_at(&self, o: u64) -> u64 {
        let mut t = o;
        for r in self.cut_union() {
            if r.start <= t {
                t += r.end - r.start;
            } else {
                break;
            }
        }
        t
    }

    /// True when source frame `t` is inside a cut.
    pub fn is_cut(&self, t: u64) -> bool {
        self.cut_union().iter().any(|r| r.start <= t && t < r.end)
    }

    /// Length after the cuts for a take of `total` frames: `total` minus the union of the cuts
    /// inside `[0, total)`.
    pub fn edited_len(&self, total: u64) -> u64 {
        out_of(&self.cut_union(), total)
    }

    /// The part starts in raw time for a take of `total` frames: sorted, unique, first is 0.
    /// A boundary inside a cut moves to the end of the cut; one at or past `total` is dropped.
    /// Each start comes with the part name.
    pub fn part_starts(&self, total: u64) -> Vec<(u64, String)> {
        let union = self.cut_union();
        let mut v: Vec<(u64, String)> = vec![(0, String::new())];
        for p in &self.parts {
            let mut at = p.at;
            if let Some(r) = union.iter().find(|r| r.start <= at && at < r.end) {
                at = r.end;
            }
            if at >= total {
                continue;
            }
            if at == 0 {
                v[0].1.clone_from(&p.name);
            } else if v.last().is_some_and(|l| l.0 == at) {
                // Two boundaries landed on the same spot: keep the first name.
            } else {
                v.push((at, p.name.clone()));
            }
        }
        v
    }

    /// True when a part plays somewhere else than where it was recorded (a chapter retake,
    /// [`Part::plays_at`]). Without one, the edited time is the raw time without the cuts.
    pub fn reordered(&self) -> bool {
        self.parts.iter().any(|p| p.plays_at.is_some())
    }

    /// The stretches between the part boundaries over `[0, total)`, in play order: by chapter,
    /// and inside a chapter by raw position (the first reading, then its retakes). A retake whose
    /// `plays_at` is not a boundary any more plays with the part that holds `plays_at`.
    pub fn part_windows(&self, total: u64) -> Vec<PartWindow> {
        let mut parts: Vec<&Part> = self.parts.iter().filter(|p| p.at < total).collect();
        parts.sort_by_key(|p| p.at);
        let mut starts: Vec<(u64, String, Option<u64>)> = vec![(0, String::new(), None)];
        for p in parts {
            if p.at == 0 {
                starts[0].1.clone_from(&p.name);
            } else if starts.last().is_some_and(|l| l.0 != p.at) {
                starts.push((p.at, p.name.clone(), p.plays_at));
            }
        }
        let mut out: Vec<PartWindow> = Vec::with_capacity(starts.len());
        for (i, (from, name, plays_at)) in starts.iter().enumerate() {
            let to = starts.get(i + 1).map_or(total, |s| s.0);
            // `plays_at < from` (checked when it was added), so the part that holds it is one
            // of those already in `out`, with its own key resolved.
            let key = match plays_at {
                Some(at) if *at < *from => out
                    .iter()
                    .rev()
                    .find(|w| w.from <= *at)
                    .map_or(*at, |w| w.key),
                _ => *from,
            };
            out.push(PartWindow {
                from: *from,
                to,
                key,
                name: name.clone(),
            });
        }
        out.retain(|w| w.from < w.to);
        out.sort_by_key(|w| (w.key, w.from));
        out
    }

    /// The chapters over `[0, total)` in play order, each with its readings.
    pub fn chapters(&self, total: u64) -> Vec<ChapterSpan> {
        let mut out: Vec<ChapterSpan> = Vec::new();
        for w in self.part_windows(total) {
            match out.last_mut() {
                Some(c) if c.key == w.key => c.readings.push(w.from..w.to),
                _ => out.push(ChapterSpan {
                    key: w.key,
                    name: w.name.clone(),
                    readings: std::iter::once(w.from..w.to).collect(),
                }),
            }
        }
        out
    }

    /// The kept stretches of `[0, total)` in play order.
    pub fn kept_in_order(&self, total: u64) -> Vec<Range<u64>> {
        let union = self.cut_union();
        if !self.reordered() {
            return kept_ranges(&union, 0, total);
        }
        self.part_windows(total)
            .iter()
            .flat_map(|w| kept_ranges(&union, w.from, w.to))
            .collect()
    }

    /// Edited time of source time `t` in a take of `total` frames, in play order (chapter
    /// retakes play in their chapter). The same as [`EditState::out`] when nothing is reordered.
    pub fn out_in_take(&self, t: u64, total: u64) -> u64 {
        if !self.reordered() {
            return self.out(t.min(total));
        }
        let union = self.cut_union();
        let mut acc = 0;
        for w in self.part_windows(total) {
            if w.from <= t && t < w.to {
                return acc + out_of(&union, t) - out_of(&union, w.from);
            }
            acc += out_of(&union, w.to) - out_of(&union, w.from);
        }
        acc
    }

    /// Source time of edited time `o` in a take of `total` frames, in play order: the inverse of
    /// [`EditState::out_in_take`] on kept time. `total` when `o` is at or past the end.
    pub fn source_in_take(&self, o: u64, total: u64) -> u64 {
        if !self.reordered() {
            return self.source_at(o).min(total);
        }
        let union = self.cut_union();
        let mut acc = 0;
        for w in self.part_windows(total) {
            let base = out_of(&union, w.from);
            let len = out_of(&union, w.to) - base;
            if o < acc + len {
                return self.source_at(base + (o - acc)).min(w.to);
            }
            acc += len;
        }
        total
    }

    /// The source ranges to read for one track across the whole take, in play order.
    pub fn plan_track(&self, track: &str, total: u64) -> TrackPlan {
        let kept = self.kept_in_order(total);
        self.plan_track_kept(track, &kept, total)
    }

    /// The source ranges to read for the whole take: one [`PartPlan`] with every track, in play
    /// order.
    pub fn plan_take(&self, total: u64, tracks: &[&str]) -> PartPlan {
        if !self.reordered() {
            return self.plan_window(0, total, total, "", tracks);
        }
        let kept = self.kept_in_order(total);
        self.plan_kept(kept, 0, total, "", tracks)
    }

    /// The kept stretches of each chapter in play order (with its name), clipped to the edited
    /// window `[lo, hi)` of a take of `total` frames. Chapters with nothing left are left out.
    pub fn chapter_kept_in(&self, lo: u64, hi: u64, total: u64) -> Vec<(String, Vec<Range<u64>>)> {
        let union = self.cut_union();
        let mut out = Vec::new();
        let mut at = 0u64;
        for c in self.chapters(total) {
            let kept: Vec<Range<u64>> = c
                .readings
                .iter()
                .flat_map(|r| kept_ranges(&union, r.start, r.end))
                .collect();
            let mut mine = Vec::new();
            for r in kept {
                let len = r.end - r.start;
                let (a, b) = (at.max(lo), (at + len).min(hi));
                if a < b {
                    mine.push(r.start + (a - at)..r.start + (b - at));
                }
                at += len;
            }
            if !mine.is_empty() {
                out.push((c.name, mine));
            }
        }
        out
    }

    /// A [`PartPlan`] that reads the raw stretches `kept` one after the other, for every track.
    pub fn plan_ranges(
        &self,
        kept: Vec<Range<u64>>,
        total: u64,
        name: &str,
        tracks: &[&str],
    ) -> PartPlan {
        let src_from = kept.first().map_or(0, |r| r.start);
        self.plan_kept(kept, src_from, total, name, tracks)
    }

    fn plan_kept(
        &self,
        kept: Vec<Range<u64>>,
        src_from: u64,
        total: u64,
        name: &str,
        tracks: &[&str],
    ) -> PartPlan {
        let frames: u64 = kept.iter().map(|r| r.end - r.start).sum();
        let plans = tracks
            .iter()
            .map(|t| self.plan_track_kept(t, &kept, total))
            .collect();
        PartPlan {
            name: name.to_owned(),
            src_from,
            frames,
            tracks: plans,
        }
    }

    /// One [`PartPlan`] per part between the markers ("Each part"). A part that is entirely cut
    /// away is left out. With chapter retakes, one per chapter in play order, holding what is
    /// kept of all its readings.
    pub fn plan_parts(&self, total: u64, tracks: &[&str]) -> Vec<PartPlan> {
        if self.reordered() {
            let union = self.cut_union();
            return self
                .chapters(total)
                .into_iter()
                .filter_map(|c| {
                    let kept: Vec<Range<u64>> = c
                        .readings
                        .iter()
                        .flat_map(|r| kept_ranges(&union, r.start, r.end))
                        .collect();
                    let src_from = kept.first().map_or(c.key, |r| r.start);
                    let plan = self.plan_kept(kept, src_from, total, &c.name, tracks);
                    (plan.frames > 0).then_some(plan)
                })
                .collect();
        }
        let starts = self.part_starts(total);
        let mut out = Vec::new();
        for (i, (from, name)) in starts.iter().enumerate() {
            let to = starts.get(i + 1).map_or(total, |s| s.0);
            let plan = self.plan_window(*from, to, total, name, tracks);
            if plan.frames > 0 {
                out.push(plan);
            }
        }
        out
    }

    /// The source ranges to read for a raw window `[lo, hi)`.
    pub fn plan_window(
        &self,
        lo: u64,
        hi: u64,
        total: u64,
        name: &str,
        tracks: &[&str],
    ) -> PartPlan {
        let kept = kept_ranges(&self.cut_union(), lo, hi);
        let frames: u64 = kept.iter().map(|r| r.end - r.start).sum();
        let plans = tracks
            .iter()
            .map(|t| self.plan_track_kept(t, &kept, total))
            .collect();
        PartPlan {
            name: name.to_owned(),
            src_from: lo,
            frames,
            tracks: plans,
        }
    }

    fn plan_track_kept(&self, track: &str, kept: &[Range<u64>], total: u64) -> TrackPlan {
        let nudge = self.nudge_of(track);
        // This track's silences, made non-overlapping (the earlier one wins).
        let mut sil: Vec<(Range<u64>, SilenceFill)> = Vec::new();
        let mut mine: Vec<&SilenceEntry> =
            self.silences.iter().filter(|s| s.track == track).collect();
        mine.sort_by_key(|s| (s.from, id_num(&s.id)));
        for s in mine {
            let from = sil.last().map_or(s.from, |l| s.from.max(l.0.end));
            if from < s.to {
                sil.push((from..s.to, s.fill));
            }
        }
        let mut pieces: Vec<Piece> = Vec::new();
        let mut out_at = 0;
        let push = |pieces: &mut Vec<Piece>, p: Piece| {
            // Join neighbours that continue each other.
            if let Some(last) = pieces.last_mut() {
                match (last, &p) {
                    (
                        Piece::Source { from, frames, .. },
                        Piece::Source {
                            from: f2,
                            frames: n2,
                            ..
                        },
                    ) if *from + *frames == *f2 => {
                        *frames += *n2;
                        return;
                    }
                    (
                        Piece::Silence {
                            frames, fill: a, ..
                        },
                        Piece::Silence {
                            frames: n2,
                            fill: b,
                            ..
                        },
                    ) if a == b => {
                        *frames += *n2;
                        return;
                    }
                    _ => {}
                }
            }
            pieces.push(p);
        };
        for seg in kept {
            // Split the stretch at the silences, then each plain stretch at the file ends.
            let mut at = seg.start;
            let emit_plain = |pieces: &mut Vec<Piece>, a: u64, b: u64, out_at: &mut u64| {
                if a >= b {
                    return;
                }
                // The track's audio at common time x is raw time x - nudge.
                let src_a = i128::from(a) - i128::from(nudge);
                let src_b = i128::from(b) - i128::from(nudge);
                let len = b - a;
                let lead = (-src_a).clamp(0, i128::from(len)) as u64;
                let lo = src_a.max(0);
                let hi = src_b.min(i128::from(total));
                let body = (hi - lo).clamp(0, i128::from(len - lead)) as u64;
                let tail = len - lead - body;
                if lead > 0 {
                    push(
                        pieces,
                        Piece::Silence {
                            out_at: *out_at,
                            frames: lead,
                            fill: SilenceFill::Digital,
                        },
                    );
                    *out_at += lead;
                }
                if body > 0 {
                    push(
                        pieces,
                        Piece::Source {
                            out_at: *out_at,
                            from: lo as u64,
                            frames: body,
                        },
                    );
                    *out_at += body;
                }
                if tail > 0 {
                    push(
                        pieces,
                        Piece::Silence {
                            out_at: *out_at,
                            frames: tail,
                            fill: SilenceFill::Digital,
                        },
                    );
                    *out_at += tail;
                }
            };
            for (r, fill) in &sil {
                if r.end <= at {
                    continue;
                }
                if r.start >= seg.end {
                    break;
                }
                emit_plain(&mut pieces, at, r.start.max(at), &mut out_at);
                let a = r.start.max(at);
                let b = r.end.min(seg.end);
                push(
                    &mut pieces,
                    Piece::Silence {
                        out_at,
                        frames: b - a,
                        fill: *fill,
                    },
                );
                out_at += b - a;
                at = b;
            }
            emit_plain(&mut pieces, at, seg.end, &mut out_at);
        }
        TrackPlan {
            track: track.to_owned(),
            pieces,
        }
    }
}

fn kept_ranges(union: &[Range<u64>], lo: u64, hi: u64) -> Vec<Range<u64>> {
    let mut kept = Vec::new();
    let mut pos = lo;
    for r in union {
        if r.end <= pos {
            continue;
        }
        if r.start >= hi {
            break;
        }
        if r.start > pos {
            kept.push(pos..r.start);
        }
        pos = r.end.max(pos);
    }
    if pos < hi {
        kept.push(pos..hi);
    }
    kept
}

/// `out(t)` for a merged cut list: `t` minus the cut time before `t`. A `t` inside a cut gives the
/// output position where that cut was.
fn out_of(union: &[Range<u64>], t: u64) -> u64 {
    let mut removed = 0;
    for r in union {
        if r.start >= t {
            break;
        }
        removed += r.end.min(t) - r.start;
    }
    t - removed
}

fn fmt_time(frames: u64, rate: u32) -> String {
    crate::time::clock_text(frames / u64::from(rate.max(1)))
}

impl EditList {
    /// A new, empty list (nothing is written until the first change).
    pub fn new(dir: &Path, rate: u32) -> EditList {
        EditList {
            dir: dir.to_path_buf(),
            rate,
            version: 0,
            next_cut: 1,
            next_silence: 1,
            next_marker: 1,
            next_gain: 1,
            next_step: 1,
            cursor: 0,
            state: EditState::default(),
            steps: Vec::new(),
            load_notes: Vec::new(),
        }
    }

    /// This list with `parts` (raw frame and name) when it has none of its own. In memory only:
    /// nothing is written and there is no history step, so a script's headings can split an export
    /// without becoming an edit.
    pub fn with_default_parts(mut self, parts: &[(u64, String)]) -> EditList {
        if self.state.parts.is_empty() {
            self.state.parts = parts
                .iter()
                .map(|(at, name)| Part {
                    at: *at,
                    name: name.clone(),
                    plays_at: None,
                })
                .collect();
            self.state.parts.sort_by_key(|p| p.at);
        }
        self
    }

    /// Loads `edits.toml` from the take folder, or starts an empty list when there is none.
    pub fn open(dir: &Path, rate: u32) -> Result<EditList> {
        let path = dir.join(EDITS_FILE);
        if !path.exists() {
            return Ok(EditList::new(dir, rate));
        }
        let text = fs::read_to_string(&path)?;
        let f: EditsFile =
            toml::from_str(&text).map_err(|e| Error::Journal(format!("{EDITS_FILE}: {e}")))?;
        if f.schema != EDITS_SCHEMA {
            return Err(Error::Invalid(format!(
                "{EDITS_FILE} has schema {}, this version reads {EDITS_SCHEMA}",
                f.schema
            )));
        }
        if f.rate != rate && rate != 0 {
            return Err(Error::Invalid(format!(
                "{EDITS_FILE} is for {} Hz, the take is {rate} Hz",
                f.rate
            )));
        }
        let mut notes = Vec::new();
        let gains = f
            .gains
            .into_iter()
            .filter_map(|g| g.sanitized(&mut notes))
            .collect();
        let cuts = f
            .cuts
            .into_iter()
            .filter(|c| {
                let ok = c.from < c.to;
                if !ok {
                    notes.push(format!(
                        "{EDITS_FILE}: cut {} ends before it starts and was left out",
                        c.id
                    ));
                }
                ok
            })
            .collect();
        let silences = f
            .silences
            .into_iter()
            .filter(|s| {
                let ok = s.from < s.to;
                if !ok {
                    notes.push(format!(
                        "{EDITS_FILE}: silence {} ends before it starts and was left out",
                        s.id
                    ));
                }
                ok
            })
            .collect();
        // Level changes inside the history are limited the same way, so a redo cannot bring a
        // bad one back. A step that adds a reversed stretch keeps it: `factor_at` is 1.0 there.
        let mut steps = f.steps;
        let mut history_fixed = false;
        for step in &mut steps {
            for c in &mut step.changes {
                if let Change::GainAdded(g) | Change::GainRemoved(g) = c {
                    let mut ignored = Vec::new();
                    if let Some(fixed) = g.clone().sanitized(&mut ignored)
                        && !ignored.is_empty()
                    {
                        *g = fixed;
                        history_fixed = true;
                    }
                }
            }
        }
        if history_fixed {
            notes.push(format!(
                "{EDITS_FILE}: a level change in the undo history was out of range and was limited"
            ));
        }
        Ok(EditList {
            dir: dir.to_path_buf(),
            rate: f.rate,
            version: f.version,
            next_cut: f.next_cut,
            next_silence: f.next_silence,
            next_marker: f.next_marker.max(1),
            next_gain: f.next_gain.max(1),
            next_step: f.next_step,
            cursor: f.cursor.min(steps.len()),
            state: EditState {
                cuts,
                silences,
                nudges: f.nudges,
                parts: f.parts,
                markers: f.markers,
                gains,
            },
            steps,
            load_notes: notes,
        })
    }

    /// Writes `edits.toml` atomically (temporary file, `fdatasync`, `rename`).
    pub fn save(&self) -> Result<()> {
        let f = EditsFile {
            schema: EDITS_SCHEMA,
            version: self.version,
            rate: self.rate,
            next_cut: self.next_cut,
            next_silence: self.next_silence,
            next_marker: self.next_marker,
            next_gain: self.next_gain,
            next_step: self.next_step,
            cursor: self.cursor,
            cuts: self.state.cuts.clone(),
            silences: self.state.silences.clone(),
            nudges: self.state.nudges.clone(),
            parts: self.state.parts.clone(),
            markers: self.state.markers.clone(),
            gains: self.state.gains.clone(),
            steps: self.steps.clone(),
        };
        let text = toml::to_string_pretty(&f).map_err(|e| Error::Journal(e.to_string()))?;
        let tmp = self.dir.join(EDITS_TMP_FILE);
        let mut file = File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp, self.dir.join(EDITS_FILE))?;
        Ok(())
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// What [`EditList::open`] found wrong in a hand-edited or damaged `edits.toml` and repaired
    /// in memory (F10): reversed stretches left out, levels and edges limited. Empty for a list
    /// this program wrote. The file itself is only rewritten by the next change.
    pub fn load_notes(&self) -> &[String] {
        &self.load_notes
    }

    /// Goes up with every change, undo and redo.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn state(&self) -> &EditState {
        &self.state
    }

    pub fn cuts(&self) -> &[Cut] {
        &self.state.cuts
    }

    /// The level changes ([`Op::Gain`]), sorted by id number.
    pub fn gains(&self) -> &[GainEntry] {
        &self.state.gains
    }

    /// The whole history, oldest first. The first [`EditList::cursor`] steps are applied.
    pub fn history(&self) -> &[Step] {
        &self.steps
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor < self.steps.len()
    }

    /// Who made the step Undo would revert, and its label: "Agent removed pauses · Undo".
    pub fn undo_hint(&self) -> Option<(Caller, &str)> {
        self.cursor
            .checked_sub(1)
            .map(|i| (self.steps[i].by, self.steps[i].label.as_str()))
    }

    /// The same for Redo.
    pub fn redo_hint(&self) -> Option<(Caller, &str)> {
        self.steps
            .get(self.cursor)
            .map(|s| (s.by, s.label.as_str()))
    }

    /// The cut time as merged ranges (sorted, not touching).
    pub fn cut_union(&self) -> Vec<Range<u64>> {
        self.state.cut_union()
    }

    /// Output (edited) time of source time `t`. Inside a cut it is where the cut sits.
    pub fn out(&self, t: u64) -> u64 {
        self.state.out(t)
    }

    /// The source time of edited time `o`: the first source frame whose output position is `o`
    /// and which is not cut. Inverse of [`EditList::out`] on kept time.
    pub fn source_at(&self, o: u64) -> u64 {
        self.state.source_at(o)
    }

    /// True when source frame `t` is inside a cut.
    pub fn is_cut(&self, t: u64) -> bool {
        self.state.is_cut(t)
    }

    /// Length after the cuts for a take of `total` frames: `total` minus the union of the cuts
    /// inside `[0, total)`.
    pub fn edited_len(&self, total: u64) -> u64 {
        self.state.edited_len(total)
    }

    fn check_version(&self, expect: Option<u64>) -> Result<()> {
        match expect {
            Some(e) if e != self.version => Err(Error::VersionMismatch {
                expected: e,
                actual: self.version,
            }),
            _ => Ok(()),
        }
    }

    /// Does `ops` as one history step. Fails, and changes nothing, when an op is wrong or when
    /// `expect_version` is set and no longer matches. Saves the file.
    pub fn apply(
        &mut self,
        by: Caller,
        label: &str,
        ops: &[Op],
        expect_version: Option<u64>,
        now: CivilTime,
    ) -> Result<Applied> {
        self.apply_with_tool(by, label, None, ops, expect_version, now)
    }

    /// Does `ops` as one history step, tagging the step with an optional tool identifier (e.g.
    /// `"tighten-pauses"`).
    pub fn apply_with_tool(
        &mut self,
        by: Caller,
        label: &str,
        tool: Option<&str>,
        ops: &[Op],
        expect_version: Option<u64>,
        now: CivilTime,
    ) -> Result<Applied> {
        self.check_version(expect_version)?;
        let step_id = self.next_step;
        let mut work = self.state.clone();
        let mut ids = (
            self.next_cut,
            self.next_silence,
            self.next_marker,
            self.next_gain,
        );
        let mut changes = Vec::new();
        for op in ops {
            Self::plan_op(&mut work, &mut ids, &mut changes, op, by, step_id)?;
        }
        if changes.is_empty() {
            return Err(Error::Invalid("nothing to change".into()));
        }
        (
            self.next_cut,
            self.next_silence,
            self.next_marker,
            self.next_gain,
        ) = ids;
        self.commit_step(by, label, tool, Vec::new(), work, changes, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_step(
        &mut self,
        by: Caller,
        label: &str,
        tool: Option<&str>,
        reverted_steps: Vec<u64>,
        work: EditState,
        changes: Vec<Change>,
        now: CivilTime,
    ) -> Result<Applied> {
        let step_id = self.next_step;
        self.state = work;
        self.next_step += 1;
        self.steps.truncate(self.cursor);
        self.steps.push(Step {
            id: step_id,
            by,
            label: label.to_owned(),
            time: now.to_iso(),
            tool: tool.map(str::to_owned),
            reverted: false,
            reverted_steps,
            changes,
        });
        self.cursor = self.steps.len();
        if self.steps.len() > MAX_STEPS {
            let drop = self.steps.len() - MAX_STEPS;
            self.steps.drain(..drop);
            self.cursor -= drop;
        }
        self.version += 1;
        self.save()?;
        Ok(Applied {
            version: self.version,
            step: step_id,
            by,
            label: label.to_owned(),
        })
    }

    fn plan_op(
        work: &mut EditState,
        ids: &mut (u64, u64, u64, u64),
        changes: &mut Vec<Change>,
        op: &Op,
        by: Caller,
        step: u64,
    ) -> Result<()> {
        let mut push = |work: &mut EditState, c: Change| {
            work.apply_change(&c);
            changes.push(c);
        };
        match op {
            Op::Cut { from, to, why } => {
                if from >= to {
                    return Err(Error::Invalid("a cut must end after it starts".into()));
                }
                let id = format!("c{}", ids.0);
                ids.0 += 1;
                push(
                    work,
                    Change::CutAdded(Cut {
                        id,
                        from: *from,
                        to: *to,
                        why: why.clone(),
                        by,
                        step,
                    }),
                );
            }
            Op::Restore { id } => {
                let cut = work
                    .cuts
                    .iter()
                    .find(|c| &c.id == id)
                    .cloned()
                    .ok_or_else(|| Error::Invalid(format!("no cut {id}")))?;
                push(work, Change::CutRemoved(cut));
            }
            Op::RestoreRange { from, to } => {
                if from >= to {
                    return Err(Error::Invalid("an empty range".into()));
                }
                let hit: Vec<Cut> = work
                    .cuts
                    .iter()
                    .filter(|c| c.from < *to && *from < c.to)
                    .cloned()
                    .collect();
                if hit.is_empty() {
                    return Err(Error::Invalid("nothing is cut there".into()));
                }
                for c in hit {
                    push(work, Change::CutRemoved(c.clone()));
                    if c.from < *from {
                        let mut left = c.clone();
                        left.to = *from;
                        push(work, Change::CutAdded(left));
                    }
                    if c.to > *to {
                        let mut right = c.clone();
                        right.id = format!("c{}", ids.0);
                        ids.0 += 1;
                        right.from = *to;
                        push(work, Change::CutAdded(right));
                    }
                }
            }
            Op::Split { at, name } => {
                if work.parts.iter().any(|p| p.at == *at) {
                    return Err(Error::Invalid("there is a part boundary there".into()));
                }
                push(
                    work,
                    Change::PartAdded(Part {
                        at: *at,
                        name: name.clone(),
                        plays_at: None,
                    }),
                );
            }
            Op::SplitRetake { at, name, plays_at } => {
                if *at == 0 || work.parts.iter().any(|p| p.at == *at) {
                    return Err(Error::Invalid("there is a part boundary there".into()));
                }
                if plays_at >= at {
                    return Err(Error::Invalid(
                        "a retake plays where an earlier part plays".into(),
                    ));
                }
                push(
                    work,
                    Change::PartAdded(Part {
                        at: *at,
                        name: name.clone(),
                        plays_at: Some(*plays_at),
                    }),
                );
            }
            Op::RemovePart { at } => {
                let p = work
                    .parts
                    .iter()
                    .find(|p| p.at == *at)
                    .cloned()
                    .ok_or_else(|| Error::Invalid("no part boundary there".into()))?;
                push(work, Change::PartRemoved(p));
            }
            Op::Silence {
                track,
                from,
                to,
                fill,
            } => {
                if from >= to {
                    return Err(Error::Invalid("silence must end after it starts".into()));
                }
                let id = format!("s{}", ids.1);
                ids.1 += 1;
                push(
                    work,
                    Change::SilenceAdded(SilenceEntry {
                        id,
                        track: track.clone(),
                        from: *from,
                        to: *to,
                        fill: *fill,
                    }),
                );
            }
            Op::RemoveSilence { id } => {
                let s = work
                    .silences
                    .iter()
                    .find(|s| &s.id == id)
                    .cloned()
                    .ok_or_else(|| Error::Invalid(format!("no silence {id}")))?;
                push(work, Change::SilenceRemoved(s));
            }
            Op::Nudge { track, samples } => {
                let from = work.nudge_of(track);
                if from != *samples {
                    push(
                        work,
                        Change::NudgeSet {
                            track: track.clone(),
                            from,
                            to: *samples,
                        },
                    );
                }
            }
            Op::AddMarker { frame, kind, label } => {
                let id = format!("em{}", ids.2);
                ids.2 += 1;
                push(
                    work,
                    Change::MarkerAdded(EditMarker {
                        id,
                        frame: *frame,
                        kind: *kind,
                        label: label.clone(),
                        by,
                    }),
                );
            }
            Op::RemoveMarker { id } => {
                let m = work
                    .markers
                    .iter()
                    .find(|m| &m.id == id)
                    .cloned()
                    .ok_or_else(|| Error::Invalid(format!("no marker {id}")))?;
                push(work, Change::MarkerRemoved(m));
            }
            Op::Gain {
                track,
                from,
                to,
                gain_mdb,
                fade_ms,
                why,
            } => {
                if from >= to {
                    return Err(Error::Invalid(
                        "a level change must end after it starts".into(),
                    ));
                }
                if !GAIN_MDB_RANGE.contains(gain_mdb) {
                    return Err(Error::Invalid(format!(
                        "a level change must be between {} and {} dB",
                        GAIN_MDB_RANGE.start() / 1000,
                        GAIN_MDB_RANGE.end() / 1000
                    )));
                }
                if *gain_mdb == 0 {
                    return Err(Error::Invalid(
                        "a level change of 0 dB changes nothing".into(),
                    ));
                }
                if *fade_ms > GAIN_MAX_FADE_MS {
                    return Err(Error::Invalid(format!(
                        "a level change fades over at most {GAIN_MAX_FADE_MS} ms"
                    )));
                }
                // F8: running "Reduce breaths" or "Fix pops" again replaces the level change of
                // the same kind (`why`) on the same track where they overlap, instead of stacking
                // (-20 dB twice must stay -20 dB, not become -40 dB). Changes made earlier in this
                // same step are kept, and Undo brings the old ones back.
                let replaced: Vec<GainEntry> = work
                    .gains
                    .iter()
                    .filter(|g| {
                        g.step != step
                            && g.why == *why
                            && g.track == *track
                            && g.from < *to
                            && *from < g.to
                    })
                    .cloned()
                    .collect();
                for g in replaced {
                    push(work, Change::GainRemoved(g));
                }
                let id = format!("g{}", ids.3);
                ids.3 += 1;
                push(
                    work,
                    Change::GainAdded(GainEntry {
                        id,
                        track: track.clone(),
                        from: *from,
                        to: *to,
                        gain_mdb: *gain_mdb,
                        fade_ms: *fade_ms,
                        why: why.clone(),
                        by,
                        step,
                    }),
                );
            }
            Op::RemoveGain { id } => {
                let g = work
                    .gains
                    .iter()
                    .find(|g| &g.id == id)
                    .cloned()
                    .ok_or_else(|| Error::Invalid(format!("no level change {id}")))?;
                push(work, Change::GainRemoved(g));
            }
        }
        Ok(())
    }

    /// Undoes the last applied step. The step stays in the history so it can be redone.
    pub fn undo(&mut self, expect_version: Option<u64>) -> Result<Applied> {
        self.check_version(expect_version)?;
        let i = self
            .cursor
            .checked_sub(1)
            .ok_or_else(|| Error::Invalid("nothing to undo".into()))?;
        for c in self.steps[i].changes.iter().rev() {
            self.state.apply_change(&c.inverse());
        }
        let unrevert = self.steps[i].reverted_steps.clone();
        if !unrevert.is_empty() {
            for s in &mut self.steps[..i] {
                if unrevert.contains(&s.id) {
                    s.reverted = false;
                }
            }
        }
        self.cursor = i;
        self.version += 1;
        self.save()?;
        let s = &self.steps[i];
        Ok(Applied {
            version: self.version,
            step: s.id,
            by: s.by,
            label: s.label.clone(),
        })
    }

    /// Does the undone step again.
    pub fn redo(&mut self, expect_version: Option<u64>) -> Result<Applied> {
        self.check_version(expect_version)?;
        let i = self.cursor;
        if i >= self.steps.len() {
            return Err(Error::Invalid("nothing to redo".into()));
        }
        for c in &self.steps[i].changes {
            self.state.apply_change(c);
        }
        let re_revert = self.steps[i].reverted_steps.clone();
        if !re_revert.is_empty() {
            for s in &mut self.steps[..i] {
                if re_revert.contains(&s.id) {
                    s.reverted = true;
                }
            }
        }
        self.cursor = i + 1;
        self.version += 1;
        self.save()?;
        let s = &self.steps[i];
        Ok(Applied {
            version: self.version,
            step: s.id,
            by: s.by,
            label: s.label.clone(),
        })
    }

    /// Shorthand for one cut, labelled "Cut m:ss-m:ss".
    pub fn cut(
        &mut self,
        by: Caller,
        from: u64,
        to: u64,
        why: &str,
        now: CivilTime,
    ) -> Result<Applied> {
        let label = format!(
            "Cut {}-{}",
            fmt_time(from, self.rate),
            fmt_time(to, self.rate)
        );
        self.apply(
            by,
            &label,
            &[Op::Cut {
                from,
                to,
                why: why.to_owned(),
            }],
            None,
            now,
        )
    }

    /// True when there is at least one applied, un-reverted assistant-authored
    /// ([`Caller::Agent`]) step with `id >= since_step`.
    pub fn can_revert_agent_since(&self, since_step: u64) -> bool {
        self.steps[..self.cursor]
            .iter()
            .any(|s| s.id >= since_step && s.by == Caller::Agent && !s.reverted)
    }

    /// Reverts all assistant-authored ([`Caller::Agent`]) edit operations from `since_step`
    /// onwards as **one** new undoable history step ("Revert the assistant's changes since
    /// step N", research 05 section 6.4).
    ///
    /// Interleaved [`Caller::User`] steps are preserved unless an assistant step already
    /// overwrote them. Fails with [`Error::VersionMismatch`] when `expect_version` does not
    /// match, or [`Error::Invalid`] when there are no applied assistant changes from `since_step`
    /// onwards.
    pub fn revert_agent_since(
        &mut self,
        since_step: u64,
        expect_version: Option<u64>,
        now: CivilTime,
    ) -> Result<Applied> {
        self.check_version(expect_version)?;
        let applied = &self.steps[..self.cursor];
        if !applied
            .iter()
            .any(|s| s.id >= since_step && s.by == Caller::Agent && !s.reverted)
        {
            return Err(Error::Invalid(format!(
                "no assistant changes to revert since step {since_step}"
            )));
        }

        let mut work = self.state.clone();
        let mut changes = Vec::new();
        let mut reverted_ids = Vec::new();
        let mut push = |work: &mut EditState, c: Change| {
            work.apply_change(&c);
            changes.push(c);
        };

        for step in applied
            .iter()
            .rev()
            .filter(|s| s.id >= since_step && s.by == Caller::Agent && !s.reverted)
        {
            reverted_ids.push(step.id);
            for c in step.changes.iter().rev() {
                match c {
                    Change::CutAdded(cut) => {
                        if let Some(current) = work.cuts.iter().find(|x| x.id == cut.id).cloned() {
                            push(&mut work, Change::CutRemoved(current));
                        }
                    }
                    Change::CutRemoved(cut) => {
                        if !work.cuts.iter().any(|x| x.id == cut.id) {
                            push(&mut work, Change::CutAdded(cut.clone()));
                        }
                    }
                    Change::SilenceAdded(sil) => {
                        if let Some(current) =
                            work.silences.iter().find(|x| x.id == sil.id).cloned()
                        {
                            push(&mut work, Change::SilenceRemoved(current));
                        }
                    }
                    Change::SilenceRemoved(sil) => {
                        if !work.silences.iter().any(|x| x.id == sil.id) {
                            push(&mut work, Change::SilenceAdded(sil.clone()));
                        }
                    }
                    Change::PartAdded(part) => {
                        if work.parts.iter().any(|x| x == part) {
                            push(&mut work, Change::PartRemoved(part.clone()));
                        }
                    }
                    Change::PartRemoved(part) => {
                        if !work.parts.iter().any(|x| x.at == part.at) {
                            push(&mut work, Change::PartAdded(part.clone()));
                        }
                    }
                    Change::NudgeSet { track, from, to } => {
                        if work.nudge_of(track) == *to {
                            push(
                                &mut work,
                                Change::NudgeSet {
                                    track: track.clone(),
                                    from: *to,
                                    to: *from,
                                },
                            );
                        }
                    }
                    Change::MarkerAdded(marker) => {
                        if let Some(current) =
                            work.markers.iter().find(|x| x.id == marker.id).cloned()
                        {
                            push(&mut work, Change::MarkerRemoved(current));
                        }
                    }
                    Change::MarkerRemoved(marker) => {
                        if !work.markers.iter().any(|x| x.id == marker.id) {
                            push(&mut work, Change::MarkerAdded(marker.clone()));
                        }
                    }
                    Change::GainAdded(gain) => {
                        if let Some(current) = work.gains.iter().find(|x| x.id == gain.id).cloned()
                        {
                            push(&mut work, Change::GainRemoved(current));
                        }
                    }
                    Change::GainRemoved(gain) => {
                        if !work.gains.iter().any(|x| x.id == gain.id) {
                            push(&mut work, Change::GainAdded(gain.clone()));
                        }
                    }
                }
            }
        }

        // Remove any split cut fragments originating from an assistant step >= since_step
        // (for instance after a user `RestoreRange` split an assistant cut).
        let leftover: Vec<Cut> = work
            .cuts
            .iter()
            .filter(|c| c.by == Caller::Agent && c.step >= since_step)
            .cloned()
            .collect();
        for c in leftover {
            push(&mut work, Change::CutRemoved(c));
        }

        if changes.is_empty() {
            return Err(Error::Invalid(format!(
                "no assistant changes to revert since step {since_step}"
            )));
        }

        for s in &mut self.steps[..self.cursor] {
            if reverted_ids.contains(&s.id) {
                s.reverted = true;
            }
        }
        let label = format!("Revert assistant changes since step {since_step}");
        self.commit_step(
            Caller::User,
            &label,
            Some("revert-assistant"),
            reverted_ids,
            work,
            changes,
            now,
        )
    }

    // ----- Export -----

    /// The part starts in raw time for a take of `total` frames: sorted, unique, first is 0.
    /// A boundary inside a cut moves to the end of the cut; one at or past `total` is dropped.
    /// Each start comes with the part name.
    pub fn part_starts(&self, total: u64) -> Vec<(u64, String)> {
        self.state.part_starts(total)
    }

    /// The source ranges to read for one track across the whole take.
    pub fn plan_track(&self, track: &str, total: u64) -> TrackPlan {
        self.state.plan_track(track, total)
    }

    /// The chapters in play order, each with its readings ([`EditState::chapters`]).
    pub fn chapters(&self, total: u64) -> Vec<ChapterSpan> {
        self.state.chapters(total)
    }

    /// The source ranges to read for the whole take: one [`PartPlan`] with every track.
    pub fn plan_take(&self, total: u64, tracks: &[&str]) -> PartPlan {
        self.state.plan_take(total, tracks)
    }

    /// One [`PartPlan`] per part between the markers ("Each part"). A part that is entirely cut
    /// away is left out.
    pub fn plan_parts(&self, total: u64, tracks: &[&str]) -> Vec<PartPlan> {
        self.state.plan_parts(total, tracks)
    }

    /// The source ranges to read for a raw window `[lo, hi)`.
    pub fn plan_window(
        &self,
        lo: u64,
        hi: u64,
        total: u64,
        name: &str,
        tracks: &[&str],
    ) -> PartPlan {
        self.state.plan_window(lo, hi, total, name, tracks)
    }
}
