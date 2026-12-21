//! The transcription pane in Recording studio (research 06 §4.5 and §7.3; phase T3):
//!
//! * Shown below the tracks when a take is open (`layout.rs`). Reads `<take>/transcript.json`
//!   (or the demo transcript for virtual demo takes) and keeps struck words synchronized with
//!   `take.edits.cuts`.
//! * When a take has no transcript yet, offers a clear `"Transcribe"` button (starting
//!   `ProcessingJobSpec::Transcribe` through `ProcessingStart`) and shows progress and `"Cancel
//!   transcription"` while it runs.
//! * Clicking a word moves the timeline playhead (`from_frame`); `Shift+click` selects a word
//!   range and mirrors it onto `view.selection`.
//! * Striking selected words (`"Strike selected"`, `Delete`, `Backspace`, or right-click) applies
//!   a snapped `StudioEditApply` cut as ONE undo step. Restoring struck words (`"Restore
//!   selected"`) also applies as ONE undo step.
//! * `"Next filler"` jumps to the next uncut hesitation word; the search box highlights matches
//!   and jumps between hits with `"Previous transcript match"` / `"Next transcript match"`.
//! * Zero idle repaints, palette roles only, and globally unique AccessKit names.

use super::edit;
use super::kit;
use super::layout::Breakpoint;
use super::state::{Selection, Sheet, StudioAction, StudioView};
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Key, Modifiers, Rect, RichText, Role, ScrollArea,
    Sense, Stroke, StrokeKind, TextEdit, Ui, WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    Event, ProcessingCancelRequest, ProcessingJobSpec, ProcessingJobStatus, ProcessingKind,
    ProcessingStartRequest, ProcessingState, Request, Response, StudioCaller, StudioEditOp,
    StudioTakeDetail, StudioTakeState, TranscriptDoc, TranscriptGap, TranscriptWord, WordCutState,
    cut_words_ops, group_word_ids, is_filler_word, merged_cuts, word_cut_state, word_cuts,
};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Height of one word row in the transcript flow.
const WORD_ROW_H: f32 = 22.0;
/// Horizontal padding inside a word token.
const WORD_PAD_X: f32 = 5.0;
/// Gap between words on a line.
const WORD_GAP_X: f32 = 4.0;
/// Vertical gap between wrapped word rows.
const WORD_GAP_Y: f32 = 3.0;

/// Actions the transcription pane sends through `StudioView::requests_for`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptAction {
    /// Start `ProcessingJobSpec::Transcribe` for the shown take.
    Transcribe,
    /// Cancel a running or queued transcription job.
    CancelTranscribe(String),
    /// Cut the given word ids as one undo step (`StudioEditApply`).
    StrikeWords(Vec<u32>),
    /// Restore struck ranges covering the given word ids as one undo step.
    RestoreWords(Vec<u32>),
    /// Cut a voiced `possible-filler` gap as one undo step.
    StrikeGap(u32),
}

impl TranscriptAction {
    /// Plain-English verb for error banners ("Couldn't …").
    pub fn doing(&self) -> &'static str {
        match self {
            TranscriptAction::Transcribe => "start transcription",
            TranscriptAction::CancelTranscribe(_) => "cancel transcription",
            TranscriptAction::StrikeWords(_) | TranscriptAction::StrikeGap(_) => "strike the words",
            TranscriptAction::RestoreWords(_) => "restore the words",
        }
    }
}

/// Window-local state for the transcription pane.
#[derive(Clone, Debug, Default)]
pub struct TranscriptUi {
    /// Take id currently loaded or checked.
    pub take: Option<String>,
    /// Path checked on disk (used to detect external appearance of `transcript.json`).
    checked_path: Option<PathBuf>,
    /// Loaded transcript data for `take`.
    pub data: Option<TranscriptDoc>,
    /// Error message when `transcript.json` exists but is unreadable/invalid.
    pub load_error: Option<String>,
    /// Cut state per word in `data.words`, kept in sync with `take.edits.version`.
    pub word_cuts: Vec<WordCutState>,
    /// Edit-list version `word_cuts` was computed for.
    cuts_version: Option<u64>,
    /// Inclusive word-id selection `(anchor_id, focus_id)`.
    pub selected: Option<(u32, u32)>,
    /// Timeline selection bounds last synced from `Shift+click`, to avoid stealing timeline drags.
    synced_selection: Option<(u64, u64)>,
    /// Search input text.
    pub search: String,
    /// Cached search hit word ids for `(take, search)`.
    search_key: (Option<String>, String),
    /// Matching word ids for the current search text.
    pub search_hits: Vec<u32>,
    /// Active hit index inside `search_hits`.
    pub search_cursor: Option<usize>,
    /// Word id to scroll into view on the next draw.
    scroll_to_word: Option<u32>,
    /// Last active playhead word while playing, so auto-scroll only fires when the word changes.
    last_play_word: Option<u32>,
    /// Active transcription job id for the shown take.
    pub job_id: Option<String>,
    /// Active transcription job state.
    pub job_state: Option<ProcessingState>,
    /// Progress `0..=1` of the active transcription job.
    pub job_progress: f32,
    /// Status note from the active transcription job.
    pub job_note: Option<String>,
    /// Transient note shown in the toolbar.
    pub note: Option<String>,
    /// Demo take ids transcribed in this session (when `summary.path` is virtual).
    demo_transcribed: BTreeSet<String>,
}

