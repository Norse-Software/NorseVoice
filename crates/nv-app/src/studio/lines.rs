//! The lines panel: the takes of each script line, to listen to and choose (research 05, 7.2;
//! phase S14; D17.19, D17.29). Beside the tracks in a wide window, a drawer from the right
//! otherwise.
//!
//! Top to bottom in the region's body:
//!
//! * the filter (All, Missing, Several takes, each with its count) and "Record missing lines",
//!   which puts the teleprompter on the first line with no take and shows it;
//! * the lines: number, first words, and status ("Missing", "1 take", "3 takes" with the chosen
//!   take's number by a star). The teleprompter's line has its number in the accent;
//! * the takes of the picked line, below the list in a tall panel and in its place in a short one
//!   ("All lines" goes back): take number, length, the time it was recorded, a small waveform
//!   from the timeline's peak cache when it holds that stretch (read only: the panel never asks
//!   for peaks; "Show in timeline" zooms the timeline to the take, which brings them), Listen,
//!   "Use this take" and "Show in timeline".
//!
//! **Keys.** Tab reaches the filter and the list; Up and Down move through the lines, Enter (or a
//! click) opens one and puts the keyboard on its chosen take; Tab goes through the take's buttons
//! and Esc goes back to the list. The studio's keymap has no action of its own for the takes, so
//! nothing here takes a key from it.
//!
//! **The service.** "Use this take" is `StudioSelectLineTake`: one undo step that cuts the other
//! takes of the line as `retake` and brings the chosen one back. Listen is `StudioPlay` over the
//! take (edited time for kept takes, or raw recording time for cut retakes). "Record missing lines"
//! queues lines that do not yet have a usable take in the teleprompter (using `missing_only`) and
//! shows it. While a take is recorded the list is read again when the teleprompter moves, and once
//! more when it stops.
//!
//! Without a script the takes of the shown take still list by their own text; with neither the
//! panel says how to get one, with a button that opens the teleprompter's "Load script".
//!
//! Data: `view.script`, `view.take.line_takes` and `edits.cuts`, `view.prompter`,
//! `view.timeline.cache`, `view.lines_ui`. Asks with `StudioAction::SelectLineTake`, `LineTakes`,
//! `ShowPrompter` and its own [`LinesAction`]s.

use super::kit;
use super::layout::Breakpoint;
use super::state::{StudioAction, StudioView, TimelineCmd};
use super::waveform::{self, Axis, Ink, Source};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    Align, Align2, CornerRadius, EventFilter, FontId, Id, Key, Layout, Modifiers, Painter, Rect,
    Response, Role, ScrollArea, Sense, Shape, Ui, UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    Event, LineTake, PlaybackState, PlaybackStatus, Request, Response as Answer, StudioStatus,
    StudioTakeDetail, StudioTransportState, UnusedTakes,
};
use std::collections::HashMap;

/// One line in the list.
const ROW_H: f32 = 28.0;
/// One take card.
const CARD_H: f32 = 84.0;
/// The line numbers' column.
const NUMBER_W: f32 = 32.0;
/// From this body height the takes show under the list; below it, in its place.
const SPLIT_MIN: f32 = 400.0;
/// The list keeps at least this many rows when the takes show under it.
const LIST_MIN_ROWS: f32 = 5.0;
/// Columns of the small waveform, in points.
const WAVE_COL: f32 = 2.0;
/// The most a take's small waveform is raised to fill its height.
const WAVE_GAIN: f32 = 8.0;
/// The small waveform needs at least this many bins over the take to mean anything.
const WAVE_MIN_BINS: u64 = 8;
/// The coarsest peak level there is (`waveform`'s own limit).
const TOP_LEVEL: u8 = 24;
/// "Show in timeline" shows the take with this much room: the take is 1 / this of the view.
const JUMP_ROOM: f64 = 1.6;
/// Below this width the take's recording time drops "Recorded".
const WIDE_CARD: f32 = 300.0;

/// Which lines the list shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    /// Every line.
    #[default]
    All,
    /// Lines with no take.
    Missing,
    /// Lines read more than once.
    Several,
}

impl Filter {
    const ALL: [Filter; 3] = [Filter::All, Filter::Missing, Filter::Several];

    /// The word on the control.
    fn word(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Missing => "Missing",
            Filter::Several => "Several takes",
        }
    }

    /// Its accessible name (unique in the window).
    fn name(self) -> &'static str {
        match self {
            Filter::All => "All lines",
            Filter::Missing => "Missing lines",
            Filter::Several => "Lines with several takes",
        }
    }

    fn keeps(self, takes: usize) -> bool {
        match self {
            Filter::All => true,
            Filter::Missing => takes == 0,
            Filter::Several => takes >= 2,
        }
    }
}

/// What the panel asks for besides the studio's own actions.
#[derive(Clone, Debug, PartialEq)]
pub enum LinesAction {
    /// Play a line's take: raw frames `[from, to)` of the shown take, sent in edited time.
    Listen {
        /// Line id.
        line: String,
        /// Take number, from 1.
        take_no: u32,
        /// First raw frame.
        from: u64,
        /// End raw frame.
        to: u64,
    },
    /// Stop what plays.
    StopListening,
    /// Show raw `[from, to)` in the timeline: playhead to its start, zoomed to it. Only this window.
    Show {
        /// First raw frame.
        from: u64,
        /// End raw frame.
        to: u64,
    },
    /// Put the teleprompter into missing-lines mode starting at `line` (0-based) and show it.
    RecordMissing {
        /// Line index.
        line: usize,
    },
    /// Return the teleprompter from missing-lines mode to the full script.
    ShowAllLines,
    /// Cut every take another was chosen over, as one step.
    CutUnused,
}

impl LinesAction {
    /// What it does, for "Couldn't …".
    pub fn doing(&self) -> &'static str {
        match self {
            LinesAction::Listen { .. } => "play the take",
            LinesAction::StopListening => "stop playback",
            LinesAction::Show { .. } => "show the take",
            LinesAction::RecordMissing { .. } => "set the prompter to the missing lines",
            LinesAction::ShowAllLines => "show all lines in the prompter",
            LinesAction::CutUnused => "cut the unused takes",
        }
    }
}

/// A line's take that plays (or was asked to).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playing {
    /// Take id.
    pub take: String,
    /// Line id.
    pub line: String,
    /// Take number.
    pub take_no: u32,
}

