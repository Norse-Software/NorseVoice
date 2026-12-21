//! Chapters on the timeline and in the Chapters drawer (D17.37):
//!
//! * Named chapter bands along the top of the timeline ruler, with boundary drag-to-move and
//!   click-to-jump / double-click-to-rename.
//! * `"Add chapter"` at the playhead (toolbar button + keyboard shortcut `C`) and a `"Chapters"`
//!   drawer listing every chapter with Jump, Rename, Move to playhead, and Delete controls.
//! * Every mutation (Add, Rename, Move, Delete) goes through `Request::StudioEditApply` (`Part`
//!   ops in `edits.toml`) so every step is undoable and redoable.

use super::edit;
use super::kit::{self, Head};
use super::state::{StudioAction, StudioView, TimelineCmd};
use super::timeline::{self, TimelineView};
use super::waveform::Axis;
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use eframe::egui::{
    self, Align2, CornerRadius, CursorIcon, Id, Key, Rect, Role, ScrollArea, Sense, Stroke,
    StrokeKind, TextEdit, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::{Request, StudioCaller, StudioEditOp, StudioTakeDetail};

/// Height of the chapter band at the top of the timeline ruler.
pub const BAND_H: f32 = 16.0;
/// Hit radius in points around a chapter boundary divider in the ruler band.
const EDGE_HIT_PX: f32 = 5.0;

/// What only this window knows about the Chapters UI.
#[derive(Clone, Debug, Default)]
pub struct ChaptersUi {
    /// Whether the Chapters drawer is open over the right of the tracks.
    pub open: bool,
    /// Currently selected chapter raw start frame, if any.
    pub selected: Option<u64>,
    /// Active inline rename `(at_frame, draft_text)`.
    pub renaming: Option<(u64, String)>,
    /// Request keyboard focus on the rename text box on the next frame.
    pub focus_rename: bool,
    /// Active drag on a chapter boundary `(from_at, preview_to_at, name)`.
    pub dragging: Option<(u64, u64, String)>,
    /// Drawer rectangle from the last frame (to capture scroll events inside the drawer).
    pub drawer: Option<Rect>,
    /// Short status/validation message shown in the Chapters drawer.
    pub note: Option<String>,
    /// The last chapter read again from this window `(take id, chapter)`, for "Retake chapter
    /// N + 1" and "Use previous reading" after it stops.
    pub last_retake: Option<(String, u32)>,
    /// Last take id seen (clears transient rename/drag state on take switch).
    take: Option<String>,
}

/// Actions emitted by the Chapters UI and keymap.
#[derive(Clone, Debug, PartialEq)]
pub enum ChapterAction {
    /// Open (`true`) or close (`false`) the Chapters drawer.
    Toggle(bool),
    /// Add a new chapter at the current playhead (`StudioEditOp::Split`).
    AddAtPlayhead,
    /// Add a chapter for every heading of the script, as one step.
    AddFromScript,
    /// Rename the chapter starting at `at` (`StudioEditOp::RenamePart`).
    Rename { at: u64, name: String },
    /// Move a non-zero chapter boundary from `from_at` to `to_at` (`RemovePart` + `Split`).
    Move { from_at: u64, to_at: u64 },
    /// Delete the chapter boundary at `at` (`StudioEditOp::RemovePart`).
    Delete { at: u64 },
    /// Move the playhead to the start of the chapter at `at`.
    JumpTo { at: u64 },
    /// Cancel an inline rename, or close the Chapters drawer.
    Escape,
    /// Read chapter `chapter` (1-based, play order) again: continue the take with the prompter on
    /// its first line; the recording stops after its last line ("Retake chapter").
    Retake { chapter: u32 },
    /// "Retake chapter" for the chapter of the teleprompter's current line.
    RetakeAtLine,
    /// Hear reading `reading` (1-based) of chapter `chapter`.
    UseReading { chapter: u32, reading: u32 },
    /// Hear the reading before the one in use of chapter `chapter` ("Use previous reading").
    UsePrevious { chapter: u32 },
}

impl ChapterAction {
    /// Short verb phrase shown in error banners ("Couldn't ...").
    pub fn doing(&self) -> &'static str {
        match self {
            Self::Toggle(_) | Self::Escape => "toggle the chapters panel",
            Self::AddAtPlayhead => "add a chapter",
            Self::AddFromScript => "add the chapters",
            Self::Rename { .. } => "rename the chapter",
            Self::Move { .. } => "move the chapter",
            Self::Delete { .. } => "delete the chapter",
            Self::JumpTo { .. } => "jump to the chapter",
            Self::Retake { .. } | Self::RetakeAtLine => "read the chapter again",
            Self::UseReading { .. } | Self::UsePrevious { .. } => "choose the reading",
        }
    }

    /// Actions that only update local window state never show a refusal banner.
    pub fn quiet(&self) -> bool {
        matches!(self, Self::Toggle(_) | Self::Escape | Self::JumpTo { .. })
    }
}

/// One resolved chapter for display in the ruler band and Chapters drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChapterItem {
    /// 1-based chapter index.
    pub index: usize,
    /// Raw start frame.
    pub from: u64,
    /// Exclusive raw end frame.
    pub to: u64,
    /// Raw title stored in `edits.parts` (may be empty for implicit chapter 1).
    pub raw_name: String,
    /// Display title (falls back to `"Chapter N"` when blank).
    pub display_name: String,
    /// True when `edits.parts` has an explicit boundary at `from`.
    pub explicit: bool,
    /// Raw start of the first reading (the chapter's key in play order).
    pub key: u64,
    /// Every reading `[from, to)` in raw frames, the first reading first ("Retake chapter").
    pub readings: Vec<(u64, u64)>,
}

