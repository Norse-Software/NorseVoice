//! The transport line at the bottom: Record, Pause or Resume, Stop, the time field, the take,
//! markers and the disk (research 05, 4; D17.20, D17.21, D17.29).
//!
//! Above the line, joined to it, a row for what needs the person now, nearest first:
//!
//! * **Paused** (D17.20): calm but unmistakable. Who paused (you, an automatic rule with its
//!   reason, or the assistant), for how long, and the three ways on: "Resume here", "Resume with
//!   pre-roll" and "Pick up" (from the line start or the last marker). Automatic pause never
//!   resumes by itself, so the row stays until the person acts.
//! * **A request** from the assistant (or the command line) to start, resume or continue a take
//!   (D17.10, D17.29), with Allow and Decline and the time it waits. Pausing and stopping need no
//!   request; the paused row says when the assistant paused.
//! * **A note** when a request expired or was withdrawn.
//! * **Sound lost**: the disk or the computer could not keep up, so the take has silence in it. It
//!   stays after Stop until it is dismissed.
//! * **An early start**: someone spoke during the count-in, which is recorded but cut. Keep
//!   brings it back.
//!
//! After Stop the time field shows the last take's length, with "Continue this take" (also days
//! later, D17.29). Recording can never be started from here without the person pressing Record or
//! Allow.
//!
//! The panel only pushes [`StudioAction`]s; keys are the key editor's (`studio/mod.rs`). The clock
//! runs on between the service's events while recording ([`StudioView::position_secs`]); the window
//! draws on a timer only while a take is open (D17.13), so nothing here asks for repaints. A count
//! or a time left that would need a timer is shown as a fixed time instead while the take is not
//! open.

use super::edit::EditCmd;
use super::kit;
use super::layout::Breakpoint;
use super::state::{StudioAction, StudioView};
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_CARD, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    Align, Align2, Color32, CornerRadius, Label, Layout, Rect, Response, RichText, Role, Sense,
    Stroke, StrokeKind, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    PauseOrigin, PendingAction, PendingConfirmation, PendingState, ResumeMode, StudioEarlySpeech,
    StudioMarkerKind, StudioTakeState, StudioTransportState as T,
};
use nv_look::ButtonRole;

/// The count-in before Record, in seconds (research 05, 4.4: visual, 3 s, on by default).
pub const COUNT_IN_SECS: f32 = 3.0;
/// What "Resume with pre-roll" and "Pick up" play in the headphones first (research 05, 4.4).
pub const PREROLL_SECS: f32 = 2.0;
/// Less recording time left than this is a warning.
const DISK_WARN_SECS: u64 = 60 * 60;
/// Less than this is a problem.
const DISK_LOW_SECS: u64 = 10 * 60;
/// A request waits this long when the service does not say (research 05, 8.1).
const PENDING_SECS: u64 = 60;
/// Record, Pause and Stop: 36 high with text, 28 in a compact window.
/// The width the right-hand group of the transport line needs with its marker buttons in full
/// (measured with the Count-in, Disk and Continue this take showing, plus a little margin).
const RIGHT_GROUP_FULL: f32 = 800.0;
/// Below this the Live badge, Auto-pause and Disk also shorten (the narrowest regular window).
const RIGHT_GROUP_TIGHT: f32 = 640.0;
/// Below this "Continue this take" is the icon alone too (the window's narrowest regular width).
const RIGHT_GROUP_TIGHTEST: f32 = 560.0;
/// The room the line needs left of the right-hand group for "/ length" to show after the
/// playhead.
const LENGTH_MIN_ROOM: f32 = 700.0;
const BIG: f32 = 36.0;
/// The row above the line.
pub const ROW: f32 = 40.0;

/// The word before the time. Colour is never the only sign (research 05, 9), so the word says it.
fn state_word(state: T) -> &'static str {
    match state {
        T::Idle => "Ready",
        T::CountIn => "COUNT-IN",
        T::Recording => "REC",
        T::Paused => "PAUSED",
        T::Stopped => "Stopped",
    }
}

/// `0:42`, `12:05`, `1:02:03`: how long a pause or a wait has lasted.
pub fn clock(secs: u64) -> String {
    look_pro::duration(secs as f64)
}

/// The wall-clock time `secs` after `created` (`YYYY-MM-DDTHH:MM:SS`, the service's local time),
/// as `HH:MM:SS`. `None` when `created` is not such a time.
pub fn time_after(created: &str, secs: u64) -> Option<String> {
    let hms = created.split('T').nth(1)?;
    let mut parts = hms
        .split(':')
        .map(|p| p.get(..2).unwrap_or(p).parse::<u64>());
    let (h, m, s) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    if h > 23 || m > 59 || s > 60 {
        return None;
    }
    let t = (h * 3600 + m * 60 + s + secs) % 86_400;
    Some(format!(
        "{:02}:{:02}:{:02}",
        t / 3600,
        (t / 60) % 60,
        t % 60
    ))
}

/// The disk line: recording time left, and how worried to be.
pub fn disk_text(secs: u64) -> (String, Concern) {
    let text = if secs >= 3600 {
        format!("{} h left", secs / 3600)
    } else {
        format!("{} min left", secs / 60)
    };
    let concern = if secs < DISK_LOW_SECS {
        Concern::Low
    } else if secs < DISK_WARN_SECS {
        Concern::Warn
    } else {
        Concern::Fine
    };
    (text, concern)
}

/// The channels of `sources` that do not reach the recorded mix, in words.
fn left_out(mixer: &nv_ipc::MixerState, sources: &[String]) -> Option<String> {
    let here: Vec<&nv_ipc::MixerChannelState> = mixer
        .channels
        .iter()
        .filter(|c| {
            let of = |s: &String| c.channel.strip_prefix(s.as_str());
            let rest = sources.iter().find_map(of);
            rest.is_some_and(|r| r.is_empty() || r.starts_with('/'))
        })
        .collect();
    let any_solo = here.iter().any(|c| c.solo);
    let names: Vec<&str> = here
        .iter()
        .filter(|c| c.mute || (any_solo && !c.solo))
        .map(|c| c.label.as_str())
        .collect();
    (!names.is_empty()).then(|| format!("Not in the mix: {}", names.join(", ")))
}

/// How worried the disk line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concern {
    /// Plenty of room.
    Fine,
    /// Under an hour.
    Warn,
    /// Under ten minutes.
    Low,
}