/// What only this window knows about the lines panel.
#[derive(Clone, Debug, Default)]
pub struct LinesUi {
    /// Which lines show.
    pub filter: Filter,
    /// The line picked (its id).
    pub selected: Option<String>,
    /// Its takes are open (a short panel shows them in the list's place).
    pub open: bool,
    /// What plays, once the service said so.
    pub playing: Option<Playing>,
    /// What was asked to play, until the service answers.
    asked: Option<Playing>,
    /// A short note under the buttons ("The prompter starts at line 12.").
    pub note: Option<String>,
    /// The takes per line must be read again (the teleprompter moved during a take, or it
    /// stopped).
    stale: bool,
    /// Give the keyboard to the takes of the picked line next frame.
    focus_takes: bool,
    /// Give the keyboard to this line's row next frame.
    focus_row: Option<String>,
    /// Scroll the list so the picked line shows.
    reveal: bool,
    /// The list's scroll offset and height last frame.
    list_at: (f32, f32),
    /// A control of the panel had the keyboard last frame.
    keyboard_here: bool,
    /// A row of the list had the keyboard last frame (or was given it).
    keyboard_on_row: bool,
}

impl LinesUi {
    fn playback(&mut self, state: &PlaybackState) {
        match state.state {
            // Something plays: ours when we asked. The service sends both an answer and an
            // event for one start, so a second notice keeps what we have. Someone else's
            // playback stops ours first (a Stopped notice clears it).
            PlaybackStatus::Playing | PlaybackStatus::Paused => {
                if let Some(asked) = self.asked.take() {
                    self.playing = Some(asked);
                }
            }
            PlaybackStatus::Stopped => {
                self.playing = None;
                self.asked = None;
            }
        }
    }
}

/// An answer or an event, before the view takes it in: what plays, and whether the takes per
/// line of the shown take changed (the teleprompter moved while it records, or it stopped or
/// paused), so the list is read again.
fn heard_any(
    view: &mut StudioView,
    playback: Option<&PlaybackState>,
    status: Option<&StudioStatus>,
    prompter: bool,
) {
    let shown = view.shown_take().map(str::to_owned);
    let live_here = view.is_live() && shown.is_some() && view.status.take_id == shown;
    let was = view.status.state;
    let ui = &mut view.lines_ui;
    if let Some(p) = playback {
        ui.playback(p);
    }
    if let Some(s) = status
        && s.state != was
    {
        ui.stale |= shown.is_some() && s.take_id == shown;
    }
    ui.stale |= prompter && live_here;
}

/// The service answered (before the view takes it in).
pub fn heard(view: &mut StudioView, resp: &Answer) {
    match resp {
        Answer::PlaybackState { state } => heard_any(view, Some(state), None, false),
        Answer::StudioStatus { status } | Answer::StudioTransport { status } => {
            heard_any(view, None, Some(status), false);
        }
        Answer::StudioPrompter { .. } => heard_any(view, None, None, true),
        _ => {}
    }
}

/// An event (before the view takes it in).
pub fn heard_event(view: &mut StudioView, ev: &Event) {
    match ev {
        Event::PlaybackState { state } => heard_any(view, Some(state), None, false),
        Event::StudioTransportChanged { status } => heard_any(view, None, Some(status), false),
        Event::StudioPrompterChanged { .. } => heard_any(view, None, None, true),
        _ => {}
    }
}

/// Whether there is a lines panel: in a wide window when there are lines to show (a script, or
/// takes per line in the shown take); in a narrow one always, as a drawer to open, so "Load a
/// script" can be found there too.
pub fn sync(view: &mut StudioView, window: Vec2) {
    let drawer = matches!(
        Breakpoint::of(window),
        Breakpoint::Compact | Breakpoint::Medium
    );
    view.layout.lines = drawer || has_lines(view);
}

fn has_lines(view: &StudioView) -> bool {
    view.script.is_some() || view.take.as_ref().is_some_and(|t| !t.line_takes.is_empty())
}