/// Resolves the chapter list for `take` over `total_raw` frames, in play order. A chapter read
/// again later ("Retake chapter") is one item with several readings.
pub fn items(take: &StudioTakeDetail, total_raw: u64) -> Vec<ChapterItem> {
    if take.edits.parts.is_empty() || total_raw == 0 {
        return Vec::new();
    }
    let mut out: Vec<ChapterItem> = Vec::new();
    for w in nv_ipc::part_windows(&take.edits.parts, total_raw) {
        if let Some(last) = out.last_mut()
            && last.key == w.key
        {
            last.readings.push((w.from, w.to));
            continue;
        }
        let idx = out.len() + 1;
        let trimmed = w.name.trim();
        let display_name = if trimmed.is_empty() {
            format!("Chapter {idx}")
        } else {
            trimmed.to_owned()
        };
        let explicit = take.edits.parts.iter().any(|p| p.at == w.from);
        out.push(ChapterItem {
            index: idx,
            from: w.from,
            to: w.to,
            raw_name: w.name.clone(),
            display_name,
            explicit,
            key: w.key,
            readings: vec![(w.from, w.to)],
        });
    }
    out
}

/// Frames of raw `[from, to)` that are not cut.
fn kept_frames(take: &StudioTakeDetail, from: u64, to: u64) -> u64 {
    let cut: u64 = super::waveform::merge_cuts(&take.edits.cuts, to)
        .iter()
        .map(|&(a, b)| b.min(to).saturating_sub(a.max(from)))
        .sum();
    (to - from).saturating_sub(cut)
}

/// The 0-based reading of `ch` that is heard (the last one with kept time), if any.
pub fn reading_in_use(take: &StudioTakeDetail, ch: &ChapterItem) -> Option<usize> {
    ch.readings
        .iter()
        .rposition(|&(a, b)| kept_frames(take, a, b) > 0)
}

/// True when `Esc` should cancel a rename or close the Chapters drawer.
pub fn escapes(view: &StudioView) -> bool {
    view.chapters.renaming.is_some() || view.chapters.open
}

fn sync_take(view: &mut StudioView) {
    let shown = view.shown_take().map(str::to_owned);
    if view.chapters.take != shown {
        view.chapters.take = shown;
        view.chapters.selected = None;
        view.chapters.renaming = None;
        view.chapters.focus_rename = false;
        view.chapters.dragging = None;
        view.chapters.note = None;
        view.chapters.last_retake = None;
    }
}

/// The chapters of `take` as "Retake chapter" counts them: its own, or the script's headings when
/// it has none (the service adds those with the retake).
fn retake_items(take: &StudioTakeDetail, total: u64) -> Vec<ChapterItem> {
    if take.edits.parts.is_empty() && !take.script_parts.is_empty() {
        let mut t = take.clone();
        t.edits.parts = take.script_parts.clone();
        return items(&t, total);
    }
    items(take, total)
}

/// The 1-based chapter of script line `line` (0-based) in `take`: the chapter named like the
/// line's heading, or else the one its chosen take was read in.
pub fn chapter_of_line(
    take: &StudioTakeDetail,
    script: Option<&nv_ipc::StudioScript>,
    line: usize,
) -> Option<u32> {
    let list = retake_items(take, take.summary.frames);
    let section = script
        .and_then(|s| s.lines.get(line))
        .and_then(|l| l.section.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(sec) = section
        && let Some(c) = list.iter().find(|c| c.display_name == sec)
    {
        return Some(c.index as u32);
    }
    let group = take.line_takes.iter().find(|g| g.line_index == line)?;
    let at = group
        .takes
        .iter()
        .find(|t| t.chosen)
        .or(group.takes.last())?
        .from_frame;
    list.iter()
        .find(|c| c.readings.iter().any(|&(a, b)| a <= at && at < b))
        .map(|c| c.index as u32)
}

/// Why "Retake chapter" cannot start now, if it cannot.
pub fn retake_blocked(view: &StudioView) -> Option<&'static str> {
    let take = view.take.as_ref()?;
    if view.is_live()
        || !matches!(
            view.status.state,
            nv_ipc::StudioTransportState::Idle | nv_ipc::StudioTransportState::Stopped
        )
    {
        return Some("Stop the recording first.");
    }
    if take.line_takes.is_empty() {
        return Some("Only a take read from the teleprompter has chapter lines to read again.");
    }
    if take.edits.parts.is_empty() && take.script_parts.is_empty() {
        return Some("The take has no chapters. Use headings in the script or add chapters.");
    }
    None
}

