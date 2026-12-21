//! Cutting in the tracks (research 05, 6.3 and 6.4; phase S9; D17.16, D17.17, D17.29): the edits
//! of a take are a list in the service (`edits.toml`), the recording files never change, and
//! every cut can be brought back.
//!
//! **What you can do.** Cut the selection on every track (Delete or Ctrl+X, or the scissors in
//! the timeline bar), or silence it on one track when the selection is held to that track (Ctrl
//! while dragging): cutting one track alone would pull it out of sync with the others, so one
//! track is silenced and keeps its length (research 05, 6.1). Split the take into parts at the
//! playhead (Ctrl+I). Click a cut to pick it: in Original the hatched stretch, in Edited its seam.
//! A picked cut shows a small menu with "Restore cut" and "Play around cut" (Shift+click on a seam
//! plays around it at once). In Original the edges of every cut can be dragged; they snap like
//! the timeline (Alt drags freely). A picked edge, or a picked end of the selection (click it),
//! moves 10 ms with `,` and `.`, and a focused edge with the arrow keys. Original and Edited stay
//! the timeline's toggle. Each change is one undo step.
//!
//! **When.** Editing is off while recording, and the bar says why. It is on while paused (within
//! frames recorded so far) and after Stop (research 05, 6.3, D17.29).
//!
//! **Undo.** Ctrl+Z and Ctrl+Shift+Z (or Ctrl+Y) undo in the region you used last (research 05,
//! 6.4): after a change in the mixer (a fader, a stage, a voice, mute or solo) they go to the
//! mixer's own history; after anything in the tracks (an edit, the playhead, a selection, Clean
//! up) to the take's edits. The bar says what was undone ("Undid: Cut 12:31.0–12:34.0").
//!
//! **Versions.** Every edit, undo, redo and revert carries the version this window last read
//! (`expect_version`) and reads the history right after. When the edits changed in the meantime
//! (the assistant cut something), the service refuses, the read brings the new state, and the bar
//! says so in one line. Going back several steps in the history is one undo or redo at a time,
//! each with the version the last one gave.
//!
//! **Playback.** Space plays from the playhead (or stops), Shift+Space plays the selection, and
//! "Play around cut" plays 2 s before and after a seam (`StudioPlay` takes edited frames, so cut
//! time is skipped in both views). The playhead runs on the clock from the service's
//! `PlaybackState` until it says Paused or Stopped or the range ends; only then does this panel
//! ask for frames (about 30 a second), never in idle.
//!
//! The history drawer is in `history.rs`.

use super::history;
use super::keymap::Command;
use super::kit;
use super::state::{Selection, StudioAction, StudioView, TimelineCmd};
use super::timeline;
use super::waveform::Axis;
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_CARD, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, Event, EventFilter, Id, Key, Label, Layout,
    Modifiers, Rect, Response, RichText, Role, Sense, Stroke, StrokeKind, Ui, UiBuilder,
    WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    PlaybackState, PlaybackStatus, Request, Response as Answer, StudioCaller, StudioCut,
    StudioEditApplied, StudioEditOp, StudioMarkerKind, StudioNewMarker, StudioSilenceFill,
    StudioTakeDetail, StudioTransportState,
};

/// "Play around cut" plays this long before and after the seam (research 05, 6.3).
pub const AROUND_SECS: f64 = 2.0;
/// A click this close to a seam or an edge picks it, in points.
pub const EDGE_PX: f32 = 4.0;
/// One press of `,` or `.` (or an arrow on a focused edge) moves this far, in milliseconds.
pub const NUDGE_MS: i32 = 10;
/// From this bar width the edit tools have words.
pub const TOOL_WORDS: f32 = 1100.0;
/// Below this bar width Split and Play are left to their keys.
pub const TOOL_ROOM: f32 = 760.0;
/// Frames a second while playing (the playhead only).
const PLAY_FPS: f32 = 60.0;
/// The picked cut's menu: width and height.
const MENU_W: f32 = 300.0;
const MENU_H: f32 = 96.0;
/// What the bar says when the edits changed under this window.
pub const CHANGED: &str =
    "The edits changed in the meantime, so they were read again. Try once more.";
/// Why nothing can be edited while recording.
pub const OFF_WHILE_RECORDING: &str = "Editing is off while recording. Pause or stop to edit.";

/// What the edit tools ask for. Turned into requests by [`requests`].
#[derive(Clone, Debug, PartialEq)]
pub enum EditCmd {
    /// Cut the selection on every track, or silence it on its one track.
    Cut,
    /// Cut the selection on every track (even if held to one track).
    CutAll,
    /// Silence the selection on one specific track, keeping all tracks in sync.
    SilenceTrack(String),
    /// Cut everything from the start of the take up to the playhead.
    CutBeforePlayhead,
    /// Cut everything from the playhead to the end of the take.
    CutAfterPlayhead,
    /// A part boundary at the playhead.
    Split,
    /// Cut the whole take in Edited ("Clear everything"): one undoable step, nothing deleted.
    ClearAll,
    /// A split point on every track at the playhead ("Split at playhead", like a blade).
    SplitAtPlayhead,
    /// A split point on every track at this raw frame (a click in blade mode).
    SplitAt(u64),
    /// Bring these cuts back.
    Restore(Vec<String>),
    /// One cut from `from` to `to` instead (an edge was dragged or nudged).
    MoveEdge {
        /// Cut id.
        id: String,
        /// New first frame.
        from: u64,
        /// New end frame.
        to: u64,
    },
    /// Move the picked edge (or end of the selection) by this many milliseconds.
    Nudge(i32),
    /// Undo the last edit step.
    Undo,
    /// Redo it.
    Redo,
    /// Go back (or forward) to this history position: the number of steps applied.
    GoTo(usize),
    /// Undo every assistant step from this step on, as one new step.
    RevertSince(u64),
    /// Play [`AROUND_SECS`] before and after the seam of the cut covering raw `from..to`.
    PlayAround {
        /// The cut's first raw frame.
        from: u64,
        /// Its end.
        to: u64,
    },
    /// Play the selection.
    PlaySelection,
    /// Play from the playhead, or stop when playing.
    PlayStop,
    /// Stop playback.
    Stop,
    /// Open or close the history drawer.
    History(bool),
    /// Esc: drop what is picked, else close the history.
    Escape,
    /// Give a take a new display name (non-destructive: `take.toml` only).
    RenameTake {
        /// Take id.
        take: String,
        /// The new name.
        name: String,
    },
}

impl EditCmd {
    /// Changes and reads are answered in the timeline bar (`edit.rs` reads the history after
    /// each and tells a changed version from another refusal); playback refusals are notices.
    pub fn quiet(&self) -> bool {
        !matches!(
            self,
            EditCmd::PlayAround { .. } | EditCmd::PlaySelection | EditCmd::PlayStop | EditCmd::Stop
        )
    }

    /// What it does, for "Couldn't …".
    pub fn doing(&self) -> &'static str {
        match self {
            EditCmd::Cut | EditCmd::CutAll => "cut the selection",
            EditCmd::SilenceTrack(_) => "silence the selection",
            EditCmd::CutBeforePlayhead => "cut before the playhead",
            EditCmd::CutAfterPlayhead => "cut after the playhead",
            EditCmd::Split => "split the take",
            EditCmd::ClearAll => "clear the take",
            EditCmd::SplitAtPlayhead | EditCmd::SplitAt(_) => "split the take",
            EditCmd::Restore(_) => "restore the cut",
            EditCmd::MoveEdge { .. } | EditCmd::Nudge(_) => "move the cut",
            EditCmd::Undo => "undo the edit",
            EditCmd::Redo => "redo the edit",
            EditCmd::GoTo(_) => "go back in the history",
            EditCmd::RevertSince(_) => "undo the assistant's edits",
            EditCmd::RenameTake { .. } => "rename the take",
            EditCmd::PlayAround { .. } | EditCmd::PlaySelection | EditCmd::PlayStop => {
                "play the take"
            }
            EditCmd::Stop => "stop playback",
            EditCmd::History(_) => "read the history",
            EditCmd::Escape => "pick the cut",
        }
    }
}

/// What a key asks of the edit tools (`keymap.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKey {
    /// Delete, Ctrl+X.
    Cut,
    /// Ctrl+[.
    CutBeforePlayhead,
    /// Ctrl+].
    CutAfterPlayhead,
    /// Ctrl+I.
    Split,
    /// Ctrl+\: a split point at the playhead.
    SplitAtPlayhead,
    /// Ctrl+H.
    History,
    /// Alt+, or Alt+. (10 ms edge nudge).
    EdgeNudge(i32),
    /// Space.
    PlayStop,
    /// Shift+Space.
    PlaySelection,
}

/// One end of a stretch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum End {
    /// The first frame.
    From,
    /// The end frame.
    To,
}

/// What a click picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Picked {
    /// A cut, by the raw stretch it covers (its id changes when an edge moves). `seam`: picked
    /// at its seam in Edited, so it stands for every cut inside the stretch. `edge`: one edge.
    Cut {
        /// First raw frame.
        from: u64,
        /// End raw frame.
        to: u64,
        /// Every cut inside `from..to` (a seam), or the one cut with exactly these edges.
        seam: bool,
        /// The edge `,` and `.` move.
        edge: Option<End>,
    },
    /// An end of the selection.
    Selection(End),
}

/// Where Ctrl+Z goes: the region used last (research 05, 6.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Region {
    /// The take's edits.
    #[default]
    Tracks,
    /// The mixer's own history.
    Mixer,
}

/// Playback as this window follows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Play {
    /// The take playing.
    pub take: String,
    /// Edited frame at `at`.
    pub from: u64,
    /// Earliest edited frame in the active range (`0` when playing in reverse).
    pub bounds_from: u64,
    /// Where it ends, in edited frames.
    pub to: u64,
    /// When `from` was heard (egui time).
    pub at: f64,
    /// Frames a second.
    pub rate: u32,
    /// Playback speed multiplier (`-4.0..=4.0`).
    pub speed: f32,
    /// True when playing in raw recording frames rather than edited frames.
    pub raw: bool,
    /// Paused at `from`.
    pub paused: bool,
    /// The edited axis it counts in: the edits as they were when it started. Someone else's edit
    /// changes the take, not what is being played.
    pub axis: Axis,
    /// The service's end of it, which tells one playback from the next.
    total: u64,
}

impl Play {
    /// The raw frame heard at its own frame `at`.
    pub fn raw_frame(&self, at: u64) -> u64 {
        if self.raw {
            at
        } else {
            self.axis.frame_at(at as f64)
        }
    }

