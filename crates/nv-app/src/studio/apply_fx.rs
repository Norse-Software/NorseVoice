//! "Apply voice effect…" (VX7, D17.56): a dialog that gives a finished take a voice effect, as a
//! new version made from the raw tracks. The recording itself is never changed.
//!
//! The effects are the service's (`voice-fx-list`), drawn with the Live tab's own tiles and slider
//! (`live/tiles.rs`), so they look and read the same in both places. The dialog can play 10 s first, shows progress with Cancel, and ends with
//! what was made, a switch between Original and Voice effect, and Close. Closing the dialog while
//! it works leaves the job running; opening it again shows the progress.
//!
//! As the other panels: no service calls here (actions become requests in [`requests`]), and
//! nothing is drawn while idle.

use super::state::{StudioAction, StudioView};
use super::takes::notice_box;
use super::versions::{self, preview_range};
use crate::live::fx::{self, DISGUISE_NOTE};
use crate::live::tiles::{self, Face, Mark};
use crate::look::{self, Palette};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    self, Align, Color32, Id, Label, Layout, RichText, Role, ScrollArea, Sense, Ui, UiBuilder,
    WidgetInfo, vec2,
};
use nv_ipc::{
    Event, PlaybackState, PlaybackStatus, PreviewRange, ProcessingCancelRequest, ProcessingJobSpec,
    ProcessingJobStatus, ProcessingKind, ProcessingStartRequest, ProcessingState, Request,
    Response, StudioCaller, StudioTransportState, VOICE_FX_VERSION, VoiceFxApply,
    VoiceFxEffectInfo,
};
use std::collections::BTreeSet;

/// The dialog's width.
const WIDTH: f32 = 560.0;

/// A job the person started here.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyFxJob {
    /// The service's id, once it answered.
    pub id: Option<String>,
    /// Take id.
    pub take: String,
    /// The range, for a preview.
    pub preview: Option<PreviewRange>,
    /// Done, 0..=1.
    pub fraction: f32,
    /// Waiting for a recording to finish.
    pub waiting: bool,
}

/// What was made.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyFxDone {
    /// Take id.
    pub take: String,
    /// "Robot is applied to TX1 and the mix."
    pub text: String,
    /// The service's note on how the mix was made.
    pub note: Option<String>,
}

/// The dialog's state.
#[derive(Clone, Debug)]
pub struct ApplyFxUi {
    /// The take the dialog is open for.
    pub open: Option<String>,
    /// The service's effects.
    pub effects: Vec<VoiceFxEffectInfo>,
    /// The chosen effect's id.
    pub effect: Option<String>,
    /// Its slider, 0 to 100.
    pub amount: f32,
    /// Voice track files that do not get the effect.
    pub left_out: BTreeSet<String>,
    /// Shape the voice with the mixer's voice settings first.
    pub voice_settings: bool,
    /// The running job.
    pub job: Option<ApplyFxJob>,
    /// The finished job, until the dialog is opened for something new.
    pub done: Option<ApplyFxDone>,
    /// Why it was refused or failed.
    pub error: Option<String>,
    /// A preview is on in the service.
    audition: bool,
    asked_play: bool,
    /// The preview plays now.
    pub playing: bool,
}

impl Default for ApplyFxUi {
    fn default() -> Self {
        Self {
            open: None,
            effects: Vec::new(),
            effect: None,
            amount: 50.0,
            left_out: BTreeSet::new(),
            voice_settings: true,
            job: None,
            done: None,
            error: None,
            audition: false,
            asked_play: false,
            playing: false,
        }
    }
}

impl ApplyFxUi {
    fn chosen(&self) -> Option<&VoiceFxEffectInfo> {
        let id = self.effect.as_deref()?;
        self.effects.iter().find(|e| e.id == id)
    }

    /// The service refused the request (`why`, for people), or did not answer: no job runs.
    /// Returns true when the dialog is open and says it, so no notice is needed.
    pub fn refused_unless_started(&mut self, why: Option<String>) -> bool {
        self.job.take_if(|j| j.id.is_none());
        if self.open.is_none() {
            return false;
        }
        let said = why.is_some();
        if said {
            self.error = why;
        }
        said
    }
}