impl TranscriptUi {
    /// Inclusive sorted `(lo, hi)` bounds of the selected word range.
    pub fn selected_bounds(&self) -> Option<(u32, u32)> {
        self.selected.map(|(a, b)| (a.min(b), a.max(b)))
    }

    /// Word ids currently selected (in order).
    pub fn selected_word_ids(&self) -> Vec<u32> {
        let Some((lo, hi)) = self.selected_bounds() else {
            return Vec::new();
        };
        let Some(data) = &self.data else {
            return Vec::new();
        };
        data.words
            .iter()
            .filter(|w| w.id >= lo && w.id <= hi)
            .map(|w| w.id)
            .collect()
    }

    /// Recomputes `word_cuts` from `take.edits.cuts` whenever `edits.version` changes.
    fn sync_cuts(&mut self, take: &StudioTakeDetail) {
        if self.cuts_version == Some(take.edits.version)
            && self
                .data
                .as_ref()
                .is_some_and(|d| d.words.len() == self.word_cuts.len())
        {
            return;
        }
        self.cuts_version = Some(take.edits.version);
        let Some(data) = &self.data else {
            self.word_cuts.clear();
            return;
        };
        let rate = data.effective_rate(take.summary.rate);
        self.word_cuts = word_cuts(data, &take.edits.cuts, rate);
    }

    fn reload_for_take(&mut self, take: &StudioTakeDetail, force: bool) {
        let id = &take.summary.id;
        let path = take.summary.path.join(nv_ipc::worker::TRANSCRIPT_FILE);
        let same_take = self.take.as_deref() == Some(id.as_str());
        if !force && same_take && self.checked_path.as_ref() == Some(&path) && self.data.is_some() {
            self.sync_cuts(take);
            return;
        }
        if !same_take {
            self.take = Some(id.clone());
            self.selected = None;
            self.synced_selection = None;
            self.search_cursor = None;
            self.scroll_to_word = None;
            self.last_play_word = None;
            self.note = None;
            self.job_id = None;
            self.job_state = None;
            self.job_progress = 0.0;
            self.job_note = None;
        }
        self.checked_path = Some(path.clone());
        self.cuts_version = None;
        self.load_error = None;

        if path.is_file() {
            match std::fs::read_to_string(&path) {
                Ok(text) => match TranscriptDoc::from_json(&text) {
                    Ok(doc) => {
                        self.data = Some(doc);
                        self.sync_cuts(take);
                    }
                    Err(e) => {
                        self.data = None;
                        self.word_cuts.clear();
                        self.load_error = Some(e);
                    }
                },
                Err(e) => {
                    self.data = None;
                    self.word_cuts.clear();
                    self.load_error = Some(format!("Could not read transcript.json: {e}."));
                }
            }
            return;
        }

        if is_demo_path(&take.summary.path) {
            let transcribed = self.demo_transcribed.contains(id);
            if let Some(json) = crate::demo::studio_transcript::demo_transcript_json(
                id,
                take.summary.rate,
                take.summary.duration_secs,
                transcribed,
            ) {
                match TranscriptDoc::from_json(&json) {
                    Ok(doc) => {
                        self.data = Some(doc);
                        self.sync_cuts(take);
                        return;
                    }
                    Err(e) => {
                        self.load_error = Some(e);
                    }
                }
            }
        }
        self.data = None;
        self.word_cuts.clear();
    }

    fn sync_search(&mut self) {
        let key = (self.take.clone(), self.search.clone());
        if self.search_key == key {
            return;
        }
        self.search_key = key;
        self.search_hits.clear();
        self.search_cursor = None;
        let q = self.search.trim().to_lowercase();
        if q.is_empty() {
            return;
        }
        let Some(data) = &self.data else {
            return;
        };
        for w in &data.words {
            if w.text.to_lowercase().contains(&q) {
                self.search_hits.push(w.id);
            }
        }
        if !self.search_hits.is_empty() {
            self.search_cursor = Some(0);
        }
    }

    fn update_job(&mut self, job: &ProcessingJobStatus, shown_take: Option<&str>) {
        if job.kind != ProcessingKind::Transcribe || shown_take != Some(job.take.as_str()) {
            return;
        }
        match job.state {
            ProcessingState::Queued
            | ProcessingState::WaitingForRecording
            | ProcessingState::Running => {
                self.job_id = Some(job.id.clone());
                self.job_state = Some(job.state);
                self.job_progress = job.progress.clamp(0.0, 1.0);
                self.job_note = job.note.clone().or_else(|| job.device.clone());
            }
            ProcessingState::Completed => {
                self.job_id = None;
                self.job_state = None;
                self.job_progress = 1.0;
                self.job_note = None;
                self.note = None;
                self.demo_transcribed.insert(job.take.clone());
            }
            ProcessingState::Failed => {
                self.job_id = None;
                self.job_state = None;
                self.job_progress = 0.0;
                self.job_note = None;
                self.note = Some(
                    job.error
                        .clone()
                        .unwrap_or_else(|| "Transcription failed.".into()),
                );
            }
            ProcessingState::Cancelled => {
                self.job_id = None;
                self.job_state = None;
                self.job_progress = 0.0;
                self.job_note = None;
                self.note = Some("Transcription cancelled.".into());
            }
        }
    }
}