    /// The edited frame playing at egui time `t`.
    pub fn frame(&self, t: f64) -> u64 {
        if self.paused {
            return self.from;
        }
        let dt = (t - self.at).max(0.0);
        let delta = dt * f64::from(self.rate) * f64::from(self.speed);
        if self.speed < 0.0 {
            (self.from as f64 + delta)
                .max(self.bounds_from as f64)
                .round() as u64
        } else {
            ((self.from as f64 + delta).max(0.0).round() as u64).min(self.to)
        }
    }
}

/// An edge being dragged.
#[derive(Clone, Debug, PartialEq)]
struct Drag {
    id: String,
    end: End,
    /// Where it is now, in raw frames.
    at: u64,
    from: u64,
    to: u64,
}

/// What kind of change is on its way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Edit,
    Undo,
    Redo,
    Revert,
    Walk,
}

/// A change sent and not answered yet.
#[derive(Clone, Debug, PartialEq)]
struct Pending {
    take: String,
    expect: Option<u64>,
    kind: Kind,
    acked: bool,
    /// What it does, for "Couldn't …".
    doing: &'static str,
    /// What the bar says when it is done (the step's own label otherwise).
    said: Option<String>,
    /// The selection and the playhead before it, to put back when it is refused.
    was: Option<(Option<Selection>, u64)>,
}

impl Pending {
    fn new(take: &str, expect: Option<u64>, kind: Kind) -> Self {
        Pending {
            take: take.to_owned(),
            expect,
            kind,
            acked: false,
            doing: "go back in the history",
            said: None,
            was: None,
        }
    }
}

/// Several undos or redos, one at a time.
#[derive(Clone, Debug, PartialEq)]
struct Walk {
    take: String,
    undo: bool,
    /// Steps still to send after the one on its way.
    left: usize,
    /// The history position it ends at.
    to: usize,
}

/// The edit tools' own state in this window.
#[derive(Clone, Debug, Default)]
pub struct EditUi {
    /// The history drawer is open.
    pub history_open: bool,
    /// Blade mode: a click on the tracks sets a split point there (B, like a video editor).
    pub blade: bool,
    /// What a click picked.
    pub picked: Option<Picked>,
    /// One line in the timeline bar: what was undone, why something did not happen.
    pub note: Option<String>,
    /// True when `note` is an applied edit that can offer a clickable "Undo" action in the bar.
    pub note_undo: bool,
    /// True when `note` says why something did not happen.
    pub note_warn: bool,
    /// Track name whose selection context menu is open.
    pub(super) menu_track: Option<String>,
    /// Playback, while it runs.
    pub play: Option<Play>,
    /// Where Ctrl+Z goes.
    pub last: Region,
    /// The take these are for.
    take: Option<String>,
    drag: Option<Drag>,
    pending: Option<Pending>,
    walk: Option<Walk>,
    /// The range and speed of the last `StudioPlay`, in edited frames.
    asked_play: Option<(u64, Option<u64>, f32)>,
    /// True when the latest playback request was `StudioScrub` (40 ms slice, no continuous timer).
    pub(super) asked_scrub: bool,
    /// The history was asked for this take and version.
    read_for: Option<(String, u64)>,
    /// Where the history drawer was drawn last.
    pub(super) drawer: Option<Rect>,
}

impl EditUi {
    /// The note says why something did not happen.
    pub(super) fn refused(&self) -> bool {
        self.note_warn && self.note.is_some()
    }

    /// The cut whose edge is dragged: its stretch as it would be, and the edge.
    pub(super) fn dragged(&self) -> Option<(u64, u64, u64)> {
        self.drag.as_ref().map(|d| match d.end {
            End::From => (d.at, d.to, d.at),
            End::To => (d.from, d.at, d.at),
        })
    }
}

// ---- requests -------------------------------------------------------------------------------

/// Why nothing can be edited now, or `None`.
pub fn blocked(view: &StudioView) -> Option<&'static str> {
    if view.take.is_none() {
        return Some("Open a take first.");
    }
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            Some(OFF_WHILE_RECORDING)
        }
        _ => None,
    }
}

/// What is still heard of the shown take: (nothing before the playhead, nothing after it,
/// nothing at all), for "Clear…" (`fresh.rs`).
pub(super) fn heard_around_playhead(view: &StudioView) -> (bool, bool, bool) {
    let limit = editable_frames(view);
    let at = view.timeline.playhead.min(limit);
    let heard = edited_axis(view);
    (
        heard.frames(0, at) == 0,
        heard.frames(at, limit) == 0,
        heard.frames(0, limit) == 0,
    )
}

/// The take's split points ("Split at playhead"), raw frames, sorted.
pub fn split_points(take: &StudioTakeDetail) -> Vec<u64> {
    let mut v: Vec<u64> = take
        .markers
        .iter()
        .filter(|m| m.kind == StudioMarkerKind::Split)
        .map(|m| m.frame)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The piece between the split points around raw frame `at`: `[from, to)`, the take's start and
/// end standing in where there is no split point. `None` when the take has no split points.
pub fn piece_at(take: &StudioTakeDetail, at: u64, limit: u64) -> Option<(u64, u64)> {
    let points = split_points(take);
    if points.is_empty() {
        return None;
    }
    let from = points
        .iter()
        .rev()
        .find(|&&p| p <= at)
        .copied()
        .unwrap_or(0);
    let to = points
        .iter()
        .find(|&&p| p > at)
        .copied()
        .unwrap_or(limit)
        .min(limit);
    (from < to).then_some((from, to))
}

/// Why nothing can be played now, or `None`.
pub(super) fn play_blocked(view: &StudioView) -> Option<&'static str> {
    if view.take.is_none() {
        return Some("Open a take first.");
    }
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            Some("Playback waits while recording. Pause or stop first.")
        }
        _ => None,
    }
}

/// The one recorded track the selection is held to, or `None` when it covers every track (a
/// selection held to the mix lane covers them all too).
pub fn one_track(view: &StudioView) -> Option<String> {
    let t = view.selection.as_ref()?.track.as_deref()?;
    let take = view.take.as_ref()?;
    take.summary
        .tracks
        .iter()
        .any(|x| x.name == t)
        .then(|| t.to_owned())
}

/// The frames that can be edited: the take as far as it is recorded.
pub fn editable_frames(view: &StudioView) -> u64 {
    let Some(t) = view.take.as_ref() else {
        return 0;
    };
    let tracks = t.summary.tracks.iter().map(|x| x.frames).max().unwrap_or(0);
    let mut n = t.summary.frames.max(tracks);
    if view.is_live() && view.status.take_id.as_deref() == Some(t.summary.id.as_str()) {
        n = n.max(view.status.position_frames);
    }
    n
}

/// The edited axis of the shown take (cut time out), what `StudioPlay` counts in.
fn edited_axis(view: &StudioView) -> Axis {
    let cuts = view.take.as_ref().map_or(&[][..], |t| &t.edits.cuts[..]);
    let parts = view.take.as_ref().map_or(&[][..], |t| &t.edits.parts[..]);
    Axis::new(cuts, editable_frames(view), true).with_parts(parts)
}

/// A place on the take, to the millisecond (`look_pro::precise`): `12:31.200`.
pub fn clock(frames: u64, rate: u32) -> String {
    look_pro::precise(frames as f64 / f64::from(rate.max(1)))
}

/// A stretch, `12:20.0–12:31.2`.
pub fn span(from: u64, to: u64, rate: u32) -> String {
    format!("{}\u{2013}{}", clock(from, rate), clock(to, rate))
}

/// The cuts a pick stands for: every cut inside a seam's stretch, or the one cut with exactly
/// those edges (the newest when two are the same).
pub fn cuts_of<'a>(take: &'a StudioTakeDetail, picked: &Picked) -> Vec<&'a StudioCut> {
    let Picked::Cut { from, to, seam, .. } = picked else {
        return Vec::new();
    };
    let cuts = take.edits.cuts.iter();
    if *seam {
        cuts.filter(|c| c.from >= *from && c.to <= *to).collect()
    } else {
        cuts.filter(|c| c.from == *from && c.to == *to)
            .max_by_key(|c| c.step)
            .into_iter()
            .collect()
    }
}

/// The requests for `cmd`, after its local part (picking, playback state, the drawer).
pub fn requests(view: &mut StudioView, cmd: EditCmd) -> Vec<Request> {
    match cmd {
        EditCmd::Escape => {
            if std::mem::take(&mut view.edit.blade) {
                return Vec::new();
            }
            if view.edit.picked.take().is_none() {
                view.edit.history_open = false;
            }
            Vec::new()
        }
        EditCmd::History(open) => {
            view.edit.history_open = open;
            // One drawer at a time: the history closes Clean up (and a sheet closes the history).
            if open {
                view.sheet = None;
            }
            match (open, view.shown_take()) {
                (true, Some(take)) => vec![Request::StudioEditHistory {
                    take: take.to_owned(),
                }],
                _ => Vec::new(),
            }
        }
        EditCmd::RenameTake { take, name } => {
            let name = name.trim().to_owned();
            if name.is_empty() {
                refuse(view, "A take needs a name.");
                return Vec::new();
            }
            vec![Request::StudioRenameTake { take, name }]
        }
        EditCmd::Stop => stop(view),
        EditCmd::PlayStop if view.edit.play.is_some() => stop(view),
        EditCmd::PlayStop | EditCmd::PlaySelection | EditCmd::PlayAround { .. } => play(view, cmd),
        cmd => edit(view, cmd),
    }
}

pub(super) fn stop(view: &mut StudioView) -> Vec<Request> {
    view.edit.play = None;
    view.edit.asked_play = None;
    view.edit.asked_scrub = false;
    view.timeline.shuttle = 0;
    view.timeline.shuttle_jog = false;
    view.timeline.note = None;
    vec![Request::StudioPlayStop]
}

fn set_note(view: &mut StudioView, text: impl Into<String>) {
    view.edit.note = Some(text.into());
    view.edit.note_undo = false;
    view.edit.note_warn = false;
}

/// Says in the bar, as a warning, why something did not happen. Never silent: a cut that does
/// nothing without a word looks like a cut that failed.
pub(super) fn refuse(view: &mut StudioView, why: impl Into<String>) {
    set_note(view, why);
    view.edit.note_warn = true;
}

/// Clears a transient note (an edit made or undone, or one refused) when the person starts a new
/// timeline selection or click.
pub(super) fn clear_transient_note(view: &mut StudioView) {
    if view.edit.note_undo
        || view.edit.refused()
        || view
            .edit
            .note
            .as_deref()
            .is_some_and(|n| n.starts_with("Undid:") || n.starts_with("Redid:"))
    {
        view.edit.note = None;
        view.edit.note_undo = false;
    }
}