/// What the dialog asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum ApplyFxAction {
    /// Open the dialog for the shown take.
    Open,
    /// Close it; a running job goes on, a preview stops.
    Close,
    /// Hear 10 s with the effect.
    Preview,
    /// Stop the preview.
    StopPreview,
    /// Make the version.
    Apply,
    /// Stop the job.
    Cancel,
    /// Play and export the version with the effect, or the original.
    UseVersion(bool),
}

impl ApplyFxAction {
    /// What it does, for "Couldn't …".
    pub fn doing(&self) -> &'static str {
        match self {
            ApplyFxAction::Open => "read the voice effects",
            ApplyFxAction::Close | ApplyFxAction::StopPreview => "stop the preview",
            ApplyFxAction::Preview => "preview the voice effect",
            ApplyFxAction::Apply => "apply the voice effect",
            ApplyFxAction::Cancel => "cancel the voice effect",
            ApplyFxAction::UseVersion(_) => "choose the version",
        }
    }
}

/// The take's voice tracks (file, name): not the mix, which is made from them.
fn voices(view: &StudioView) -> Vec<(String, String)> {
    versions::voice_tracks(view)
        .into_iter()
        .filter(|(f, n)| !f.eq_ignore_ascii_case("mix.wav") && !n.eq_ignore_ascii_case("mix"))
        .map(|(f, n)| (f.to_owned(), n.to_owned()))
        .collect()
}

fn chosen_voices(view: &StudioView) -> Vec<(String, String)> {
    let mut v = voices(view);
    v.retain(|(f, _)| !view.apply_fx.left_out.contains(f));
    v
}

/// Why the dialog cannot be opened, or `None`.
pub fn open_blocked(view: &StudioView) -> Option<&'static str> {
    let Some(take) = view.take.as_ref() else {
        return Some("Open a take first.");
    };
    let open = matches!(
        view.status.state,
        StudioTransportState::Recording
            | StudioTransportState::CountIn
            | StudioTransportState::Paused
    );
    if open && view.status.take_id.as_deref() == Some(take.summary.id.as_str()) {
        return Some("Stop the recording first.");
    }
    if voices(view).is_empty() {
        return Some("This take has no voice track.");
    }
    None
}

/// Why Preview and Apply are off, or `None`.
fn apply_blocked(view: &StudioView) -> Option<&'static str> {
    open_blocked(view).or_else(|| {
        if view.apply_fx.chosen().is_none() {
            Some("Choose an effect first.")
        } else if chosen_voices(view).is_empty() {
            Some("Choose at least one track.")
        } else {
            None
        }
    })
}

fn start(view: &mut StudioView, take: String, preview: Option<PreviewRange>) -> Request {
    let chosen = chosen_voices(view);
    let all = chosen.len() == voices(view).len();
    let ui = &mut view.apply_fx;
    let builtin = ui.chosen().is_some_and(|e| e.builtin);
    ui.error = None;
    ui.done = None;
    ui.job = Some(ApplyFxJob {
        id: None,
        take: take.clone(),
        preview,
        fraction: 0.0,
        waiting: false,
    });
    Request::ProcessingStart(ProcessingStartRequest {
        job: ProcessingJobSpec::VoiceFx(VoiceFxApply {
            take,
            tracks: if all {
                Vec::new()
            } else {
                chosen.into_iter().map(|(f, _)| f).collect()
            },
            effect: ui.effect.clone().unwrap_or_default(),
            amount: builtin.then_some(ui.amount),
            voice_settings: ui.voice_settings,
            select: preview.is_none(),
            preview,
        }),
        by: StudioCaller::User,
    })
}