/// Converts a [`ChapterAction`] into service requests and updates local state.
pub fn requests(view: &mut StudioView, action: ChapterAction) -> Vec<Request> {
    sync_take(view);
    match action {
        ChapterAction::Toggle(open) => {
            view.chapters.open = open;
            view.chapters.note = None;
            if open {
                view.edit.history_open = false;
                view.sheet = None;
            } else {
                view.chapters.renaming = None;
            }
            Vec::new()
        }
        ChapterAction::Escape => {
            if view.chapters.renaming.take().is_some() {
                view.chapters.focus_rename = false;
            } else {
                view.chapters.open = false;
                view.chapters.note = None;
            }
            Vec::new()
        }
        ChapterAction::JumpTo { at } => {
            view.chapters.selected = Some(at);
            view.chapters.note = None;
            let limit = edit::editable_frames(view);
            view.timeline.playhead = at.min(limit);
            timeline::command(view, TimelineCmd::Follow);
            if view.edit.play.is_some() {
                super::edit::requests(view, super::edit::EditCmd::Stop)
            } else {
                Vec::new()
            }
        }
        ChapterAction::RetakeAtLine => {
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            match chapter_of_line(take, view.script.as_ref(), view.prompter.line_index) {
                Some(chapter) => requests(view, ChapterAction::Retake { chapter }),
                None => {
                    let msg = "This line is in no chapter. Pick the chapter in Chapters.";
                    view.chapters.note = Some(msg.to_owned());
                    super::edit::refuse(view, msg);
                    Vec::new()
                }
            }
        }
        ChapterAction::Retake { chapter } => {
            if let Some(why) = retake_blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            let take_id = take.summary.id.clone();
            view.chapters.note = None;
            view.chapters.last_retake = Some((take_id.clone(), chapter));
            vec![Request::StudioRetakeChapter {
                take: take_id,
                chapter,
                count_in_secs: (!view.transport.count_in_off)
                    .then_some(super::transport::COUNT_IN_SECS),
                by: StudioCaller::User,
                confirm_token: None,
            }]
        }
        ChapterAction::UsePrevious { chapter } => {
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            let list = items(take, take.summary.frames);
            let Some(ch) = list.iter().find(|c| c.index as u32 == chapter) else {
                return Vec::new();
            };
            let used = reading_in_use(take, ch).unwrap_or(ch.readings.len().saturating_sub(1));
            if ch.readings.len() < 2 {
                view.chapters.note = Some("This chapter was read only once.".into());
                return Vec::new();
            }
            let reading = if used == 0 { ch.readings.len() } else { used } as u32;
            requests(view, ChapterAction::UseReading { chapter, reading })
        }
        ChapterAction::UseReading { chapter, reading } => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            let take_id = take.summary.id.clone();
            view.chapters.note = None;
            vec![
                Request::StudioChooseChapterReading {
                    take: take_id.clone(),
                    chapter,
                    reading,
                    by: StudioCaller::User,
                    expect_version: Some(take.edits.version),
                },
                Request::StudioEditHistory { take: take_id },
            ]
        }
        ChapterAction::AddAtPlayhead => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.clone() else {
                return Vec::new();
            };
            let limit = edit::editable_frames(view);
            let at = view.timeline.playhead.min(limit);
            if limit == 0 || at >= limit {
                let msg = "Move the playhead inside the take to add a chapter.";
                view.chapters.note = Some(msg.to_owned());
                super::edit::refuse(view, msg);
                return Vec::new();
            }
            if take.edits.parts.iter().any(|p| p.at == at) {
                let msg = "A chapter already starts at the playhead.";
                view.chapters.note = Some(msg.to_owned());
                super::edit::refuse(view, msg);
                return Vec::new();
            }
            // What lies before the first boundary is a chapter too, the first, marked or not.
            let later = take.edits.parts.iter().filter(|p| p.at > 0).count();
            let n = if at == 0 { 1 } else { later + 2 };
            let name = format!("Chapter {n}");
            let label = format!("Add chapter \"{name}\"");
            view.chapters.selected = Some(at);
            view.chapters.note = None;
            view.edit.note = None;
            view.edit.last = edit::Region::Tracks;
            apply_chapter_ops(&take, vec![StudioEditOp::Split { at, name }], label)
        }
        ChapterAction::AddFromScript => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.as_ref() else {
                return Vec::new();
            };
            if !take.edits.parts.is_empty() || take.script_parts.is_empty() {
                return Vec::new();
            }
            let split = |p: &nv_ipc::StudioPart| StudioEditOp::Split {
                at: p.at,
                name: p.name.clone(),
            };
            let ops = take.script_parts.iter().map(split).collect();
            view.chapters.note = None;
            apply_chapter_ops(take, ops, "Add chapters from the script".to_owned())
        }
        ChapterAction::Rename { at, name } => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.clone() else {
                return Vec::new();
            };
            let trimmed = name.trim().to_owned();
            if trimmed.is_empty() {
                view.chapters.note = Some("Chapter title cannot be empty.".into());
                return Vec::new();
            }
            let current = take
                .edits
                .parts
                .iter()
                .find(|p| p.at == at)
                .map(|p| p.name.as_str());
            if current == Some(trimmed.as_str()) {
                return Vec::new();
            }
            if at != 0 && current.is_none() {
                view.chapters.note = Some("That chapter is not there any more.".into());
                return Vec::new();
            }
            view.chapters.note = None;
            view.edit.note = None;
            view.edit.last = edit::Region::Tracks;
            let label = format!("Rename chapter to \"{trimmed}\"");
            apply_chapter_ops(
                &take,
                vec![StudioEditOp::RenamePart { at, name: trimmed }],
                label,
            )
        }
        ChapterAction::Move { from_at, to_at } => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.clone() else {
                return Vec::new();
            };
            let limit = edit::editable_frames(view);
            if from_at == 0 {
                view.chapters.note = Some("The first chapter stays at the start.".into());
                return Vec::new();
            }
            if to_at == 0 || to_at >= limit {
                view.chapters.note = Some("Move the boundary inside the take.".into());
                return Vec::new();
            }
            if from_at == to_at {
                return Vec::new();
            }
            let Some(existing) = take.edits.parts.iter().find(|p| p.at == from_at).cloned() else {
                view.chapters.note = Some("That chapter is not there any more.".into());
                return Vec::new();
            };
            if take.edits.parts.iter().any(|p| p.at == to_at) {
                view.chapters.note = Some("Another chapter already starts there.".into());
                return Vec::new();
            }
            view.chapters.selected = Some(to_at);
            view.chapters.note = None;
            view.edit.note = None;
            view.edit.last = edit::Region::Tracks;
            let label = format!("Move chapter \"{}\"", existing.name);
            apply_chapter_ops(
                &take,
                vec![
                    StudioEditOp::RemovePart { at: from_at },
                    StudioEditOp::Split {
                        at: to_at,
                        name: existing.name,
                    },
                ],
                label,
            )
        }
        ChapterAction::Delete { at } => {
            if let Some(why) = edit::blocked(view) {
                view.chapters.note = Some(why.to_owned());
                super::edit::refuse(view, why);
                return Vec::new();
            }
            let Some(take) = view.take.clone() else {
                return Vec::new();
            };
            let Some(existing) = take.edits.parts.iter().find(|p| p.at == at).cloned() else {
                view.chapters.note = Some("That chapter has no boundary to delete.".into());
                return Vec::new();
            };
            if view.chapters.selected == Some(at) {
                view.chapters.selected = None;
            }
            if view
                .chapters
                .renaming
                .as_ref()
                .is_some_and(|(a, _)| *a == at)
            {
                view.chapters.renaming = None;
            }
            view.chapters.note = None;
            view.edit.note = None;
            view.edit.last = edit::Region::Tracks;
            let label = format!("Delete chapter \"{}\"", existing.name);
            apply_chapter_ops(&take, vec![StudioEditOp::RemovePart { at }], label)
        }
    }
}