/// The requests for a [`LinesAction`], after its local part.
pub fn requests(view: &mut StudioView, a: LinesAction) -> Vec<Request> {
    match a {
        LinesAction::Listen {
            line,
            take_no,
            from,
            to,
        } => {
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            let (a, b, raw) = match edited_range(take, from, to) {
                Some((a, b)) => (a, b, false),
                None if to > from => (from, to, true),
                None => return Vec::new(),
            };
            let id = take.summary.id.clone();
            view.lines_ui.asked = Some(Playing {
                take: id.clone(),
                line,
                take_no,
            });
            vec![Request::StudioPlay {
                take: id,
                from_frame: Some(a),
                to_frame: Some(b),
                speed: None,
                raw,
            }]
        }
        LinesAction::StopListening => {
            view.lines_ui.asked = None;
            vec![Request::StudioPlayStop]
        }
        LinesAction::Show { from, to } => {
            show_in_timeline(view, from, to);
            Vec::new()
        }
        LinesAction::RecordMissing { line } => {
            let mut out = view.requests_for(StudioAction::PrompterMissingOnly {
                missing_only: true,
                line: Some(line),
                take: view.shown_take().map(str::to_owned),
            });
            if !view.layout.prompter {
                out.extend(view.requests_for(StudioAction::ShowPrompter(true)));
            }
            view.lines_ui.note = Some(format!(
                "The prompter skips recorded lines, starting at line {}.",
                line + 1
            ));
            out
        }
        LinesAction::CutUnused => {
            if let Some(why) = super::edit::blocked(view) {
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            let unused = UnusedTakes::of(take);
            if unused.ranges.is_empty() {
                return Vec::new();
            }
            super::chapters::apply_chapter_ops(take, unused.ops(), unused.label())
        }
        LinesAction::ShowAllLines => {
            let out = view.requests_for(StudioAction::PrompterMissingOnly {
                missing_only: false,
                line: None,
                take: view.shown_take().map(str::to_owned),
            });
            view.lines_ui.note = None;
            out
        }
    }
}

/// The shown take's raw length (with the longest track, as the timeline counts it).
fn take_frames(take: &StudioTakeDetail) -> u64 {
    take.summary
        .tracks
        .iter()
        .map(|t| t.frames)
        .fold(take.summary.frames, u64::max)
}

/// Raw `[from, to)` in edited time; `None` when it is all cut.
fn edited_range(take: &StudioTakeDetail, from: u64, to: u64) -> Option<(u64, u64)> {
    let axis = Axis::for_take(&take.edits, take_frames(take), true);
    let a = axis.to_axis(from as f64).round() as u64;
    let b = axis.to_axis(to as f64).round() as u64;
    (b > a).then_some((a, b))
}

/// The playhead to raw `from`, and the timeline zoomed so `[from, to)` fills part of it.
fn show_in_timeline(view: &mut StudioView, from: u64, to: u64) {
    // The timeline first catches up with the shown take (it starts over for another one).
    super::timeline::command(view, TimelineCmd::MovePlayhead(0));
    let Some(take) = view.take.as_ref() else {
        return;
    };
    let mut axis = Axis::for_take(&take.edits, take_frames(take), view.timeline.edited);
    if axis.frames(from, to) == 0 {
        // A retake that is cut away: only Original has it.
        view.timeline.edited = false;
        axis.edited = false;
    }
    let (a, b) = (axis.to_axis(from as f64), axis.to_axis(to as f64));
    let span = (b - a).max(1.0);
    let tl = &mut view.timeline;
    let width = if tl.lane.is_positive() {
        f64::from(tl.lane.width())
    } else {
        1000.0
    };
    tl.fitted = false;
    tl.follow = false;
    tl.spp = span * JUMP_ROOM / width;
    tl.start = a - span * (JUMP_ROOM - 1.0) / 2.0;
    tl.playhead = from;
    // Keeps the zoom and the view inside their limits, and the playhead in view.
    super::timeline::command(view, TimelineCmd::MovePlayhead(0));
}

// ---- the lines -----------------------------------------------------------------------------

/// One line of the list.
#[derive(Clone, Debug)]
struct Row {
    /// The line id.
    key: String,
    /// Its index in the script, when it is in it.
    index: Option<usize>,
    /// Its spoken text.
    text: String,
    /// Its section, when known.
    section: Option<String>,
    /// Its takes, oldest first.
    takes: Vec<LineTake>,
}

impl Row {
    /// "Line 12", or "Old line 4" for a line no longer in the script.
    fn title(&self) -> String {
        match self.index {
            Some(i) => format!("Line {}", i + 1),
            None => format!("Old line {}", self.old_number()),
        }
    }

    fn old_number(&self) -> usize {
        self.key
            .rsplit('-')
            .next()
            .and_then(|n| n.parse::<usize>().ok())
            .map_or(0, |n| n + 1)
    }

    /// The take in use: the one marked chosen, else the last (the service's default).
    fn chosen(&self) -> Option<&LineTake> {
        self.takes
            .iter()
            .find(|t| t.chosen)
            .or_else(|| self.takes.last())
    }

    /// "missing", "1 take" or "3 takes, take 2 chosen", for a screen reader.
    fn status(&self) -> String {
        match self.takes.len() {
            0 => "missing".to_owned(),
            1 => "1 take".to_owned(),
            n => format!(
                "{n} takes, take {} chosen",
                self.chosen().map_or(n as u32, |t| t.take_no)
            ),
        }
    }
}

/// The lines: the script's, each with its takes from the shown take, then takes of lines no
/// longer in the script. Without a script, the shown take's lines by their own text.
fn rows(view: &StudioView) -> Vec<Row> {
    let groups = view.take.as_ref().map_or(&[][..], |t| &t.line_takes[..]);
    let Some(script) = view.script.as_ref() else {
        let mut out: Vec<Row> = groups
            .iter()
            .map(|g| Row {
                key: g.line_id.clone(),
                index: Some(g.line_index),
                text: g.text.clone(),
                section: None,
                takes: g.takes.clone(),
            })
            .collect();
        out.sort_by_key(|r| r.index);
        return out;
    };
    let by_id: HashMap<&str, &nv_ipc::LineTakesGroup> =
        groups.iter().map(|g| (g.line_id.as_str(), g)).collect();
    let mut out: Vec<Row> = script
        .lines
        .iter()
        .map(|l| Row {
            key: l.id.clone(),
            index: Some(l.index),
            text: l.text.clone(),
            section: l.section.clone(),
            takes: by_id
                .get(l.id.as_str())
                .map(|g| g.takes.clone())
                .unwrap_or_default(),
        })
        .collect();
    let known: std::collections::HashSet<&str> =
        script.lines.iter().map(|l| l.id.as_str()).collect();
    out.extend(
        groups
            .iter()
            .filter(|g| !known.contains(g.line_id.as_str()) && !g.takes.is_empty())
            .map(|g| Row {
                key: g.line_id.clone(),
                index: None,
                text: g.text.clone(),
                section: None,
                takes: g.takes.clone(),
            }),
    );
    out
}

fn row_id(key: &str) -> Id {
    Id::unique(("studio-lines-row", key))
}

/// The time of day a take was recorded: the take's start (or the end of the last pause before
/// it) and the recording time since. `None` when the take's times can't be read.
fn recorded_at(take: &StudioTakeDetail, frame: u64) -> Option<String> {
    let rate = f64::from(take.summary.rate.max(1));
    let (iso, at) = take
        .pauses
        .iter()
        .filter(|p| p.at_frame <= frame)
        .filter_map(|p| p.wall_end.as_deref().map(|e| (e, p.at_frame)))
        .max_by_key(|(_, at)| *at)
        .unwrap_or((take.summary.started_iso.as_str(), 0));
    let clock = iso.split('T').nth(1)?;
    let mut parts = clock.split(':').map(|p| p.trim().parse::<f64>().ok());
    let (h, m, s) = (
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0.0),
    );
    let t = (h * 3600.0 + m * 60.0 + s + (frame - at) as f64 / rate).floor() as u64 % 86_400;
    Some(format!(
        "{:02}:{:02}:{:02}",
        t / 3600,
        (t / 60) % 60,
        t % 60
    ))
}

/// A length: "3.9 s", or "1:02.4" from a minute.
fn length_text(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1} s")
    } else {
        let m = (secs / 60.0).floor();
        format!("{m}:{:04.1}", secs - m * 60.0)
    }
}

// ---- drawing -------------------------------------------------------------------------------