/// Stops the preview, and takes it off playback.
fn end_preview(view: &mut StudioView, take: &str) -> Vec<Request> {
    let ui = &mut view.apply_fx;
    let mut out = Vec::new();
    if ui.playing || ui.asked_play {
        out.push(Request::StudioPlayStop);
    }
    (ui.playing, ui.asked_play) = (false, false);
    if std::mem::take(&mut ui.audition) {
        out.push(Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::PreviewAudition {
                take: take.to_owned(),
                enhanced: false,
                strength: 1.0,
                loudness_matched: false,
            },
            by: StudioCaller::User,
        }));
    }
    out
}

/// Turns an action into requests.
pub fn requests(view: &mut StudioView, a: ApplyFxAction) -> Vec<Request> {
    let shown = view.shown_take().map(str::to_owned);
    let open = view.apply_fx.open.clone();
    match a {
        ApplyFxAction::Open => {
            if open_blocked(view).is_some() {
                return Vec::new();
            }
            let ui = &mut view.apply_fx;
            if ui.open != shown {
                ui.left_out.clear();
            }
            ui.open = shown;
            ui.done = None;
            ui.error = None;
            vec![Request::VoiceFxList]
        }
        ApplyFxAction::Close => {
            let Some(take) = open else {
                return Vec::new();
            };
            // A preview that is still being made is not wanted any more.
            let mut out = Vec::new();
            if let Some(j) = view.apply_fx.job.take_if(|j| j.preview.is_some()) {
                out.extend(cancel(j));
            }
            out.extend(end_preview(view, &take));
            view.apply_fx.open = None;
            view.apply_fx.done = None;
            view.apply_fx.error = None;
            out
        }
        ApplyFxAction::Preview => match (open, preview_range(view)) {
            (Some(take), Some(range))
                if apply_blocked(view).is_none() && view.apply_fx.job.is_none() =>
            {
                vec![start(view, take, Some(range))]
            }
            _ => Vec::new(),
        },
        ApplyFxAction::StopPreview => open.map_or_else(Vec::new, |take| end_preview(view, &take)),
        ApplyFxAction::Apply => match open {
            Some(take) if apply_blocked(view).is_none() && view.apply_fx.job.is_none() => {
                // The job itself takes the preview off playback when it is done.
                let mut out = vec![start(view, take.clone(), None)];
                out.extend(end_preview(view, &take));
                out
            }
            _ => Vec::new(),
        },
        ApplyFxAction::Cancel => {
            let Some(j) = view.apply_fx.job.take() else {
                return Vec::new();
            };
            view.apply_fx.error = None;
            cancel(j)
        }
        ApplyFxAction::UseVersion(on) => {
            let Some(take) = open else {
                return Vec::new();
            };
            vec![Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::ChooseVersion {
                    take,
                    track: None,
                    version: Some(if on { VOICE_FX_VERSION } else { "original" }.into()),
                    strength: None,
                },
                by: StudioCaller::User,
            })]
        }
    }
}

fn cancel(j: ApplyFxJob) -> Vec<Request> {
    j.id.map(|job| {
        Request::ProcessingCancel(ProcessingCancelRequest {
            job,
            by: StudioCaller::User,
        })
    })
    .into_iter()
    .collect()
}

/// "TX1", "TX1 and TX2", "TX1, TX2 and the mix".
fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn apply_status(view: &mut StudioView, job: &ProcessingJobStatus, follow: &mut Vec<Request>) {
    if job.kind != ProcessingKind::VoiceFx || job.by != StudioCaller::User {
        return;
    }
    let ours = view
        .apply_fx
        .job
        .as_ref()
        .is_some_and(|j| j.take == job.take && j.id.as_ref().is_none_or(|id| *id == job.id));
    if !ours {
        return;
    }
    let names = track_names(view, job);
    let ui = &mut view.apply_fx;
    match job.state {
        ProcessingState::Queued
        | ProcessingState::WaitingForRecording
        | ProcessingState::Running => {
            if let Some(j) = ui.job.as_mut() {
                j.id = Some(job.id.clone());
                j.fraction = job.progress.clamp(0.0, 1.0);
                j.waiting = job.state == ProcessingState::WaitingForRecording;
            }
        }
        ProcessingState::Completed => {
            let range = ui.job.take().and_then(|j| j.preview);
            if let Some(r) = range {
                ui.audition = true;
                ui.asked_play = true;
                // One preview at a time in the service: Enhance's is gone.
                view.enhance.preview = None;
                match versions::play_range_request(view, &job.take, r) {
                    Some(play) if view.apply_fx.open.is_some() => follow.push(play),
                    _ => view.apply_fx.asked_play = false,
                }
                return;
            }
            // The service took a preview off playback itself.
            ui.audition = false;
            let effect = applied_name(job)
                .or_else(|| ui.chosen().map(|e| e.name.clone()))
                .unwrap_or_else(|| "The voice effect".into());
            ui.done = Some(ApplyFxDone {
                take: job.take.clone(),
                text: format!("{effect} is applied to {}.", list(&names)),
                note: job.note.clone(),
            });
        }
        ProcessingState::Cancelled => {
            ui.job = None;
        }
        ProcessingState::Failed => {
            ui.job = None;
            ui.error = Some(
                job.error
                    .clone()
                    .unwrap_or_else(|| "The voice effect could not be applied.".into()),
            );
        }
    }
}