/// Marks that `StudioScrub` is taking over playback so `PlaybackState` syncs the playhead
/// without starting a continuous 30 FPS play clock.
pub(super) fn begin_scrub(view: &mut StudioView) {
    view.edit.asked_scrub = true;
    view.edit.play = None;
    view.edit.asked_play = None;
}

/// Starts `StudioPlay` at `speed` (`-4.0..=4.0`) from edited `from` to `to`.
pub(super) fn play_at_speed(
    view: &mut StudioView,
    from: u64,
    to: Option<u64>,
    speed: f32,
) -> Vec<Request> {
    if let Some(why) = play_blocked(view) {
        refuse(view, why);
        return Vec::new();
    }
    let Some(take) = view.take.as_ref() else {
        return Vec::new();
    };
    let speed = speed.clamp(-4.0, 4.0);
    view.edit.note = None;
    view.edit.note_undo = false;
    view.edit.asked_scrub = false;
    view.edit.play = None;
    view.edit.asked_play = Some((from, to, speed));
    vec![Request::StudioPlay {
        take: take.summary.id.clone(),
        from_frame: Some(from),
        to_frame: to,
        speed: Some(speed),
        raw: false,
    }]
}

/// `StudioPlay` for the range `cmd` names, in edited frames.
fn play(view: &mut StudioView, cmd: EditCmd) -> Vec<Request> {
    if let Some(why) = play_blocked(view) {
        refuse(view, why);
        return Vec::new();
    }
    let Some(take) = view.take.as_ref() else {
        return Vec::new();
    };
    let id = take.summary.id.clone();
    let rate = f64::from(take.summary.rate.max(1));
    let axis = edited_axis(view);
    let len = axis.len();
    let out = |raw: u64| (axis.to_axis(raw as f64).round() as u64).min(len);
    let (from, to) = match cmd {
        EditCmd::PlayAround { from, .. } => {
            let seam = out(from);
            let r = (AROUND_SECS * rate).round() as u64;
            (seam.saturating_sub(r), Some((seam + r).min(len)))
        }
        EditCmd::PlaySelection => {
            let Some(s) = view.selection.as_ref() else {
                refuse(view, "Select a stretch first: drag across the tracks.");
                return Vec::new();
            };
            (out(s.from), Some(out(s.to)))
        }
        _ => {
            let at = out(view.timeline.playhead);
            (if at >= len { 0 } else { at }, None)
        }
    };
    if to.is_some_and(|t| t <= from) || from >= len {
        refuse(view, "There is nothing left to play there: it is all cut.");
        return Vec::new();
    }
    view.edit.note = None;
    view.edit.note_undo = false;
    view.edit.asked_scrub = false;
    view.edit.play = None;
    view.edit.asked_play = Some((from, to, 1.0));
    vec![Request::StudioPlay {
        take: id,
        from_frame: Some(from),
        to_frame: to,
        speed: None,
        raw: false,
    }]
}

/// The cut of raw `from..to` and what the bar says about it: "Cut 1.2 s", by what is heard less.
/// Time that is cut already is left out at both ends, so each cut can be brought back by itself.
/// `None` when nothing is left to cut there.
fn cut(view: &StudioView, from: u64, to: u64, rate: u32) -> Option<(StudioEditOp, String, String)> {
    let axis = edited_axis(view);
    let (from, to) = axis.kept(from, to);
    if from >= to {
        return None;
    }
    let secs = axis.frames(from, to) as f64 / f64::from(rate);
    let said = if secs < 1.0 {
        format!("Cut {secs:.2} s")
    } else {
        format!("Cut {}", super::cleanup::span_text(secs))
    };
    let op = StudioEditOp::Cut {
        from,
        to,
        why: "you".into(),
    };
    Some((op, format!("Cut {}", span(from, to, rate)), said))
}

fn cut_selection_with_track(
    view: &mut StudioView,
    id: &str,
    rate: u32,
    version: Option<u64>,
    limit: u64,
    track: Option<String>,
) -> Option<(Request, Kind, Option<String>)> {
    let Some(sel) = view.selection.clone() else {
        refuse(view, "Select a stretch first: drag across the tracks.");
        return None;
    };
    let (from, to) = (sel.from.min(limit), sel.to.min(limit));
    if to <= from {
        refuse(view, "Nothing is recorded there yet.");
        return None;
    }
    let (op, label, said) = match track {
        // One track only: silence it, so it keeps its length and stays in sync.
        Some(track) => (
            StudioEditOp::Silence {
                track: track.clone(),
                from,
                to,
                fill: StudioSilenceFill::RoomTone,
            },
            format!("Silence {track} {}", span(from, to, rate)),
            None,
        ),
        None => {
            let Some((op, label, said)) = cut(view, from, to, rate) else {
                refuse(view, "That stretch is cut already.");
                return None;
            };
            (op, label, Some(said))
        }
    };
    view.selection = None;
    view.edit.picked = None;
    view.edit.menu_track = None;
    view.timeline.playhead = from;
    Some((apply(id, vec![op], label, version), Kind::Edit, said))
}

/// An edit, undo, redo, step back or revert: the request with the version last read, then the
/// history (which also tells a refusal for a changed version from any other).
fn edit(view: &mut StudioView, cmd: EditCmd) -> Vec<Request> {
    if let Some(why) = blocked(view) {
        refuse(view, why);
        return Vec::new();
    }
    let Some(take) = view.take.clone() else {
        return Vec::new();
    };
    let id = take.summary.id.clone();
    let rate = take.summary.rate.max(1);
    let version = Some(take.edits.version);
    let limit = editable_frames(view);
    let doing = cmd.doing();
    let was = (view.selection.clone(), view.timeline.playhead);
    let mut said = None;
    let (first, kind) = match cmd {
        EditCmd::Cut => {
            let track = one_track(view);
            let Some((req, kind, what)) =
                cut_selection_with_track(view, &id, rate, version, limit, track)
            else {
                return Vec::new();
            };
            said = what;
            (req, kind)
        }
        EditCmd::CutAll => {
            let Some((req, kind, what)) =
                cut_selection_with_track(view, &id, rate, version, limit, None)
            else {
                return Vec::new();
            };
            said = what;
            (req, kind)
        }
        EditCmd::SilenceTrack(track) => {
            if !take.summary.tracks.iter().any(|t| t.name == track) {
                return Vec::new();
            }
            let Some((req, kind, _)) =
                cut_selection_with_track(view, &id, rate, version, limit, Some(track))
            else {
                return Vec::new();
            };
            (req, kind)
        }
        EditCmd::CutBeforePlayhead => {
            let at = view.timeline.playhead.min(limit);
            let Some((op, label, what)) = cut(view, 0, at, rate) else {
                refuse(view, "Nothing before the playhead to cut.");
                return Vec::new();
            };
            said = Some(what);
            view.selection = None;
            view.edit.picked = None;
            view.edit.menu_track = None;
            view.timeline.playhead = at;
            (apply(&id, vec![op], label, version), Kind::Edit)
        }
        EditCmd::CutAfterPlayhead => {
            let at = view.timeline.playhead.min(limit);
            let Some((op, label, what)) = cut(view, at, limit, rate) else {
                refuse(view, "Nothing after the playhead to cut.");
                return Vec::new();
            };
            said = Some(what);
            view.selection = None;
            view.edit.picked = None;
            view.edit.menu_track = None;
            view.timeline.playhead = at;
            (apply(&id, vec![op], label, version), Kind::Edit)
        }
        EditCmd::ClearAll => {
            let Some((op, _, what)) = cut(view, 0, limit, rate) else {
                refuse(view, "Everything is cleared already.");
                return Vec::new();
            };
            said = Some(format!(
                "Cleared everything ({})",
                what.trim_start_matches("Cut ")
            ));
            view.selection = None;
            view.edit.picked = None;
            view.edit.menu_track = None;
            view.timeline.playhead = 0;
            (
                apply(&id, vec![op], "Clear everything".to_owned(), version),
                Kind::Edit,
            )
        }
        EditCmd::SplitAtPlayhead | EditCmd::SplitAt(_) => {
            let at = match cmd {
                EditCmd::SplitAt(frame) => frame,
                _ => view.timeline.playhead,
            }
            .min(limit);
            if at == 0 || at >= limit {
                refuse(view, "Move the playhead inside the take to split it.");
                return Vec::new();
            }
            if split_points(&take).contains(&at) {
                refuse(view, "There is a split point there already.");
                return Vec::new();
            }
            let label = format!("Split at {}", clock(at, rate));
            said = Some(label.clone());
            view.timeline.playhead = at;
            (
                Request::StudioAddTakeMarkers {
                    take: id.clone(),
                    markers: vec![StudioNewMarker {
                        at_frame: at,
                        label: "Split".to_owned(),
                        kind: StudioMarkerKind::Split,
                    }],
                    label: Some(label),
                    by: StudioCaller::User,
                },
                Kind::Edit,
            )
        }
        EditCmd::Split => {
            let at = view.timeline.playhead.min(limit);
            if at == 0 || at >= limit || take.edits.parts.iter().any(|p| p.at == at) {
                refuse(
                    view,
                    "Move the playhead inside the take, away from a part boundary.",
                );
                return Vec::new();
            }
            let n = take.edits.parts.len().max(1) + 1;
            let op = StudioEditOp::Split {
                at,
                name: format!("Part {n}"),
            };
            let label = format!("Split at {}", clock(at, rate));
            (apply(&id, vec![op], label, version), Kind::Edit)
        }
        EditCmd::Restore(ids) => {
            let cuts: Vec<&StudioCut> = take
                .edits
                .cuts
                .iter()
                .filter(|c| ids.contains(&c.id))
                .collect();
            let label = match cuts.as_slice() {
                [] => {
                    refuse(view, "That cut is not there any more.");
                    view.edit.picked = None;
                    return Vec::new();
                }
                [c] => format!("Restore cut {}", span(c.from, c.to, rate)),
                many => format!("Restore {} cuts", many.len()),
            };
            let ops = cuts
                .iter()
                .map(|c| StudioEditOp::Restore { id: c.id.clone() })
                .collect();
            view.edit.picked = None;
            (apply(&id, ops, label, version), Kind::Edit)
        }
        EditCmd::MoveEdge {
            id: cut,
            from,
            to: end,
        } => {
            let Some(c) = take.edits.cuts.iter().find(|c| c.id == cut) else {
                refuse(view, "That cut is not there any more.");
                return Vec::new();
            };
            let (from, end) = (from.min(limit), end.min(limit));
            if end <= from || (from, end) == (c.from, c.to) {
                return Vec::new();
            }
            let ops = vec![
                StudioEditOp::Restore { id: cut.clone() },
                StudioEditOp::Cut {
                    from,
                    to: end,
                    why: c.why.clone(),
                },
            ];
            // The cut comes back with a new id: the pick follows its edges.
            if let Some(Picked::Cut { from: f, to: t, .. }) = view.edit.picked.as_mut()
                && (*f, *t) == (c.from, c.to)
            {
                (*f, *t) = (from, end);
            }
            let label = format!("Adjust cut {}", span(from, end, rate));
            (apply(&id, ops, label, version), Kind::Edit)
        }
        EditCmd::Nudge(ms) => return nudge(view, &take, ms),
        EditCmd::Undo | EditCmd::Redo => {
            let undo = cmd == EditCmd::Undo;
            let req = step(&id, undo, version);
            (req, if undo { Kind::Undo } else { Kind::Redo })
        }
        EditCmd::GoTo(target) => {
            let Some(h) = view.history.as_ref().filter(|h| h.take == id) else {
                refuse(view, "The history is still being read.");
                return Vec::new();
            };
            let now = h.cursor;
            let target = target.min(h.steps.len());
            if target == now {
                return Vec::new();
            }
            let undo = target < now;
            view.edit.walk = Some(Walk {
                take: id.clone(),
                undo,
                left: now.abs_diff(target) - 1,
                to: target,
            });
            // One step at a time; the history is read after the last (`acked`).
            view.edit.note = None;
            view.edit.note_undo = false;
            view.edit.pending = Some(Pending::new(&id, version, Kind::Walk));
            return vec![step(&id, undo, version)];
        }
        EditCmd::RevertSince(since_step) => (
            Request::StudioEditRevertAgentSince {
                take: id.clone(),
                since_step,
                expect_version: version,
            },
            Kind::Revert,
        ),
        _ => return Vec::new(),
    };
    view.edit.note = None;
    view.edit.note_undo = false;
    view.edit.walk = None;
    view.edit.pending = Some(Pending {
        doing,
        said,
        was: Some(was),
        ..Pending::new(&id, version, kind)
    });
    let mut out = vec![first, Request::StudioEditHistory { take: id }];
    // What plays goes by the old edits: stop it, rather than play on what was just cut.
    if view.edit.play.is_some() {
        out.splice(0..0, stop(view));
    }
    out
}