/// Draws the lines panel into its region body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    if std::mem::take(&mut view.lines_ui.stale) && view.take.is_some() {
        actions.push(StudioAction::LineTakes);
    }
    let area = ui.max_rect();
    ui.advance_cursor_after_rect(area);
    let rows = rows(view);
    if rows.is_empty() {
        empty(ui, view, pal, area, actions);
        return;
    }
    let ui_state = &mut view.lines_ui;
    if ui_state
        .selected
        .as_ref()
        .is_some_and(|k| !rows.iter().any(|r| &r.key == k))
    {
        ui_state.selected = None;
        ui_state.open = false;
    }
    // Esc goes back from the takes to the list (only when the keyboard is in the panel).
    if ui_state.open
        && ui_state.keyboard_here
        && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    {
        ui_state.open = false;
        ui_state.focus_row = ui_state.selected.clone();
        ui_state.reveal = true;
    }
    ui_state.keyboard_here = false;

    let tall = area.height() >= SPLIT_MIN;
    let shown: Vec<&Row> = rows
        .iter()
        .filter(|r| ui_state.filter.keeps(r.takes.len()))
        .collect();
    let picked = ui_state
        .selected
        .as_ref()
        .and_then(|k| rows.iter().find(|r| &r.key == k));
    let takes_open = picked.is_some() && (tall || ui_state.open);

    let mut top = area.top();
    let line =
        |top: f32, h: f32| Rect::from_min_size(pos2(area.left(), top), vec2(area.width(), h));
    if !(takes_open && !tall) {
        filter_bar(ui, pal, line(top, space::CONTROL), &rows, view);
        top += space::CONTROL + space::XS;
        if view.script.is_some() {
            missing_bar(ui, pal, line(top, space::CONTROL), &rows, view, actions);
            top += space::CONTROL + space::SM;
        }
        let unused = view.take.as_ref().map(UnusedTakes::of).unwrap_or_default();
        if unused.takes > 0 {
            let mut bar = ui.new_child(
                UiBuilder::new()
                    .max_rect(line(top, space::CONTROL))
                    .layout(Layout::left_to_right(Align::Center)),
            );
            let off = super::edit::blocked(view);
            let resp = cut_unused_button(&mut bar, pal, &unused, off, actions);
            view.lines_ui.keyboard_here |= resp.has_focus();
            top += space::CONTROL + space::SM;
        }
    }
    let rest = Rect::from_min_max(pos2(area.left(), top), area.max);
    match picked {
        Some(row) if takes_open && tall => {
            let list_h = (rest.height() * 0.45)
                .max(ROW_H * LIST_MIN_ROWS)
                .min(rest.height());
            let list = Rect::from_min_size(rest.min, vec2(rest.width(), list_h));
            lines_list(ui, view, pal, list, &shown);
            let takes = Rect::from_min_max(pos2(rest.left(), list.bottom() + space::SM), rest.max);
            takes_of(ui, view, pal, takes, row, false, actions);
        }
        Some(row) if takes_open => takes_of(ui, view, pal, area, row, true, actions),
        _ => lines_list(ui, view, pal, rest, &shown),
    }
}

/// "Cut 69 unused takes": the lines read again keep only their chosen take.
pub(super) fn cut_unused_button(
    ui: &mut Ui,
    pal: &Palette,
    unused: &UnusedTakes,
    off: Option<&str>,
    actions: &mut Vec<StudioAction>,
) -> Response {
    let label = unused.label();
    let hint = "Keeps the chosen take of each line. One step you can undo.";
    let (on, hint) = (off.is_none(), Some(off.unwrap_or(hint)));
    let resp = button(
        ui,
        pal,
        Some(Icon::Scissors),
        Some(&label),
        &label,
        on,
        hint,
    );
    if resp.clicked() {
        actions.push(StudioAction::Lines(LinesAction::CutUnused));
    }
    resp
}

/// No lines: what to do, and a button that opens the teleprompter's "Load script".
fn empty(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    area: Rect,
    actions: &mut Vec<StudioAction>,
) {
    let mut inner = ui.new_child(
        UiBuilder::new()
            .max_rect(area)
            .layout(Layout::top_down(Align::Center).with_main_align(Align::Center)),
    );
    inner.label(
        eframe::egui::RichText::new("Load a script to see takes per line")
            .font(look_pro::font(inner.ctx(), Weight::Medium, size::TITLE))
            .color(pal.text),
    );
    kit::placeholder(
        &mut inner,
        pal,
        "Each line gets its takes here as you read.",
    );
    inner.add_space(space::SM);
    let resp = look::action_icon_button(
        &mut inner,
        pal,
        Some(Icon::FolderOpen),
        Some("Load a script\u{2026}"),
        "Load a script\u{2026}",
        true,
    );
    if resp.clicked() {
        // The browser is the teleprompter's: it draws while the teleprompter shows.
        if !view.layout.prompter {
            actions.push(StudioAction::ShowPrompter(true));
        }
        let script = view.script.as_ref().and_then(|s| s.path.clone());
        view.prompter_ui.open_browser(None, script.as_ref(), pal);
    }
}

/// The filter: All, Missing and Several takes, each with its count.
fn filter_bar(ui: &mut Ui, pal: &Palette, rect: Rect, rows: &[Row], view: &mut StudioView) {
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let p = ui.painter().clone();
    p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.well);
    let inner = rect.shrink(2.0);
    let counts: Vec<usize> = Filter::ALL
        .iter()
        .map(|f| rows.iter().filter(|r| f.keeps(r.takes.len())).count())
        .collect();
    let texts: Vec<String> = Filter::ALL
        .iter()
        .zip(&counts)
        .map(|(f, c)| format!("{} {c}", f.word()))
        .collect();
    let natural: Vec<f32> = texts
        .iter()
        .map(|t| {
            ui.painter()
                .layout_no_wrap(t.clone(), font.clone(), pal.text)
                .size()
                .x
                + space::MD
        })
        .collect();
    let total_nat: f32 = natural.iter().sum::<f32>().max(1.0);
    let widths: Vec<f32> = if total_nat <= inner.width() {
        let extra = (inner.width() - total_nat) / natural.len() as f32;
        natural.iter().map(|w| w + extra).collect()
    } else {
        let scale = inner.width() / total_nat;
        natural.iter().map(|w| w * scale).collect()
    };
    let mut x = inner.left();
    for (i, ((f, count), (text, w))) in Filter::ALL
        .into_iter()
        .zip(counts)
        .zip(texts.into_iter().zip(widths))
        .enumerate()
    {
        let r = Rect::from_min_size(pos2(x, inner.top()), vec2(w, inner.height()));
        x += w;
        let resp = ui.interact(r, Id::unique(("studio-lines-filter", i)), Sense::click());
        let on = view.lines_ui.filter == f;
        if resp.clicked() && !on {
            view.lines_ui.filter = f;
            view.lines_ui.reveal = true;
        }
        let (bg, fg) = if on {
            (pal.accent, pal.on_accent)
        } else if resp.hovered() {
            (pal.hover, pal.text)
        } else {
            (pal.well, pal.text_dim)
        };
        if on || resp.hovered() {
            p.rect_filled(r, CornerRadius::same(RADIUS_SM - 2), bg);
        }
        let g = fitted(
            ui,
            &text,
            font.clone(),
            fg,
            (r.width() - space::SM).max(8.0),
        );
        p.galley(r.center() - g.size() / 2.0, g, fg);
        widgets::focus_ring(ui, pal, r, RADIUS_SM - 2, &resp);
        view.lines_ui.keyboard_here |= resp.has_focus();
        resp.widget_info(|| {
            let mut info = WidgetInfo::selected(Role::RadioButton, true, on, f.name());
            info.value = Some(count as f64);
            info
        });
    }
}