/// Who paused, in words.
fn paused_by(origin: Option<PauseOrigin>) -> &'static str {
    match origin {
        Some(PauseOrigin::You) => "Paused by you",
        Some(PauseOrigin::Auto) => "Paused automatically",
        Some(PauseOrigin::Assistant) => "Paused by the assistant",
        None => "Paused",
    }
}

/// What a request asks for, as a verb phrase, when it is the transport's.
fn asks_for(p: &PendingConfirmation) -> Option<&'static str> {
    match p.action {
        PendingAction::StartRecording { .. } => Some("start recording"),
        PendingAction::ResumeRecording { .. } => Some("resume the recording"),
        PendingAction::ContinueTake { .. } => Some("continue the take"),
        PendingAction::RetakeChapter { .. } => Some("read a chapter again"),
        PendingAction::OverwriteVoicePreset { .. } | PendingAction::TrashTake { .. } => None,
    }
}

/// The waiting requests this panel answers: start, resume and continue (D17.10, D17.29).
fn waiting(view: &StudioView) -> impl Iterator<Item = &PendingConfirmation> {
    view.status
        .pending
        .iter()
        .filter(|p| p.state == PendingState::Pending && asks_for(p).is_some())
        .filter(|p| !view.transport.pending_hidden.contains(&p.id))
}

/// How many rows are drawn above the transport line right now (Paused, waiting requests, note,
/// trash undo).
pub fn banner_rows(view: &StudioView) -> usize {
    usize::from(view.status.state == T::Paused)
        + waiting(view).count()
        + usize::from(view.transport.note.is_some())
        + usize::from(sound_lost(view).is_some())
        + usize::from(early_speech(view).is_some())
        + usize::from(view.takes_ui.trashed.is_some())
}

/// Seconds of sound the open or last take lost, until the person dismisses it.
fn sound_lost(view: &StudioView) -> Option<f64> {
    let secs = view.status.sound_lost_secs?;
    let take = view.status.take_id.as_deref();
    let seen = view.transport.sound_lost_dismissed.as_ref();
    let dismissed = seen.is_some_and(|(id, s)| take == Some(id.as_str()) && secs <= *s);
    (!dismissed).then_some(secs)
}

/// Speech in the count-in of the take just recorded, until it is kept or dismissed. Asked after
/// Stop, and only about takes recorded while this window was open.
fn early_speech(view: &StudioView) -> Option<&StudioEarlySpeech> {
    let take = view.take.as_ref()?;
    let id = &take.summary.id;
    let t = &view.transport;
    (!view.is_live() && t.recorded.contains(id) && !t.early_dismissed.contains(id))
        .then_some(take.early_speech.as_ref())?
}

/// Remembers when each waiting request was first drawn, and forgets those that are gone.
fn track_pending(view: &mut StudioView, now: f64) {
    let ids: Vec<String> = view.status.pending.iter().map(|p| p.id.clone()).collect();
    let t = &mut view.transport;
    t.pending_seen.retain(|(id, _)| ids.contains(id));
    t.pending_hidden.retain(|id| ids.contains(id));
    for id in ids {
        if !t.pending_seen.iter().any(|(s, _)| *s == id) {
            t.pending_seen.push((id, now));
        }
    }
}

/// Seconds a request has left at `now`, counted from when it was first drawn.
fn seconds_left(view: &StudioView, p: &PendingConfirmation, now: f64) -> f64 {
    let seen = view
        .transport
        .pending_seen
        .iter()
        .find(|(id, _)| *id == p.id)
        .map_or(now, |(_, t)| *t);
    p.expires_in_secs.unwrap_or(PENDING_SECS) as f64 - (now - seen)
}

/// Draws the transport into its region body, and the row above it when something needs the
/// person.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    let now = ui.input(|i| i.time);
    let compact = view.breakpoint == Some(Breakpoint::Compact);
    track_pending(view, now);
    let card = ui.max_rect().expand(kit::PAD);

    // The rows above the line, nearest first, each joined to the one below.
    let mut bottom = card.top() - space::XS;
    let mut n = 0;
    let mut row = |ui: &mut Ui, name: &str, edge: Color32| {
        let rect = Rect::from_min_max(pos2(card.left(), bottom - ROW), pos2(card.right(), bottom));
        bottom -= ROW + space::XS;
        n += 1;
        row_ui(ui, pal, rect, name, edge, n)
    };
    if view.status.state == T::Paused {
        let mut r = row(ui, "Paused", pal.warning);
        paused_row(&mut r, view, pal, now, actions);
    }
    let asks: Vec<PendingConfirmation> = waiting(view).cloned().collect();
    for p in &asks {
        let mut r = row(ui, "Request to record", pal.accent);
        request_row(&mut r, view, pal, p, now, compact, actions);
    }
    if let Some(note) = view.transport.note.clone() {
        let mut r = row(ui, "Transport note", pal.text_dim);
        note_row(&mut r, view, pal, &note);
    }
    if let Some(secs) = sound_lost(view) {
        let mut r = row(ui, "Sound lost", pal.danger);
        sound_lost_row(&mut r, view, pal, secs);
    }
    if let Some(early) = early_speech(view).cloned() {
        let mut r = row(ui, "Early start", pal.accent);
        early_row(&mut r, view, pal, &early, actions);
    }
    if let Some(trashed) = view.takes_ui.trashed.clone() {
        let mut r = row(ui, "Moved to Trash", pal.accent);
        trashed_row(&mut r, view, pal, &trashed, actions);
    }

    // The line itself, centred in the card (the body is shorter than Record in a compact window;
    // the card clips it).
    let line = Rect::from_min_max(
        pos2(card.left() + kit::PAD, card.top()),
        pos2(card.right() - kit::PAD, card.bottom()),
    );
    let mut l = ui.new_child(
        UiBuilder::new()
            .id_salt("transport-line")
            .max_rect(line)
            .layout(Layout::left_to_right(Align::Center)),
    );
    main_line(&mut l, view, pal, now, compact, actions);
}