fn apply(take: &str, ops: Vec<StudioEditOp>, label: String, version: Option<u64>) -> Request {
    Request::StudioEditApply {
        take: take.to_owned(),
        ops,
        by: StudioCaller::User,
        label,
        expect_version: version,
    }
}

fn step(take: &str, undo: bool, version: Option<u64>) -> Request {
    if undo {
        Request::StudioEditUndo {
            take: take.to_owned(),
            by: None,
            expect_version: version,
        }
    } else {
        Request::StudioEditRedo {
            take: take.to_owned(),
            expect_version: version,
        }
    }
}

/// `,` and `.`: the picked edge of a cut becomes one edit step; an end of the selection only
/// moves here.
fn nudge(view: &mut StudioView, take: &StudioTakeDetail, ms: i32) -> Vec<Request> {
    let rate = i64::from(take.summary.rate.max(1));
    let d = i64::from(ms) * rate / 1000;
    let limit = editable_frames(view) as i64;
    let moved = |v: u64, lo: i64, hi: i64| (v as i64 + d).clamp(lo, hi.max(lo)) as u64;
    // An end of the selection moves in the time on screen: over a seam, not into the cut.
    let mut shown = edited_axis(view);
    shown.edited = view.timeline.edited;
    let along = |v: u64| shown.frame_at(shown.to_axis(v as f64) + d as f64);
    match view.edit.picked.clone() {
        Some(Picked::Selection(end)) => {
            if let Some(s) = view.selection.clone() {
                let (from, to) = match end {
                    End::From => (along(s.from).min(s.to - 1), s.to),
                    End::To => (s.from, along(s.to).max(s.from + 1)),
                };
                let (from, to) = shown.kept(from, to);
                if from >= to {
                    return Vec::new();
                }
                let anchor = if end == End::From { to } else { from };
                view.selection = Some(Selection {
                    from,
                    to,
                    track: s.track,
                    anchor,
                });
            }
            Vec::new()
        }
        Some(
            p @ Picked::Cut {
                edge: Some(end), ..
            },
        ) => {
            let Some(c) = cuts_of(take, &p).first().map(|c| (*c).clone()) else {
                refuse(view, "That cut is not there any more.");
                return Vec::new();
            };
            let (from, to) = match end {
                End::From => (moved(c.from, 0, c.to as i64 - 1), c.to),
                End::To => (c.from, moved(c.to, c.from as i64 + 1, limit)),
            };
            edit(
                view,
                EditCmd::MoveEdge {
                    id: c.id.clone(),
                    from,
                    to,
                },
            )
        }
        _ => Vec::new(),
    }
}

/// Remembers the region of each action, for Ctrl+Z (called for every action).
pub fn noted(view: &mut StudioView, a: &StudioAction) {
    use StudioAction as A;
    view.edit.last = match a {
        A::MixerSet { .. }
        | A::MixerStage { .. }
        | A::MixerControl { .. }
        | A::MixerAb { .. }
        | A::ApplyVoicePreset { .. }
        | A::MixerUndo
        | A::MixerRedo => Region::Mixer,
        A::EditCmd(_)
        | A::Timeline(_)
        | A::Scrub { .. }
        | A::Edit { .. }
        | A::Undo
        | A::Redo
        | A::Cleanup(_)
        | A::SelectLineTake { .. } => Region::Tracks,
        _ => return,
    };
}

// ---- answers and events ---------------------------------------------------------------------

/// An answer from the service, before the view takes it in. `Some` only while stepping through
/// the history: the next undo or redo (or, after the last, the take and its history), and the
/// view's own handling of the answer is skipped.
pub fn heard(view: &mut StudioView, resp: &Answer, now: f64) -> Option<Vec<Request>> {
    match resp {
        Answer::PlaybackState { state } => {
            playback(view, state, now);
            None
        }
        Answer::StudioEditApplied { take, applied } => acked(view, take, applied),
        Answer::StudioEditHistory { take, state, .. } => {
            read(view, take, state.version);
            None
        }
        _ => None,
    }
}

/// An event from the service, before the view takes it in.
pub fn heard_event(view: &mut StudioView, ev: &nv_ipc::Event, now: f64) {
    match ev {
        nv_ipc::Event::PlaybackState { state } => playback(view, state, now),
        nv_ipc::Event::StudioTransportChanged { status }
            if matches!(
                status.state,
                StudioTransportState::Recording | StudioTransportState::CountIn
            ) =>
        {
            view.edit.play = None;
        }
        _ => {}
    }
}

fn acked(view: &mut StudioView, take: &str, applied: &StudioEditApplied) -> Option<Vec<Request>> {
    if let Some(p) = view.edit.pending.as_mut().filter(|p| p.take == take) {
        p.acked = true;
        match p.kind {
            Kind::Edit => {
                let said = p.said.take();
                set_note(view, said.unwrap_or_else(|| applied.label.clone()));
                view.edit.note_undo = true;
            }
            Kind::Undo => set_note(view, format!("Undid: {}", applied.label)),
            Kind::Redo => set_note(view, format!("Redid: {}", applied.label)),
            Kind::Revert => set_note(view, "The assistant's edits are undone, as one new step."),
            Kind::Walk => {
                view.edit.note = None;
                view.edit.note_undo = false;
            }
        }
    }
    let walk = view.edit.walk.as_mut().filter(|w| w.take == take)?;
    // What the view does with this answer, since it is skipped.
    if let Some(t) = view.take.as_mut().filter(|t| t.summary.id == take) {
        t.edits.version = applied.version;
        t.edits.edited_frames = applied.edited_frames;
    }
    let take = take.to_owned();
    if walk.left == 0 {
        let to = walk.to;
        view.edit.walk = None;
        set_note(
            view,
            if to == 0 {
                "Back to before any edits.".to_owned()
            } else {
                format!("Back to step {to}.")
            },
        );
        return Some(vec![
            Request::StudioGetTake { take: take.clone() },
            Request::StudioEditHistory { take },
        ]);
    }
    walk.left -= 1;
    let undo = walk.undo;
    view.edit.pending = Some(Pending::new(&take, Some(applied.version), Kind::Walk));
    Some(vec![step(&take, undo, Some(applied.version))])
}

/// The history was read: a change on its way that was never answered was refused, and when the
/// version moved meanwhile, the edits had changed under this window.
fn read(view: &mut StudioView, take: &str, version: u64) {
    view.edit.read_for = Some((take.to_owned(), version));
    let Some(p) = view.edit.pending.take_if(|p| p.take == take) else {
        return;
    };
    if !p.acked {
        refused(view, p, version);
    }
}

/// A change that was never answered: when the version moved, the edits changed under this
/// window (it has read them again by now); otherwise the service said no for its own reason.
fn refused(view: &mut StudioView, p: Pending, version: u64) {
    view.edit.walk = None;
    // Nothing was cut, so what was selected still is: try again with one key.
    if let Some((selection, playhead)) = p.was
        && view.selection.is_none()
        && selection.is_some()
    {
        view.selection = selection;
        view.timeline.playhead = playhead;
    }
    let msg = if p.expect.is_some_and(|v| v != version) {
        CHANGED.to_owned()
    } else {
        format!("Couldn't {}. Nothing changed.", p.doing)
    };
    refuse(view, msg);
}

fn sync_playhead(view: &mut StudioView, frame: u64, raw: bool, axis: &Axis) {
    if raw {
        let limit = editable_frames(view);
        view.timeline.playhead = frame.min(limit);
        return;
    }
    let current = (axis.to_axis(view.timeline.playhead as f64).round() as u64).min(axis.len());
    if current != frame {
        view.timeline.playhead = axis.frame_at(frame as f64);
    }
}