/// "Record missing lines", and the last note.
fn missing_bar(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    rows: &[Row],
    view: &mut StudioView,
    actions: &mut Vec<StudioAction>,
) {
    let first = rows
        .iter()
        .find(|r| r.takes.is_empty() && r.index.is_some())
        .and_then(|r| r.index);
    let mut bar = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    bar.spacing_mut().item_spacing.x = space::SM;
    let small = look_pro::font(bar.ctx(), Weight::Regular, size::SMALL);
    let recording = matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    );
    if view.prompter.missing_only {
        let resp = button(
            &mut bar,
            pal,
            Some(Icon::Teleprompter),
            Some("Show all lines"),
            "Show all lines",
            !recording,
            Some(if recording {
                "Pause or stop the recording first."
            } else {
                "Return the teleprompter to reading all lines in order."
            }),
        );
        view.lines_ui.keyboard_here |= resp.has_focus();
        if resp.clicked() {
            actions.push(StudioAction::Lines(LinesAction::ShowAllLines));
        }
    } else {
        let Some(line) = first else {
            let g = fitted(
                &bar,
                "Every line has a take.",
                small,
                pal.text_dim,
                rect.width(),
            );
            bar.painter().galley(
                pos2(rect.left(), rect.center().y - g.size().y / 2.0),
                g,
                pal.text_dim,
            );
            return;
        };
        let hint = if recording {
            "Pause or stop the recording first: the prompter changes line while paused or stopped."
        } else {
            "Queues only the script lines without a usable take and shows the teleprompter."
        };
        let resp = button(
            &mut bar,
            pal,
            Some(Icon::Teleprompter),
            Some("Record missing lines"),
            "Record missing lines",
            !recording,
            Some(hint),
        );
        view.lines_ui.keyboard_here |= resp.has_focus();
        if resp.clicked() {
            actions.push(StudioAction::Lines(LinesAction::RecordMissing { line }));
        }
    }
    if let Some(note) = view.lines_ui.note.as_deref() {
        let room = rect.right() - bar.cursor().left();
        if room > 40.0 {
            let g = fitted(&bar, note, small, pal.text_dim, room);
            let at = pos2(bar.cursor().left(), rect.center().y - g.size().y / 2.0);
            bar.painter().galley(at, g, pal.text_dim);
        }
    }
}

/// The list of lines, only the rows in view made. Up and Down move through it while a row has
/// the keyboard; Enter or a click opens one.
fn lines_list(ui: &mut Ui, view: &mut StudioView, pal: &Palette, rect: Rect, shown: &[&Row]) {
    if shown.is_empty() {
        let text = match view.lines_ui.filter {
            Filter::Missing => "Every line has a take.",
            Filter::Several => "No line has more than one take.",
            Filter::All => "No lines.",
        };
        let mut q = ui.new_child(UiBuilder::new().max_rect(rect));
        kit::placeholder(&mut q, pal, text);
        return;
    }
    let ctx = ui.ctx().clone();
    // The keys first, so the row they move to is made this frame.
    let focused = ctx.memory(|m| m.focused());
    let at = focused
        .and_then(|f| shown.iter().position(|r| row_id(&r.key) == f))
        .or_else(|| {
            // The keyboard was just given to a row: egui may hand it over a frame late.
            let ui_state = &view.lines_ui;
            ui_state
                .keyboard_on_row
                .then_some(ui_state.selected.as_ref())
                .flatten()
                .and_then(|k| shown.iter().position(|r| &r.key == k))
        });
    if let Some(i) = at {
        let (up, down) = ui.input_mut(|inp| {
            (
                inp.consume_key(Modifiers::NONE, Key::ArrowUp),
                inp.consume_key(Modifiers::NONE, Key::ArrowDown),
            )
        });
        let to = if up {
            i.saturating_sub(1)
        } else if down {
            (i + 1).min(shown.len() - 1)
        } else {
            i
        };
        if to != i {
            let key = shown[to].key.clone();
            view.lines_ui.selected = Some(key.clone());
            view.lines_ui.focus_row = Some(key);
            view.lines_ui.reveal = true;
        }
    }
    let ui_state = &mut view.lines_ui;
    let target = if std::mem::take(&mut ui_state.reveal) {
        ui_state
            .selected
            .as_ref()
            .and_then(|k| shown.iter().position(|r| &r.key == k))
    } else {
        None
    };
    let mut area = ScrollArea::vertical()
        .id_salt("studio-lines-list")
        .max_height(rect.height())
        .auto_shrink([false, false]);
    if let Some(i) = target {
        let (now, seen) = ui_state.list_at;
        let seen = if seen > 0.0 { seen } else { rect.height() };
        let top = i as f32 * ROW_H;
        let off = if top < now {
            top
        } else if top + ROW_H > now + seen {
            top + ROW_H - seen
        } else {
            now
        };
        area = area.vertical_scroll_offset(off);
    }
    let focus_row = ui_state.focus_row.take();
    let prompter_line = view
        .prompter
        .loaded
        .then_some(view.prompter.line_index)
        .filter(|_| view.script.is_some());
    let mut clicked: Option<(String, bool)> = None;
    let mut here = false;
    let mut list = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::List)
            .accessibility_label("Script lines"),
    );
    widgets::group_bounds(&list, rect);
    list.set_clip_rect(rect.intersect(ui.clip_rect()));
    let selected = view.lines_ui.selected.clone();
    // The rows touch: the list counts them by `ROW_H` alone.
    list.spacing_mut().item_spacing.y = 0.0;
    let out = area.show_rows(&mut list, ROW_H, shown.len(), |ui, range| {
        for i in range {
            let row = shown[i];
            let on = selected.as_deref() == Some(row.key.as_str());
            let current = row.index.is_some() && row.index == prompter_line;
            let resp = line_row(ui, pal, row, on, current);
            let given = focus_row.as_deref() == Some(row.key.as_str());
            if given {
                resp.request_focus();
            }
            if given || resp.has_focus() {
                here = true;
                ui.memory_mut(|m| {
                    m.set_focus_lock_filter(
                        resp.id,
                        EventFilter {
                            vertical_arrows: true,
                            ..Default::default()
                        },
                    );
                });
            }
            if resp.clicked() {
                let by_key = ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Space));
                clicked = Some((row.key.clone(), by_key));
            }
        }
    });
    let ui_state = &mut view.lines_ui;
    ui_state.list_at = (out.state.clamped_offset().y, out.inner_rect.height());
    ui_state.keyboard_here |= here;
    ui_state.keyboard_on_row = here;
    if let Some((key, by_key)) = clicked {
        ui_state.selected = Some(key);
        ui_state.open = true;
        ui_state.focus_takes = by_key;
    }
}