/// A row above the transport at `rect`: a card with a coloured edge, a group named `name`, and a
/// left-to-right body.
fn row_ui(ui: &mut Ui, pal: &Palette, rect: Rect, name: &str, edge: Color32, n: usize) -> Ui {
    // The body clips to the transport card; the row sits above it.
    let mut p = ui.painter().clone();
    p.set_clip_rect(rect.expand(1.0));
    p.rect(
        rect,
        CornerRadius::same(RADIUS_CARD),
        pal.card,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let bar = Rect::from_min_max(
        rect.left_top() + vec2(0.0, 8.0),
        pos2(rect.left() + 3.0, rect.bottom() - 8.0),
    );
    p.rect_filled(bar, CornerRadius::same(2), edge);
    let inner = rect.shrink2(vec2(kit::PAD, 0.0));
    let mut r = ui.new_child(
        UiBuilder::new()
            .id_salt(("transport-row", n))
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center))
            .accessibility_role(Role::Group)
            .accessibility_label(name),
    );
    widgets::group_bounds(&r, rect);
    r.set_clip_rect(rect);
    r.spacing_mut().item_spacing.x = space::SM;
    r
}

/// Text in the transport: `weight` and `size`, in `colour`.
fn text(ui: &Ui, s: &str, weight: Weight, size: f32, colour: Color32) -> RichText {
    RichText::new(s)
        .font(look_pro::font(ui.ctx(), weight, size))
        .color(colour)
}

/// A line that gives way: cut short with an ellipsis when the room runs out.
fn give_way(ui: &mut Ui, t: RichText) -> Response {
    ui.add(Label::new(t).truncate())
}

/// The paused row (D17.20): who and how long on the left, the three ways on at the right.
fn paused_row(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    now: f64,
    actions: &mut Vec<StudioAction>,
) {
    let s = &view.status;
    let pick = view.pick_up_point();
    let h = space::CONTROL;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        let hint = match pick {
            Some((_, from)) => format!(
                "Go back to the {from} and record it again. What you said since is kept as a cut \
                 you can restore. Plays {PREROLL_SECS:.0} s first."
            ),
            None => "Pick up goes back to a marker or the start of a line. Add a marker first."
                .to_owned(),
        };
        let pick_label = match pick {
            Some((_, "line start")) => "Pick up from line start",
            _ => "Pick up from last marker",
        };
        let b = Button::new(Some(Icon::Retake), "Pick up", pick_label)
            .enabled(pick.is_some())
            .height(h)
            .hint(&hint);
        if b.show(ui, pal).clicked()
            && let Some((frame, _)) = pick
        {
            actions.push(StudioAction::Resume {
                mode: ResumeMode::PickUp,
                pick_up_from: Some(frame),
                preroll_secs: PREROLL_SECS,
            });
        }
        let preroll = format!(
            "Plays the last {PREROLL_SECS:.0} s in your headphones, then records from where \
             you paused. Needs headphones, or the mic records it."
        );
        if Button::new(Some(Icon::Headphones), "Pre-roll", "Resume with pre-roll")
            .height(h)
            .hint(&preroll)
            .show(ui, pal)
            .clicked()
        {
            actions.push(StudioAction::Resume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: PREROLL_SECS,
            });
        }
        if Button::new(Some(Icon::Record), "Resume here", "Resume here")
            .tint(pal.recording)
            .height(h)
            .hint("Record again from where you paused")
            .show(ui, pal)
            .clicked()
        {
            actions.push(resume_here());
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            ui.add(Icon::Pause.image_active(kit::ICON, pal.warning));
            ui.label(text(
                ui,
                paused_by(s.paused_by),
                Weight::SemiBold,
                size::LABEL,
                pal.text,
            ));
            if let Some(p) = s.paused_secs {
                let secs = p + (now - view.status_at).max(0.0) as u64;
                ui.label(text(
                    ui,
                    &format!("for {}", clock(secs)),
                    Weight::Medium,
                    size::LABEL,
                    pal.warning,
                ));
            }
            let why = match (s.paused_by, &s.auto_pause) {
                (_, Some(note)) => note.message.clone(),
                (Some(PauseOrigin::Assistant), _) => {
                    "Nothing is written. Only you can resume.".to_owned()
                }
                _ => "Nothing is written. The meters keep running.".to_owned(),
            };
            give_way(
                ui,
                text(ui, &why, Weight::Regular, size::SMALL, pal.text_dim),
            );
        });
    });
}

/// A request from the assistant (or the command line) to record: what it wants, how long it
/// waits, Allow and Decline (D17.10, D17.29).
fn request_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    p: &PendingConfirmation,
    now: f64,
    compact: bool,
    actions: &mut Vec<StudioAction>,
) {
    let left = seconds_left(view, p, now);
    let expired = left <= 0.0;
    let live = view.is_live();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        let h = space::CONTROL;
        if expired {
            if Button::new(None, "Dismiss", "Dismiss")
                .height(h)
                .show(ui, pal)
                .clicked()
            {
                view.transport.pending_hidden.push(p.id.clone());
            }
        } else {
            if Button::new(None, "Decline", "Decline")
                .height(h)
                .hint("Nothing is recorded. The assistant is told.")
                .show(ui, pal)
                .clicked()
            {
                actions.push(StudioAction::RejectPending(p.id.clone()));
            }
            if Button::new(Some(Icon::Record), "Allow", "Allow")
                .face(Face::Primary)
                .height(h)
                .hint("Do what it asks, as if you pressed it yourself")
                .show(ui, pal)
                .clicked()
            {
                actions.push(StudioAction::ConfirmPending(p.id.clone()));
            }
            // A count that runs needs the window to draw: only while a take is open. Otherwise
            // the time it waits until, which never goes stale.
            let wait = if live {
                Some(format!("{} s left", left.ceil() as u64))
            } else {
                time_after(&p.created_at, p.expires_in_secs.unwrap_or(PENDING_SECS))
                    .map(|t| format!("Waits until {t}"))
            };
            if let Some(wait) = wait
                && !compact
            {
                ui.label(text(ui, &wait, Weight::Regular, size::SMALL, pal.text_dim));
            }
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            let tint = if expired { pal.text_dim } else { pal.accent };
            ui.add(Icon::Record.image(kit::ICON, tint));
            let what = asks_for(p).unwrap_or("record");
            let line = if expired {
                format!("The request to {what} expired.")
            } else if p.summary.is_empty() {
                format!("The assistant asks to {what}.")
            } else {
                p.summary.clone()
            };
            let colour = if expired { pal.text_dim } else { pal.text };
            give_way(ui, text(ui, &line, Weight::Medium, size::LABEL, colour));
        });
    });
}

/// A note about a request that expired or was withdrawn, with Dismiss.
fn note_row(ui: &mut Ui, view: &mut StudioView, pal: &Palette, note: &str) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if Button::new(None, "Dismiss", "Dismiss note")
            .height(space::CONTROL)
            .show(ui, pal)
            .clicked()
        {
            view.transport.note = None;
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            give_way(
                ui,
                text(ui, note, Weight::Regular, size::LABEL, pal.text_dim),
            );
        });
    });
}