fn playback(view: &mut StudioView, state: &PlaybackState, now: f64) {
    // Another take's playback (it was just left, or another program plays it) is not this one's.
    if let Some(name) = state.dir.as_deref().and_then(|d| d.file_name())
        && view.shown_take().is_some_and(|id| name != id)
        && view.takes.iter().any(|t| name == t.id.as_str())
    {
        return;
    }
    let now_axis = edited_axis(view);
    match state.state {
        PlaybackStatus::Playing => {
            let Some(t) = view.take.as_ref() else {
                return;
            };
            if view.edit.asked_scrub {
                view.edit.play = None;
                sync_playhead(view, state.frame, state.raw, &now_axis);
                return;
            }
            let take = t.summary.id.clone();
            // The same playback as before keeps the edits it started with.
            let begun = view
                .edit
                .play
                .as_ref()
                .filter(|p| p.take == take && p.raw == state.raw && p.total == state.total_frames)
                .map(|p| (p.axis.clone(), p.to));
            let len = if state.raw {
                t.summary.frames.max(state.total_frames)
            } else if t.edits.edited_frames > 0 {
                t.edits.edited_frames
            } else {
                t.summary.frames
            };
            let (bounds_from, to, speed) = match view.edit.asked_play {
                Some((from, to, spd)) if !state.raw => {
                    let bounds_from = if spd < 0.0 { 0 } else { from };
                    let to = if spd < 0.0 {
                        from.min(len)
                    } else {
                        to.unwrap_or(len)
                    };
                    (bounds_from, to, spd)
                }
                _ => (
                    state.range_from.unwrap_or(0),
                    state.range_to.unwrap_or(len),
                    1.0,
                ),
            };
            let (axis, to) = begun.unwrap_or((now_axis, to));
            let rate = if state.rate > 0 {
                state.rate
            } else {
                t.summary.rate.max(1)
            };
            // The same start heard twice (the answer, then the event) keeps the first time when
            // it arrives as an immediate echo (< 30 ms). Later reports at the same frame (e.g.
            // while an output sink's latency pipeline is priming) refresh `p.at`.
            let same = view.edit.play.as_ref().is_some_and(|p| {
                !p.paused
                    && p.take == take
                    && p.from == state.frame
                    && p.raw == state.raw
                    && (p.speed - speed).abs() < 1e-4
                    && (now - p.at).abs() < 0.03
            });
            if !same {
                view.edit.play = Some(Play {
                    take,
                    from: state.frame,
                    bounds_from,
                    to,
                    at: now,
                    rate,
                    speed,
                    raw: state.raw,
                    paused: false,
                    axis: axis.clone(),
                    total: state.total_frames,
                });
                sync_playhead(view, state.frame, state.raw, &axis);
            }
        }
        PlaybackStatus::Paused => {
            view.edit.asked_scrub = false;
            let mut axis = now_axis;
            if let Some(p) = view.edit.play.as_mut() {
                p.from = state.frame;
                p.at = now;
                p.paused = true;
                axis = p.axis.clone();
            }
            sync_playhead(view, state.frame, state.raw, &axis);
        }
        PlaybackStatus::Stopped => {
            let played = view.edit.play.take();
            view.edit.asked_play = None;
            view.edit.asked_scrub = false;
            view.timeline.shuttle = 0;
            view.timeline.shuttle_jog = false;
            view.timeline.note = None;
            if let Some(p) = played
                && state.dir.is_some()
                && state.total_frames > 0
            {
                sync_playhead(view, state.frame, state.raw, &p.axis);
            }
            if let Some(e) = &state.error {
                refuse(view, e.clone());
            }
        }
    }
    if let Some(w) = state.warnings.first() {
        set_note(view, w.clone());
    }
}

// ---- keys -----------------------------------------------------------------------------------

/// What an edit key does now (`keymap.rs`); empty when there is nothing to act on.
pub fn key(k: EditKey, view: &StudioView) -> Vec<Command> {
    let take = view.take.is_some();
    let sel = view.selection.is_some();
    let cmd = match k {
        // Without a selection the bar says how to make one (the transcript's picked words are
        // struck by the transcript itself).
        EditKey::Cut if sel || (take && view.transcript.selected.is_none()) => EditCmd::Cut,
        EditKey::CutBeforePlayhead if take => EditCmd::CutBeforePlayhead,
        EditKey::CutAfterPlayhead if take => EditCmd::CutAfterPlayhead,
        EditKey::Split if take => EditCmd::Split,
        EditKey::SplitAtPlayhead if take => EditCmd::SplitAtPlayhead,
        EditKey::History if take => EditCmd::History(!view.edit.history_open),
        EditKey::EdgeNudge(ms) if take && nudges(view, ms) => EditCmd::Nudge(ms),
        EditKey::PlayStop if take => EditCmd::PlayStop,
        EditKey::PlaySelection if sel => EditCmd::PlaySelection,
        _ => return Vec::new(),
    };
    vec![Command::Studio(StudioAction::EditCmd(cmd))]
}

/// Ctrl+Z (`undo`) or Ctrl+Shift+Z: in the region used last.
pub fn undo_keys(undo: bool, view: &StudioView) -> Vec<Command> {
    let a = match view.edit.last {
        Region::Mixer if undo => StudioAction::MixerUndo,
        Region::Mixer => StudioAction::MixerRedo,
        Region::Tracks if view.take.is_some() => {
            StudioAction::EditCmd(if undo { EditCmd::Undo } else { EditCmd::Redo })
        }
        Region::Tracks => return Vec::new(),
    };
    vec![Command::Studio(a)]
}

/// Esc has something here to close: a picked cut or the history.
pub fn escapes(view: &StudioView) -> bool {
    view.edit.picked.is_some() || view.edit.history_open || view.edit.blade
}

/// `,` or `.` moves something picked instead of the playhead.
pub fn nudges(view: &StudioView, ms: i32) -> bool {
    ms.abs() == NUDGE_MS
        && matches!(
            view.edit.picked,
            Some(Picked::Cut { edge: Some(_), .. } | Picked::Selection(_))
        )
}

// ---- drawing --------------------------------------------------------------------------------

/// Before the timeline draws: another take starts over, the playhead runs while playing, Ctrl+H
/// opens the history, and the wheel over the history drawer is left to its list.
pub fn before(ui: &mut Ui, view: &mut StudioView, now: f64) {
    let shown = view.shown_take().map(str::to_owned);
    if view.edit.take != shown {
        view.edit = EditUi {
            history_open: view.edit.history_open,
            last: view.edit.last,
            play: view.edit.play.take(),
            take: shown.clone(),
            ..EditUi::default()
        };
    }
    // A change still waiting now was never answered (a step of a walk refused): the requests of
    // the last action are all done by the time the window draws.
    if let Some(p) = view.edit.pending.take() {
        let version = view.take.as_ref().map_or(0, |t| t.edits.version);
        if !p.acked {
            refused(view, p, version);
        }
        view.edit.read_for = None;
    }
    follow_playback(ui, view, now);

    if view.sheet.is_some() {
        view.edit.history_open = false;
    }
    if let (true, Some(r)) = (view.edit.history_open, view.edit.drawer)
        && ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| r.contains(p))
        && super::timeline::wheel_here(ui)
    {
        ui.input_mut(|i| {
            i.events
                .retain(|e| !matches!(e, Event::MouseWheel { .. } | Event::Zoom(_)));
        });
    }
}

/// While playing: the playhead where the clock says, the view paging after it, and the next
/// frame asked for. Nothing once it stops.
fn follow_playback(ui: &Ui, view: &mut StudioView, now: f64) {
    let Some(p) = view.edit.play.clone() else {
        return;
    };
    let recording = matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    );
    if recording || view.shown_take() != Some(p.take.as_str()) {
        view.edit.play = None;
        return;
    }
    let at = p.frame(now);
    let raw = p.raw_frame(at);
    view.timeline.playhead = raw.min(editable_frames(view));
    if p.paused {
        return;
    }
    let done = if p.speed < 0.0 {
        at <= p.bounds_from
    } else {
        at >= p.to
    };
    if done {
        // The service says Stopped too; the playhead stays where it ended.
        view.edit.play = None;
        view.timeline.shuttle = 0;
        view.timeline.shuttle_jog = false;
        view.timeline.note = None;
        return;
    }
    let tl = &view.timeline;
    if tl.follow && tl.lane.is_positive() {
        let cuts = view.take.as_ref().map_or(&[][..], |t| &t.edits.cuts[..]);
        let parts = view.take.as_ref().map_or(&[][..], |t| &t.edits.parts[..]);
        let axis = Axis::new(cuts, editable_frames(view), tl.edited).with_parts(parts);
        let x = tl.x_of(axis.to_axis(raw as f64));
        if x > tl.lane.right() || x < tl.lane.left() {
            timeline::command(view, TimelineCmd::Follow);
        }
    }
    ui.ctx().request_repaint_after_secs(1.0 / PLAY_FPS);
}

/// A tool button that may be off, with the reason as its tooltip.
#[allow(clippy::too_many_arguments)]
fn tool(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    label: &str,
    shown_text: Option<&str>,
    on: Option<bool>,
    why_not: Option<&str>,
    tip: &str,
) -> bool {
    let enabled = why_not.is_none();
    let tip_text = why_not.unwrap_or(tip);
    let effective_tip = (!tip_text.is_empty()).then_some(tip_text);
    look::tool_button_tipped(
        ui,
        pal,
        icon,
        shown_text,
        label,
        on,
        enabled,
        kit::HEADER,
        effective_tip,
    )
    .clicked()
}

/// The keys of an action, for a tooltip: ` (Delete)`, as the keymap has them in this state.
fn keys_of(view: &StudioView, a: nv_keys::Action) -> String {
    super::keymap::hint_paren(view, a)
}