/// One line: number, first words, status.
fn line_row(ui: &mut Ui, pal: &Palette, row: &Row, on: bool, current: bool) -> Response {
    let w = ui.available_width().max(0.0);
    let (_, rect) = ui.allocate_space(vec2(w, ROW_H));
    let resp = ui.interact(rect, row_id(&row.key), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if on {
            p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.raised);
            let mark = Rect::from_min_size(
                pos2(rect.left() + 1.0, rect.top() + 6.0),
                vec2(2.0, ROW_H - 12.0),
            );
            p.rect_filled(mark, CornerRadius::same(1), pal.accent);
        } else if resp.hovered() {
            p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.hover);
        }
        let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let number = match row.index {
            Some(i) => (i + 1).to_string(),
            None => "\u{2013}".to_owned(),
        };
        let number_font = if current {
            look_pro::font(ui.ctx(), Weight::SemiBold, size::SMALL)
        } else {
            small.clone()
        };
        look_pro::paint_tabular(
            p,
            pos2(rect.left() + NUMBER_W, rect.center().y),
            Align::Max,
            &number,
            &number_font,
            if current { pal.accent } else { pal.text_dim },
        );
        // The status on the right: a star and the chosen take's number when there are several.
        let mut right = rect.right() - space::SM;
        let n = row.takes.len();
        let (status, colour) = match n {
            0 => ("Missing".to_owned(), pal.text_faint),
            1 => ("1 take".to_owned(), pal.text_dim),
            n => (format!("{n} takes"), pal.text_dim),
        };
        if n >= 2 {
            let chosen = row.chosen().map_or(0, |t| t.take_no).to_string();
            let g = p.layout_no_wrap(chosen, small.clone(), pal.text);
            let at = pos2(right - g.size().x, rect.center().y - g.size().y / 2.0);
            right = at.x - 2.0;
            p.galley(at, g, pal.text);
            let star =
                Rect::from_min_size(pos2(right - 12.0, rect.center().y - 6.0), vec2(12.0, 12.0));
            Icon::Star
                .image_as(12.0, pal.accent, true)
                .paint_at(ui, star);
            right = star.left() - space::SM;
        }
        let g = p.layout_no_wrap(status, small.clone(), colour);
        let at = pos2(right - g.size().x, rect.center().y - g.size().y / 2.0);
        right = at.x - space::MD;
        p.galley(at, g, colour);
        let left = rect.left() + NUMBER_W + space::MD;
        let text_colour = if n == 0 { pal.text_dim } else { pal.text };
        let g = fitted(ui, &row.text, small, text_colour, (right - left).max(0.0));
        p.galley(
            pos2(left, rect.center().y - g.size().y / 2.0),
            g,
            text_colour,
        );
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    let mut name = format!("{}, {}", row.title(), row.status());
    if current {
        name.push_str(", in the prompter");
    }
    name.push_str(". ");
    name.push_str(&row.text);
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, true, on, &name));
    resp
}

/// The takes of `row`: its text, then a card per take. `back` adds "All lines" (a short panel,
/// where the takes are in the list's place).
fn takes_of(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    rect: Rect,
    row: &Row,
    back: bool,
    actions: &mut Vec<StudioAction>,
) {
    let title = row.title();
    let label = format!("Takes of {}", title.to_lowercase());
    let mut ui = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(&label),
    );
    widgets::group_bounds(&ui, rect);
    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
    let ui = &mut ui;
    let mut top = rect.top();

    // Heading: "All lines" (short panel), the line and its section.
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), space::CONTROL));
    let mut x = head.left();
    if back {
        let mut b = ui.new_child(
            UiBuilder::new()
                .max_rect(head)
                .layout(Layout::left_to_right(Align::Center)),
        );
        let resp = button(
            &mut b,
            pal,
            None,
            Some("All lines"),
            "Back to all lines",
            true,
            None,
        );
        view.lines_ui.keyboard_here |= resp.has_focus();
        if resp.clicked() {
            view.lines_ui.open = false;
            view.lines_ui.focus_row = Some(row.key.clone());
            view.lines_ui.reveal = true;
        }
        x = resp.rect.right() + space::SM;
    }
    let heading = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let mut text = title.clone();
    if let Some(s) = &row.section {
        text.push_str(" \u{b7} ");
        text.push_str(s);
    }
    let g = fitted(ui, &text, heading, pal.text, (head.right() - x).max(0.0));
    ui.painter()
        .galley(pos2(x, head.center().y - g.size().y / 2.0), g, pal.text);
    top += space::CONTROL;

    // The sentence, up to three rows.
    let body = look_pro::font(ui.ctx(), Weight::Regular, size::BODY);
    let mut job = LayoutJob::simple(row.text.clone(), body, pal.text_dim, rect.width());
    job.wrap = TextWrapping {
        max_width: rect.width(),
        max_rows: 3,
        break_anywhere: false,
        overflow_character: Some('\u{2026}'),
    };
    let g = ui.painter().layout_job(job);
    let text_rect = Rect::from_min_size(pos2(rect.left(), top), g.size());
    ui.painter().galley(text_rect.min, g, pal.text_dim);
    let resp = ui.interact(text_rect, Id::unique("studio-lines-text"), Sense::hover());
    let sentence = format!("{title}: {}", row.text);
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, &sentence));
    top = text_rect.bottom() + space::SM;

    let cards = Rect::from_min_max(pos2(rect.left(), top), rect.max);
    if row.takes.is_empty() {
        missing_line(ui, view, pal, cards, row, actions);
        return;
    }
    let Some(take) = view.take.clone() else {
        return;
    };
    let focus = std::mem::take(&mut view.lines_ui.focus_takes);
    let mut q = ui.new_child(
        UiBuilder::new()
            .max_rect(cards)
            .layout(Layout::top_down(Align::Min)),
    );
    ScrollArea::vertical()
        .id_salt(("studio-lines-takes", &row.key))
        .max_height(cards.height())
        .auto_shrink([false, false])
        .show(&mut q, |ui| {
            ui.spacing_mut().item_spacing.y = space::XS;
            let chosen = row.chosen().map(|t| t.take_no);
            for t in &row.takes {
                let w = ui.available_width();
                let (_, r) = ui.allocate_space(vec2(w, CARD_H));
                let focus_here = focus && Some(t.take_no) == chosen;
                take_card(ui, view, pal, r, &take, row, t, focus_here, actions);
            }
        });
}

/// A line with no take: say so, and offer the teleprompter on it.
fn missing_line(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    rect: Rect,
    row: &Row,
    actions: &mut Vec<StudioAction>,
) {
    let mut q = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
    );
    kit::placeholder(&mut q, pal, "Not recorded yet.");
    let Some(index) = row.index.filter(|_| view.script.is_some()) else {
        return;
    };
    q.add_space(space::SM);
    let recording = matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    );
    let hint = if recording {
        "Pause or stop the recording first: the prompter changes line while paused or stopped."
    } else {
        "Puts the prompter on this line and shows it."
    };
    let resp = look::action_icon_button(
        &mut q,
        pal,
        Some(Icon::Teleprompter),
        Some("Show in prompter"),
        &format!("Show {} in the prompter", row.title().to_lowercase()),
        !recording,
    );
    let resp = if recording {
        resp.on_disabled_hover_text(hint)
    } else {
        resp.on_hover_text(hint)
    };
    view.lines_ui.keyboard_here |= resp.has_focus();
    if std::mem::take(&mut view.lines_ui.focus_takes) {
        resp.request_focus();
    }
    if resp.clicked() {
        actions.push(StudioAction::Lines(LinesAction::RecordMissing {
            line: index,
        }));
        view.lines_ui.note = None;
    }
}