/// Sound was lost while recording: how much, why, and where to find it.
fn sound_lost_row(ui: &mut Ui, view: &mut StudioView, pal: &Palette, secs: f64) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if Button::new(None, "Dismiss", "Dismiss lost sound")
            .height(space::CONTROL)
            .show(ui, pal)
            .clicked()
            && let Some(id) = view.status.take_id.clone()
        {
            view.transport.sound_lost_dismissed = Some((id, secs));
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            ui.add(Icon::Marker.image(kit::ICON, pal.danger));
            let line = format!(
                "{:.1} s of sound was lost. The take has silence there, with a marker.",
                secs.max(0.1)
            );
            give_way(ui, text(ui, &line, Weight::Medium, size::LABEL, pal.text)).on_hover_text(
                "The disk or the computer could not keep up. Close programs that use the disk, \
                 or record to a faster one.",
            );
        });
    });
}

/// Someone spoke before the count-in was over: keep it (the count-in's cut comes back) or not.
fn early_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    early: &StudioEarlySpeech,
    actions: &mut Vec<StudioAction>,
) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        let h = space::CONTROL;
        if Button::new(None, "Dismiss", "Dismiss early start")
            .height(h)
            .hint("Leave the count-in cut. It can still be restored at its seam.")
            .show(ui, pal)
            .clicked()
            && let Some(id) = view.shown_take().map(str::to_owned)
        {
            view.transport.early_dismissed.push(id);
        }
        if Button::new(Some(Icon::Restore), "Keep", "Keep early start")
            .face(Face::Primary)
            .height(h)
            .hint("Bring the count-in back, with what you said in it")
            .show(ui, pal)
            .clicked()
        {
            actions.push(StudioAction::EditCmd(EditCmd::Restore(vec![
                early.cut_id.clone(),
            ])));
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            ui.add(Icon::CountIn.image(kit::ICON, pal.accent));
            give_way(
                ui,
                text(
                    ui,
                    "You started early. Keep it?",
                    Weight::Medium,
                    size::LABEL,
                    pal.text,
                ),
            );
        });
    });
}

/// Seconds of count-in left, as the number to show; `None` when none runs.
fn count_in_left(view: &StudioView, now: f64) -> Option<u64> {
    if view.status.state != T::CountIn {
        return None;
    }
    let left = view.status.count_in_left_secs.unwrap_or(COUNT_IN_SECS);
    Some((f64::from(left) - (now - view.status_at)).ceil().max(1.0) as u64)
}

/// The count-in over the tracks: 3, 2, 1, large enough to read from where one speaks.
pub fn count_in(ui: &Ui, view: &StudioView, pal: &Palette, area: Rect) {
    let Some(left) = count_in_left(view, ui.input(|i| i.time)) else {
        return;
    };
    let side = (area.height() * 0.8).min(area.width() * 0.5).min(220.0);
    let card = Rect::from_center_size(area.center(), vec2(side, side));
    let resp = ui.interact(card, ui.scope_id().with("count-in"), Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("Starting in {left}")));
    if !ui.is_rect_visible(card) {
        return;
    }
    let p = ui.painter();
    p.rect(
        card,
        CornerRadius::same(RADIUS_CARD),
        pal.card,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let at = card.center() - vec2(0.0, side * 0.06);
    p.text(
        at,
        Align2::CENTER_CENTER,
        left,
        look_pro::font(ui.ctx(), Weight::SemiBold, side * 0.6),
        pal.text,
    );
    p.text(
        pos2(card.center().x, card.bottom() - side * 0.12),
        Align2::CENTER_CENTER,
        "Get ready",
        look_pro::font(ui.ctx(), Weight::Medium, size::LABEL),
        pal.text_dim,
    );
}

/// `"Moved to Trash · Undo"` banner row after a take is moved to Trash, with Undo and Dismiss.
fn trashed_row(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    banner: &super::takes::TrashedBanner,
    actions: &mut Vec<StudioAction>,
) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        let h = space::CONTROL;
        if Button::new(None, "Dismiss", "Dismiss trash notice")
            .height(h)
            .show(ui, pal)
            .clicked()
        {
            view.takes_ui.trashed = None;
        }
        let undo_hint = match &banner.trash_path {
            Some(p) => format!(
                "Restore \u{201c}{}\u{201d} from {}",
                banner.name,
                p.display()
            ),
            None => format!("Restore \u{201c}{}\u{201d} from Trash", banner.name),
        };
        if Button::new(Some(Icon::Undo), "Undo", "Undo move to Trash")
            .face(Face::Primary)
            .height(h)
            .hint(&undo_hint)
            .show(ui, pal)
            .clicked()
        {
            view.takes_ui.trashed = None;
            actions.push(StudioAction::RestoreTake {
                take: banner.take_id.clone(),
                trash_entry: banner.trash_entry.clone(),
            });
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = space::SM;
            ui.add(Icon::Delete.image(kit::ICON, pal.accent));
            let line = format!("Moved to Trash \u{00b7} Undo ({})", banner.name);
            give_way(ui, text(ui, &line, Weight::Medium, size::LABEL, pal.text));
        });
    });
}

/// Resume where the take paused, without pre-roll.
fn resume_here() -> StudioAction {
    StudioAction::Resume {
        mode: ResumeMode::Here,
        pick_up_from: None,
        preroll_secs: 0.0,
    }
}