pub(super) fn apply_chapter_ops(
    take: &StudioTakeDetail,
    ops: Vec<StudioEditOp>,
    label: String,
) -> Vec<Request> {
    let take_id = take.summary.id.clone();
    vec![
        Request::StudioEditApply {
            take: take_id.clone(),
            ops,
            by: StudioCaller::User,
            label,
            expect_version: Some(take.edits.version),
        },
        Request::StudioEditHistory { take: take_id },
    ]
}

// ---- timeline bar & ruler hooks ------------------------------------------------------------

/// Draws `"Chapters"` and `"Add chapter"` tool buttons in the timeline bar (`timeline.rs`).
pub fn bar_controls(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    bar_width: f32,
    actions: &mut Vec<StudioAction>,
) {
    sync_take(view);
    let open = view.chapters.open;
    let show_chapters_text = bar_width > 700.0;
    if kit::tool_button(
        ui,
        pal,
        Some(Icon::Marker),
        "Chapters",
        show_chapters_text,
        Some(open),
    )
    .on_hover_text("Show or hide the chapters list")
    .clicked()
    {
        actions.push(StudioAction::Chapters(ChapterAction::Toggle(!open)));
    }

    let off = edit::blocked(view);
    let limit = edit::editable_frames(view);
    let at = view.timeline.playhead.min(limit);
    let at_taken = view
        .take
        .as_ref()
        .is_some_and(|t| t.edits.parts.iter().any(|p| p.at == at));
    let why_not = off
        .or((limit == 0 || at >= limit).then_some("Move the playhead inside the take."))
        .or(at_taken.then_some("A chapter already starts at the playhead."));
    let key_hint = view
        .keys
        .map
        .keys_for(nv_keys::Action::EditAddChapter)
        .first()
        .map_or_else(String::new, |k| format!(" ({k})"));
    let show_add_text = bar_width > 1180.0;
    let r = ui
        .add_enabled_ui(why_not.is_none(), |ui| {
            kit::tool_button(
                ui,
                pal,
                Some(Icon::Plus),
                "Add chapter",
                show_add_text,
                None,
            )
        })
        .inner;
    let clicked = match why_not {
        None => r
            .on_hover_text(format!("Add chapter at playhead{key_hint}"))
            .clicked(),
        Some(why) => {
            r.on_disabled_hover_text(why);
            false
        }
    };
    if clicked {
        actions.push(StudioAction::Chapters(ChapterAction::AddAtPlayhead));
    }
}