/// One take: number and length, the small waveform, when it was recorded, and Listen, "Use this
/// take" and "Show in timeline".
#[allow(clippy::too_many_arguments)]
fn take_card(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    rect: Rect,
    take: &StudioTakeDetail,
    row: &Row,
    t: &LineTake,
    focus: bool,
    actions: &mut Vec<StudioAction>,
) {
    let n = row.takes.len();
    let chosen = row.chosen().map(|c| c.take_no) == Some(t.take_no);
    let title = row.title();
    let lower = title.to_lowercase();
    let at = recorded_at(take, t.from_frame);
    let mut label = format!("{title}, take {} of {n}", t.take_no);
    if chosen {
        label.push_str(", chosen");
    }
    label.push_str(&format!(", {}", length_text(t.duration_secs)));
    if let Some(a) = &at {
        label.push_str(&format!(", recorded {a}"));
    }
    let mut card = ui.new_child(
        UiBuilder::new()
            .id_salt(("studio-lines-take-card", &row.key, t.take_no))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .accessibility_role(Role::Group)
            .accessibility_label(&label),
    );
    widgets::group_bounds(&card, rect);
    let p = card.painter().clone();
    let fill = if chosen { pal.raised } else { pal.card };
    p.rect_filled(rect, CornerRadius::same(RADIUS_SM), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(RADIUS_SM),
        eframe::egui::Stroke::new(1.0, pal.hairline),
        eframe::egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(space::SM);

    // Row 1: star, "Take 2", "chosen"; the length on the right.
    let r1 = Rect::from_min_size(inner.min, vec2(inner.width(), 18.0));
    let star = Rect::from_min_size(pos2(r1.left(), r1.center().y - 7.0), vec2(14.0, 14.0));
    let star_ink = if chosen { pal.accent } else { pal.text_faint };
    Icon::Star
        .image_as(14.0, star_ink, chosen)
        .paint_at(&card, star);
    let medium = look_pro::font(card.ctx(), Weight::Medium, size::LABEL);
    let small = look_pro::font(card.ctx(), Weight::Regular, size::SMALL);
    let g = p.layout_no_wrap(format!("Take {}", t.take_no), medium, pal.text);
    let mut x = star.right() + space::XS + 2.0;
    p.galley(
        pos2(x, r1.center().y - g.size().y / 2.0),
        g.clone(),
        pal.text,
    );
    x += g.size().x + space::SM;
    if chosen {
        p.text(
            pos2(x, r1.center().y),
            Align2::LEFT_CENTER,
            "chosen",
            small.clone(),
            pal.accent,
        );
    }
    look_pro::paint_tabular(
        &p,
        pos2(r1.right(), r1.center().y),
        Align::Max,
        &length_text(t.duration_secs),
        &small,
        pal.text_dim,
    );

    // Row 2: the waveform.
    let r2 = Rect::from_min_size(
        pos2(inner.left(), r1.bottom() + 4.0),
        vec2(inner.width(), 22.0),
    );
    mini_wave(
        &p,
        pal,
        r2,
        &view.timeline.cache,
        take,
        t.from_frame,
        t.to_frame,
    );

    // Row 3: when, and the buttons right to left.
    let r3 = Rect::from_min_max(pos2(inner.left(), r2.bottom() + 4.0), inner.max);
    let mut bar = card.new_child(
        UiBuilder::new()
            .max_rect(r3)
            .layout(Layout::right_to_left(Align::Center)),
    );
    bar.spacing_mut().item_spacing.x = space::XS;
    let live = matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    );
    let live_here = live && view.status.take_id.as_deref() == Some(take.summary.id.as_str());

    // "Use this take": one undo step.
    let use_hint = if chosen {
        "This take is the one in use."
    } else if live_here {
        "Stop or pause the recording first."
    } else {
        "Cuts the other takes of this line, as one step you can undo."
    };
    let used = button(
        &mut bar,
        pal,
        Some(Icon::Apply),
        Some(if chosen { "In use" } else { "Use this take" }),
        &format!("Use take {} for {lower}", t.take_no),
        !chosen && !live_here,
        Some(use_hint),
    );
    if used.clicked() {
        actions.push(StudioAction::SelectLineTake {
            line: row.key.clone(),
            take_no: t.take_no,
        });
    }

    // Listen, or Stop while it plays.
    let playing =
        view.lines_ui.playing.as_ref().is_some_and(|p| {
            p.take == take.summary.id && p.line == row.key && p.take_no == t.take_no
        });
    let in_edited = edited_range(take, t.from_frame, t.to_frame).is_some();
    let playable = t.to_frame > t.from_frame;
    let listen = if playing {
        button(
            &mut bar,
            pal,
            Some(Icon::Stop),
            None,
            &format!("Stop {lower}, take {}", t.take_no),
            true,
            None,
        )
    } else {
        let hint = if live {
            Some("Pause or stop the recording to listen.")
        } else if !playable {
            Some("This take has no recorded frames.")
        } else if !in_edited {
            Some("Listen to this cut take in raw recording time.")
        } else {
            None
        };
        button(
            &mut bar,
            pal,
            Some(Icon::Play),
            None,
            &format!("Listen to {lower}, take {}", t.take_no),
            !live && playable,
            hint,
        )
    };
    if listen.clicked() {
        actions.push(StudioAction::Lines(if playing {
            LinesAction::StopListening
        } else {
            LinesAction::Listen {
                line: row.key.clone(),
                take_no: t.take_no,
                from: t.from_frame,
                to: t.to_frame,
            }
        }));
    }

    // Show in timeline.
    let shown = button(
        &mut bar,
        pal,
        Some(Icon::Fit),
        None,
        &format!("Show {lower}, take {} in the timeline", t.take_no),
        true,
        Some("Moves the playhead to it and zooms the timeline to it."),
    );
    if shown.clicked() {
        actions.push(StudioAction::Lines(LinesAction::Show {
            from: t.from_frame,
            to: t.to_frame,
        }));
    }
    if focus {
        if listen.enabled() {
            listen.request_focus();
        } else {
            shown.request_focus();
        }
    }
    view.lines_ui.keyboard_here |= used.has_focus() || listen.has_focus() || shown.has_focus();

    // When it was recorded, in what room is left.
    if let Some(a) = at {
        let room = bar.min_rect().left() - r3.left() - space::SM;
        let text = if rect.width() >= WIDE_CARD {
            format!("Recorded {a}")
        } else {
            a
        };
        let g = p.layout_no_wrap(text, small, pal.text_dim);
        if g.size().x <= room {
            p.galley(
                pos2(r3.left(), r3.center().y - g.size().y / 2.0),
                g,
                pal.text_dim,
            );
        }
    }
}