/// The line: Record, Pause or Resume, Stop, the time; then the take, markers, count-in and disk
/// from the right.
fn main_line(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    now: f64,
    compact: bool,
    actions: &mut Vec<StudioAction>,
) {
    let state = view.status.state;
    let live = view.is_live();
    let open = matches!(state, T::Recording | T::Paused);
    let h = if compact { space::CONTROL } else { BIG };
    ui.spacing_mut().item_spacing.x = space::SM;

    // Record: not a switch (research 05, 4.1). Filled and not clickable while recording.
    let recording = state == T::Recording;
    let record = Button::new(
        Some(Icon::Record),
        if recording { "Recording" } else { "Record" },
        if recording { "Recording" } else { "Record" },
    )
    .face(if recording {
        Face::Filled(pal.recording)
    } else {
        Face::Outline(pal.recording)
    })
    .tint(if recording { pal.text } else { pal.recording })
    .active(recording)
    .enabled(!live)
    .height(h)
    .short(compact)
    .hint(if live {
        "A take is open. Stop it to start a new one."
    } else {
        "Start a new take"
    });
    if record.show(ui, pal).clicked() {
        let count_in = (!view.transport.count_in_off).then_some(COUNT_IN_SECS);
        actions.push(StudioAction::Record {
            name: None,
            count_in_secs: count_in,
        });
    }

    // Pause and Resume: one button that toggles (D17.20), shown only while a take is open, so
    // stopped and playing have one Pause, the playback one (F5, decision 21 of the night).
    // Each state has three fixed places: [Record][Stop][Play] or [Recording][Pause][Stop].
    let paused = state == T::Paused;
    let pause = open.then(|| {
        Button::new(
            Some(Icon::Pause),
            if paused { "Resume" } else { "Pause" },
            if paused {
                "Resume recording"
            } else {
                "Pause recording"
            },
        )
        .toggled(paused)
        .face(if paused {
            Face::Outline(pal.warning)
        } else {
            Face::Outline(pal.hairline)
        })
        .tint(if paused { pal.warning } else { pal.text })
        .active(paused)
        .height(h)
        .short(compact)
        .hint(if paused {
            "Record again from where you paused"
        } else {
            "Pause the take. Nothing is written while paused."
        })
    });
    if let Some(pause) = pause
        && pause.show(ui, pal).clicked()
    {
        actions.push(if paused {
            resume_here()
        } else {
            StudioAction::Pause
        });
    }

    let playing = view.is_playing();
    let pb_paused = view.is_playback_paused();
    let can_stop_play = !live && (playing || pb_paused);
    let stop_name = if can_stop_play {
        "Stop playing"
    } else {
        "Stop recording"
    };
    let stop = Button::new(Some(Icon::Stop), "Stop", stop_name)
        .face(Face::Outline(pal.hairline))
        .tint(pal.text)
        .enabled(live || can_stop_play)
        .height(h)
        .short(compact)
        .hint(if state == T::CountIn {
            "Stop before it starts. The take is kept, with the count-in cut."
        } else if live {
            "Stop and save the take. You can continue it later."
        } else if can_stop_play {
            "Stop playback and return to where it started"
        } else {
            "Stop works while recording or playing"
        });
    if stop.show(ui, pal).clicked() {
        actions.push(if live {
            StudioAction::Stop
        } else {
            StudioAction::TransportPlayStop
        });
    }

    if !live {
        let has_take = view.take.is_some();
        let has_sel = view.selection.is_some();
        let play_btn = if playing {
            Button::new(Some(Icon::Pause), "Pause", "Pause playback")
                .face(Face::Outline(pal.accent))
                .tint(pal.accent)
                .active(true)
                .height(h)
                .short(compact)
                .hint("Pause playback at the current position")
        } else {
            let hint = if !has_take {
                "Open or record a take first"
            } else if pb_paused {
                "Resume playback from where you paused"
            } else if has_sel {
                "Play the selected stretch"
            } else {
                "Play from the playhead"
            };
            Button::new(Some(Icon::Play), "Play", "Play take")
                .face(Face::Outline(pal.hairline))
                .tint(pal.text)
                .enabled(has_take)
                .height(h)
                .short(compact)
                .hint(hint)
        };
        if play_btn.show(ui, pal).clicked() {
            actions.push(StudioAction::TransportPlayPause);
        }
    }

    ui.add_space(space::SM);
    // The take's length after the playhead is the first thing to go when the line is short.
    let with_length = !compact && ui.available_width() >= LENGTH_MIN_ROOM;
    time_field(ui, view, pal, now, compact, with_length);

    // What is left for the right-hand group. When "Continue this take" and the full group do not
    // both fit beside the time field, the markers shrink to their icons (the names stay as the
    // accessible names and the hints) instead of running over the time field.
    let tight = !compact && ui.available_width() < RIGHT_GROUP_FULL;
    let tighter = !compact && ui.available_width() < RIGHT_GROUP_TIGHT;
    let tightest = !compact && ui.available_width() < RIGHT_GROUP_TIGHTEST;

    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        if let Some(secs) = view.status.disk_left_secs {
            let (t, concern) = disk_text(secs);
            let colour = match concern {
                Concern::Fine => pal.text_dim,
                Concern::Warn => pal.warning,
                Concern::Low => pal.danger,
            };
            let shown = if compact || tighter { t } else { format!("Disk {t}") };
            ui.label(text(ui, &shown, Weight::Regular, size::SMALL, colour))
                .on_hover_text("Recording time left on the disk, at this take's size");
        }
        if live && let Some(out) = left_out(&view.mixer, &view.status.sources) {
            ui.label(text(ui, &out, Weight::Medium, size::SMALL, pal.warning))
                .on_hover_text(
                    "Muted in the mixer, or another channel is soloed. Its own track is still \
                     recorded.",
                );
        }
        if !live && !compact {
            let on = !view.transport.count_in_off;
            let label = format!("Count-in {COUNT_IN_SECS:.0} s");
            if kit::tool_button(ui, pal, Some(Icon::CountIn), &label, true, Some(on))
                .on_hover_text("Count down on screen first. It is recorded and then cut, so nothing is lost if you start early.")
                .clicked()
            {
                view.transport.count_in_off = on;
            }
        }
        // Norse Voice Mix and the voice effects live on the Live tab (D17.57): a small badge
        // here opens it, lit while the source is on. Without voice effects (D17.58) there is no
        // Live tab: the mixer's heading has the source.
        if view.voice_fx_on && live_badge(ui, view, pal, compact || tighter).clicked() {
            actions.push(StudioAction::OpenLive);
        }
        auto_pause_menu(ui, view, pal, compact || tighter, actions);
        let marker_hint = if open {
            "At the recording position"
        } else {
            "Markers go into a take while it is recorded or paused"
        };
        for (icon, shown, name, kind) in [
            (
                Icon::Retake,
                "Mistake",
                "Mark mistake",
                StudioMarkerKind::Mistake,
            ),
            (
                Icon::MarkerAdd,
                "Marker",
                "Add marker",
                StudioMarkerKind::User,
            ),
        ] {
            let b = Button::new(Some(icon), shown, name)
                .enabled(open)
                .height(space::CONTROL)
                .short(compact || tight)
                .hint(marker_hint);
            if b.show(ui, pal).clicked() {
                actions.push(StudioAction::Marker { label: None, kind });
            }
        }
        if !compact {
            take_part(ui, view, pal, tightest, actions);
        }
    });
}