/// The effect's name in the version the job made.
fn applied_name(job: &ProcessingJobStatus) -> Option<String> {
    let file = job.tracks.first()?;
    let track = job
        .versions
        .as_ref()?
        .tracks
        .iter()
        .find(|t| t.file == *file)?;
    let v = track.versions.iter().find(|v| v.id == VOICE_FX_VERSION)?;
    v.voice_fx.as_ref().map(|a| a.name.clone())
}

fn track_names(view: &StudioView, job: &ProcessingJobStatus) -> Vec<String> {
    let known = versions::voice_tracks(view);
    job.tracks
        .iter()
        .map(|f| match known.iter().find(|(file, _)| file == f) {
            Some((_, n)) if n.eq_ignore_ascii_case("mix") => "the mix".to_owned(),
            Some((_, n)) => (*n).to_owned(),
            None => f.strip_suffix(".wav").unwrap_or(f).to_owned(),
        })
        .collect()
}

fn on_playback(ui: &mut ApplyFxUi, state: &PlaybackState) {
    match state.state {
        PlaybackStatus::Playing | PlaybackStatus::Paused => {
            if std::mem::take(&mut ui.asked_play) {
                ui.playing = true;
            }
        }
        PlaybackStatus::Stopped => ui.playing = false,
    }
}

/// Takes in an answer; returns the requests that follow (playing a finished preview).
pub fn heard(view: &mut StudioView, resp: &Response) -> Vec<Request> {
    let mut follow = Vec::new();
    match resp {
        Response::VoiceFxEffects { effects, .. } => view.apply_fx.effects.clone_from(effects),
        Response::ProcessingJob(r) => apply_status(view, &r.job, &mut follow),
        // The window was opened again while a job runs.
        Response::Processing(r) if view.apply_fx.job.is_none() => {
            view.apply_fx.job = r
                .status
                .jobs
                .iter()
                .find(|j| {
                    j.kind == ProcessingKind::VoiceFx
                        && j.by == StudioCaller::User
                        && !j.preview
                        && !j.state.is_final()
                })
                .map(|j| ApplyFxJob {
                    id: Some(j.id.clone()),
                    take: j.take.clone(),
                    preview: None,
                    fraction: j.progress,
                    waiting: j.state == ProcessingState::WaitingForRecording,
                });
        }
        Response::PlaybackState { state } => on_playback(&mut view.apply_fx, state),
        _ => {}
    }
    follow
}

/// Takes in an event; returns the requests that follow.
pub fn heard_event(view: &mut StudioView, ev: &Event) -> Vec<Request> {
    let mut follow = Vec::new();
    match ev {
        Event::ProcessingProgress(e) | Event::ProcessingDone(e) | Event::ProcessingFailed(e) => {
            apply_status(view, &e.job, &mut follow);
        }
        Event::VoiceFxEffectsChanged { effects } => view.apply_fx.effects.clone_from(effects),
        Event::PlaybackState { state } => on_playback(&mut view.apply_fx, state),
        _ => {}
    }
    follow
}