fn is_demo_path(path: &std::path::Path) -> bool {
    !path.is_absolute() && path.starts_with("Norse Voice")
}

/// True when `word` is flagged as filler or matches `nv_speech`'s filler lists.
pub fn is_filler(word: &TranscriptWord, language: &str) -> bool {
    word.filler || is_filler_word(&word.text, language)
}

/// Keeps `view.layout.transcript` and `view.transcript` in step with the shown take and edits.
pub fn sync(view: &mut StudioView) {
    view.layout.transcript =
        view.take.is_some() && !matches!(view.sheet, Some(Sheet::Tester | Sheet::Cleanup));
    let Some(take) = view.take.clone() else {
        view.transcript.take = None;
        view.transcript.data = None;
        view.transcript.word_cuts.clear();
        view.transcript.selected = None;
        view.transcript.synced_selection = None;
        return;
    };
    view.transcript.reload_for_take(&take, false);
    // If the user dragged a selection on the timeline, drop the transcript's own word selection.
    let current_sel = view.selection.as_ref().map(|s| (s.from, s.to));
    if let Some(synced) = view.transcript.synced_selection
        && current_sel != Some(synced)
    {
        view.transcript.synced_selection = None;
        view.transcript.selected = None;
    }
}

/// Handles responses from `norse-voiced` (or `DemoBackend`) for transcription and edits.
pub fn heard(view: &mut StudioView, resp: &Response) {
    let shown = view.shown_take().map(str::to_owned);
    match resp {
        Response::StudioTake { take } => {
            view.transcript.reload_for_take(take, false);
        }
        Response::ProcessingJob(r) => {
            view.transcript.update_job(&r.job, shown.as_deref());
            if r.job.state == ProcessingState::Completed
                && r.job.kind == ProcessingKind::Transcribe
                && let Some(take) = view.take.clone()
                && take.summary.id == r.job.take
            {
                view.transcript.reload_for_take(&take, true);
            }
        }
        Response::Processing(r) => {
            if let Some(job) = r.status.jobs.iter().find(|j| {
                j.kind == ProcessingKind::Transcribe && shown.as_deref() == Some(j.take.as_str())
            }) {
                view.transcript.update_job(job, shown.as_deref());
            }
        }
        Response::StudioEditApplied { take, .. } if shown.as_deref() == Some(take.as_str()) => {
            view.transcript.note = None;
            view.transcript.selected = None;
            view.transcript.synced_selection = None;
        }
        Response::Error { message } if view.transcript.job_id.is_some() => {
            view.transcript.note = Some(message.clone());
        }
        _ => {}
    }
}

/// Handles broadcast events from `norse-voiced` (or `DemoBackend`).
pub fn heard_event(view: &mut StudioView, ev: &Event) {
    let shown = view.shown_take().map(str::to_owned);
    match ev {
        Event::ProcessingProgress(e) | Event::ProcessingDone(e) | Event::ProcessingFailed(e) => {
            view.transcript.update_job(&e.job, shown.as_deref());
            if e.job.state == ProcessingState::Completed
                && e.job.kind == ProcessingKind::Transcribe
                && let Some(take) = view.take.clone()
                && take.summary.id == e.job.take
            {
                view.transcript.reload_for_take(&take, true);
            }
        }
        Event::StudioTakeEdited { take, .. } if shown.as_deref() == Some(take.as_str()) => {
            if let Some(t) = view.take.as_ref() {
                view.transcript.sync_cuts(t);
            }
        }
        _ => {}
    }
}