/// The accessible name of the transport's Live badge.
pub const LIVE_BADGE: &str = "Open the Live tab";

/// What the Live badge's tooltip says: the source's state and what it costs while it is on.
pub fn live_badge_tip(view: &StudioView) -> String {
    let v = &view.voice_mix;
    if v.on {
        format!(
            "{} {} Norse Voice Mix and the voice effects are on the Live tab.",
            super::voice_mix::status_line(v),
            super::voice_mix::IN_USE
        )
    } else {
        "Norse Voice Mix and the voice effects are on the Live tab: what OBS, Discord and \
         Audacity hear."
            .to_owned()
    }
}

/// "Live" (or "Mix on" while Norse Voice Mix is on, in the accent): opens the Live tab.
fn live_badge(ui: &mut Ui, view: &StudioView, pal: &Palette, compact: bool) -> Response {
    let on = view.voice_mix.on;
    let text = if on { "Mix on" } else { "Live" };
    let name = if on {
        format!("{LIVE_BADGE}, Norse Voice Mix is on")
    } else {
        LIVE_BADGE.to_owned()
    };
    look::tool_button_tipped(
        ui,
        pal,
        Some(Icon::Mixer),
        (!compact).then_some(text),
        &name,
        Some(on),
        true,
        kit::HEADER,
        Some(&live_badge_tip(view)),
    )
}

/// The silence a new "Long silence" rule starts with, in seconds.
const SILENCE_START_SECS: u32 = 30;
/// The range the service takes for "Long silence" (`AutoPauseConfig::silence_secs`).
const SILENCE_RANGE: std::ops::RangeInclusive<u32> = 10..=300;

/// "Auto-pause": the rules that pause a take by themselves (D17.29): a long silence (with the
/// seconds), the end of the script and a transmitter that drops out. The switches show what the
/// service has (the script's end is switched on when a script is loaded), and each change sends
/// the whole set. Pausing before the computer sleeps is always on.
fn auto_pause_menu(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    compact: bool,
    actions: &mut Vec<StudioAction>,
) {
    let cfg = view.status.auto_pause_config;
    let n = u32::from(cfg.silence_secs.is_some())
        + u32::from(cfg.script_end)
        + u32::from(cfg.tx_dropout);
    let tip = format!(
        "Pause by itself on a long silence, at the end of the script or when a transmitter \
         drops out. {n} of 3 on."
    );
    let resp = Button::new(Some(Icon::Pause), "Auto-pause", "Auto-pause rules")
        .face(Face::Ghost)
        .toggled(n > 0)
        .height(space::CONTROL)
        .short(compact)
        .hint(&tip)
        .show(ui, pal);
    eframe::egui::Popup::menu(&resp)
        .close_behavior(eframe::egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
        ui.set_min_width(260.0);
        let memory = ui.make_persistent_id("auto-pause-silence");
        let mut secs = ui
            .data(|d| d.get_temp::<u32>(memory))
            .or(cfg.silence_secs)
            .unwrap_or(SILENCE_START_SECS)
            .clamp(*SILENCE_RANGE.start(), *SILENCE_RANGE.end());
        let mut next = cfg;

        let row = |ui: &mut Ui, id: &str, label: &str, tip: &str, on: bool| -> (bool, Response) {
            let (rect, _) = ui.allocate_exact_size(
                vec2(ui.available_width(), widgets::SWITCH.y + 6.0),
                Sense::hover(),
            );
            let sw = Rect::from_min_size(
                pos2(rect.left(), rect.center().y - widgets::SWITCH.y / 2.0),
                widgets::SWITCH,
            );
            let mut v = on;
            let r = widgets::switch_at(ui, pal, sw, ui.make_persistent_id(id), label, &mut v, true)
                .on_hover_text(tip);
            ui.painter().text(
                pos2(sw.right() + space::SM, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                look_pro::font(ui.ctx(), Weight::Regular, size::LABEL),
                pal.text,
            );
            (v, r)
        };

        let (silence_on, r) = row(
            ui,
            "auto-pause-silence-on",
            "Long silence",
            "Pause when nothing is heard for this long. It never resumes by itself.",
            cfg.silence_secs.is_some(),
        );
        if r.changed() {
            next.silence_secs = silence_on.then_some(secs);
        }
        ui.horizontal(|ui| {
            ui.add_space(widgets::SWITCH.x + space::SM);
            let drag = ui
                .add_enabled(
                    cfg.silence_secs.is_some(),
                    eframe::egui::DragValue::new(&mut secs)
                        .range(SILENCE_RANGE)
                        .suffix(" s"),
                )
                .on_hover_text("Seconds of silence before it pauses (10 to 300)");
            drag.widget_info(|| {
                WidgetInfo::labeled(Role::SpinButton, cfg.silence_secs.is_some(), "Long silence seconds")
            });
            ui.data_mut(|d| d.insert_temp(memory, secs));
            if (drag.drag_stopped() || drag.lost_focus())
                && cfg.silence_secs.is_some()
                && cfg.silence_secs != Some(secs)
            {
                next.silence_secs = Some(secs);
            }
        });
        let (script_end, r) = row(
            ui,
            "auto-pause-script-end",
            "End of script",
            "Pause when the prompter reaches the end of the script. On when a script is loaded.",
            cfg.script_end,
        );
        if r.changed() {
            next.script_end = script_end;
        }
        let (tx, r) = row(
            ui,
            "auto-pause-tx-dropout",
            "TX dropout",
            "Pause when a wireless transmitter drops out.",
            cfg.tx_dropout,
        );
        if r.changed() {
            next.tx_dropout = tx;
        }
        ui.label(
            text(
                ui,
                "Pausing before the computer sleeps is always on.",
                Weight::Regular,
                size::SMALL,
                pal.text_faint,
            ),
        );
        if next != cfg {
            actions.push(StudioAction::SetAutoPause(next));
        }
    });
}