/// The edit tools in the second timeline toolbar row (left to right): Play/Stop, Cut, Cut
/// before playhead, Cut after playhead, Split at playhead, Blade, Undo, Redo, History. `width` is the
/// bar's: with words from [`TOOL_WORDS`], and below [`TOOL_ROOM`] Split, Cut before/after and
/// Play are left to their keys (Stop stays while playing).
pub fn tools(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    width: f32,
    actions: &mut Vec<StudioAction>,
) {
    use nv_keys::Action as K;
    let text = width > TOOL_WORDS;
    let full_cut_labels = width > 1160.0;
    let wide_text = width > 1340.0;
    let room = width > TOOL_ROOM;
    let act = StudioAction::EditCmd;
    let off = blocked(view);
    let sel = view.selection.as_ref();
    let p_off = play_blocked(view);
    if view.edit.play.is_some() {
        if tool(
            ui,
            pal,
            Some(Icon::Stop),
            "Stop playback",
            None,
            None,
            None,
            "Stop playback",
        ) {
            actions.push(act(EditCmd::Stop));
        }
        kit::group_line(ui, pal);
    } else if !room {
        // Space plays; the button waits for room.
    } else if sel.is_some() {
        let play_sel_tip = format!(
            "Play the selected range{}",
            keys_of(view, K::TransportPlaySelection)
        );
        if tool(
            ui,
            pal,
            Some(Icon::Play),
            "Play selection",
            None,
            None,
            p_off,
            &play_sel_tip,
        ) {
            actions.push(act(EditCmd::PlaySelection));
        }
        kit::group_line(ui, pal);
    } else {
        let play_tip = format!(
            "Play from the playhead{}",
            keys_of(view, K::TransportPlayStop)
        );
        if tool(
            ui,
            pal,
            Some(Icon::Play),
            "Play from playhead",
            None,
            None,
            p_off,
            &play_tip,
        ) {
            actions.push(act(EditCmd::PlayStop));
        }
        kit::group_line(ui, pal);
    }

    let (label, tip) = match one_track(view) {
        Some(t) => (
            format!("Silence on {t}"),
            format!(
                "Silence the selection on {t} only, so it stays in sync{}",
                keys_of(view, K::EditCut)
            ),
        ),
        None => (
            "Cut".to_owned(),
            format!(
                "Cut the selection out on every track; it can be undone{}",
                keys_of(view, K::EditCut)
            ),
        ),
    };
    let none = format!(
        "Drag across the tracks to select first{}",
        keys_of(view, K::EditCut)
    );
    if tool(
        ui,
        pal,
        Some(Icon::Scissors),
        &label,
        room.then_some(label.as_str()),
        None,
        off.or(sel.is_none().then_some(none.as_str())),
        &tip,
    ) {
        actions.push(act(EditCmd::Cut));
    }
    let limit = editable_frames(view);
    let at = view.timeline.playhead.min(limit);
    let heard = edited_axis(view);
    let (at_start, at_end) = (heard.frames(0, at) == 0, heard.frames(at, limit) == 0);
    let before_label = if full_cut_labels {
        Some("Cut before playhead")
    } else if text {
        Some("Cut before")
    } else {
        None
    };
    let before_tip = format!(
        "Cut everything from the start up to the playhead; it can be undone{}",
        keys_of(view, K::EditCutBeforePlayhead)
    );
    let before_none = "Move the playhead past the start to cut before it.";
    if room
        && tool(
            ui,
            pal,
            before_label.is_none().then_some(Icon::GoStart),
            "Cut before playhead",
            before_label,
            None,
            off.or(at_start.then_some(before_none)),
            &before_tip,
        )
    {
        actions.push(act(EditCmd::CutBeforePlayhead));
    }
    let after_label = if full_cut_labels {
        Some("Cut after playhead")
    } else if text {
        Some("Cut after")
    } else {
        None
    };
    let after_tip = format!(
        "Cut everything from the playhead to the end; it can be undone{}",
        keys_of(view, K::EditCutAfterPlayhead)
    );
    let after_none = "Move the playhead before the end to cut after it.";
    if room
        && tool(
            ui,
            pal,
            after_label.is_none().then_some(Icon::GoEnd),
            "Cut after playhead",
            after_label,
            None,
            off.or(at_end.then_some(after_none)),
            &after_tip,
        )
    {
        actions.push(act(EditCmd::CutAfterPlayhead));
    }
    // A split point on every track, like a blade in a video editor (D17.47): click a piece
    // between split points to pick it, then Delete or Backspace takes it out and closes the gap.
    // (A chapter is "Add chapter"; Ctrl+I still starts a new part.)
    let tip = format!(
        "Split every track at the playhead; click a piece to pick it, Delete removes it{}",
        keys_of(view, K::EditSplitAtPlayhead)
    );
    let inside = (!at_start && !at_end)
        .then_some(())
        .ok_or("Move the playhead inside the take to split it.");
    if room
        && tool(
            ui,
            pal,
            Some(Icon::Knife),
            "Split at playhead",
            wide_text.then_some("Split at playhead"),
            None,
            off.or(inside.err()),
            &tip,
        )
    {
        actions.push(act(EditCmd::SplitAtPlayhead));
    }
    let blade = view.edit.blade;
    let blade_tip = format!(
        "{}{}",
        if blade {
            "Blade mode is on: a click on the tracks splits there. Click here or press Esc to stop."
        } else {
            "Blade mode: a click on the tracks splits there"
        },
        keys_of(view, K::EditBladeMode)
    );
    if room
        && tool(
            ui,
            pal,
            None,
            "Blade",
            Some("Blade"),
            Some(blade),
            off,
            &blade_tip,
        )
    {
        view.edit.blade = !blade;
    }
    kit::group_line(ui, pal);
    let shown = view.shown_take();
    let (undo, redo) = view
        .history
        .as_ref()
        .filter(|h| Some(h.take.as_str()) == shown)
        .map_or((false, false), |h| (h.cursor > 0, h.cursor < h.steps.len()));
    let why = |ok: bool, none: &'static str| off.or((!ok).then_some(none));
    let undo_tip = format!("Undo the last edit{}", keys_of(view, K::EditUndo));
    if tool(
        ui,
        pal,
        Some(Icon::Undo),
        "Undo edit",
        None,
        None,
        why(undo, "Nothing to undo."),
        &undo_tip,
    ) {
        actions.push(act(EditCmd::Undo));
    }
    let redo_tip = format!("Redo the last undone edit{}", keys_of(view, K::EditRedo));
    if tool(
        ui,
        pal,
        Some(Icon::Redo),
        "Redo edit",
        None,
        None,
        why(redo, "Nothing to redo."),
        &redo_tip,
    ) {
        actions.push(act(EditCmd::Redo));
    }
    let open = view.edit.history_open;
    if kit::tool_button(ui, pal, None, "History", true, Some(open))
        .on_hover_text(format!(
            "The edits of this take, newest first{}",
            keys_of(view, K::EditHistory)
        ))
        .clicked()
    {
        actions.push(act(EditCmd::History(!open)));
    }
}

/// What [`note`] says, and whether it is a warning.
fn note_text(view: &StudioView) -> Option<(String, bool)> {
    match (&view.edit.note, blocked(view)) {
        (_, Some(why)) if view.take.is_some() => Some((why.to_owned(), true)),
        // Said when it was pressed; over as soon as the recording is.
        (Some(n), None) if n == OFF_WHILE_RECORDING => None,
        (Some(n), _) => Some((n.clone(), view.edit.note_warn)),
        _ => None,
    }
}

/// The room the note wants in the bar, so a long take name gives way to it.
pub(super) fn note_width(ui: &Ui, view: &StudioView, pal: &Palette) -> f32 {
    let Some((text, warn)) = note_text(view) else {
        return 0.0;
    };
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let w = ui.painter().layout_no_wrap(text, font, pal.text).size().x;
    w + if warn { 40.0 } else { 80.0 }
}

/// The note in the bar: why editing is off, what was cut or undone (with Undo), a refusal (on a
/// warning ground, so it is not missed).
pub fn note(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let Some((text, warn)) = note_text(view) else {
        return;
    };
    ui.add_space(space::XS);
    if warn {
        // While recording it stands there all along, so it is quiet until someone tries to edit.
        let ground = if view.edit.refused() {
            pal.soft(pal.warning)
        } else {
            Color32::TRANSPARENT
        };
        eframe::egui::Frame::new()
            .fill(ground)
            .corner_radius(CornerRadius::same(RADIUS_SM))
            .inner_margin(eframe::egui::Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.add(
                    Label::new(
                        RichText::new(text)
                            .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
                            .color(pal.warning),
                    )
                    .truncate(),
                );
            });
        return;
    }
    let (colour, show_undo) = {
        let can_undo = view.edit.note_undo
            && view
                .history
                .as_ref()
                .filter(|h| Some(h.take.as_str()) == view.shown_take())
                .is_none_or(|h| h.cursor > 0);
        (pal.text_dim, can_undo)
    };
    if show_undo {
        let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let tip = format!("Undo this edit{}", keys_of(view, nv_keys::Action::EditUndo));
        let undo_font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        let undo_text_w = ui
            .painter()
            .layout_no_wrap("Undo".to_owned(), undo_font, pal.text)
            .size()
            .x;
        let undo_w = undo_text_w + 2.0 * (space::SM + 2.0);
        let note_text = format!("{text} \u{00b7}");
        let max_label_w = (ui.available_width() - undo_w - space::XS).max(0.0);
        if max_label_w > 0.0 {
            let mut job =
                eframe::egui::text::LayoutJob::simple_singleline(note_text.clone(), small, colour);
            job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(max_label_w);
            let galley = ui.painter().layout_job(job);
            let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
            if ui.is_rect_visible(rect) {
                ui.painter().galley(rect.min, galley, colour);
            }
            resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &note_text));
        }
        if look::tool_button_tipped(
            ui,
            pal,
            None,
            Some("Undo"),
            "Undo",
            None,
            true,
            kit::HEADER - 4.0,
            Some(&tip),
        )
        .clicked()
        {
            actions.push(StudioAction::EditCmd(EditCmd::Undo));
        }
    } else {
        ui.add(
            Label::new(
                RichText::new(text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(colour),
            )
            .truncate(),
        );
    }
}