/// Turns a [`TranscriptAction`] into IPC requests.
pub fn requests(view: &mut StudioView, action: TranscriptAction) -> Vec<Request> {
    let Some(take) = view.take.clone() else {
        return Vec::new();
    };
    let take_id = take.summary.id.clone();
    match action {
        TranscriptAction::Transcribe => {
            view.transcript.note = None;
            vec![Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::Transcribe {
                    take: take_id,
                    track: None,
                    model: None,
                    language: None,
                },
                by: StudioCaller::User,
            })]
        }
        TranscriptAction::CancelTranscribe(job) => {
            vec![Request::ProcessingCancel(ProcessingCancelRequest {
                job,
                by: StudioCaller::User,
            })]
        }
        TranscriptAction::StrikeWords(word_ids) => {
            if let Some(why) = edit::blocked(view) {
                view.transcript.note = Some(why.to_owned());
                return Vec::new();
            }
            let Some(data) = &view.transcript.data else {
                return Vec::new();
            };
            let (valid, raw_ops) = match cut_words_ops(data, take.summary.rate, &word_ids, "you") {
                Ok(pair) => pair,
                Err(msg) => {
                    view.transcript.note = Some(msg);
                    return Vec::new();
                }
            };
            let first_frame = raw_ops.iter().find_map(|wop| match &wop.op {
                StudioEditOp::Cut { from, .. } => Some(*from),
                _ => None,
            });
            let ops: Vec<StudioEditOp> = raw_ops.into_iter().map(|wop| wop.op).collect();
            if ops.is_empty() {
                view.transcript.note = Some("Those words have no audio length to cut.".into());
                return Vec::new();
            }
            let label = if valid.len() == 1 {
                let w = data.word(valid[0]).map_or("word", |w| w.text.as_str());
                format!("Strike \"{w}\"")
            } else {
                format!("Strike {} words", valid.len())
            };
            if let Some(f) = first_frame {
                view.timeline.playhead = f;
            }
            view.selection = None;
            view.transcript.selected = None;
            view.transcript.synced_selection = None;
            view.transcript.note = None;
            view.edit.last = edit::Region::Tracks;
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
        TranscriptAction::RestoreWords(word_ids) => {
            if let Some(why) = edit::blocked(view) {
                view.transcript.note = Some(why.to_owned());
                return Vec::new();
            }
            let Some(data) = &view.transcript.data else {
                return Vec::new();
            };
            let mut valid: Vec<u32> = word_ids
                .into_iter()
                .filter(|&id| data.word(id).is_some())
                .collect();
            if valid.is_empty() {
                return Vec::new();
            }
            valid.sort_unstable();
            valid.dedup();
            let ranges = group_word_ids(&valid);
            let rate = data.effective_rate(take.summary.rate);
            let union = merged_cuts(&take.edits.cuts);
            let mut ops = Vec::new();
            for r in ranges {
                let (Some(w0), Some(w1)) = (data.word(*r.start()), data.word(*r.end())) else {
                    continue;
                };
                let from = data.frame_of(w0.start, rate);
                let to = data.frame_of(w1.end, rate);
                if to > from && word_cut_state(&union, from, to).is_cut() {
                    ops.push(StudioEditOp::RestoreRange { from, to });
                }
            }
            if ops.is_empty() {
                view.transcript.note = Some("None of the selected words are cut.".into());
                return Vec::new();
            }
            let label = if valid.len() == 1 {
                "Restore word".to_owned()
            } else {
                format!("Restore {} words", valid.len())
            };
            view.selection = None;
            view.transcript.selected = None;
            view.transcript.synced_selection = None;
            view.transcript.note = None;
            view.edit.last = edit::Region::Tracks;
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
        TranscriptAction::StrikeGap(gap_id) => {
            if let Some(why) = edit::blocked(view) {
                view.transcript.note = Some(why.to_owned());
                return Vec::new();
            }
            let Some(data) = &view.transcript.data else {
                return Vec::new();
            };
            let Some(gap) = data.gaps.iter().find(|g| g.id == gap_id) else {
                return Vec::new();
            };
            let rate = data.effective_rate(take.summary.rate);
            let from = data.frame_of(gap.start, rate);
            let to = data.frame_of(gap.end, rate);
            if to <= from {
                return Vec::new();
            }
            view.timeline.playhead = from;
            view.selection = None;
            view.transcript.selected = None;
            view.transcript.synced_selection = None;
            view.transcript.note = None;
            view.edit.last = edit::Region::Tracks;
            vec![
                Request::StudioEditApply {
                    take: take_id.clone(),
                    ops: vec![StudioEditOp::Cut {
                        from,
                        to,
                        why: "filler".into(),
                    }],
                    by: StudioCaller::User,
                    label: "Strike filler gap".into(),
                    expect_version: Some(take.edits.version),
                },
                Request::StudioEditHistory { take: take_id },
            ]
        }
    }
}

/// Draws the transcription pane into its region body (`Panel` signature).
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    sync(view);
    let Some(take) = view.take.clone() else {
        kit::empty_state(
            ui,
            pal,
            "No take open.",
            "Open or record a take to see its transcript.",
        );
        return;
    };

    if view.transcript.data.is_none() {
        no_transcript(ui, view, pal, &take, actions);
        return;
    }

    // Handle Delete/Backspace for word cuts when transcript owns a word selection.
    if view.transcript.selected.is_some() && !ui.ctx().text_edit_focused() {
        let owns_sel = match view.selection.as_ref() {
            None => true,
            Some(sel) => view.transcript.synced_selection == Some((sel.from, sel.to)),
        };
        if owns_sel
            && ui.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Delete)
                    || i.consume_key(Modifiers::NONE, Key::Backspace)
            })
        {
            let ids = view.transcript.selected_word_ids();
            if !ids.is_empty() {
                actions.push(StudioAction::Transcript(TranscriptAction::StrikeWords(ids)));
            }
        }
    }

    view.transcript.sync_search();
    toolbar(ui, view, pal, &take, actions);
    ui.add_space(space::XS);
    word_flow(ui, view, pal, &take, actions);
}