/// The time field: the state word and the time (or the count-in), in digit cells so it never
/// jumps. At rest it shows the playhead with the take's length after it (night decision 15).
fn time_field(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    now: f64,
    compact: bool,
    with_length: bool,
) {
    // --- new recording --- (the empty studio is ready, not the last take stopped)
    let state = match view.status.state {
        T::Stopped if view.fresh.blank => T::Idle,
        s => s,
    };
    let playing = view.is_playing();
    let pb_paused = view.is_playback_paused();
    let (word, colour) = if playing {
        ("Playing", pal.accent)
    } else if pb_paused {
        ("Paused", pal.text)
    } else {
        let colour = match state {
            T::Recording | T::CountIn => pal.recording,
            T::Paused => pal.warning,
            T::Stopped => pal.text_dim,
            _ => pal.text,
        };
        (state_word(state), colour)
    };
    let big = if compact { size::TITLE } else { 22.0 };
    ui.label(text(ui, word, Weight::SemiBold, size::SMALL, colour));
    // Stopped with a take shown: the playhead, as in every DAW, with the take's length quietly
    // after it (night decision 15, ux.md F13).
    let at_rest = !playing && !pb_paused && matches!(state, T::Idle | T::Stopped);
    let rest = at_rest
        .then(|| super::timeline::playhead_and_length(view, now))
        .flatten();
    let shown = if let Some((at, _)) = rest {
        look_pro::clock(at)
    } else if playing || pb_paused {
        let secs = if let Some(p) = view.edit.play.as_ref() {
            let rate = f64::from(p.rate.max(1));
            p.frame(now) as f64 / rate
        } else if let Some(paused) = view.transport.play_paused.as_ref() {
            let rate = view
                .take
                .as_ref()
                .map_or(48_000.0, |t| f64::from(t.summary.rate.max(1)));
            paused.at_frame as f64 / rate
        } else {
            view.last_take_secs()
        };
        look_pro::clock(secs)
    } else {
        match state {
            T::CountIn => count_in_left(view, now).unwrap_or(1).to_string(),
            T::Stopped => look_pro::clock(view.last_take_secs()),
            T::Idle if view.fresh.blank => look_pro::clock(0.0),
            _ => look_pro::clock(view.recording_secs(now)),
        }
    };
    let font = look_pro::font(ui.ctx(), Weight::Medium, big);
    let w = look_pro::tabular_width(ui.ctx(), &font, "00:00:00.0");
    let colour = if rest.is_some() { pal.text } else { colour };
    look_pro::readout_text(ui, pal, &shown, "", big, w, colour);
    if let Some((_, len)) = rest.filter(|_| with_length) {
        let r = ui.label(text(
            ui,
            &format!("/ {}", look_pro::duration(len)),
            Weight::Regular,
            size::LABEL,
            pal.text_dim,
        ));
        r.on_hover_text("The playhead, and the length of the take");
    }
}

/// The take's name, and "Continue this take" after Stop (research 05, 4.6; D17.29).
fn take_part(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    short: bool,
    actions: &mut Vec<StudioAction>,
) {
    // --- new recording --- (the take that was put away is under Takes…, not here)
    if view.fresh.blank && !view.is_live() {
        return;
    }
    let s = &view.status;
    // The take that is shown, also after a restart (D29: also days later), when it is finished;
    // right after Stop, the take just stopped. The service takes any finished take.
    let id = if view.is_live() {
        None
    } else {
        view.take
            .as_ref()
            .filter(|t| {
                matches!(
                    t.summary.state,
                    StudioTakeState::Complete | StudioTakeState::Recovered
                )
            })
            .map(|t| t.summary.id.as_str())
            .or_else(|| s.take_id.as_deref().filter(|_| s.state == T::Stopped))
    };
    if let Some(id) = id {
        let edited = view
            .takes
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.has_edits)
            || view.take.as_ref().is_some_and(|t| {
                t.summary.id == id && (!t.edits.cuts.is_empty() || t.summary.has_edits)
            });
        let hint = if edited {
            "Record more at the end of this take. It has edits; they stay as they are."
        } else {
            "Record more at the end of this take, as one file with a pause mark"
        };
        if Button::new(
            Some(Icon::Record),
            "Continue this take",
            "Continue this take",
        )
        .tint(pal.recording)
        .height(space::CONTROL)
        .short(short)
        .hint(hint)
        .show(ui, pal)
        .clicked()
        {
            actions.push(StudioAction::ContinueTake {
                take: id.to_owned(),
                allow_edited: edited,
            });
        }
    }
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        // The count-in is shown once here, in the time field (F16), and large over the tracks.
        let line = match s.state {
            T::CountIn => String::new(),
            _ => s.take_name.clone().unwrap_or_default(),
        };
        if !line.is_empty() {
            give_way(ui, text(ui, &line, Weight::Medium, size::LABEL, pal.text));
        }
    });
}

/// How a transport button is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Face {
    /// No edge until hovered.
    Ghost,
    /// A 1.5 px edge in this colour.
    Outline(Color32),
    /// Filled with this colour (Record while recording).
    Filled(Color32),
    /// The accent (Allow).
    Primary,
}

/// A transport button: icon and text (or the icon alone in a compact window), an accessible name
/// that says what it does, a hint, and a toggled state for Pause.
struct Button<'a> {
    icon: Option<Icon>,
    shown: &'a str,
    name: &'a str,
    enabled: bool,
    toggled: Option<bool>,
    face: Face,
    tint: Option<Color32>,
    active: bool,
    height: f32,
    short: bool,
    hint: Option<&'a str>,
}