/// Draws the named chapter bands along the top of the ruler and handles click / boundary drag.
/// Returns the band [`Rect`] so the ruler ticks sit cleanly below it.
#[allow(clippy::too_many_arguments)]
pub fn ruler_bands(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    lane: Rect,
    axis: &Axis,
    actions: &mut Vec<StudioAction>,
) -> Rect {
    sync_take(view);
    let band = Rect::from_x_y_ranges(lane.x_range(), lane.top()..=lane.top() + BAND_H);
    let list = items(take, axis.total_raw);
    let editable = edit::blocked(view).is_none();

    if !list.is_empty() {
        let id = ui.scope_id().with("timeline-chapter-bands");
        let resp = ui.interact(band, id, Sense::click_and_drag());
        resp.widget_info(|| WidgetInfo::labeled(Role::Group, true, "Timeline chapters"));

        let hover_boundary = resp
            .hover_pos()
            .and_then(|p| hit_boundary(&list, &view.timeline, axis, p.x));
        if view.chapters.dragging.is_some() || (editable && hover_boundary.is_some()) {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        } else if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        if editable && resp.drag_started() {
            let press_x = ui
                .input(|i| i.pointer.press_origin())
                .map_or(band.left(), |o| o.x);
            if let Some((from_at, name)) = hit_boundary(&list, &view.timeline, axis, press_x) {
                view.chapters.dragging = Some((from_at, from_at, name));
                view.chapters.selected = Some(from_at);
            }
        }
        if let Some((from_at, preview_to, name)) = view.chapters.dragging.clone() {
            let mut next_to = preview_to;
            if resp.dragged()
                && let Some(p) = resp.interact_pointer_pos()
            {
                let x = p.x.clamp(band.left(), band.right());
                let raw = timeline::raw_at(ui, view, take, axis, x, true);
                let limit = axis.total_raw.saturating_sub(1).max(1);
                next_to = raw.clamp(1, limit);
                view.chapters.dragging = Some((from_at, next_to, name));
            }
            if resp.drag_stopped() {
                view.chapters.dragging = None;
                if next_to != from_at {
                    actions.push(StudioAction::Chapters(ChapterAction::Move {
                        from_at,
                        to_at: next_to,
                    }));
                }
            }
        } else if resp.double_clicked()
            && let Some(p) = resp.interact_pointer_pos()
            && let Some(ch) = hit_chapter(&list, &view.timeline, axis, p.x)
        {
            view.chapters.open = true;
            view.chapters.selected = Some(ch.from);
            view.chapters.renaming = Some((ch.from, ch.display_name.clone()));
            view.chapters.focus_rename = true;
            view.edit.history_open = false;
            view.sheet = None;
        } else if resp.clicked()
            && let Some(p) = resp.interact_pointer_pos()
            && let Some(ch) = hit_chapter(&list, &view.timeline, axis, p.x)
        {
            actions.push(StudioAction::Chapters(ChapterAction::JumpTo {
                at: ch.from,
            }));
        }
        // Right-click on a chapter's name: read it again, or hear another reading.
        if resp.secondary_clicked()
            && let Some(p) = resp.interact_pointer_pos()
            && let Some(ch) = hit_chapter(&list, &view.timeline, axis, p.x)
        {
            view.chapters.selected = Some(ch.from);
        }
        let picked = view
            .chapters
            .selected
            .and_then(|at| list.iter().find(|c| c.from == at));
        if let Some(ch) = picked {
            let blocked = retake_blocked(view);
            let several = ch.readings.len() > 1;
            let n = ch.index as u32;
            resp.context_menu(|ui| {
                let retake = ui.add_enabled(
                    blocked.is_none(),
                    egui::Button::new(format!("Retake chapter {n}")),
                );
                let retake = match blocked {
                    Some(why) => retake.on_disabled_hover_text(why),
                    None => retake.on_hover_text(
                        "Read this chapter again at the end of the take. It plays in its place.",
                    ),
                };
                if retake.clicked() {
                    actions.push(StudioAction::Chapters(ChapterAction::Retake { chapter: n }));
                    ui.close();
                }
                if several && ui.button("Use previous reading").clicked() {
                    actions.push(StudioAction::Chapters(ChapterAction::UsePrevious {
                        chapter: n,
                    }));
                    ui.close();
                }
            });
        }
    }

    if !ui.is_rect_visible(band) {
        return band;
    }

    let p = ui.painter_at(band);
    let caption = look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION);
    let tl = &view.timeline;
    let drag = view.chapters.dragging.clone();

    // Compute live preview positions while dragging a boundary. A chapter read again has one
    // chip per reading; in Edited the unused ones are empty and the one heard is in its place.
    let mut rendered: Vec<(u64, u64, String, bool, u64)> = Vec::new();
    for c in &list {
        for (j, &(a, b)) in c.readings.iter().enumerate() {
            let name = if j == 0 {
                c.display_name.clone()
            } else {
                format!("{} (reading {})", c.display_name, j + 1)
            };
            rendered.push((a, b, name, j == 0 && c.explicit, c.from));
        }
    }
    if let Some((from_at, to_at, _)) = drag {
        for i in 0..rendered.len() {
            if rendered[i].0 == from_at {
                rendered[i].0 = to_at;
                if i > 0 {
                    rendered[i - 1].1 = to_at;
                }
            }
        }
        if !axis.reordered() {
            rendered.sort_by_key(|c| c.0);
        }
    }

    for (idx, (from, to, name, explicit, chapter)) in rendered.iter().enumerate() {
        if *from >= *to {
            continue;
        }
        let (a, b) = axis.span(*from, *to);
        let (x0, x1) = (tl.x_of(a), tl.x_of(b));
        if x1 < lane.left() || x0 > lane.right() || (axis.edited && b - a < 0.5) {
            continue;
        }
        let chip = Rect::from_x_y_ranges(x0 + 0.5..=(x1 - 1.0).max(x0 + 1.0), band.y_range());
        let selected = view.chapters.selected == Some(*chapter);
        let fill = if selected {
            pal.accent.gamma_multiply(0.24)
        } else if idx % 2 == 0 {
            pal.raised
        } else {
            pal.card
        };
        p.rect_filled(chip, CornerRadius::same(3), fill);
        let border_col = if selected { pal.accent } else { pal.hairline };
        p.rect_stroke(
            chip,
            CornerRadius::same(3),
            Stroke::new(1.0, border_col),
            StrokeKind::Inside,
        );
        if *explicit && x0 >= lane.left() && x0 <= lane.right() {
            p.vline(
                x0.round() + 0.5,
                band.y_range(),
                Stroke::new(2.0, pal.accent),
            );
        }
        let text_x = x0.max(lane.left()) + space::XS + 2.0;
        let text_col = if selected { pal.text } else { pal.text_dim };
        p.with_clip_rect(chip.intersect(lane)).text(
            pos2(text_x, band.center().y),
            Align2::LEFT_CENTER,
            name,
            caption.clone(),
            text_col,
        );
    }
    band
}

fn hit_boundary(
    list: &[ChapterItem],
    tl: &TimelineView,
    axis: &Axis,
    x: f32,
) -> Option<(u64, String)> {
    let mut best: Option<(f32, u64, String)> = None;
    for ch in list {
        if !ch.explicit || ch.from == 0 {
            continue;
        }
        let bx = tl.x_of(axis.to_axis(ch.from as f64));
        let dist = (bx - x).abs();
        if dist <= EDGE_HIT_PX && best.as_ref().is_none_or(|(bd, _, _)| dist < *bd) {
            best = Some((dist, ch.from, ch.raw_name.clone()));
        }
    }
    best.map(|(_, at, name)| (at, name))
}

fn hit_chapter<'a>(
    list: &'a [ChapterItem],
    tl: &TimelineView,
    axis: &Axis,
    x: f32,
) -> Option<&'a ChapterItem> {
    list.iter().find(|ch| {
        ch.readings.iter().any(|&(a, b)| {
            let (a, b) = axis.span(a, b);
            let (x0, x1) = (tl.x_of(a), tl.x_of(b));
            x >= x0 && x <= x1 && x1 > x0
        })
    })
}

/// Draws vertical chapter boundary lines across one track lane (`timeline.rs`).
pub fn track_boundaries(
    p: &eframe::egui::Painter,
    lane: Rect,
    take: &StudioTakeDetail,
    tl: &TimelineView,
    axis: &Axis,
    pal: &Palette,
) {
    let stroke = Stroke::new(1.0, pal.accent.gamma_multiply(0.35));
    for part in &take.edits.parts {
        let x = tl.x_of(axis.to_axis(part.at as f64));
        if lane.x_range().contains(x) {
            p.vline(x, lane.y_range(), stroke);
        }
    }
}