fn no_transcript(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    actions: &mut Vec<StudioAction>,
) {
    if let Some(job_id) = view.transcript.job_id.clone() {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(space::SM, space::XS);
            let status_text = match view.transcript.job_state {
                Some(ProcessingState::WaitingForRecording) => {
                    "Waiting for the recording to finish".to_owned()
                }
                _ => format!(
                    "Transcribing\u{2026} {:.0}%",
                    view.transcript.job_progress * 100.0
                ),
            };
            ui.label(
                RichText::new(status_text)
                    .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                    .color(pal.text),
            );
            let bar_w = (ui.available_width() - 180.0).clamp(80.0, 240.0);
            let (bar_rect, bar_resp) = ui.allocate_exact_size(vec2(bar_w, 8.0), Sense::hover());
            let frac = view.transcript.job_progress.clamp(0.0, 1.0);
            if ui.is_rect_visible(bar_rect) {
                ui.painter()
                    .rect_filled(bar_rect, CornerRadius::same(4), pal.well);
                let fill_w = (bar_rect.width() * frac).max(4.0);
                let fill = Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height()));
                ui.painter()
                    .rect_filled(fill, CornerRadius::same(4), pal.accent);
            }
            let bar_label = match view.transcript.job_state {
                Some(ProcessingState::WaitingForRecording) => "Waiting for recording",
                _ => "Transcribing take",
            };
            bar_resp.widget_info(|| {
                let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, bar_label);
                info.value = Some(f64::from(frac));
                info.current_text_value = Some(format!("{:.0}%", frac * 100.0));
                info
            });
            ui.ctx().accesskit_node_builder(bar_resp.id, |node| {
                node.set_min_numeric_value(0.0);
                node.set_max_numeric_value(1.0);
            });
            if let Some(note) = view.transcript.job_note.as_deref() {
                kit::placeholder(ui, pal, note);
            }
            if look::action_button(ui, pal, "Cancel transcription").clicked() {
                actions.push(StudioAction::Transcript(
                    TranscriptAction::CancelTranscribe(job_id),
                ));
            }
        });
        return;
    }

    let recording = take.summary.state == StudioTakeState::Recording;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(space::SM, space::XS);
        if let Some(err) = view.transcript.load_error.as_deref() {
            ui.label(
                RichText::new(err)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.danger),
            );
        } else {
            kit::placeholder(ui, pal, "No transcript yet.");
        }
        let btn = ui.add_enabled(!recording, look::primary_button(pal, "Transcribe"));
        let btn = if recording {
            btn.on_disabled_hover_text("Stop the recording before transcribing this take.")
        } else {
            btn.on_hover_text("Transcribe this take on your computer")
        };
        if btn.clicked() {
            actions.push(StudioAction::Transcript(TranscriptAction::Transcribe));
        }
        if let Some(note) = view.transcript.note.as_deref() {
            ui.label(
                RichText::new(note)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.warning),
            );
        }
    });
}

fn toolbar(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    actions: &mut Vec<StudioAction>,
) {
    let compact = view.breakpoint == Some(Breakpoint::Compact);
    let selected_ids = view.transcript.selected_word_ids();
    let has_kept = selected_ids.iter().any(|&id| {
        view.transcript
            .word_cuts
            .get(id as usize)
            .is_none_or(|&s| s == WordCutState::Kept)
    });
    let has_cut = selected_ids.iter().any(|&id| {
        view.transcript
            .word_cuts
            .get(id as usize)
            .is_some_and(|s| s.is_cut())
    });
    let blocked = edit::blocked(view);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(space::XS, space::XS);
        if kit::tool_button(ui, pal, None, "Next filler", true, None)
            .on_hover_text("Jump to the next hesitation word")
            .clicked()
        {
            jump_next_filler(view, take);
        }

        let strike_btn = look::tool_button_named(
            ui,
            pal,
            "Strike selected",
            "Strike selected",
            !selected_ids.is_empty() && has_kept && blocked.is_none(),
        );
        let strike_btn = if let Some(why) = blocked {
            strike_btn.on_disabled_hover_text(why)
        } else {
            strike_btn
                .on_hover_text(format!(
                    "Cut the selected words{}",
                    super::keymap::hint_paren(view, nv_keys::Action::EditCut)
                ))
                .on_disabled_hover_text("Select words in the transcript first.")
        };
        if strike_btn.clicked() {
            actions.push(StudioAction::Transcript(TranscriptAction::StrikeWords(
                selected_ids.clone(),
            )));
        }

        let restore_btn = look::tool_button_named(
            ui,
            pal,
            "Restore selected",
            "Restore selected",
            !selected_ids.is_empty() && has_cut && blocked.is_none(),
        );
        let restore_btn = if let Some(why) = blocked {
            restore_btn.on_disabled_hover_text(why)
        } else {
            restore_btn
                .on_hover_text("Bring the selected cut words back")
                .on_disabled_hover_text("Select struck words in the transcript first.")
        };
        if restore_btn.clicked() {
            actions.push(StudioAction::Transcript(TranscriptAction::RestoreWords(
                selected_ids,
            )));
        }

        let search_w = if compact { 112.0 } else { 156.0 };
        let edit_resp = ui.add_sized(
            vec2(search_w, space::CONTROL),
            TextEdit::singleline(&mut view.transcript.search)
                .hint_text("Search transcript")
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL)),
        );
        edit_resp.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "Search transcript"));
        let enter_in_search = edit_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        view.transcript.sync_search();
        if enter_in_search {
            jump_search(view, take, true);
        }

        if !view.transcript.search.trim().is_empty() {
            let hits = view.transcript.search_hits.len();
            let count_text = if hits == 0 {
                "0 hits".to_owned()
            } else {
                let pos = view.transcript.search_cursor.map_or(1, |c| c + 1);
                format!("{pos}/{hits}")
            };
            ui.label(
                RichText::new(count_text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(if hits == 0 {
                        pal.text_faint
                    } else {
                        pal.text_dim
                    }),
            );
            let prev = look::tool_button_tipped(
                ui,
                pal,
                None,
                Some("<"),
                "Previous transcript match",
                None,
                hits > 0,
                space::CONTROL,
                Some("Previous transcript match"),
            );
            if prev.clicked() {
                jump_search(view, take, false);
            }
            let next = look::tool_button_tipped(
                ui,
                pal,
                None,
                Some(">"),
                "Next transcript match",
                None,
                hits > 0,
                space::CONTROL,
                Some("Next transcript match"),
            );
            if next.clicked() {
                jump_search(view, take, true);
            }
        }

        if let Some(note) = view.transcript.note.as_deref() {
            ui.label(
                RichText::new(note)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(pal.warning),
            );
        } else if !compact && let Some(data) = &view.transcript.data {
            let info = format!(
                "{} \u{b7} {} \u{b7} {} words",
                data.language,
                data.model.id,
                data.words.len()
            );
            kit::placeholder(ui, pal, &info);
        }
    });
}