// ---- what is drawn --------------------------------------------------------------------------

fn text(ui: &mut Ui, s: &str, colour: Color32) {
    ui.add(
        Label::new(
            RichText::new(s)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(colour),
        )
        .wrap(),
    );
}

fn heading(ui: &mut Ui, pal: &Palette, s: &str) {
    ui.label(
        RichText::new(s)
            .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
            .color(pal.text),
    );
}

/// The section in Clean up, under Enhance voice: what it does and the button.
pub fn section(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let w = ui.available_width();
    let (rule, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter().rect_filled(rule, 0.0, pal.hairline);
    ui.add_space(space::SM);
    ui.scope_builder(
        UiBuilder::new()
            .accessibility_role(Role::Group)
            .accessibility_label("Voice effect"),
        |ui| {
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
                look_pro::region_heading(ui, pal, "Voice effect");
                let running = view
                    .apply_fx
                    .job
                    .as_ref()
                    .is_some_and(|j| Some(j.take.as_str()) == view.shown_take());
                text(
                    ui,
                    if running {
                        "Applying a voice effect to this take\u{2026}"
                    } else {
                        "Robot, Deeper, Phone call and more, on a finished take, as a new version."
                    },
                    pal.text_dim,
                );
                let label = if running {
                    "Show progress\u{2026}"
                } else {
                    "Apply voice effect\u{2026}"
                };
                let blocked = open_blocked(view);
                let r = look::action_button_enabled(ui, pal, label, label, blocked.is_none());
                let r = match blocked {
                    Some(why) => r.on_disabled_hover_text(why),
                    None => r,
                };
                if r.clicked() {
                    actions.push(StudioAction::ApplyFx(ApplyFxAction::Open));
                }
            });
        },
    );
    ui.add_space(space::SM);
}

/// The dialog. Esc and a click beside it close it.
pub fn dialog(
    ctx: &egui::Context,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    if view.apply_fx.open.as_deref() != view.shown_take() {
        // Another take is shown now.
        actions.push(StudioAction::ApplyFx(ApplyFxAction::Close));
        return;
    }
    let screen = ctx.content_rect().size();
    let width = WIDTH.min((screen.x - 48.0).max(260.0));
    let room = (screen.y - 190.0).max(120.0);
    let modal = egui::Modal::new(Id::unique("studio-apply-voice-effect")).show(ctx, |ui| {
        ui.set_width(width);
        ui.scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::Group)
                .accessibility_label("Apply voice effect"),
            |ui| {
                ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
                look_pro::region_heading(ui, pal, "Apply voice effect");
                let take = view.apply_fx.open.clone().unwrap_or_default();
                let working = view
                    .apply_fx
                    .job
                    .clone()
                    .filter(|j| j.preview.is_none() && j.take == take);
                if let Some(j) = working {
                    progress(ui, pal, &j, actions);
                } else if let Some(d) = view.apply_fx.done.clone().filter(|d| d.take == take) {
                    finished(ui, view, pal, &d, actions);
                } else {
                    ScrollArea::vertical()
                        .id_salt("studio-apply-voice-effect-form")
                        .max_height(room)
                        // As tall as the form at once, so no scroll bar flashes when the
                        // effects arrive.
                        .min_scrolled_height(room)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width((width - space::MD).max(200.0));
                            form(ui, view, pal);
                        });
                    ui.add_space(space::XS);
                    footer(ui, view, pal, actions);
                }
                ui.allocate_space(vec2(width, 0.0));
            },
        );
    });
    if modal.should_close() {
        actions.push(StudioAction::ApplyFx(ApplyFxAction::Close));
    }
}