/// Draws the Chapters drawer over the right side of `region` (the tracks area) when open.
pub fn drawer(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    region: Rect,
    actions: &mut Vec<StudioAction>,
) {
    if !view.chapters.open {
        view.chapters.drawer = None;
        return;
    }
    if view.edit.history_open {
        view.chapters.open = false;
        view.chapters.renaming = None;
        view.chapters.drawer = None;
        return;
    }
    let rect = kit::drawer_rect(region, 2);
    view.chapters.drawer = Some(rect);

    // Keep pointer clicks inside the drawer from hitting the waveform underneath.
    ui.interact(
        rect,
        Id::unique("studio-chapters-under"),
        Sense::CLICK | Sense::DRAG,
    );
    let mut r = kit::region(ui, pal, rect, "Chapters", Head::Title);
    if let Some(h) = r.head.as_mut()
        && kit::close_button(h, pal, "Close chapters").clicked()
    {
        actions.push(StudioAction::Chapters(ChapterAction::Toggle(false)));
    }
    let body = &mut r.body;

    let off = edit::blocked(view);
    let editable = off.is_none();
    let limit = edit::editable_frames(view);
    let playhead = view.timeline.playhead.min(limit);
    let rate = take.summary.rate.max(1);
    let list = items(take, axis.total_raw);

    // Top drawer action bar: Add at playhead (bordered action_button per D17.35).
    body.horizontal(|ui| {
        let at_taken = take.edits.parts.iter().any(|p| p.at == playhead);
        let add_why = off
            .or((limit == 0 || playhead >= limit).then_some("Move the playhead inside the take."))
            .or(at_taken.then_some("A chapter already starts at the playhead."));
        let add_btn = look::action_button_enabled(
            ui,
            pal,
            "Add at playhead",
            "Add at playhead",
            add_why.is_none(),
        );
        let clicked = match add_why {
            None => add_btn
                .on_hover_text(format!("Add a chapter at {}", edit::clock(playhead, rate)))
                .clicked(),
            Some(why) => {
                add_btn.on_disabled_hover_text(why);
                false
            }
        };
        if clicked {
            actions.push(StudioAction::Chapters(ChapterAction::AddAtPlayhead));
        }
        ui.label(
            egui::RichText::new(format!(
                "{} {}",
                list.len(),
                if list.len() == 1 {
                    "chapter"
                } else {
                    "chapters"
                }
            ))
            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
            .color(pal.text_dim),
        );
    });

    if let Some(msg) = off.or(view.chapters.note.as_deref()) {
        body.add_space(space::XS);
        body.label(
            egui::RichText::new(msg)
                .font(look_pro::font(body.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        );
    }

    body.add_space(space::XS);
    if take.edits.parts.is_empty() && !take.script_parts.is_empty() {
        let text = "Use script headings";
        let n = take.script_parts.len();
        if look::action_button_enabled(body, pal, text, text, editable)
            .on_hover_text(format!("Add {n} chapters, one where each heading starts"))
            .clicked()
        {
            actions.push(StudioAction::Chapters(ChapterAction::AddFromScript));
        }
        body.add_space(space::XS);
    }
    if list.is_empty() {
        kit::empty_state(
            body,
            pal,
            "No chapters yet.",
            "Move the playhead and press C or Add at playhead.",
        );
        return;
    }

    let mut commit_rename: Option<(u64, String)> = None;
    let mut cancel_rename = false;

    ScrollArea::vertical()
        .id_salt("studio-chapters-list")
        .auto_shrink(false)
        .show(body, |ui| {
            let w = (ui.available_width() - space::MD).max(180.0);
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(0.0, space::XS);
            ui.scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::List)
                    .accessibility_label("Chapters list"),
                |ui| {
                    for ch in &list {
                        chapter_row(
                            ui,
                            view,
                            pal,
                            take,
                            axis,
                            ch,
                            playhead,
                            limit,
                            rate,
                            editable,
                            &mut commit_rename,
                            &mut cancel_rename,
                            actions,
                        );
                    }
                },
            );
        });

    if cancel_rename {
        view.chapters.renaming = None;
        view.chapters.focus_rename = false;
    } else if let Some((at, name)) = commit_rename {
        view.chapters.renaming = None;
        view.chapters.focus_rename = false;
        actions.push(StudioAction::Chapters(ChapterAction::Rename { at, name }));
    }
}