/// The small waveform of raw `[from, to)`: from the timeline's cache at the finest level it holds
/// over the take, a hairline when it holds none. Never asks for peaks.
fn mini_wave(
    p: &Painter,
    pal: &Palette,
    rect: Rect,
    cache: &waveform::PeakCache,
    take: &StudioTakeDetail,
    from: u64,
    to: u64,
) {
    p.rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.well);
    let lane = rect.shrink2(vec2(2.0, 2.0));
    let len = to.saturating_sub(from);
    let n = (lane.width() / WAVE_COL).floor().max(1.0) as usize;
    if len > 0 {
        let spp = len as f64 / n as f64;
        let axis = Axis::new(&[], take_frames(take), false);
        let ideal = waveform::level_for(spp);
        let coarsest = (0..=TOP_LEVEL)
            .rev()
            .find(|&l| waveform::bin_frames(l) * WAVE_MIN_BINS <= len)
            .unwrap_or(0);
        // The level that suits, then finer ones (more bins per column), then coarser.
        let levels = (ideal.saturating_sub(6)..=ideal)
            .rev()
            .chain(ideal.saturating_add(1)..=coarsest);
        let mut tracks: Vec<&str> = take
            .summary
            .tracks
            .iter()
            .map(|t| t.name.as_str())
            .filter(|t| *t != "Mix")
            .collect();
        tracks.push("Mix");
        for level in levels.filter(|&l| l <= coarsest) {
            for track in &tracks {
                let src = Source {
                    take: &take.summary.id,
                    track,
                    level,
                    shift: 0,
                };
                let mut cols = waveform::columns(cache, &src, &axis, from as f64, spp, n);
                if cols.iter().filter(|c| c.is_some()).count() * 2 >= n {
                    // A small picture: the take fills its height (up to `WAVE_GAIN` times).
                    let top = cols
                        .iter()
                        .flatten()
                        .map(|c| c.max.abs().max(c.min.abs()))
                        .fold(0.0_f32, f32::max);
                    let gain = (1.0 / top.max(1.0 / WAVE_GAIN)).min(WAVE_GAIN);
                    for c in cols.iter_mut().flatten() {
                        c.min *= gain;
                        c.max *= gain;
                        c.rms *= gain;
                    }
                    let ink = Ink {
                        peak: pal.text_faint,
                        rms: Some(pal.text_dim),
                    };
                    p.add(Shape::mesh(waveform::column_mesh(
                        &cols,
                        lane,
                        lane.left(),
                        WAVE_COL,
                        ink,
                    )));
                    return;
                }
            }
        }
    }
    p.hline(
        lane.x_range(),
        lane.center().y,
        eframe::egui::Stroke::new(1.0, pal.hairline),
    );
}

/// `text` on one line, cut with "…" to `width`.
fn fitted(
    ui: &Ui,
    text: &str,
    font: FontId,
    colour: eframe::egui::Color32,
    width: f32,
) -> std::sync::Arc<eframe::egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, colour);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

/// A borderless tool button (`ButtonRole::Tool`): icon and `shown` text (or the icon alone),
/// the accessible name `name`, and an optional tooltip/disabled reason `hint`.
#[allow(clippy::too_many_arguments)]
fn button(
    ui: &mut Ui,
    pal: &Palette,
    icon: Option<Icon>,
    shown: Option<&str>,
    name: &str,
    enabled: bool,
    hint: Option<&str>,
) -> Response {
    let tip = match (shown == Some(name), hint) {
        (true, h) => h.map(str::to_owned),
        (false, Some(h)) => Some(format!("{name}. {h}")),
        (false, None) => Some(name.to_owned()),
    };
    look::tool_button_tipped(
        ui,
        pal,
        icon,
        shown,
        name,
        None,
        enabled,
        space::CONTROL,
        tip.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{PauseOrigin, StudioPause};

    /// A stopped take of `secs` seconds at 48 kHz that started at 10:04:00.
    fn take(secs: u64) -> StudioTakeDetail {
        let frames = secs * 48_000;
        StudioTakeDetail {
            summary: nv_ipc::StudioTakeSummary {
                id: "t".into(),
                name: "T".into(),
                path: "t".into(),
                started_iso: "2026-12-13T10:04:00".into(),
                stopped_iso: None,
                rate: 48_000,
                frames,
                duration_secs: secs as f64,
                edited_frames: frames,
                edited_duration_secs: secs as f64,
                channels: 1,
                tracks: Vec::new(),
                state: nv_ipc::StudioTakeState::Complete,
                size_bytes: 0,
                marker_count: 0,
                pause_count: 0,
                has_edits: false,
                edits_version: None,
            },
            markers: Vec::new(),
            pauses: Vec::new(),
            edits: nv_ipc::StudioEditState::default(),
            script_parts: Vec::new(),
            line_takes: Vec::new(),
            room_tone: None,
            early_speech: None,
        }
    }

    #[test]
    fn a_take_is_dated_from_the_start_or_the_last_pause_before_it() {
        let mut take = take(60);
        assert_eq!(recorded_at(&take, 48_000 * 20).as_deref(), Some("10:04:20"));
        take.pauses.push(StudioPause {
            at_frame: 48_000 * 30,
            wall_start: "2026-12-13T10:04:30".into(),
            wall_end: Some("2026-12-13T10:20:00".into()),
            seconds: Some(930),
            by: PauseOrigin::You,
            reason: "user".into(),
        });
        assert_eq!(recorded_at(&take, 48_000 * 20).as_deref(), Some("10:04:20"));
        assert_eq!(recorded_at(&take, 48_000 * 35).as_deref(), Some("10:20:05"));
        assert_eq!(length_text(3.94), "3.9 s");
        assert_eq!(length_text(62.4), "1:02.4");
    }

    #[test]
    fn a_cut_take_has_no_edited_range_and_a_kept_one_moves_with_the_cuts() {
        let mut take = take(1);
        take.summary.frames = 1000;
        take.edits.cuts.push(nv_ipc::StudioCut {
            id: "r1".into(),
            from: 100,
            to: 200,
            why: "retake".into(),
            by: nv_ipc::StudioCaller::User,
            step: 1,
        });
        assert_eq!(edited_range(&take, 100, 200), None, "all cut");
        assert_eq!(edited_range(&take, 300, 400), Some((200, 300)));
        assert_eq!(edited_range(&take, 0, 50), Some((0, 50)));
    }
}