/// Right-click context menu on a track selection: Cut, Silence on this track, Play selection,
/// and Export selection.
pub(super) fn selection_context_menu(
    view: &mut StudioView,
    pal: &Palette,
    track: &str,
    resp: &Response,
    sel_rect: Option<Rect>,
    actions: &mut Vec<StudioAction>,
) {
    let Some(sr) = sel_rect else {
        if view.edit.menu_track.as_deref() == Some(track) {
            view.edit.menu_track = None;
        }
        return;
    };
    if resp.secondary_clicked() {
        let hit = resp
            .interact_pointer_pos()
            .is_some_and(|p| sr.expand(2.0).contains(p));
        if hit {
            view.edit.menu_track = Some(track.to_owned());
        } else if view.edit.menu_track.as_deref() == Some(track) {
            view.edit.menu_track = None;
        }
    }
    if view.edit.menu_track.as_deref() != Some(track) {
        return;
    }
    let open = resp.context_menu(|ui| {
        ui.set_min_width(176.0);
        let off = blocked(view);
        let p_off = play_blocked(view);
        let cut_tip = match off {
            Some(why) => why.to_owned(),
            None => format!(
                "Cut the selection out on every track{}",
                keys_of(view, nv_keys::Action::EditCut)
            ),
        };
        if look::tool_button_tipped(
            ui,
            pal,
            Some(Icon::Scissors),
            Some("Cut"),
            "Cut",
            None,
            off.is_none(),
            kit::HEADER,
            Some(&cut_tip),
        )
        .clicked()
        {
            actions.push(StudioAction::EditCmd(EditCmd::CutAll));
            ui.close();
        }
        let silence_tip = match off {
            Some(why) => why.to_owned(),
            None => format!("Silence {track} only, keeping all tracks in sync"),
        };
        if look::tool_button_tipped(
            ui,
            pal,
            Some(Icon::Mute),
            Some("Silence on this track"),
            "Silence on this track",
            None,
            off.is_none(),
            kit::HEADER,
            Some(&silence_tip),
        )
        .clicked()
        {
            actions.push(StudioAction::EditCmd(EditCmd::SilenceTrack(
                track.to_owned(),
            )));
            ui.close();
        }
        let play_tip = match p_off {
            Some(why) => why.to_owned(),
            None => format!(
                "Play the selected range{}",
                keys_of(view, nv_keys::Action::TransportPlaySelection)
            ),
        };
        if look::tool_button_tipped(
            ui,
            pal,
            Some(Icon::Play),
            Some("Play selection"),
            "Play selection",
            None,
            p_off.is_none(),
            kit::HEADER,
            Some(&play_tip),
        )
        .clicked()
        {
            actions.push(StudioAction::EditCmd(EditCmd::PlaySelection));
            ui.close();
        }
        let export_why = view.is_live().then_some("Stop recording before exporting.");
        let export_tip = export_why.unwrap_or("Export only the selected range");
        if look::tool_button_tipped(
            ui,
            pal,
            Some(Icon::Export),
            Some("Export selection"),
            "Export selection",
            None,
            export_why.is_none(),
            kit::HEADER,
            Some(export_tip),
        )
        .clicked()
        {
            view.export_ui.scope = super::export::Scope::Selection;
            view.sheet = Some(super::state::Sheet::Export);
            ui.close();
        }
    });
    if open.is_none() {
        view.edit.menu_track = None;
    }
}

/// A click in a lane, before the timeline's own: a hatched cut (Original) or a seam (Edited)
/// is picked, Shift on a seam plays around it, and an end of the selection is picked. True when
/// the click was taken.
#[allow(clippy::too_many_arguments)]
pub fn lane(
    ui: &Ui,
    view: &mut StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    track: &str,
    resp: &Response,
    actions: &mut Vec<StudioAction>,
) -> bool {
    if axis.edited
        && let Some((a, b)) = seam_at(view, axis, resp)
    {
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            let secs = (b - a) as f64 / f64::from(take.summary.rate.max(1));
            resp.clone().on_hover_text_at_pointer(format!(
                "{} cut here. Click to bring it back.",
                super::cleanup::span_text(secs)
            ));
        }
        if resp.clicked() {
            if ui.input(|i| i.modifiers.shift) {
                actions.push(StudioAction::EditCmd(EditCmd::PlayAround {
                    from: a,
                    to: b,
                }));
            } else {
                view.edit.picked = Some(Picked::Cut {
                    from: a,
                    to: b,
                    seam: true,
                    edge: None,
                });
            }
            return true;
        }
        return false;
    }
    if !resp.clicked() {
        return false;
    }
    let Some(p) = resp.interact_pointer_pos() else {
        return false;
    };
    let shift = ui.input(|i| i.modifiers.shift);
    let tl = &view.timeline;
    // An end of the selection on this track.
    if let Some(s) = view.selection.as_ref().filter(|s| s.covers(track)) {
        for (end, f) in [(End::From, s.from), (End::To, s.to)] {
            if !shift && (tl.x_of(axis.to_axis(f as f64)) - p.x).abs() <= EDGE_PX {
                view.edit.picked = Some(Picked::Selection(end));
                return true;
            }
        }
    }
    // A hatched cut in Original.
    if !axis.edited && !shift {
        let raw = tl.axis_at(p.x).max(0.0) as u64;
        if let Some(c) = take
            .edits
            .cuts
            .iter()
            .filter(|c| c.from <= raw && raw < c.to)
            .max_by_key(|c| c.step)
        {
            view.edit.picked = Some(Picked::Cut {
                from: c.from,
                to: c.to,
                seam: false,
                edge: None,
            });
            return true;
        }
    }
    view.edit.picked = None;
    false
}

/// The merged cut whose seam is under the pointer (Edited view), within [`EDGE_PX`].
fn seam_at(view: &StudioView, axis: &Axis, resp: &Response) -> Option<(u64, u64)> {
    let p = resp.hover_pos().or(resp.interact_pointer_pos())?;
    let tl = &view.timeline;
    axis.cuts()
        .iter()
        .find(|&&(a, _)| (tl.x_of(axis.to_axis(a as f64)) - p.x).abs() <= EDGE_PX)
        .copied()
}

/// After the timeline drew: the edges of the cuts (Original), what is picked, the picked cut's
/// menu, the history drawer, and the history read again when the edits changed.
#[allow(clippy::too_many_arguments)]
pub fn over(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    body: Rect,
    tracks: Rect,
    actions: &mut Vec<StudioAction>,
) {
    let lanes = lanes_rect(view, tracks);
    if let Some(lanes) = lanes {
        edges(ui, view, pal, take, axis, lanes, actions);
        marks(ui, view, pal, take, axis, lanes);
        if view.edit.drag.is_none() {
            menu(ui, view, pal, take, axis, lanes, actions);
        }
    }
    if view.edit.history_open {
        // In the tracks region, under its toolbar, as every drawer (F6).
        history::drawer(ui, view, pal, super::timeline::region_of(body), actions);
    } else {
        view.edit.drawer = None;
    }
    // The history follows the edits (for Undo, Redo and the drawer): read once per version.
    let now = (take.summary.id.clone(), take.edits.version);
    if view.edit.read_for.as_ref() != Some(&now) && view.edit.pending.is_none() {
        view.edit.read_for = Some(now);
        actions.push(StudioAction::History);
        ui.ctx().request_repaint();
    }
}

/// The lanes of the drawn tracks, inside the tracks area.
fn lanes_rect(view: &StudioView, tracks: Rect) -> Option<Rect> {
    let d = &view.timeline.drawn;
    let top = d.iter().map(|t| t.lane.top()).reduce(f32::min)?;
    let bottom = d.iter().map(|t| t.lane.bottom()).reduce(f32::max)?;
    let r = Rect::from_x_y_ranges(view.timeline.lane.x_range(), top..=bottom).intersect(tracks);
    r.is_positive().then_some(r)
}

/// The edges of every cut in Original: drag them (they snap), or focus one and move it with the
/// arrow keys. Each move is one edit step when it ends.
#[allow(clippy::too_many_arguments)]
fn edges(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    lanes: Rect,
    actions: &mut Vec<StudioAction>,
) {
    if axis.edited || blocked(view).is_some() {
        view.edit.drag = None;
        return;
    }
    let rate = take.summary.rate.max(1);
    let limit = editable_frames(view);
    let mut cuts: Vec<&StudioCut> = take.edits.cuts.iter().collect();
    cuts.sort_by_key(|c| (c.from, c.to));
    for (i, c) in cuts.iter().enumerate() {
        for (end, f) in [(End::From, c.from), (End::To, c.to)] {
            let dragging = view
                .edit
                .drag
                .as_ref()
                .filter(|d| d.id == c.id && d.end == end)
                .map(|d| d.at);
            let x = view.timeline.x_of(dragging.unwrap_or(f) as f64);
            if !lanes.x_range().contains(x) && dragging.is_none() {
                continue;
            }
            let r = Rect::from_x_y_ranges(x - EDGE_PX..=x + EDGE_PX, lanes.y_range());
            let id = Id::unique(("studio-cut-edge", i, end));
            let resp = ui.interact(r, id, Sense::click_and_drag());
            let which = if end == End::From { "Start" } else { "End" };
            let name = format!("{which} of cut {} at {}", i + 1, clock(f, rate));
            resp.widget_info(|| WidgetInfo::labeled(Role::Splitter, true, &name));
            let pick = Picked::Cut {
                from: c.from,
                to: c.to,
                seam: false,
                edge: Some(end),
            };
            if resp.hovered() || resp.dragged() || resp.has_focus() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                ui.painter_at(lanes)
                    .vline(x, lanes.y_range(), Stroke::new(2.0, pal.accent));
            }
            if resp.drag_started() {
                view.edit.drag = Some(Drag {
                    id: c.id.clone(),
                    end,
                    at: f,
                    from: c.from,
                    to: c.to,
                });
            }
            if resp.dragged()
                && let Some(p) = resp.interact_pointer_pos()
            {
                let raw = timeline::edge_at(ui, view, take, axis, p.x, None);
                if let Some(d) = view.edit.drag.as_mut() {
                    d.at = match end {
                        End::From => raw.min(d.to - 1),
                        End::To => raw.max(d.from + 1).min(limit),
                    };
                }
            }
            if resp.drag_stopped()
                && let Some(d) = view.edit.drag.take()
            {
                let (from, to) = match d.end {
                    End::From => (d.at, d.to),
                    End::To => (d.from, d.at),
                };
                if (from, to) != (d.from, d.to) {
                    view.edit.picked = Some(pick.clone());
                    actions.push(StudioAction::EditCmd(EditCmd::MoveEdge {
                        id: d.id,
                        from,
                        to,
                    }));
                }
            }
            if resp.clicked() || resp.gained_focus() {
                view.edit.picked = Some(pick.clone());
            }
            if resp.has_focus() {
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        id,
                        EventFilter {
                            horizontal_arrows: true,
                            ..Default::default()
                        },
                    );
                });
                let (l, rr) = ui.input_mut(|i| {
                    (
                        i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                        i.consume_key(Modifiers::NONE, Key::ArrowRight),
                    )
                });
                for (hit, ms) in [(l, -NUDGE_MS), (rr, NUDGE_MS)] {
                    if hit {
                        view.edit.picked = Some(pick.clone());
                        actions.push(StudioAction::EditCmd(EditCmd::Nudge(ms)));
                    }
                }
            }
            widgets::focus_ring(ui, pal, r, 2, &resp);
        }
    }
}