impl<'a> Button<'a> {
    fn new(icon: Option<Icon>, shown: &'a str, name: &'a str) -> Self {
        Button {
            icon,
            shown,
            name,
            enabled: true,
            toggled: None,
            face: Face::Ghost,
            tint: None,
            active: false,
            height: space::CONTROL,
            short: false,
            hint: None,
        }
    }
    fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    fn toggled(mut self, on: bool) -> Self {
        self.toggled = Some(on);
        self
    }
    fn face(mut self, f: Face) -> Self {
        self.face = f;
        self
    }
    fn tint(mut self, c: Color32) -> Self {
        self.tint = Some(c);
        self
    }
    fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }
    fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }
    /// Icon only (the name becomes the tooltip), when there is an icon.
    fn short(mut self, on: bool) -> Self {
        self.short = on && self.icon.is_some();
        self
    }
    fn hint(mut self, h: &'a str) -> Self {
        self.hint = Some(h);
        self
    }

    fn show(self, ui: &mut Ui, pal: &Palette) -> Response {
        let icon_size = if self.height >= BIG { 18.0 } else { kit::ICON };
        let font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
        let tool_bs = pal.button_style(ButtonRole::Tool);
        let filled = matches!(self.face, Face::Filled(_));
        let rest_text_colour = match self.face {
            Face::Filled(_) => pal.text,
            _ if !self.enabled => pal.text_disabled,
            Face::Primary => pal.on_accent,
            Face::Ghost if self.toggled == Some(true) => look::color(tool_bs.text_hover),
            Face::Ghost => look::color(tool_bs.text),
            Face::Outline(_) => pal.text,
        };
        let galley = (!self.short).then(|| {
            // Uncoloured: the colour is chosen when painted (F2).
            ui.painter()
                .layout_no_wrap(self.shown.to_owned(), font, Color32::PLACEHOLDER)
        });
        let icon_w = if self.icon.is_some() { icon_size } else { 0.0 };
        let gap = if self.icon.is_some() && galley.is_some() {
            space::XS + 2.0
        } else {
            0.0
        };
        let text_w = galley.as_ref().map_or(0.0, |g| g.size().x);
        let pad = if galley.is_some() {
            space::MD
        } else {
            (self.height - icon_size) / 2.0
        };
        let size = vec2(pad * 2.0 + icon_w + gap + text_w, self.height);
        let sense = if self.enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(size, sense);
        if ui.is_rect_visible(rect) {
            let radius = CornerRadius::same(RADIUS_SM);
            let hovered = self.enabled && resp.hovered();
            let text_colour = if matches!(self.face, Face::Ghost) && self.enabled && hovered {
                look::color(tool_bs.text_hover)
            } else {
                rest_text_colour
            };
            let p = ui.painter();
            let fill = match self.face {
                Face::Filled(c) => Some(c),
                Face::Primary if self.enabled => Some(pal.accent),
                Face::Primary => Some(pal.raised),
                Face::Outline(_) if hovered => Some(pal.hover),
                Face::Outline(_) if self.toggled == Some(true) => Some(pal.raised),
                Face::Outline(_) => None,
                Face::Ghost if self.toggled == Some(true) => Some(look::color(tool_bs.active_fill)),
                Face::Ghost if hovered => Some(look::color(tool_bs.hover_fill)),
                Face::Ghost => tool_bs.rest_fill.map(look::color),
            };
            if let Some(fill) = fill {
                p.rect_filled(rect, radius, fill);
            }
            if let Face::Outline(c) = self.face {
                let edge = if self.enabled { c } else { pal.hairline };
                p.rect_stroke(rect, radius, Stroke::new(1.5, edge), StrokeKind::Inside);
            } else if matches!(self.face, Face::Primary) {
                let action_bs = pal.button_style(ButtonRole::Action);
                if let Some(stroke_rgb) = action_bs.stroke {
                    p.rect_stroke(
                        rect,
                        radius,
                        Stroke::new(action_bs.stroke_width, look::color(stroke_rgb)),
                        StrokeKind::Inside,
                    );
                }
            }
            let mut x = rect.left() + pad;
            if let Some(icon) = self.icon {
                let tint = if self.enabled || filled {
                    match self.face {
                        Face::Primary => pal.on_accent,
                        _ => self.tint.unwrap_or(pal.text_dim),
                    }
                } else {
                    pal.text_disabled
                };
                let r = Rect::from_min_size(
                    pos2(x, rect.center().y - icon_size / 2.0),
                    vec2(icon_size, icon_size),
                );
                icon.image_as(icon_size, tint, self.active).paint_at(ui, r);
                x += icon_size + gap;
            }
            if let Some(g) = galley {
                ui.painter()
                    .galley(pos2(x, rect.center().y - g.size().y / 2.0), g, text_colour);
            }
        }
        widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
        let (enabled, name) = (self.enabled, self.name);
        resp.widget_info(|| match self.toggled {
            Some(on) => WidgetInfo::selected(Role::Button, enabled, on, name),
            None => WidgetInfo::labeled(Role::Button, enabled, name),
        });
        let tip = match (self.short, self.hint) {
            (true, Some(h)) => Some(format!("{}. {h}", self.name)),
            (true, None) => Some(self.name.to_owned()),
            (false, h) => h.map(str::to_owned),
        };
        match tip {
            Some(t) if ui.is_enabled() => resp.on_hover_text(t),
            Some(t) => resp.on_disabled_hover_text(t),
            None => resp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_that_does_not_reach_the_mix_is_named() {
        let strip = |channel: &str, label: &str| -> nv_ipc::MixerChannelState {
            serde_json::from_value(
                serde_json::json!({ "channel": channel, "label": label, "slot": "a" }),
            )
            .unwrap()
        };
        let mut m = nv_ipc::MixerState {
            channels: vec![
                strip("wm/tx1", "TX1"),
                strip("wm/tx2", "TX2"),
                strip("x", "Other"),
            ],
            ..Default::default()
        };
        let sources = ["wm".to_owned()];
        assert_eq!(left_out(&m, &sources), None);
        // A strip that is not recorded says nothing.
        m.channels[2].solo = true;
        assert_eq!(left_out(&m, &sources), None);
        m.channels[1].mute = true;
        assert_eq!(left_out(&m, &sources).unwrap(), "Not in the mix: TX2");
        m.channels[1].solo = true;
        assert_eq!(left_out(&m, &sources).unwrap(), "Not in the mix: TX1, TX2");
    }

    #[test]
    fn the_wait_and_pause_clocks_read_plainly() {
        assert_eq!(clock(0), "0:00");
        assert_eq!(clock(42), "0:42");
        assert_eq!(clock(725), "12:05");
        assert_eq!(clock(3723), "1:02:03");
        // A pause of a day still reads (Continue this take, D17.29).
        assert_eq!(clock(86_400 + 61), "24:01:01");
    }

    #[test]
    fn a_request_waits_until_a_wall_clock_time() {
        assert_eq!(
            time_after("2026-12-13T11:10:00", 60).as_deref(),
            Some("11:11:00")
        );
        assert_eq!(
            time_after("2026-12-13T23:59:30", 60).as_deref(),
            Some("00:00:30")
        );
        assert_eq!(time_after("not a time", 60), None);
        assert_eq!(time_after("2026-12-13T25:00:00", 60), None);
    }

    #[test]
    fn the_disk_warns_under_an_hour_and_worries_under_ten_minutes() {
        assert_eq!(disk_text(80 * 3600), ("80 h left".into(), Concern::Fine));
        assert_eq!(disk_text(59 * 60), ("59 min left".into(), Concern::Warn));
        assert_eq!(disk_text(9 * 60), ("9 min left".into(), Concern::Low));
    }
}