fn jump_next_filler(view: &mut StudioView, take: &StudioTakeDetail) {
    let Some(data) = &view.transcript.data else {
        return;
    };
    let fillers: Vec<u32> = data
        .words
        .iter()
        .enumerate()
        .filter(|(idx, w)| {
            is_filler(w, &data.language)
                && view
                    .transcript
                    .word_cuts
                    .get(*idx)
                    .is_none_or(|&s| s == WordCutState::Kept)
        })
        .map(|(_, w)| w.id)
        .collect();
    if fillers.is_empty() {
        view.transcript.note = Some("No uncut filler words left.".into());
        return;
    }
    let after = view
        .transcript
        .selected_bounds()
        .map(|(_, hi)| hi)
        .or_else(|| {
            let rate = data.effective_rate(take.summary.rate);
            data.words
                .iter()
                .find(|w| data.frame_of(w.end, rate) > view.timeline.playhead)
                .map(|w| w.id.saturating_sub(1))
        });
    let next_id = after
        .and_then(|cur| fillers.iter().copied().find(|&id| id > cur))
        .unwrap_or(fillers[0]);
    if let Some(w) = data.word(next_id) {
        let rate = data.effective_rate(take.summary.rate);
        let frame = data.frame_of(w.start, rate);
        view.timeline.playhead = frame;
        view.transcript.selected = Some((next_id, next_id));
        view.transcript.synced_selection = None;
        view.selection = None;
        view.transcript.scroll_to_word = Some(next_id);
        view.transcript.note = None;
    }
}

fn jump_search(view: &mut StudioView, take: &StudioTakeDetail, forward: bool) {
    let hits = &view.transcript.search_hits;
    if hits.is_empty() {
        return;
    }
    let idx = match (view.transcript.search_cursor, forward) {
        (None, true) => 0,
        (None, false) => hits.len() - 1,
        (Some(cur), true) => (cur + 1) % hits.len(),
        (Some(cur), false) => (cur + hits.len() - 1) % hits.len(),
    };
    view.transcript.search_cursor = Some(idx);
    let id = hits[idx];
    if let Some(data) = &view.transcript.data
        && let Some(w) = data.word(id)
    {
        let rate = data.effective_rate(take.summary.rate);
        view.timeline.playhead = data.frame_of(w.start, rate);
        view.transcript.selected = Some((id, id));
        view.transcript.synced_selection = None;
        view.selection = None;
        view.transcript.scroll_to_word = Some(id);
    }
}

#[derive(Clone)]
enum FlowItem {
    Word(usize),
    Gap(usize),
}