/// What is picked or dragged, over the lanes.
fn marks(
    ui: &Ui,
    view: &StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    lanes: Rect,
) {
    if !ui.is_rect_visible(lanes) {
        return;
    }
    let tl = &view.timeline;
    let p = ui.painter_at(lanes);
    let x = |raw: u64| tl.x_of(axis.to_axis(raw as f64));
    if let Some(d) = &view.edit.drag {
        let (from, to) = match d.end {
            End::From => (d.at, d.to),
            End::To => (d.from, d.at),
        };
        let r = Rect::from_x_y_ranges(x(from)..=x(to).max(x(from) + 1.0), lanes.y_range());
        p.rect_filled(r, 0.0, pal.accent.gamma_multiply(0.10));
        p.vline(x(d.at), lanes.y_range(), Stroke::new(2.0, pal.accent));
        return;
    }
    match &view.edit.picked {
        Some(pick @ Picked::Cut { from, to, edge, .. }) => {
            if cuts_of(take, pick).is_empty() {
                return;
            }
            let (x0, x1) = (x(*from), x(*to));
            if axis.edited {
                p.vline(x0, lanes.y_range(), Stroke::new(2.0, pal.accent));
            } else {
                let r = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lanes.y_range());
                p.rect_stroke(
                    r,
                    CornerRadius::same(2),
                    Stroke::new(1.5, pal.accent),
                    StrokeKind::Inside,
                );
                if let Some(e) = edge {
                    let at = if *e == End::From { x0 } else { x1 };
                    p.vline(at, lanes.y_range(), Stroke::new(2.0, pal.accent));
                }
            }
        }
        Some(Picked::Selection(end)) => {
            if let Some(s) = &view.selection {
                let f = if *end == End::From { s.from } else { s.to };
                p.vline(x(f), lanes.y_range(), Stroke::new(2.0, pal.accent));
            }
        }
        None => {}
    }
}

/// The picked cut's menu: what it is and who cut it, Restore and Play around.
#[allow(clippy::too_many_arguments)]
fn menu(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    lanes: Rect,
    actions: &mut Vec<StudioAction>,
) {
    let Some(pick @ Picked::Cut { from, to, .. }) = view.edit.picked.clone() else {
        return;
    };
    let cuts = cuts_of(take, &pick);
    if cuts.is_empty() {
        view.edit.picked = None;
        return;
    }
    let rate = take.summary.rate.max(1);
    let tl = &view.timeline;
    let (x0, x1) = (
        tl.x_of(axis.to_axis(from as f64)),
        tl.x_of(axis.to_axis(to as f64)),
    );
    let w = MENU_W.min(lanes.width());
    let cx = ((x0 + x1) / 2.0).clamp(lanes.left() + w / 2.0, lanes.right() - w / 2.0);
    let rect = Rect::from_min_size(pos2(cx - w / 2.0, lanes.top() + space::XS), vec2(w, MENU_H));
    // Clicks on the card stay on it.
    ui.interact(
        rect,
        Id::unique("studio-cut-menu-under"),
        Sense::CLICK | Sense::DRAG,
    );
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            CornerRadius::same(RADIUS_CARD),
            pal.raised,
            Stroke::new(1.0, pal.hairline),
            StrokeKind::Inside,
        );
    }
    let title = match cuts.as_slice() {
        // In Edited the cut is one spot, in the time of the ruler above it.
        [_] if axis.edited => format!(
            "Cut at {}",
            clock(axis.to_axis(from as f64).round() as u64, rate)
        ),
        [c] => format!("Cut {}", span(c.from, c.to, rate)),
        many => format!("{} cuts {}", many.len(), span(from, to, rate)),
    };
    let mut m = ui.new_child(
        UiBuilder::new()
            .id_salt("studio-cut-menu")
            .max_rect(rect.shrink(space::SM))
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label("Picked cut"),
    );
    widgets::group_bounds(&m, rect);
    m.spacing_mut().item_spacing = vec2(space::XS, space::XS);
    let small = look_pro::font(m.ctx(), Weight::Regular, size::SMALL);
    m.horizontal(|ui| {
        ui.add(
            Label::new(
                RichText::new(&title)
                    .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::LABEL))
                    .color(pal.text),
            )
            .truncate(),
        );
        if cuts.iter().any(|c| c.by == StudioCaller::Agent) {
            assistant_chip(ui, pal);
        }
    });
    let len: u64 = cuts.iter().map(|c| c.to - c.from).max().unwrap_or(0);
    let why: Vec<&str> = cuts.iter().map(|c| c.why.as_str()).collect();
    let mut line = format!(
        "{} cut",
        super::cleanup::span_text(len as f64 / f64::from(rate))
    );
    if let [w] = why.as_slice()
        && !w.is_empty()
        && *w != "you"
    {
        let w = match *w {
            "handle" if from == 0 => "the count-in",
            "handle" => "the pre-roll",
            w => w,
        };
        line.push_str(&format!(", {w}"));
    }
    m.label(RichText::new(line).font(small).color(pal.text_dim));
    m.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = space::XS;
        let ids: Vec<String> = cuts.iter().map(|c| c.id.clone()).collect();
        let restore = if ids.len() == 1 {
            "Restore cut"
        } else {
            "Restore cuts"
        };
        if tool(
            ui,
            pal,
            Some(Icon::Restore),
            restore,
            Some(restore),
            None,
            blocked(view),
            "Bring the cut time back",
        ) {
            actions.push(StudioAction::EditCmd(EditCmd::Restore(ids)));
        }
        if tool(
            ui,
            pal,
            Some(Icon::Play),
            "Play around cut",
            Some("Play around cut"),
            None,
            play_blocked(view),
            "2 s before and after the seam (Shift and click a seam in Edited)",
        ) {
            actions.push(StudioAction::EditCmd(EditCmd::PlayAround { from, to }));
        }
    });
}

/// The quiet "Assistant" mark, as the mixer has it.
pub fn assistant_chip(ui: &mut Ui, pal: &Palette) -> Response {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION);
    let g = ui
        .painter()
        .layout_no_wrap("Assistant".to_owned(), font, pal.text);
    let size = vec2(g.size().x + 2.0 * space::XS + 2.0, 16.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(RADIUS_SM - 4),
            pal.soft(pal.accent),
        );
        ui.painter().galley(
            pos2(
                rect.center().x - g.size().x / 2.0,
                rect.center().y - g.size().y / 2.0,
            ),
            g,
            pal.accent,
        );
    }
    resp.on_hover_text("Made by the assistant")
}

/// A colour for text that is undone or quiet.
pub fn quiet(pal: &Palette, on: bool) -> Color32 {
    if on { pal.text } else { pal.text_faint }
}

/// Text centred left in `rect`.
pub fn text_at(ui: &Ui, rect: Rect, text: &str, font: eframe::egui::FontId, colour: Color32) {
    let mut job = eframe::egui::text::LayoutJob::simple_singleline(text.to_owned(), font, colour);
    job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(rect.width().max(0.0));
    let g = ui.painter().layout_job(job);
    ui.painter().galley(
        Align2::LEFT_CENTER
            .align_size_within_rect(g.size(), rect)
            .min,
        g,
        colour,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{Event, StudioTakeState, StudioTakeSummary, StudioTrackInfo};

    fn test_view(rate: u32, frames: u64) -> StudioView {
        StudioView {
            take: Some(StudioTakeDetail {
                summary: StudioTakeSummary {
                    id: "t1".into(),
                    name: "Test".into(),
                    path: std::path::PathBuf::from("/tmp/t1"),
                    started_iso: "2026-12-14T09:00:00".into(),
                    stopped_iso: Some("2026-12-14T09:00:02".into()),
                    rate,
                    frames,
                    duration_secs: frames as f64 / f64::from(rate),
                    edited_frames: frames,
                    edited_duration_secs: frames as f64 / f64::from(rate),
                    channels: 1,
                    tracks: vec![StudioTrackInfo {
                        name: "Mix".into(),
                        file: "Mix.wav".into(),
                        channels: 1,
                        sample_format: "f32".into(),
                        frames,
                        size_bytes: frames * 4,
                        exists: true,
                    }],
                    state: StudioTakeState::Complete,
                    size_bytes: frames * 4,
                    marker_count: 0,
                    pause_count: 0,
                    has_edits: false,
                    edits_version: Some(0),
                },
                markers: Vec::new(),
                pauses: Vec::new(),
                edits: nv_ipc::StudioEditState {
                    version: 0,
                    edited_frames: frames,
                    cuts: Vec::new(),
                    silences: Vec::new(),
                    parts: Vec::new(),
                    shifts: Vec::new(),
                    gains: Vec::new(),
                },
                script_parts: Vec::new(),
                line_takes: Vec::new(),
                room_tone: None,
                early_speech: None,
            }),
            ..StudioView::default()
        }
    }

    #[test]
    fn playback_clock_keeps_immediate_echo_and_refreshes_delayed_same_frame_sync() {
        let mut view = test_view(44_100, 88_200);
        let dir = Some(std::path::PathBuf::from("/tmp/t1"));
        let msg = |frame: u64, status: PlaybackStatus| PlaybackState {
            state: status,
            dir: dir.clone(),
            frame,
            total_frames: 88_200,
            rate: 44_100,
            range_from: Some(0),
            range_to: Some(88_200),
            raw: false,
            error: None,
            warnings: Vec::new(),
        };

        heard(
            &mut view,
            &Answer::PlaybackState {
                state: msg(0, PlaybackStatus::Playing),
            },
            1.000,
        );
        // Immediate duplicate echo (3 ms later) preserves original `at = 1.000`.
        heard_event(
            &mut view,
            &Event::PlaybackState {
                state: Box::new(msg(0, PlaybackStatus::Playing)),
            },
            1.003,
        );
        assert_eq!(view.edit.play.as_ref().unwrap().at, 1.000);

        // Delayed report at same frame 0 (e.g. Bluetooth priming at +100 ms) refreshes `at = 1.100`.
        heard_event(
            &mut view,
            &Event::PlaybackState {
                state: Box::new(msg(0, PlaybackStatus::Playing)),
            },
            1.100,
        );
        let p = view.edit.play.as_ref().unwrap();
        assert_eq!(p.at, 1.100);
        assert_eq!(p.frame(1.600), 22_050);

        // Pause freezes playhead at reported frame.
        heard_event(
            &mut view,
            &Event::PlaybackState {
                state: Box::new(msg(22_050, PlaybackStatus::Paused)),
            },
            1.600,
        );
        let p = view.edit.play.as_ref().unwrap();
        assert!(p.paused);
        assert_eq!(p.frame(5.000), 22_050);
    }

    #[test]
    fn rename_take_sends_the_trimmed_name_and_refuses_an_empty_one() {
        let mut view = test_view(48_000, 96_000);
        let reqs = requests(
            &mut view,
            EditCmd::RenameTake {
                take: "t1".into(),
                name: "  Episode 2 ".into(),
            },
        );
        assert_eq!(
            reqs,
            vec![Request::StudioRenameTake {
                take: "t1".into(),
                name: "Episode 2".into(),
            }]
        );
        let none = requests(
            &mut view,
            EditCmd::RenameTake {
                take: "t1".into(),
                name: "   ".into(),
            },
        );
        assert!(none.is_empty());
        assert!(view.edit.refused());
    }
}