fn form(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    text(
        ui,
        "Makes a new version from the raw tracks. Your recording is not changed, and you can go \
         back to it at any time.",
        pal.text_dim,
    );
    if let Some(e) = view.apply_fx.error.clone() {
        notice_box(ui, pal, pal.warning, &e);
    }

    heading(ui, pal, "Effect");
    effects(ui, view, pal);
    match view.apply_fx.chosen().cloned() {
        Some(e) => {
            if let Some(label) = &e.amount_label {
                let name = format!("{label} of the voice effect");
                let v = &mut view.apply_fx.amount;
                tiles::amount(ui, pal, (label, &name), v, true, true);
            } else {
                hint(ui, pal, "Your saved effect is used as it is.");
            }
            if e.id == "disguise" {
                text(ui, DISGUISE_NOTE, pal.text_dim);
            }
        }
        // As high as the slider, so nothing jumps when an effect is chosen.
        None => hint(ui, pal, "Choose an effect to go on."),
    }

    heading(ui, pal, "Tracks");
    ui.horizontal_wrapped(|ui| {
        for (file, name) in voices(view) {
            let mut on = !view.apply_fx.left_out.contains(&file);
            if ui.checkbox(&mut on, &name).changed() {
                if on {
                    view.apply_fx.left_out.remove(&file);
                } else {
                    view.apply_fx.left_out.insert(file);
                }
            }
        }
    });
    text(
        ui,
        "The mix is put together again from all the voices, the soundboard and the faders as they \
         are now.",
        pal.text_dim,
    );
    ui.checkbox(
        &mut view.apply_fx.voice_settings,
        "Use my voice settings from the mixer",
    )
    .on_hover_text(
        "EQ, compressor and the other voice settings, as they are in the mixer now, before the \
         effect. Off gives the effect the plain raw voice.",
    );
}

/// A line in the slider's place.
fn hint(ui: &mut Ui, pal: &Palette, s: &str) {
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        text(ui, s, pal.text_dim);
    });
}

/// The effects, as the Live tab's tiles.
fn effects(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    if view.apply_fx.effects.is_empty() {
        text(ui, "The service has no voice effects.", pal.warning);
        return;
    }
    let chosen = view.apply_fx.effect.clone();
    let faces: Vec<Face> = fx::effect_tiles(&view.apply_fx.effects)
        .into_iter()
        .map(|t| Face {
            name: t.name.clone(),
            mark: if chosen.as_deref() == Some(t.id.as_str()) {
                Mark::Chosen
            } else {
                Mark::Plain
            },
            enabled: true,
            tile: t,
        })
        .collect();
    let clicked = ui
        .scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::RadioGroup)
                .accessibility_label("Voice effects"),
            |ui| tiles::grid(ui, pal, "apply-voice-effect-tiles", &faces),
        )
        .inner;
    if let Some(f) = clicked.map(|k| &faces[k])
        && f.mark != Mark::Chosen
    {
        view.apply_fx.effect = Some(f.tile.id.clone());
        view.apply_fx.amount = 50.0;
    }
}

/// Buttons from the right, one row high (a bare right-to-left layout takes all the height).
fn button_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| ui.with_layout(Layout::right_to_left(Align::Center), add));
}

/// "Preview 10 s", then Stop or Cancel while one plays or is made.
fn preview_button(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let making = view
        .apply_fx
        .job
        .as_ref()
        .is_some_and(|j| j.preview.is_some());
    let playing = view.apply_fx.playing;
    let recording = matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    );
    let blocked = if recording {
        Some("Preview waits while recording.")
    } else {
        apply_blocked(view)
    };
    // The names say more than the text: Enhance under the dialog has a preview too.
    let (label, name, action) = if making {
        (
            "Cancel preview",
            "Cancel preview of the voice effect",
            ApplyFxAction::Cancel,
        )
    } else if playing {
        (
            "Stop preview",
            "Stop preview of the voice effect",
            ApplyFxAction::StopPreview,
        )
    } else {
        (
            "Preview 10 s",
            "Preview 10 s of the voice effect",
            ApplyFxAction::Preview,
        )
    };
    let on = making || playing || blocked.is_none();
    let r = look::action_button_enabled(ui, pal, label, name, on);
    let r = match blocked.filter(|_| !on) {
        Some(why) => r.on_disabled_hover_text(why),
        None => r.on_hover_text("Hear 10 s around the playhead, or the selection"),
    };
    if r.clicked() {
        actions.push(StudioAction::ApplyFx(action));
    }
    if making {
        text(ui, "Making the preview\u{2026}", pal.text_dim);
    }
}