fn word_flow(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    actions: &mut Vec<StudioAction>,
) {
    let Some(data) = view.transcript.data.clone() else {
        return;
    };
    if data.words.is_empty() {
        kit::placeholder(ui, pal, "No spoken words were detected in this take.");
        return;
    }
    let rate = data.effective_rate(take.summary.rate);
    let playhead = view.timeline.playhead;
    let active_word = data
        .words
        .iter()
        .find(|w| {
            let f0 = data.frame_of(w.start, rate);
            let f1 = data.frame_of(w.end, rate);
            f0 <= playhead && playhead < f1.max(f0 + 1)
        })
        .map(|w| w.id);
    if view.edit.play.is_some() && active_word != view.transcript.last_play_word {
        view.transcript.last_play_word = active_word;
        if let Some(id) = active_word {
            view.transcript.scroll_to_word = Some(id);
        }
    } else if view.edit.play.is_none() {
        view.transcript.last_play_word = active_word;
    }

    let font = look_pro::font(ui.ctx(), Weight::Regular, size::BODY);
    let small_font = look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION);
    let scroll_to = view.transcript.scroll_to_word.take();
    let sel_bounds = view.transcript.selected_bounds();
    let active_hit = view
        .transcript
        .search_cursor
        .and_then(|c| view.transcript.search_hits.get(c).copied());
    let union = merged_cuts(&take.edits.cuts);

    // Pre-build ordered sequence of words and inline possible-filler gaps.
    let mut items: Vec<(FlowItem, f32)> = Vec::with_capacity(data.words.len() + data.gaps.len());
    for (idx, w) in data.words.iter().enumerate() {
        let g = ui
            .painter()
            .layout_no_wrap(w.text.clone(), font.clone(), pal.text);
        let extra = if is_filler(w, &data.language) {
            8.0
        } else {
            0.0
        };
        items.push((FlowItem::Word(idx), g.size().x + WORD_PAD_X * 2.0 + extra));
        for (gidx, gap) in data.gaps.iter().enumerate() {
            if gap.after == w.id && gap.kind == "possible-filler" {
                let label = format!("gap {:.1}s", (gap.end - gap.start).max(0.0));
                let gg = ui
                    .painter()
                    .layout_no_wrap(label, small_font.clone(), pal.text_dim);
                items.push((FlowItem::Gap(gidx), gg.size().x + WORD_PAD_X * 2.0));
            }
        }
    }

    let mut clicked_word: Option<(u32, bool)> = None;
    let mut clicked_gap: Option<u32> = None;

    ScrollArea::vertical()
        .id_salt("studio-transcript-words")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let max_w = (ui.available_width() - space::SM).max(80.0);
            let mut rows: Vec<Vec<(FlowItem, f32)>> = Vec::new();
            let mut cur_row: Vec<(FlowItem, f32)> = Vec::new();
            let mut cur_w = 0.0f32;
            for (item, w) in items {
                let add = if cur_row.is_empty() {
                    w
                } else {
                    WORD_GAP_X + w
                };
                if !cur_row.is_empty() && cur_w + add > max_w {
                    rows.push(std::mem::take(&mut cur_row));
                    cur_w = 0.0;
                }
                cur_w += if cur_row.is_empty() {
                    w
                } else {
                    WORD_GAP_X + w
                };
                cur_row.push((item, w));
            }
            if !cur_row.is_empty() {
                rows.push(cur_row);
            }

            ui.spacing_mut().item_spacing = vec2(WORD_GAP_X, WORD_GAP_Y);
            for row in rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = WORD_GAP_X;
                    for (item, width) in row {
                        match item {
                            FlowItem::Word(idx) => {
                                let w = &data.words[idx];
                                let cut_state = view
                                    .transcript
                                    .word_cuts
                                    .get(idx)
                                    .copied()
                                    .unwrap_or(WordCutState::Kept);
                                let is_sel =
                                    sel_bounds.is_some_and(|(lo, hi)| w.id >= lo && w.id <= hi);
                                let is_active = active_word == Some(w.id);
                                let is_hit = view.transcript.search_hits.contains(&w.id);
                                let is_cur_hit = active_hit == Some(w.id);
                                let filler = is_filler(w, &data.language);
                                let resp = draw_word(
                                    ui, pal, &font, w, width, cut_state, is_sel, is_active, is_hit,
                                    is_cur_hit, filler,
                                );
                                if scroll_to == Some(w.id) {
                                    resp.scroll_to_me(Some(Align::Center));
                                }
                                if resp.clicked() {
                                    let shift = ui.input(|i| i.modifiers.shift);
                                    clicked_word = Some((w.id, shift));
                                }
                                resp.context_menu(|ui| {
                                    if cut_state.is_cut() {
                                        if look::tool_button(ui, pal, "Restore word").clicked() {
                                            actions.push(StudioAction::Transcript(
                                                TranscriptAction::RestoreWords(vec![w.id]),
                                            ));
                                            ui.close();
                                        }
                                    } else if look::tool_button(ui, pal, "Strike word").clicked() {
                                        actions.push(StudioAction::Transcript(
                                            TranscriptAction::StrikeWords(vec![w.id]),
                                        ));
                                        ui.close();
                                    }
                                });
                            }
                            FlowItem::Gap(gidx) => {
                                let gap = &data.gaps[gidx];
                                let g_from = data.frame_of(gap.start, rate);
                                let g_to = data.frame_of(gap.end, rate);
                                let gap_cut = word_cut_state(&union, g_from, g_to).is_cut();
                                let resp = draw_gap(ui, pal, &small_font, gap, width, gap_cut);
                                if resp.clicked() {
                                    clicked_gap = Some(gap.id);
                                }
                                if !gap_cut {
                                    resp.context_menu(|ui| {
                                        if look::tool_button(ui, pal, "Strike filler gap").clicked()
                                        {
                                            actions.push(StudioAction::Transcript(
                                                TranscriptAction::StrikeGap(gap.id),
                                            ));
                                            ui.close();
                                        }
                                    });
                                }
                            }
                        }
                    }
                });
            }
        });

    if let Some((id, shift)) = clicked_word
        && let Some(w) = data.word(id)
    {
        let start_frame = data.frame_of(w.start, rate);
        view.timeline.playhead = start_frame;
        view.transcript.note = None;
        if shift && let Some((anchor, _)) = view.transcript.selected {
            let (lo, hi) = (anchor.min(id), anchor.max(id));
            view.transcript.selected = Some((anchor, id));
            if let (Some(w0), Some(w1)) = (data.word(lo), data.word(hi)) {
                let from = data.frame_of(w0.start, rate);
                let to = data.frame_of(w1.end, rate);
                if to > from {
                    view.selection = Selection::span(from, to, None);
                    view.transcript.synced_selection = Some((from, to));
                }
            }
        } else {
            view.transcript.selected = Some((id, id));
            view.transcript.synced_selection = None;
            view.selection = None;
        }
    }

    if let Some(gap_id) = clicked_gap
        && let Some(gap) = data.gaps.iter().find(|g| g.id == gap_id)
    {
        let from = data.frame_of(gap.start, rate);
        let to = data.frame_of(gap.end, rate);
        view.timeline.playhead = from;
        if to > from {
            view.selection = Selection::span(from, to, None);
            view.transcript.synced_selection = Some((from, to));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_word(
    ui: &mut Ui,
    pal: &Palette,
    font: &FontId,
    w: &TranscriptWord,
    width: f32,
    cut_state: WordCutState,
    selected: bool,
    active: bool,
    search_hit: bool,
    current_hit: bool,
    filler: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, WORD_ROW_H), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            pal.raised
        } else if current_hit || search_hit {
            pal.soft(pal.accent)
        } else if cut_state.is_cut() {
            pal.well
        } else if active {
            pal.hover
        } else if filler {
            pal.soft(pal.warning)
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(RADIUS_SM / 2), bg);
        }
        if selected || current_hit {
            p.rect_stroke(
                rect,
                CornerRadius::same(RADIUS_SM / 2),
                Stroke::new(1.5, pal.accent),
                StrokeKind::Inside,
            );
        } else if filler && !cut_state.is_cut() {
            p.rect_stroke(
                rect,
                CornerRadius::same(RADIUS_SM / 2),
                Stroke::new(1.0, pal.warning.gamma_multiply(0.55)),
                StrokeKind::Inside,
            );
        }

        let text_color = if cut_state.is_cut() {
            pal.text_faint
        } else if active {
            pal.accent
        } else {
            pal.text
        };
        let galley = p.layout_no_wrap(w.text.clone(), font.clone(), text_color);
        let tx = rect.left() + WORD_PAD_X;
        let ty = rect.center().y - galley.size().y / 2.0;
        let tw = galley.size().x;
        p.galley(pos2(tx, ty), galley, text_color);

        if filler {
            let dot = pos2(rect.right() - 4.0, rect.top() + 5.0);
            p.circle_filled(
                dot,
                2.0,
                if cut_state.is_cut() {
                    pal.text_faint
                } else {
                    pal.warning
                },
            );
        }

        if w.low && !cut_state.is_cut() {
            dotted_underline(p, tx, tx + tw, rect.bottom() - 3.0, pal.warning);
        }

        if active {
            let bar = Rect::from_min_max(
                pos2(rect.left() + 2.0, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom()),
            );
            p.rect_filled(bar, CornerRadius::same(1), pal.accent);
        }

        if cut_state.is_cut() {
            let y = rect.center().y;
            p.line_segment(
                [pos2(tx - 1.0, y), pos2(tx + tw + 1.0, y)],
                Stroke::new(1.5, pal.text_dim),
            );
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM / 2, &resp);
    let label = word_a11y_label(w, cut_state, filler);
    resp.widget_info(move || WidgetInfo::selected(Role::Button, true, selected, label.clone()));
    resp
}