#[allow(clippy::too_many_arguments)]
fn chapter_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    axis: &Axis,
    ch: &ChapterItem,
    playhead: u64,
    limit: u64,
    rate: u32,
    editable: bool,
    commit_rename: &mut Option<(u64, String)>,
    cancel_rename: &mut bool,
    actions: &mut Vec<StudioAction>,
) {
    let idx = ch.index;
    let selected = view.chapters.selected == Some(ch.from);
    let is_renaming = view
        .chapters
        .renaming
        .as_ref()
        .is_some_and(|(at, _)| *at == ch.from);
    let time_str = edit::clock(axis.to_axis(ch.from as f64).round() as u64, rate);

    egui::Frame::NONE
        .fill(if selected {
            pal.accent.gamma_multiply(0.14)
        } else {
            pal.well
        })
        .stroke(Stroke::new(
            1.0,
            if selected { pal.accent } else { pal.hairline },
        ))
        .corner_radius(CornerRadius::same(RADIUS_SM))
        .inner_margin(egui::Margin::same(space::SM as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if is_renaming {
                let Some((_, draft)) = view.chapters.renaming.as_mut() else {
                    return;
                };
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("{idx:02}  {time_str}"))
                            .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
                            .color(pal.text_dim),
                    );
                    let edit_resp = ui
                        .add(
                            TextEdit::singleline(draft)
                                .desired_width((ui.available_width() - 8.0).max(80.0)),
                        )
                        .accessible_name(format!("Chapter {idx} title"));
                    if view.chapters.focus_rename {
                        edit_resp.request_focus();
                        view.chapters.focus_rename = false;
                    }
                    let enter = edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let esc = ui.input(|i| i.key_pressed(Key::Escape));
                    if enter {
                        *commit_rename = Some((ch.from, draft.clone()));
                    } else if esc {
                        *cancel_rename = true;
                    }
                });
                ui.add_space(space::XS);
                ui.horizontal(|ui| {
                    let save_label = format!("Save chapter {idx}");
                    let cancel_label = format!("Cancel rename {idx}");
                    if look::action_button_enabled(ui, pal, "Save", &save_label, editable).clicked()
                        && let Some((_, d)) = view.chapters.renaming.as_ref()
                    {
                        *commit_rename = Some((ch.from, d.clone()));
                    }
                    if look::action_button_enabled(ui, pal, "Cancel", &cancel_label, true).clicked()
                    {
                        *cancel_rename = true;
                    }
                });
                return;
            }

            // Row header: jump button (index, time, title).
            ui.horizontal(|ui| {
                let jump_label = format!("Jump to chapter {idx}: {}", ch.display_name);
                let text = format!("{idx:02}  {time_str}  {}", ch.display_name);
                let jump_btn = kit::tool_button(ui, pal, None, &text, true, Some(selected));
                jump_btn.widget_info(|| WidgetInfo::labeled(Role::Button, true, &jump_label));
                if jump_btn
                    .on_hover_text(format!("Move playhead to {}", ch.display_name))
                    .clicked()
                {
                    actions.push(StudioAction::Chapters(ChapterAction::JumpTo {
                        at: ch.from,
                    }));
                }
            });

            // Row actions: Rename, Move to playhead, Delete (all bordered action buttons).
            ui.add_space(space::XS);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = space::XS;
                let rename_a11y = format!("Rename chapter {idx}");
                if look::action_button_enabled(ui, pal, "Rename", &rename_a11y, editable)
                    .on_hover_text("Rename this chapter")
                    .clicked()
                {
                    view.chapters.renaming = Some((ch.from, ch.display_name.clone()));
                    view.chapters.focus_rename = true;
                }

                let move_a11y = format!("Move chapter {idx} to playhead");
                let can_move = editable
                    && ch.explicit
                    && ch.from > 0
                    && playhead > 0
                    && playhead < limit
                    && playhead != ch.from
                    && !take.edits.parts.iter().any(|p| p.at == playhead);
                let move_tip = if !editable {
                    edit::OFF_WHILE_RECORDING
                } else if ch.from == 0 || !ch.explicit {
                    "The first chapter starts at the beginning."
                } else if playhead == 0 || playhead >= limit {
                    "Move the playhead inside the take first."
                } else if playhead == ch.from {
                    "Playhead is already at this chapter."
                } else if take.edits.parts.iter().any(|p| p.at == playhead) {
                    "Another chapter already starts at the playhead."
                } else {
                    "Move this chapter start to the playhead"
                };
                let move_btn =
                    look::action_button_enabled(ui, pal, "Move to playhead", &move_a11y, can_move);
                let moved = if can_move {
                    move_btn.on_hover_text(move_tip).clicked()
                } else {
                    move_btn.on_disabled_hover_text(move_tip);
                    false
                };
                if moved {
                    actions.push(StudioAction::Chapters(ChapterAction::Move {
                        from_at: ch.from,
                        to_at: playhead,
                    }));
                }

                let del_a11y = format!("Delete chapter {idx}");
                let can_del = editable && ch.explicit;
                let del_btn = look::action_button_enabled(ui, pal, "Delete", &del_a11y, can_del);
                let deleted = if can_del {
                    del_btn
                        .on_hover_text("Remove this chapter boundary")
                        .clicked()
                } else {
                    del_btn.on_disabled_hover_text(
                        edit::blocked(view)
                            .unwrap_or("This initial chapter has no boundary to delete."),
                    );
                    false
                };
                if deleted {
                    actions.push(StudioAction::Chapters(ChapterAction::Delete {
                        at: ch.from,
                    }));
                }
            });

            // Read it again, and which reading is heard ("Retake chapter").
            ui.add_space(space::XS);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = space::XS;
                let n = idx as u32;
                let blocked = retake_blocked(view);
                let a11y = format!("Retake chapter {idx}");
                let btn = look::action_button_enabled(ui, pal, "Retake", &a11y, blocked.is_none());
                let clicked = match blocked {
                    None => btn
                        .on_hover_text(
                            "Read this chapter again with the teleprompter. The recording stops \
                             after its last line, and the new reading plays in its place.",
                        )
                        .clicked(),
                    Some(why) => {
                        btn.on_disabled_hover_text(why);
                        false
                    }
                };
                if clicked {
                    actions.push(StudioAction::Chapters(ChapterAction::Retake { chapter: n }));
                }
                if ch.readings.len() > 1 {
                    let used = reading_in_use(take, ch);
                    ui.label(
                        egui::RichText::new("Reading")
                            .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                            .color(pal.text_dim),
                    );
                    for j in 0..ch.readings.len() {
                        let on = used == Some(j);
                        let text = format!("{}", j + 1);
                        let a11y = format!("Use reading {} of chapter {idx}", j + 1);
                        let r = kit::tool_button(ui, pal, None, &text, true, Some(on));
                        r.widget_info(|| WidgetInfo::labeled(Role::Button, editable, &a11y));
                        let tip = if on {
                            "This reading is heard"
                        } else {
                            "Hear this reading instead (undoable)"
                        };
                        if r.on_hover_text(tip).clicked() && editable && !on {
                            actions.push(StudioAction::Chapters(ChapterAction::UseReading {
                                chapter: n,
                                reading: j as u32 + 1,
                            }));
                        }
                    }
                }
            });
        });
}