/// Preview on the left; Cancel and Apply on the right. Always in view, under the scrolling form.
fn footer(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    ui.horizontal(|ui| {
        preview_button(ui, view, pal, actions);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            apply_buttons(ui, view, pal, actions);
        });
    });
}

fn apply_buttons(ui: &mut Ui, view: &StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let making = view.apply_fx.job.is_some();
    let blocked = apply_blocked(view).or(making.then_some("The preview is being made."));
    let r = ui.add_enabled(
        blocked.is_none(),
        look::primary_button(pal, "Apply").min_size(vec2(0.0, space::CONTROL)),
    );
    let r = match blocked {
        Some(why) => r.on_disabled_hover_text(why),
        None => r,
    };
    if r.clicked() {
        actions.push(StudioAction::ApplyFx(ApplyFxAction::Apply));
    }
    if look::action_button_named(ui, pal, "Cancel", "Cancel voice effect").clicked() {
        actions.push(StudioAction::ApplyFx(ApplyFxAction::Close));
    }
}

fn progress(ui: &mut Ui, pal: &Palette, j: &ApplyFxJob, actions: &mut Vec<StudioAction>) {
    let what = if j.waiting {
        "Waiting for the recording to finish\u{2026}"
    } else {
        "Applying the voice effect\u{2026}"
    };
    text(ui, what, pal.text);
    let bar = ui.add(
        egui::ProgressBar::new(j.fraction)
            .desired_width(ui.available_width())
            .desired_height(6.0)
            .fill(pal.accent),
    );
    bar.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ProgressIndicator, true, what);
        info.value = Some(f64::from(j.fraction));
        info.current_text_value = Some(format!("{:.0}%", j.fraction * 100.0));
        info
    });
    text(
        ui,
        "You can close this window; the work goes on. Cancel stops it and leaves nothing behind.",
        pal.text_dim,
    );
    button_row(ui, |ui| {
        if look::action_button_named(ui, pal, "Close", "Close voice effect").clicked() {
            actions.push(StudioAction::ApplyFx(ApplyFxAction::Close));
        }
        if look::action_button_named(ui, pal, "Cancel", "Cancel voice effect").clicked() {
            actions.push(StudioAction::ApplyFx(ApplyFxAction::Cancel));
        }
    });
}

fn finished(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    d: &ApplyFxDone,
    actions: &mut Vec<StudioAction>,
) {
    let on = view
        .enhance
        .versions_for(Some(&d.take))
        .is_some_and(|v| v.tracks.iter().any(|t| t.selected == VOICE_FX_VERSION));
    notice_box(ui, pal, pal.success, &format!("Done. {}", d.text));
    text(
        ui,
        if on {
            "Playback and export use the voice effect now. Your recording is unchanged."
        } else {
            "Playback and export use the original. The version with the effect is kept."
        },
        pal.text,
    );
    if let Some(n) = &d.note {
        text(ui, n, pal.text_dim);
    }
    ui.horizontal(|ui| {
        text(ui, "Use", pal.text_dim);
        let mut sel = usize::from(on);
        let r = ui
            .scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::RadioGroup)
                    .accessibility_label("Version to use"),
                |ui| {
                    widgets::segmented_wide_named(
                        ui,
                        pal,
                        &mut sel,
                        &["Original", "Voice effect"],
                        &["Use the original", "Use the voice effect"],
                        true,
                        0.0,
                    )
                },
            )
            .inner;
        if r.changed() {
            actions.push(StudioAction::ApplyFx(ApplyFxAction::UseVersion(sel == 1)));
        }
    });
    button_row(ui, |ui| {
        if ui
            .add(look::primary_button(pal, "Close").min_size(vec2(0.0, space::CONTROL)))
            .accessible_name("Close voice effect")
            .clicked()
        {
            actions.push(StudioAction::ApplyFx(ApplyFxAction::Close));
        }
    });
}