fn word_a11y_label(w: &TranscriptWord, cut_state: WordCutState, filler: bool) -> String {
    let mut suffix = String::new();
    if cut_state.is_cut() {
        suffix.push_str(", cut");
    }
    if filler {
        suffix.push_str(", filler");
    }
    if w.low {
        suffix.push_str(", low confidence");
    }
    format!("Word {}: {}{}", w.id + 1, w.text, suffix)
}

fn dotted_underline(p: &egui::Painter, x0: f32, x1: f32, y: f32, color: Color32) {
    let mut x = x0;
    let dash = 2.0;
    let gap = 2.0;
    while x < x1 {
        let end = (x + dash).min(x1);
        p.line_segment([pos2(x, y), pos2(end, y)], Stroke::new(1.0, color));
        x += dash + gap;
    }
}

fn draw_gap(
    ui: &mut Ui,
    pal: &Palette,
    font: &FontId,
    gap: &TranscriptGap,
    width: f32,
    cut: bool,
) -> egui::Response {
    let label = format!("gap {:.1}s", (gap.end - gap.start).max(0.0));
    let (rect, resp) = ui.allocate_exact_size(vec2(width, WORD_ROW_H), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if cut {
            pal.well
        } else if resp.hovered() {
            pal.hover
        } else {
            pal.soft(pal.warning)
        };
        p.rect_filled(rect, CornerRadius::same(RADIUS_SM / 2), bg);
        let color = if cut { pal.text_faint } else { pal.text_dim };
        let g = p.layout_no_wrap(label, font.clone(), color);
        let ty = rect.center().y - g.size().y / 2.0;
        let tw = g.size().x;
        p.galley(pos2(rect.left() + WORD_PAD_X, ty), g, color);
        if cut {
            let y = rect.center().y;
            p.line_segment(
                [
                    pos2(rect.left() + WORD_PAD_X, y),
                    pos2(rect.left() + WORD_PAD_X + tw, y),
                ],
                Stroke::new(1.2, pal.text_dim),
            );
        }
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM / 2, &resp);
    let name = format!("Possible filler gap {}", gap.id + 1);
    resp.widget_info(move || WidgetInfo::labeled(Role::Button, true, name.clone()));
    resp
}