/// Drops timeline scroll/zoom wheel events when the pointer hovers over the Chapters drawer.
pub fn capture_wheel(ui: &mut Ui, view: &StudioView) {
    if let (true, Some(r)) = (view.chapters.open, view.chapters.drawer)
        && ui
            .input(|i| i.pointer.hover_pos())
            .is_some_and(|p| r.contains(p))
    {
        ui.input_mut(|i| {
            i.events
                .retain(|e| !matches!(e, egui::Event::MouseWheel { .. } | egui::Event::Zoom(_)));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{StudioEditState, StudioPart, StudioTakeState, StudioTakeSummary};
    use std::path::PathBuf;

    fn sample_take(parts: Vec<StudioPart>) -> StudioTakeDetail {
        StudioTakeDetail {
            summary: StudioTakeSummary {
                id: "t1".into(),
                name: "Ep 1".into(),
                path: PathBuf::from("t1"),
                started_iso: "2026-12-14T10:00:00".into(),
                stopped_iso: Some("2026-12-14T10:05:00".into()),
                rate: 48_000,
                frames: 48_000 * 300,
                duration_secs: 300.0,
                edited_frames: 48_000 * 300,
                edited_duration_secs: 300.0,
                channels: 2,
                tracks: vec![],
                state: StudioTakeState::Complete,
                size_bytes: 0,
                marker_count: 0,
                pause_count: 0,
                has_edits: !parts.is_empty(),
                edits_version: Some(1),
            },
            markers: vec![],
            pauses: vec![],
            edits: StudioEditState {
                version: 1,
                edited_frames: 48_000 * 300,
                cuts: vec![],
                silences: vec![],
                shifts: vec![],
                parts,
                gains: vec![],
            },
            script_parts: Vec::new(),
            line_takes: vec![],
            room_tone: None,
            early_speech: None,
        }
    }

    #[test]
    fn items_fills_implicit_initial_chapter_and_blank_names() {
        let take = sample_take(vec![
            StudioPart {
                at: 48_000 * 60,
                name: "   ".into(),
                plays_at: None,
            },
            StudioPart {
                at: 48_000 * 180,
                name: "Outro".into(),
                plays_at: None,
            },
        ]);
        let list = items(&take, 48_000 * 300);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].from, 0);
        assert_eq!(list[0].display_name, "Chapter 1");
        assert!(!list[0].explicit);
        assert_eq!(list[1].from, 48_000 * 60);
        assert_eq!(list[1].display_name, "Chapter 2");
        assert!(list[1].explicit);
        assert_eq!(list[2].from, 48_000 * 180);
        assert_eq!(list[2].display_name, "Outro");
    }

    #[test]
    fn requests_for_add_rename_move_delete_produce_undoable_edit_applies() {
        let mut view = StudioView {
            take: Some(sample_take(vec![StudioPart {
                at: 0,
                name: "Intro".into(),
                plays_at: None,
            }])),
            ..StudioView::default()
        };
        view.timeline.playhead = 48_000 * 45;

        let reqs = requests(&mut view, ChapterAction::AddAtPlayhead);
        assert!(matches!(
            reqs.as_slice(),
            [
                Request::StudioEditApply { ops, .. },
                Request::StudioEditHistory { .. }
            ] if matches!(ops.as_slice(), [StudioEditOp::Split { at: 2_160_000, .. }])
        ));

        view.take.as_mut().unwrap().edits.parts.push(StudioPart {
            at: 48_000 * 45,
            name: "Chapter 2".into(),
            plays_at: None,
        });

        let reqs = requests(
            &mut view,
            ChapterAction::Rename {
                at: 48_000 * 45,
                name: "Setup".into(),
            },
        );
        assert!(matches!(
            reqs.as_slice(),
            [
                Request::StudioEditApply { ops, .. },
                Request::StudioEditHistory { .. }
            ] if matches!(ops.as_slice(), [StudioEditOp::RenamePart { at: 2_160_000, name }] if name == "Setup")
        ));

        let reqs = requests(
            &mut view,
            ChapterAction::Move {
                from_at: 48_000 * 45,
                to_at: 48_000 * 60,
            },
        );
        assert!(matches!(
            reqs.as_slice(),
            [
                Request::StudioEditApply { ops, .. },
                Request::StudioEditHistory { .. }
            ] if matches!(
                ops.as_slice(),
                [
                    StudioEditOp::RemovePart { at: 2_160_000 },
                    StudioEditOp::Split { at: 2_880_000, .. }
                ]
            )
        ));

        let reqs = requests(&mut view, ChapterAction::Delete { at: 48_000 * 45 });
        assert!(matches!(
            reqs.as_slice(),
            [
                Request::StudioEditApply { ops, .. },
                Request::StudioEditHistory { .. }
            ] if matches!(ops.as_slice(), [StudioEditOp::RemovePart { at: 2_160_000 }])
        ));
    }

    #[test]
    fn a_chapter_read_again_is_one_item_with_two_readings_in_its_place() {
        let part = |at: u64, name: &str, plays_at: Option<u64>| StudioPart {
            at,
            name: name.into(),
            plays_at,
        };
        let mut take = sample_take(vec![
            part(0, "One", None),
            part(1000, "Two", None),
            part(2000, "Three", None),
            part(3000, "Two", Some(1000)),
        ]);
        take.edits.cuts = vec![nv_ipc::StudioCut {
            id: "c1".into(),
            from: 1000,
            to: 2000,
            why: nv_ipc::CHAPTER_RETAKE_WHY.into(),
            by: nv_ipc::StudioCaller::User,
            step: 1,
        }];
        let list = items(&take, 4000);
        let names: Vec<&str> = list.iter().map(|c| c.display_name.as_str()).collect();
        assert_eq!(names, ["One", "Two", "Three"]);
        assert_eq!(list[1].readings, vec![(1000, 2000), (3000, 4000)]);
        assert_eq!(list[2].index, 3);
        // The new reading is heard; with the cut gone, the first one would be too, and the
        // last reading with kept time counts.
        assert_eq!(reading_in_use(&take, &list[1]), Some(1));
        take.edits.cuts.clear();
        assert_eq!(reading_in_use(&take, &list[1]), Some(1));
        take.edits.cuts = vec![nv_ipc::StudioCut {
            id: "c2".into(),
            from: 3000,
            to: 4000,
            why: nv_ipc::CHAPTER_RETAKE_WHY.into(),
            by: nv_ipc::StudioCaller::User,
            step: 2,
        }];
        assert_eq!(reading_in_use(&take, &list[1]), Some(0));
    }
}
