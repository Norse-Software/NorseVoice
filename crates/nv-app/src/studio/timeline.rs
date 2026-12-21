//! The tracks region: the timeline of the shown take (research 05, 3.1 and 6; phase S7; D17.16).
//!
//! Top to bottom: a bar with the take's name and length and the view controls (Original or
//! Edited, Snap, Zoom out, Zoom in, Zoom to fit, and Follow when the view has stopped following),
//! the overview of the whole take (always there: drag the frame to move the view, click to jump,
//! double-click for the whole take), the ruler (ticks that suit every zoom, parts on top, markers
//! as flags; click or drag to move the playhead), and the tracks as cards, one per source and the
//! mix, each with its name, mute and solo from the mixer, and its waveform.
//!
//! **One time axis, and what each track can do (design notes, 6.1).** All tracks
//! share one time axis: they were recorded together, so they scroll, zoom and scrub together, the
//! playhead is one line through all of them, and a cut is the same stretch in every track, so the
//! voices stay in sync. What each track has of its own: its height (drag the lower edge, arrow
//! keys on it, double-click to fold to 32 px and back; tracks nobody sized share the room, up to
//! 160 px each), "Show alone" (the track fills the region and the others step aside until you
//! show them all again), mute and solo, and a selection can be held to one track (Ctrl while
//! dragging in it) for what wave C3 does on one track only (silence, nudge). Moving a piece of one track on its own is left out on purpose: it would let the voices
//! slip out of sync without anyone noticing, and voice work does not need it.
//!
//! **Moving around (research 05, 6.2).** Ctrl+wheel or a pinch zooms around the pointer (the time
//! under it stays put), from the whole take down to 10 ms across the width. Shift+wheel and a
//! sideways swipe scroll in time; the plain wheel scrolls the tracks up and down when they do not
//! fit, and in time when they do. The keys come from the person's keymap (`keymap.rs`): arrows,
//! Page Up/Down, Home/End, markers and lines move the playhead, Ctrl+=/-/0/E zoom, Ctrl+A selects
//! all, Esc clears the selection (and never stops a recording), and J/K/L shuttle (−4× to +4×,
//! or ±0.25× jog while K is held). Dragging the ruler scrubs the audio in 40 ms varispeed slices.
//!
//! **Following.** While recording, the view keeps the recording head at 85 % of the width (60 s
//! across by default). Scrolling stops that and shows Follow; Follow or End brings it back. The
//! shuttle stands in for playback and pages the view the same way.
//!
//! **Edited and Original.** Original shows the whole take with the cut time hatched; Edited takes
//! the cut time out (`waveform::Axis`, `out(t)` of the edit list) and shows each seam as a thin
//! line. Markers and selections stay in raw frames, so both views agree.
//!
//! **Cost.** Peaks are asked only for what shows (and a chunk ahead of it on each side, the next
//! level while a zoom goes on), per take, track, level and chunk (`waveform::PeakCache`), never
//! while nothing moves. The window never waits for them: they go on the backend's own waveform
//! connection, and the answer wakes the window when it comes (ytelse.md F2; while a take records
//! the window draws on its timer anyway). Until then a
//! nearby level stands in. Where the service is still building a take's overview, the lane says
//! "Building overview…" until `StudioPeaksGrew` brings it. A panel never asks for repaints.

use super::edit::EditCmd;
use super::keymap;
use super::kit;
use super::layout::Breakpoint;
use super::state::{Selection, StudioAction, StudioView, TimelineCmd};
use super::waveform::{self, Axis, Ink, Source};
use crate::backend::WaveformAsk;
use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, Event, EventFilter, FontId, Key, Label,
    Layout, Modifiers, MouseWheelUnit, Painter, Pos2, Rect, Response, RichText, Role, Sense, Shape,
    Stroke, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    Request, StudioCaller, StudioCut, StudioMarkerKind, StudioSoundboardHit, StudioTakeDetail,
};
use nv_keys::Action as KeyAction;
use nv_look::ButtonRole;

/// Width of the track headers, so every waveform starts at the same x (research 05, 3.9).
pub const TRACK_HEADER: f32 = 160.0;
/// The same in a compact window.
const TRACK_HEADER_COMPACT: f32 = 112.0;
/// The closest zoom: this much time across the whole width (D17.16).
pub const MIN_WINDOW_SECS: f64 = 0.010;
/// While recording, the view shows this much time across (research 05, 6.2).
pub const RECORD_WINDOW_SECS: f64 = 60.0;
/// While following, the recording head stays this far across.
pub const FOLLOW_AT: f64 = 0.85;
/// One wheel notch or pinch step zooms this much (research 05, 6.2: soft zoom).
const WHEEL_ZOOM: f64 = 1.25;
/// Points of smooth (trackpad) wheel per zoom step.
const POINTS_PER_ZOOM_STEP: f32 = 50.0;
/// Snap reaches this far, in points.
const SNAP_PX: f32 = 8.0;
/// A cut moves at most this far to the quiet next to it (and never further than [`SNAP_PX`]).
const QUIET_REACH_MS: f64 = 250.0;
/// How much sound a quiet spot is judged by.
const QUIET_WINDOW_MS: f64 = 10.0;
/// The lowest and highest a track can be.
pub const TRACK_MIN_H: f32 = 32.0;
const TRACK_MAX_H: f32 = 320.0;
/// Fixed default height for each track row (D17.38).
pub const TRACK_ROW_DEFAULT: f32 = 96.0;
/// Minimum and maximum track-height zoom in points (D17.38).
pub const TRACK_ROW_MIN: f32 = 64.0;
pub const TRACK_ROW_MAX: f32 = 160.0;
/// Step size when zooming track row height from the toolbar.
pub const TRACK_ROW_STEP: f32 = 16.0;
/// Minimum interval between `StudioScrub` requests while dragging the ruler (matches 40 ms slice).
const SCRUB_INTERVAL: f64 = 0.04;
/// Minimum non-zero varispeed magnitude for audible scrub.
const MIN_SCRUB_SPEED: f64 = 0.05;
/// Space between track cards (the height handle sits in it).
const CARD_GAP: f32 = space::XS;
/// The row of the scrollbar under the tracks. The thumb is thinner, the whole row takes the mouse.
const SCROLLBAR_H: f32 = 14.0;
const SCROLLBAR_THUMB: f32 = 8.0;
const SCROLLBAR_MIN: f32 = 32.0;
/// The playhead dragged this close to an end of the ruler scrolls on, at most this many widths a
/// second.
const EDGE_PX: f32 = 24.0;
const EDGE_SPEED: f32 = 1.0;

#[derive(Clone, Debug)]
struct ScrubState {
    last_frame: u64,
    last_at: f64,
    sent_frame: Option<u64>,
    sent_at: f64,
    active: bool,
}

/// What only this window knows about the timeline. Kept in [`StudioView`], so the keys and the
/// buttons change the same state.
#[derive(Clone, Debug)]
pub struct TimelineView {
    /// The take this state is for; another take starts over (heights and choices stay).
    pub take: Option<String>,
    /// The axis frame at the left edge of the lanes.
    pub start: f64,
    /// Axis frames per point.
    pub spp: f64,
    /// The whole take across the width (kept so when the window changes size).
    pub fitted: bool,
    /// Where the lanes were drawn last (the waveforms' x range).
    pub lane: Rect,
    /// The Edited view (cut time taken out), as a take opens: what is cut is gone. Original
    /// otherwise, with the cut time hatched.
    pub edited: bool,
    /// Snap to markers, parts and cut edges, and a cut to the quiet next to it.
    pub snap: bool,
    /// The view follows the recording head (or the shuttle).
    pub follow: bool,
    /// The playhead, in raw frames.
    pub playhead: u64,
    /// J/K/L: 0 stopped, ±1, ±2, ±3 for 1, 2 and 4 times (or ±0.25× when `shuttle_jog`).
    pub shuttle: i8,
    /// True while jogging at ±0.25× (K held with J or L).
    pub shuttle_jog: bool,
    /// True while the shuttle-stop key (K) is held down.
    pub shuttle_hold_stop: bool,
    /// The J or L key held across frames during a jog, so releasing it stops playback.
    shuttle_jog_key: Option<Key>,
    /// A short note in the bar (e.g. shuttle speed).
    pub note: Option<&'static str>,
    /// How far the tracks are scrolled down, in points.
    pub scroll_y: f32,
    /// Set when `scroll_y` changed programmatically (wheel, `alone`), to sync `ScrollArea`.
    scroll_y_sync: bool,
    /// Fixed track row height zoom (`64..=160` px, default `96` px).
    pub row_height: f32,
    /// Heights the person gave tracks, by name.
    pub heights: Vec<(String, f32)>,
    /// The track shown alone, if any.
    pub alone: Option<String>,
    /// Waveform bins, per take, track, level and chunk.
    pub cache: waveform::PeakCache,
    /// What the last frame drew, per track (for the tests: the mesh stays small).
    pub drawn: Vec<DrawnTrack>,
    /// The overview frame is dragged, held this far (axis frames) from its left edge.
    grab: Option<f64>,
    /// The scrollbar's thumb is dragged, held this far (points) from its left edge.
    bar_grab: Option<f32>,
    /// A selection is dragged from this raw frame, on this track only or on all.
    anchor: Option<(u64, Option<String>)>,
    /// Active ruler scrub drag state.
    scrub: Option<ScrubState>,
    /// A take of this window was recording or paused last frame.
    live_was: bool,
    /// The shown take's sample rate.
    rate: u32,
    /// The axis drawn last: when its cuts change, the view stays where it was.
    axis: Axis,
    /// A wheel or pinch zoom moved the view this frame (the next level's peaks are asked).
    zooming: Option<Zooming>,
    /// The view (start, frames per point) the peaks were last asked for: a view that moved
    /// sideways since has the chunks on its sides asked too.
    asked_view: Option<(f64, f64)>,
}

/// A zoom with the wheel or a pinch, as it went this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Zooming {
    /// The axis frame under the pointer (it stays there).
    at: f64,
    /// How far across the lane the pointer is, `0..=1`.
    frac: f64,
    /// Closer (in) or farther (out).
    closer: bool,
}

impl Default for TimelineView {
    fn default() -> Self {
        TimelineView {
            take: None,
            start: 0.0,
            spp: 0.0,
            fitted: true,
            lane: Rect::NOTHING,
            edited: true,
            snap: true,
            follow: true,
            playhead: 0,
            shuttle: 0,
            shuttle_jog: false,
            shuttle_hold_stop: false,
            shuttle_jog_key: None,
            note: None,
            scroll_y: 0.0,
            scroll_y_sync: false,
            row_height: TRACK_ROW_DEFAULT,
            heights: Vec::new(),
            alone: None,
            cache: waveform::PeakCache::default(),
            drawn: Vec::new(),
            bar_grab: None,
            grab: None,
            anchor: None,
            scrub: None,
            live_was: false,
            rate: 48_000,
            axis: Axis::default(),
            zooming: None,
            asked_view: None,
        }
    }
}

// --- soundboard ---------------------------------------------------------------------------------

/// The soundboard pads played into the shown take (`StudioListSoundboardHits`, soundboard.md F2
/// step 2): drawn as named blocks on its Soundboard track. Asked once per take and again only
/// when the take changes in a way that can change them (a new soundboard marker, a longer take).
/// A hit played by mistake can be taken out of the mix (right-click, "Remove from mix…"): the
/// service makes a new version of the mix without it; moving a hit comes later.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoundboardHits {
    /// The take they belong to.
    pub take: Option<String>,
    /// That take's sample rate (frames to seconds).
    pub rate: u32,
    /// The hits, in the order they were played.
    pub hits: Vec<StudioSoundboardHit>,
    /// The mix has an earlier version to go back to.
    pub can_undo: bool,
    /// A change of the mix running: take id, job id once known, progress.
    pub job: Option<(String, Option<String>, f32)>,
    /// The hit whose "Remove from mix…" asks to be confirmed (its place, from 0).
    pub confirm: Option<usize>,
    /// What was last asked for: take id, soundboard markers and frames then.
    asked: Option<(String, usize, u64)>,
}

impl SoundboardHits {
    /// The answer came.
    pub fn arrived(
        &mut self,
        take: String,
        rate: u32,
        hits: Vec<StudioSoundboardHit>,
        can_undo: bool,
    ) {
        self.take = Some(take);
        self.rate = rate;
        self.hits = hits;
        self.can_undo = can_undo;
    }

    /// A change of `take`'s mix was asked for.
    pub fn started(&mut self, take: &str) {
        self.job = Some((take.to_owned(), None, 0.0));
        self.confirm = None;
    }

    /// The service started it as `job_id`.
    pub fn job_started(&mut self, job_id: String) {
        if let Some(job) = self.job.as_mut()
            && job.1.is_none()
        {
            job.1 = Some(job_id);
        }
    }

    /// After the request was answered: forget a job the service did not start (refused).
    pub fn refused_unless_started(&mut self) {
        if self.job.as_ref().is_some_and(|j| j.1.is_none()) {
            self.job = None;
        }
    }

    /// How far it is.
    pub fn progress(&mut self, job_id: &str, fraction: f32) {
        if let Some(job) = self.job.as_mut()
            && job.1.as_deref() == Some(job_id)
        {
            job.2 = fraction;
        }
    }

    /// It ended (or was refused: then any job without an id is forgotten too).
    pub fn done(&mut self, job_id: &str) {
        if self
            .job
            .as_ref()
            .is_some_and(|j| j.1.as_deref().is_none_or(|id| id == job_id))
        {
            self.job = None;
        }
    }

    /// The progress of a change of `take`'s mix, while one runs.
    pub fn busy(&self, take: &str) -> Option<f32> {
        self.job.as_ref().filter(|j| j.0 == take).map(|j| j.2)
    }

    /// The hits of `take`, when they are the ones held.
    pub fn of(&self, take: &str) -> &[StudioSoundboardHit] {
        if self.take.as_deref() == Some(take) {
            &self.hits
        } else {
            &[]
        }
    }

    /// The request to make now for `take`, if any: never for a take without soundboard sound,
    /// and not again until the take has changed.
    fn ask(&mut self, take: &StudioTakeDetail) -> Option<StudioAction> {
        let marks = take
            .markers
            .iter()
            .filter(|m| m.kind == StudioMarkerKind::Soundboard)
            .count();
        let has_track = soundboard_track(take).is_some();
        if marks == 0 && !has_track {
            return None;
        }
        let key = (take.summary.id.clone(), marks, take.summary.frames);
        if self.asked.as_ref() == Some(&key) {
            return None;
        }
        self.asked = Some(key);
        Some(StudioAction::SoundboardHits(take.summary.id.clone()))
    }
}

/// The name of the take's Soundboard track (`Soundboard.wav`), if it has one.
pub(crate) fn soundboard_track(take: &StudioTakeDetail) -> Option<&str> {
    take.summary
        .tracks
        .iter()
        .find(|t| t.file == "Soundboard.wav" || t.name == "Soundboard")
        .map(|t| t.name.as_str())
}

/// Who played a hit, in words.
fn hit_by(by: StudioCaller) -> &'static str {
    match by {
        StudioCaller::Agent => "the assistant",
        _ => "you",
    }
}

/// The hits as blocks along the top of the Soundboard track's lane: from where each started to
/// where it stopped (a short block when that is not known), the pad's name inside when it fits,
/// and who played it in the tip. A hit taken out of the mix is drawn faint and struck through.
/// Right-click: "Remove from mix…" (asks once), "Restore to mix", "Undo mix change".
#[allow(clippy::too_many_arguments)]
fn hit_blocks(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    lane: Rect,
    axis: &Axis,
    font: &FontId,
    actions: &mut Vec<StudioAction>,
) {
    let hits = view.soundboard_hits.of(&take.summary.id).to_vec();
    if hits.is_empty() {
        return;
    }
    let (left, start, spp) = (
        view.timeline.lane.left(),
        view.timeline.start,
        view.timeline.spp,
    );
    let x_of = |a: f64| left + ((a - start) / spp) as f32;
    let take_rate = f64::from(take.summary.rate.max(1));
    let hit_rate = f64::from(view.soundboard_hits.rate.max(1));
    let raw = |f: u64| f as f64 * take_rate / hit_rate;
    let band_h = 18.0_f32.min(lane.height() - 4.0).max(8.0);
    let clip = lane.intersect(ui.clip_rect());
    let p = ui.painter().with_clip_rect(clip);
    let colour = marker_colour(StudioMarkerKind::Soundboard, pal);
    let busy = view.soundboard_hits.busy(&take.summary.id);
    // Where each hit starts on screen, so a name may run on past a short block up to the next.
    let starts: Vec<f32> = hits
        .iter()
        .map(|h| x_of(axis.to_axis(raw(h.from_frame))))
        .collect();
    for (i, h) in hits.iter().enumerate() {
        let from = raw(h.from_frame);
        if axis.edited && axis.hidden(from as u64) {
            continue;
        }
        let x0 = x_of(axis.to_axis(from));
        let x1 = match h.to_frame {
            Some(t) => x_of(axis.to_axis(raw(t))),
            None => x0 + 6.0,
        }
        .max(x0 + 3.0);
        if x1 < lane.left() || x0 > lane.right() {
            continue;
        }
        let block = Rect::from_min_max(
            pos2(x0, lane.top() + 2.0),
            pos2(x1, lane.top() + 2.0 + band_h),
        );
        let (fill, edge, ink) = if h.removed {
            (
                colour.gamma_multiply(0.08),
                colour.gamma_multiply(0.35),
                pal.text_faint,
            )
        } else {
            (colour.gamma_multiply(0.28), colour, pal.text)
        };
        p.rect_filled(block, CornerRadius::same(2), fill);
        p.vline(x0, block.y_range(), Stroke::new(2.0, edge));
        let next = starts
            .iter()
            .copied()
            .filter(|x| *x > x0 + 0.5)
            .fold(lane.right(), f32::min);
        let inner = Rect::from_min_max(
            pos2(x0 + 5.0, block.top()),
            pos2((next - 6.0).max(x1 - 2.0), block.bottom()),
        )
        .intersect(clip);
        let mut hover = block;
        let mut strike_to = x1;
        if inner.width() >= 16.0 {
            let mut job = eframe::egui::text::LayoutJob::simple_singleline(
                h.label.clone(),
                font.clone(),
                ink,
            );
            job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(inner.width());
            let g = p.layout_job(job);
            let at = pos2(inner.left(), inner.center().y - g.size().y / 2.0);
            hover = hover.union(Rect::from_min_size(at, g.size()));
            strike_to = strike_to.max(at.x + g.size().x);
            p.with_clip_rect(inner).galley(at, g, ink);
        }
        if h.removed {
            // Struck through: still listed, no longer in the mix.
            p.hline(
                (x0 + 1.0)..=strike_to,
                block.center().y,
                Stroke::new(1.0, pal.text_faint),
            );
        }
        let rate = take_rate;
        let at = |f: f64| look_pro::format_time(f / rate, 1);
        let span = match h.to_frame {
            Some(t) => format!("{} to {}", at(from), at(raw(t))),
            None => format!("from {}", at(from)),
        };
        let name = if h.label.is_empty() {
            h.pad.as_str()
        } else {
            h.label.as_str()
        };
        let mut text = format!("{name}, played by {}, {span}", hit_by(h.by));
        if h.removed {
            text.push_str(" (removed from the mix)");
        }
        let hover = hover.intersect(clip);
        if !hover.is_positive() {
            continue;
        }
        let resp = ui.interact(
            hover,
            ui.scope_id().with(("soundboard-hit", i)),
            Sense::click(),
        );
        resp.widget_info(|| {
            WidgetInfo::labeled(Role::Button, true, format!("Soundboard sound {text}"))
        });
        let resp = resp.on_hover_text(format!("{text}. Right-click to take it out of the mix."));
        if resp.secondary_clicked() {
            view.soundboard_hits.confirm = None;
        }
        hit_menu(
            view,
            pal,
            &resp,
            &take.summary.id,
            i,
            name,
            h.removed,
            busy,
            actions,
        );
    }
    if let Some(f) = busy {
        let text = format!("Changing the mix… {:.0} %", f * 100.0);
        p.text(
            pos2(lane.right() - space::SM, lane.top() + 2.0 + band_h / 2.0),
            Align2::RIGHT_CENTER,
            text,
            font.clone(),
            pal.text_faint,
        );
    }
}

/// The right-click menu of one soundboard hit.
#[allow(clippy::too_many_arguments)]
fn hit_menu(
    view: &mut StudioView,
    pal: &Palette,
    resp: &eframe::egui::Response,
    take: &str,
    i: usize,
    name: &str,
    removed: bool,
    busy: Option<f32>,
    actions: &mut Vec<StudioAction>,
) {
    let off =
        super::edit::blocked(view).or(busy.map(|_| "The mix is being changed; wait a moment."));
    let can_undo = view.soundboard_hits.can_undo;
    let confirm = view.soundboard_hits.confirm == Some(i);
    let edit = |remove: Vec<u32>, restore: Vec<u32>, undo: bool| StudioAction::SoundboardHitsEdit {
        take: take.to_owned(),
        remove,
        restore,
        undo,
    };
    let mut ask = None;
    let popup = eframe::egui::Popup::context_menu(resp)
        .close_behavior(eframe::egui::PopupCloseBehavior::CloseOnClickOutside);
    popup.show(|ui| {
        ui.set_min_width(200.0);
        let button = |ui: &mut Ui, icon: Icon, label: &str, tip: &str, enabled: bool| {
            look::tool_button_tipped(
                ui,
                pal,
                Some(icon),
                Some(label),
                label,
                None,
                enabled,
                kit::HEADER,
                Some(tip),
            )
            .clicked()
        };
        if confirm {
            ui.label(format!("Take \u{201c}{name}\u{201d} out of the mix?"));
            ui.label(
                eframe::egui::RichText::new(
                    "Voice makes a new version of the mix without it. Mix.wav and \
                     Soundboard.wav stay as recorded; Restore or Undo puts it back.",
                )
                .small()
                .color(pal.text_faint),
            );
            ui.horizontal(|ui| {
                if button(
                    ui,
                    Icon::Mute,
                    "Remove",
                    "Take it out of the mix",
                    off.is_none(),
                ) {
                    actions.push(edit(vec![i as u32], Vec::new(), false));
                    ask = Some(None);
                    ui.close();
                }
                if button(ui, Icon::Undo, "Cancel", "Keep it in the mix", true) {
                    ask = Some(None);
                    ui.close();
                }
            });
            return;
        }
        if removed {
            let tip = off.unwrap_or("Put this sound back into the mix");
            if button(ui, Icon::Restore, "Restore to mix", tip, off.is_none()) {
                actions.push(edit(Vec::new(), vec![i as u32], false));
                ui.close();
            }
        } else {
            let tip = off.unwrap_or(
                "Take this sound out of the mix, for a pad pressed by mistake (a new version; \
                 the recording stays)",
            );
            if button(ui, Icon::Mute, "Remove from mix…", tip, off.is_none()) {
                ask = Some(Some(i));
            }
        }
        if can_undo {
            let tip = off.unwrap_or("Go back to the mix before the last Remove or Restore");
            if button(ui, Icon::Undo, "Undo mix change", tip, off.is_none()) {
                actions.push(edit(Vec::new(), Vec::new(), true));
                ui.close();
            }
        }
    });
    if let Some(c) = ask {
        view.soundboard_hits.confirm = c;
    }
}

/// One track as the last frame drew it.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnTrack {
    /// Track name.
    pub track: String,
    /// Columns across the lane.
    pub columns: usize,
    /// Vertices in its waveform mesh.
    pub vertices: usize,
    /// Its lane on screen.
    pub lane: Rect,
    /// "Building overview…" shows where its wave is missing.
    pub building: bool,
}

impl TimelineView {
    /// Lane width in points (a sane width before the first frame).
    fn width(&self) -> f64 {
        if self.lane.is_positive() {
            f64::from(self.lane.width())
        } else {
            1000.0
        }
    }

    /// Axis frames across the lanes.
    pub fn window(&self) -> f64 {
        self.width() * self.spp
    }

    /// The x of an axis frame.
    pub fn x_of(&self, axis: f64) -> f32 {
        self.lane.left() + ((axis - self.start) / self.spp) as f32
    }

    /// The axis frame at `x`.
    pub fn axis_at(&self, x: f32) -> f64 {
        self.start + f64::from(x - self.lane.left()) * self.spp
    }

    /// The zoom limits for an axis `len` frames long: 10 ms across at the closest, the whole
    /// take at the farthest (while recording at least [`RECORD_WINDOW_SECS`]).
    pub fn limits(&self, len: u64, live: bool) -> (f64, f64) {
        let w = self.width();
        let rate = f64::from(self.rate);
        let min = MIN_WINDOW_SECS * rate / w;
        let whole = if live {
            (len as f64).max(RECORD_WINDOW_SECS * rate)
        } else {
            len as f64
        };
        (min, (whole / w).max(min))
    }

    /// Keeps the zoom inside its limits and the view inside the take (while recording a little
    /// room is kept after the head).
    fn clamp(&mut self, len: u64, live: bool) {
        let (min, max) = self.limits(len, live);
        if self.fitted || !self.spp.is_finite() || self.spp <= 0.0 {
            self.spp = max;
        }
        self.spp = self.spp.clamp(min, max);
        // All the way out is the whole take (as after a recording), and it stays so when the take
        // gets longer: in Original, or when a cut comes back.
        self.fitted |= !live && self.spp >= max;
        self.start = self.start.clamp(0.0, self.last_start(len, live));
    }

    /// The farthest `start` can go.
    fn last_start(&self, len: u64, live: bool) -> f64 {
        let slack = if live {
            self.window() * (1.0 - FOLLOW_AT)
        } else {
            0.0
        };
        (len as f64 + slack - self.window()).max(0.0)
    }

    /// Zooms by `factor` (more than 1 is closer) around `x`: the time at `x` stays at `x`.
    fn zoom_around(&mut self, factor: f64, x: f32, len: u64, live: bool) {
        let x = x.clamp(self.lane.left(), self.lane.right().max(self.lane.left()));
        let t = self.axis_at(x);
        let (min, max) = self.limits(len, live);
        self.fitted = false;
        self.spp = (self.spp / factor).clamp(min, max);
        self.start = t - f64::from(x - self.lane.left()) * self.spp;
        // All the way out is the whole take, and it stays so when a cut makes it shorter.
        self.fitted = !live && self.spp >= max;
        self.clamp(len, live);
    }

    /// [`Self::zoom_around`] for the wheel or a pinch, noting the zoom for the peaks
    /// (`ask_peaks` asks the next level ahead while it goes on).
    fn zoom_wheel(&mut self, factor: f64, x: f32, len: u64, live: bool) {
        if factor == 1.0 || !factor.is_finite() {
            return;
        }
        self.zoom_around(factor, x, len, live);
        let x = x.clamp(self.lane.left(), self.lane.right().max(self.lane.left()));
        self.zooming = Some(Zooming {
            at: self.axis_at(x),
            frac: f64::from((x - self.lane.left()) / self.lane.width().max(1.0)),
            closer: factor > 1.0,
        });
    }

    /// A cut came or went (Edited): what is at the left edge stays there. When that is what was
    /// cut, the seam comes a little into view.
    fn hold_place(&mut self, axis: &Axis, live: bool) {
        if axis.edited && self.axis.edited && !self.fitted && self.axis.cuts() != axis.cuts() {
            let left = self.axis.to_raw(self.start);
            let cut = |a: &Axis| {
                a.cuts()
                    .iter()
                    .any(|&(a, b)| a as f64 <= left && left < b as f64)
            };
            let swallowed = cut(axis) && !cut(&self.axis);
            self.start = axis.to_axis(left);
            if swallowed {
                self.start -= self.window() * 0.1;
            }
            self.clamp(axis.len(), live);
        }
        if self.axis != *axis {
            self.axis = axis.clone();
        }
    }

    /// Scrolls by `dx` points (content to the right: earlier time). The person scrolled, so the
    /// view stops following.
    fn scroll_by(&mut self, dx: f32, len: u64, live: bool) {
        if dx == 0.0 {
            return;
        }
        self.start -= f64::from(dx) * self.spp;
        self.follow = false;
        self.clamp(len, live);
    }

    /// Brings raw frame `raw` into view, a page at a time.
    fn reveal(&mut self, axis: &Axis, raw: u64, live: bool) {
        let a = axis.to_axis(raw as f64);
        let w = self.window();
        if a < self.start {
            self.start = a - w * 0.9;
            self.clamp(axis.len(), live);
        } else if a > self.start + w {
            self.start = a - w * 0.1;
            self.clamp(axis.len(), live);
        }
    }

    /// The height the person gave `track`, if they did.
    pub fn height_set(&self, track: &str) -> Option<f32> {
        self.heights
            .iter()
            .find(|(t, _)| t == track)
            .map(|(_, h)| *h)
    }

    fn set_height(&mut self, track: &str, h: f32) {
        let h = h.clamp(TRACK_MIN_H, TRACK_MAX_H);
        match self.heights.iter_mut().find(|(t, _)| t == track) {
            Some((_, x)) => *x = h,
            None => self.heights.push((track.to_owned(), h)),
        }
    }
}

/// The active default track height (clamped to `TRACK_ROW_MIN..=TRACK_ROW_MAX`).
fn row_height_of(view: &StudioView) -> f32 {
    view.timeline.row_height.clamp(TRACK_ROW_MIN, TRACK_ROW_MAX)
}

// ---- time and ticks ------------------------------------------------------------------------

/// Nice tick steps in seconds, from a millisecond to two hours.
const STEPS: [f64; 24] = [
    0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0,
    60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0,
];
/// Labelled ticks are at least this far apart, in points.
const MAJOR_PX: f64 = 84.0;
/// Small ticks are at least this far apart.
const MINOR_PX: f64 = 8.0;

/// The labelled and the small tick step, in seconds, for `pps` points per second.
pub fn tick_steps(pps: f64) -> (f64, f64) {
    let major = STEPS
        .iter()
        .copied()
        .find(|s| s * pps >= MAJOR_PX)
        .unwrap_or(STEPS[STEPS.len() - 1]);
    let minor = [10.0, 5.0, 4.0, 2.0]
        .iter()
        .map(|d| major / d)
        .find(|m| m * pps >= MINOR_PX)
        .unwrap_or(major);
    (major, minor)
}

/// A tick's label: `m:ss` (`h:mm:ss` from an hour), with the decimals the step needs.
pub fn tick_label(t: f64, major: f64) -> String {
    let decimals = if major >= 1.0 {
        0
    } else if major >= 0.1 {
        1
    } else if major >= 0.01 {
        2
    } else {
        3
    };
    let scale = 10u64.pow(decimals);
    let total = (t.max(0.0) * scale as f64).round() as u64;
    let (whole, part) = (total / scale, total % scale);
    let (h, m, s) = (whole / 3600, (whole / 60) % 60, whole % 60);
    let mut out = if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    };
    if decimals > 0 {
        out.push_str(&format!(".{part:0w$}", w = decimals as usize));
    }
    out
}

// ---- the take ------------------------------------------------------------------------------

/// The shown take is the one recording or paused now.
fn live_here(view: &StudioView) -> bool {
    view.is_live() && view.status.take_id.as_deref() == view.shown_take()
}

/// The recording head in raw frames, while the shown take is open.
fn head(view: &StudioView, now: f64) -> Option<u64> {
    let take = view.take.as_ref()?;
    live_here(view).then(|| (view.position_secs(now) * f64::from(take.summary.rate)) as u64)
}

/// The shown take's raw length, with the recording head and `StudioPeaksGrew` while it grows.
fn total_frames(view: &StudioView, now: f64) -> u64 {
    let Some(take) = view.take.as_ref() else {
        return 0;
    };
    take.summary
        .frames
        .max(head(view, now).unwrap_or(0))
        .max(view.timeline.cache.known_frames(&take.summary.id))
        .max(
            take.summary
                .tracks
                .iter()
                .map(|t| t.frames)
                .max()
                .unwrap_or(0),
        )
}

/// The axis of the shown take in the chosen view.
fn axis_of(view: &StudioView, now: f64) -> Axis {
    let total = total_frames(view, now);
    let cuts = view.take.as_ref().map_or(&[][..], |t| &t.edits.cuts[..]);
    let parts = view.take.as_ref().map_or(&[][..], |t| &t.edits.parts[..]);
    if let (Some(take), Some(secs), true) = (&view.take, view.count_in_cut(), live_here(view)) {
        let mut cuts = cuts.to_vec();
        cuts.push(StudioCut {
            id: String::new(),
            from: 0,
            to: (secs * f64::from(take.summary.rate)) as u64,
            why: "handle".into(),
            by: StudioCaller::User,
            step: 0,
        });
        return Axis::new(&cuts, total, view.timeline.edited).with_parts(parts);
    }
    Axis::new(cuts, total, view.timeline.edited).with_parts(parts)
}

/// The recording head in seconds as the ruler says it, while the shown take is open.
pub(super) fn head_shown(view: &StudioView, now: f64) -> Option<f64> {
    let at = head(view, now)?;
    let rate = f64::from(view.take.as_ref()?.summary.rate.max(1));
    Some(axis_of(view, now).to_axis(at as f64) / rate)
}

/// The playhead and the length of the shown take in seconds, as the ruler counts them (Edited
/// or Original), for the transport's clock when nothing records or plays (night decision 15).
pub(crate) fn playhead_and_length(view: &StudioView, now: f64) -> Option<(f64, f64)> {
    let take = view.take.as_ref()?;
    let rate = f64::from(take.summary.rate.max(1));
    let axis = axis_of(view, now);
    let at = axis.to_axis(view.timeline.playhead as f64) / rate;
    let len = axis.len() as f64 / rate;
    Some((at.clamp(0.0, len), len))
}

/// Starts over when another take is shown: the view, the playhead and the selection go, the
/// person's heights and choices stay.
fn sync_take(view: &mut StudioView) {
    let id = view.take.as_ref().map(|t| t.summary.id.clone());
    if view.timeline.take == id {
        return;
    }
    let old = std::mem::take(&mut view.timeline);
    let mut cache = old.cache;
    cache.clear();
    view.timeline = TimelineView {
        take: id,
        edited: old.edited,
        snap: old.snap,
        row_height: old.row_height,
        heights: old.heights,
        cache,
        ..TimelineView::default()
    };
    if let Some(t) = &view.take {
        view.timeline.rate = t.summary.rate.max(1);
    }
    view.selection = None;
}

/// Where the playhead can jump to and what snaps: markers, parts, cut edges and pause seams.
fn landmarks(take: &StudioTakeDetail) -> Vec<u64> {
    let mut v: Vec<u64> = take.markers.iter().map(|m| m.frame).collect();
    v.extend(take.edits.parts.iter().map(|p| p.at));
    v.extend(take.edits.cuts.iter().flat_map(|c| [c.from, c.to]));
    v.extend(take.pauses.iter().map(|p| p.at_frame));
    v.sort_unstable();
    v.dedup();
    v
}

/// The start of each script line's chosen take (or its first), in order.
fn line_starts(take: &StudioTakeDetail) -> Vec<u64> {
    let mut v: Vec<u64> = take
        .line_takes
        .iter()
        .filter_map(|g| {
            g.takes
                .iter()
                .find(|t| t.chosen)
                .or(g.takes.first())
                .map(|t| t.from_frame)
        })
        .collect();
    v.sort_unstable();
    v
}

// ---- commands (keys and buttons) -------------------------------------------------------------

/// True when `cmd` has something to act on now (otherwise its key is left to the window).
pub fn can(cmd: TimelineCmd, view: &StudioView) -> bool {
    let Some(take) = view.take.as_ref() else {
        return false;
    };
    match cmd {
        TimelineCmd::ZoomSelection | TimelineCmd::ClearSelection => view.selection.is_some(),
        TimelineCmd::PrevLine | TimelineCmd::NextLine => !take.line_takes.is_empty(),
        TimelineCmd::Follow => !view.timeline.follow,
        _ => true,
    }
}

fn shuttle_note(shuttle: i8, jog: bool) -> &'static str {
    if jog {
        return if shuttle < 0 {
            "\u{2212}0.25\u{00d7}"
        } else {
            "0.25\u{00d7}"
        };
    }
    match shuttle {
        -3 => "\u{2212}4\u{00d7}",
        -2 => "\u{2212}2\u{00d7}",
        -1 => "\u{2212}1\u{00d7}",
        1 => "1\u{00d7}",
        2 => "2\u{00d7}",
        3 => "4\u{00d7}",
        _ => "",
    }
}

fn to_edited_frame(take: &StudioTakeDetail, total_raw: u64, raw: u64) -> u64 {
    let edited = Axis::for_take(&take.edits, total_raw, true);
    (edited.to_axis(raw as f64).round() as u64).min(edited.len())
}

/// Requests for a [`TimelineCmd`] (used by [`StudioView::requests_for`]).
pub fn requests(view: &mut StudioView, cmd: TimelineCmd) -> Vec<Request> {
    match cmd {
        TimelineCmd::Shuttle(0) => {
            view.timeline.shuttle = 0;
            view.timeline.shuttle_jog = false;
            view.timeline.shuttle_jog_key = None;
            view.timeline.note = None;
            super::edit::requests(view, EditCmd::Stop)
        }
        TimelineCmd::Shuttle(d) => {
            sync_take(view);
            if let Some(why) = super::edit::play_blocked(view) {
                super::edit::refuse(view, why);
                view.timeline.shuttle = 0;
                view.timeline.shuttle_jog = false;
                view.timeline.note = None;
                return Vec::new();
            }
            let Some(take) = view.take.clone() else {
                return Vec::new();
            };
            let now = view.status_at;
            let live = live_here(view);
            let axis = axis_of(view, now);
            let dir = d.signum();
            let jog = view.timeline.shuttle_hold_stop;
            let speed = {
                let tl = &mut view.timeline;
                tl.clamp(axis.len(), live);
                tl.shuttle_jog = jog;
                if jog {
                    tl.shuttle = dir;
                    tl.note = Some(shuttle_note(dir, true));
                    0.25 * f32::from(dir)
                } else {
                    tl.shuttle_jog_key = None;
                    tl.shuttle = if tl.shuttle.signum() == dir {
                        (tl.shuttle + dir).clamp(-3, 3)
                    } else {
                        dir
                    };
                    let mag = 1u32 << (tl.shuttle.unsigned_abs() - 1);
                    tl.note = Some(shuttle_note(tl.shuttle, false));
                    mag as f32 * f32::from(dir)
                }
            };
            let edited = Axis::for_take(&take.edits, super::edit::editable_frames(view), true);
            let len = edited.len();
            let at = (edited.to_axis(view.timeline.playhead as f64).round() as u64).min(len);
            if (speed > 0.0 && at >= len) || (speed < 0.0 && at == 0) {
                view.timeline.shuttle = 0;
                view.timeline.shuttle_jog = false;
                view.timeline.shuttle_jog_key = None;
                view.timeline.note = None;
                return if view.edit.play.is_some() {
                    super::edit::requests(view, EditCmd::Stop)
                } else {
                    Vec::new()
                };
            }
            if view.timeline.follow {
                view.timeline.reveal(&axis, view.timeline.playhead, live);
            }
            super::edit::play_at_speed(view, at, None, speed)
        }
        other => {
            command(view, other);
            let moves_head = matches!(
                other,
                TimelineCmd::GoStart
                    | TimelineCmd::GoEnd
                    | TimelineCmd::MovePlayhead(_)
                    | TimelineCmd::PrevMarker
                    | TimelineCmd::NextMarker
                    | TimelineCmd::PrevLine
                    | TimelineCmd::NextLine
            );
            if moves_head && view.edit.play.is_some() {
                super::edit::requests(view, EditCmd::Stop)
            } else {
                Vec::new()
            }
        }
    }
}

/// Requests for [`StudioAction::Scrub`] (used by [`StudioView::requests_for`]).
pub fn scrub_requests(view: &mut StudioView, frame: u64, speed: f32) -> Vec<Request> {
    if super::edit::play_blocked(view).is_some() {
        return Vec::new();
    }
    let Some(take) = view.take.as_ref().map(|t| t.summary.id.clone()) else {
        return Vec::new();
    };
    super::edit::begin_scrub(view);
    vec![Request::StudioScrub {
        take,
        frame,
        speed: speed.clamp(-4.0, 4.0),
    }]
}
pub fn command(view: &mut StudioView, cmd: TimelineCmd) {
    sync_take(view);
    let Some(take) = view.take.clone() else {
        return;
    };
    let now = view.status_at;
    let live = live_here(view);
    let axis = axis_of(view, now);
    let len = axis.len();
    let total = axis.total_raw;
    let rate = f64::from(take.summary.rate.max(1));
    let rec_head = head(view, now);
    let tl = &mut view.timeline;
    tl.clamp(len, live);
    if !matches!(cmd, TimelineCmd::Shuttle(_)) {
        tl.note = None;
        tl.shuttle = 0;
    }
    let centre_x = |tl: &TimelineView| {
        let x = tl.x_of(axis.to_axis(tl.playhead as f64));
        if tl.lane.x_range().contains(x) {
            x
        } else {
            tl.lane.center().x
        }
    };
    match cmd {
        TimelineCmd::ZoomIn => {
            let x = centre_x(tl);
            tl.zoom_around(2.0, x, len, live);
        }
        TimelineCmd::ZoomOut => {
            let x = centre_x(tl);
            tl.zoom_around(0.5, x, len, live);
        }
        TimelineCmd::ZoomFit => {
            tl.fitted = true;
            tl.start = 0.0;
            tl.clamp(len, live);
        }
        TimelineCmd::ZoomSelection => {
            if let Some(s) = &view.selection {
                let (a, b) = (axis.to_axis(s.from as f64), axis.to_axis(s.to as f64));
                let span = (b - a).max(1.0);
                tl.fitted = false;
                tl.spp = span * 1.1 / tl.width();
                tl.start = a - span * 0.05;
                tl.clamp(len, live);
            }
        }
        TimelineCmd::Follow => {
            tl.follow = true;
            match rec_head {
                Some(h) => {
                    tl.start = axis.to_axis(h as f64) - tl.window() * FOLLOW_AT;
                    tl.clamp(len, live);
                }
                None => tl.reveal(&axis, tl.playhead, live),
            }
        }
        TimelineCmd::GoStart | TimelineCmd::GoEnd => {
            tl.playhead = axis.frame_at(if cmd == TimelineCmd::GoStart {
                0.0
            } else {
                len as f64
            });
            tl.reveal(&axis, tl.playhead, live);
        }
        TimelineCmd::MovePlayhead(ms) => {
            let a = axis.to_axis(tl.playhead as f64) + f64::from(ms) * rate / 1000.0;
            tl.playhead = axis.frame_at(a);
            tl.reveal(&axis, tl.playhead, live);
        }
        TimelineCmd::PrevMarker | TimelineCmd::NextMarker => {
            let marks = landmarks(&take);
            jump(tl, &axis, &marks, cmd == TimelineCmd::NextMarker, live);
        }
        TimelineCmd::PrevLine | TimelineCmd::NextLine => {
            let lines = line_starts(&take);
            jump(tl, &axis, &lines, cmd == TimelineCmd::NextLine, live);
        }
        TimelineCmd::Page(d) => {
            let w = tl.window();
            tl.start += f64::from(d) * w * 0.9;
            tl.follow = false;
            tl.clamp(len, live);
        }
        TimelineCmd::Shuttle(0) => {
            tl.shuttle = 0;
            tl.shuttle_jog = false;
            tl.shuttle_jog_key = None;
            tl.note = None;
        }
        TimelineCmd::Shuttle(d) => {
            let dir = d.signum();
            tl.shuttle_jog = tl.shuttle_hold_stop;
            if tl.shuttle_jog {
                tl.shuttle = dir;
            } else {
                tl.shuttle = if tl.shuttle.signum() == dir {
                    (tl.shuttle + dir).clamp(-3, 3)
                } else {
                    dir
                };
            }
            tl.note = Some(shuttle_note(tl.shuttle, tl.shuttle_jog));
            if tl.follow {
                tl.reveal(&axis, tl.playhead, live);
            }
        }
        TimelineCmd::SelectAll => {
            view.selection = selection(&axis, 0, total, None);
        }
        TimelineCmd::ClearSelection => view.selection = None,
    }
}

/// A selection from `anchor` to `at` as it is seen on `axis`: in Edited its ends are kept frames,
/// so what is cut already is not cut again with it. `None` when nothing is left.
fn selection(axis: &Axis, anchor: u64, at: u64, track: Option<String>) -> Option<Selection> {
    // With a chapter retake in its place, raw time jumps at a part boundary: a selection stays
    // inside the stretch it started in, so it never takes in what lies between in the files.
    let at = axis.within_block(anchor, at);
    let mut s = Selection::span(anchor, at, track)?;
    (s.from, s.to) = axis.kept(s.from, s.to);
    (s.from < s.to).then_some(s)
}

/// The playhead to the next (or previous) of `marks`, and into view.
fn jump(tl: &mut TimelineView, axis: &Axis, marks: &[u64], next: bool, live: bool) {
    // Where each is on screen: both edges of a cut are the one seam in Edited.
    let at = |m: &u64| axis.to_axis(*m as f64);
    let p = at(&tl.playhead);
    let hidden = |m: u64| axis.edited && axis.hidden(m);
    let mut shown = marks.iter().filter(|m| !hidden(**m));
    let to = if next {
        shown.find(|m| at(m) > p)
    } else {
        shown.rfind(|m| at(m) < p)
    };
    if let Some(&m) = to {
        tl.playhead = m;
        tl.reveal(axis, m, live);
    }
}

// ---- drawing -------------------------------------------------------------------------------

/// The Zoom in tip: its key from the keymap, and Ctrl with the wheel.
fn zoom_in_tip(view: &StudioView) -> String {
    match keymap::hint(view, KeyAction::ViewZoomIn) {
        k if k.is_empty() => "Zoom in (Ctrl and the wheel)".to_owned(),
        k => format!("Zoom in ({k}, or Ctrl and the wheel)"),
    }
}

/// The cut time in view this frame, looked up once on the axis (binary search), so drawing never
/// walks every cut (ytelse.md F4).
struct Seen<'a> {
    /// Seams in view (Edited; empty in Original).
    seams: &'a [f64],
    /// Cuts in view (Original; empty in Edited).
    cuts: &'a [(u64, u64)],
}

impl<'a> Seen<'a> {
    fn of(axis: &'a Axis, tl: &TimelineView) -> Self {
        // A little past the edges, so a seam's handles at the edge still show.
        let pad = tl.spp * 8.0;
        let (a0, a1) = (tl.start - pad, tl.start + tl.window() + pad);
        Seen {
            seams: axis.seams_in(a0, a1),
            cuts: if axis.edited {
                &[]
            } else {
                axis.cuts_in(a0.max(0.0) as u64, a1.max(0.0).ceil() as u64)
            },
        }
    }
}

/// The geometry of one frame.
struct Frame {
    bar: Rect,
    tools: Rect,
    overview: Rect,
    ruler: Rect,
    tracks: Rect,
    scrollbar: Rect,
    header_w: f32,
}

/// Draws the tracks into their region body.
pub fn show(ui: &mut Ui, view: &mut StudioView, pal: &Palette, actions: &mut Vec<StudioAction>) {
    sync_take(view);
    let Some(take) = view.take.clone() else {
        let title = format!(
            "Press Record{} to start.",
            keymap::hint_paren(view, KeyAction::TransportRecord)
        );
        kit::empty_state(ui, pal, &title, "Everything is saved as you go.");
        return;
    };
    let now = ui.input(|i| i.time);
    // --- edit --- (playback moves the playhead; Ctrl+H; the history drawer keeps its wheel)
    super::edit::before(ui, view, now);
    sync_shuttle_keys(ui, view, actions);
    let compact = view.breakpoint == Some(Breakpoint::Compact);
    let body = ui.available_rect_before_wrap();
    ui.advance_cursor_after_rect(body);
    let f = frame(body, compact);
    view.timeline.rate = take.summary.rate.max(1);
    view.timeline.lane = Rect::from_x_y_ranges(
        f.ruler.left() + f.header_w..=f.ruler.right(),
        f.ruler.top()..=f.tracks.bottom(),
    );

    let live = live_here(view);
    let rec_head = head(view, now);
    let mut axis = axis_of(view, now);
    view.timeline.hold_place(&axis, live);
    follow(view, &axis, live, rec_head);

    bar(ui, view, pal, &take, &f, compact, live, &mut axis, actions);
    // The wheel belongs to what lies on top: a dialog or a menu over the tracks keeps it.
    if wheel_here(ui) {
        super::chapters::capture_wheel(ui, view);
        wheel(ui, view, &f, &axis, live);
    }
    overview(ui, view, pal, &take, &f, &axis, live);
    let seen = Seen::of(&axis, &view.timeline);
    ruler(ui, view, pal, &take, &f, &axis, &seen, rec_head, actions);
    tracks(ui, view, pal, &take, &f, &axis, &seen, actions);
    scrollbar(ui, view, pal, &f, &axis, live);
    lines_over(ui, view, pal, &f, &axis, rec_head);
    pointer_time(ui, view, pal, &f, &axis);
    ask_peaks(view, &take, &f, &axis, actions);
    // --- soundboard --- (the sounds played into the take, for the blocks on its track)
    if let Some(a) = view.soundboard_hits.ask(&take) {
        actions.push(a);
    }
    // --- edit --- (cut edges, the picked cut's menu, the history drawer)
    super::edit::over(ui, view, pal, &take, &axis, body, f.tracks, actions);
    // --- chapters --- (the chapters drawer over the right of the tracks, F6)
    super::chapters::drawer(ui, view, pal, &take, &axis, region_of(body), actions);
}

fn egui_key_of(k: nv_keys::Key) -> Option<Key> {
    use nv_keys::Key as N;
    Some(match k {
        N::A => Key::A,
        N::B => Key::B,
        N::C => Key::C,
        N::D => Key::D,
        N::E => Key::E,
        N::F => Key::F,
        N::G => Key::G,
        N::H => Key::H,
        N::I => Key::I,
        N::J => Key::J,
        N::K => Key::K,
        N::L => Key::L,
        N::M => Key::M,
        N::N => Key::N,
        N::O => Key::O,
        N::P => Key::P,
        N::Q => Key::Q,
        N::R => Key::R,
        N::S => Key::S,
        N::T => Key::T,
        N::U => Key::U,
        N::V => Key::V,
        N::W => Key::W,
        N::X => Key::X,
        N::Y => Key::Y,
        N::Z => Key::Z,
        N::Space => Key::Space,
        N::Left => Key::ArrowLeft,
        N::Right => Key::ArrowRight,
        N::Comma => Key::Comma,
        N::Period => Key::Period,
        _ => return None,
    })
}

fn plain_keys_for(view: &StudioView, action: nv_keys::Action, fallback: Key) -> Vec<Key> {
    let mut keys: Vec<Key> = view
        .keys
        .map
        .keys_for(action)
        .iter()
        .filter(|c| c.modifiers.is_empty())
        .filter_map(|c| egui_key_of(c.key))
        .collect();
    if keys.is_empty() {
        keys.push(fallback);
    }
    keys
}

/// Tracks whether the shuttle-stop key (K) is held for ±0.25× jog and stops jog when K or the
/// held jog key is released.
fn sync_shuttle_keys(ui: &Ui, view: &mut StudioView, actions: &mut Vec<StudioAction>) {
    let stop_keys = plain_keys_for(view, nv_keys::Action::NavShuttleStop, Key::K);
    let rev_keys = plain_keys_for(view, nv_keys::Action::NavShuttleReverse, Key::J);
    let fwd_keys = plain_keys_for(view, nv_keys::Action::NavShuttleForward, Key::L);
    let (k_down, j_down, l_down) = ui.input(|i| {
        (
            stop_keys.iter().any(|&k| i.key_down(k)),
            rev_keys.iter().copied().find(|&k| i.key_down(k)),
            fwd_keys.iter().copied().find(|&k| i.key_down(k)),
        )
    });
    view.timeline.shuttle_hold_stop = k_down;
    if !view.timeline.shuttle_jog {
        return;
    }
    if !k_down {
        view.timeline.shuttle_jog = false;
        view.timeline.shuttle_jog_key = None;
        actions.push(StudioAction::Timeline(TimelineCmd::Shuttle(0)));
        return;
    }
    if let Some(jk) = view.timeline.shuttle_jog_key {
        if !ui.input(|i| i.key_down(jk)) {
            view.timeline.shuttle_jog = false;
            view.timeline.shuttle_jog_key = None;
            actions.push(StudioAction::Timeline(TimelineCmd::Shuttle(0)));
        }
    } else if view.timeline.shuttle < 0 {
        view.timeline.shuttle_jog_key = j_down;
    } else if view.timeline.shuttle > 0 {
        view.timeline.shuttle_jog_key = l_down;
    }
}

/// The Tracks region card around its `body` (the drawers are placed in the card, `kit::drawer_rect`).
pub(super) fn region_of(body: Rect) -> Rect {
    Rect::from_min_max(
        pos2(
            body.left() - kit::PAD,
            body.top() - kit::PAD - kit::HEADER - space::SM,
        ),
        pos2(body.right() + kit::PAD, body.bottom() + kit::PAD),
    )
}

/// Where everything goes.
fn frame(body: Rect, compact: bool) -> Frame {
    let header_w = (if compact {
        TRACK_HEADER_COMPACT
    } else {
        TRACK_HEADER
    })
    .min(body.width() * 0.4);
    let row_h = kit::HEADER;
    let gap = 2.0;
    let bar = Rect::from_min_size(body.min, vec2(body.width(), row_h));
    let tools = Rect::from_min_size(
        pos2(body.left(), bar.bottom() + gap),
        vec2(body.width(), row_h),
    );
    let ov_h = if compact { 16.0 } else { 20.0 };
    let ruler_h = 36.0;
    let overview = Rect::from_min_size(
        pos2(body.left(), tools.bottom() + gap),
        vec2(body.width(), ov_h),
    );
    let ruler = Rect::from_min_size(
        pos2(body.left(), overview.bottom() + gap),
        vec2(body.width(), ruler_h),
    );
    let tracks = Rect::from_min_max(
        pos2(body.left(), ruler.bottom() + gap),
        pos2(
            body.right(),
            (body.bottom() - SCROLLBAR_H).max(ruler.bottom() + gap),
        ),
    );
    let scrollbar = Rect::from_min_size(tracks.left_bottom(), vec2(body.width(), SCROLLBAR_H));
    Frame {
        bar,
        tools,
        overview,
        ruler,
        tracks,
        scrollbar,
        header_w,
    }
}

/// Keeps the zoom and the view in bounds, and follows the recording head.
fn follow(view: &mut StudioView, axis: &Axis, live: bool, rec_head: Option<u64>) {
    let tl = &mut view.timeline;
    let len = axis.len();
    if live && !tl.live_was {
        // A take starts (or the open take is shown): 60 s across, following.
        tl.follow = true;
        tl.fitted = false;
        tl.spp = RECORD_WINDOW_SECS * f64::from(tl.rate) / tl.width();
    }
    tl.live_was = live;
    tl.clamp(len, live);
    if let (true, Some(h)) = (live && tl.follow, rec_head) {
        let a = axis.to_axis(h as f64);
        let at = tl.start + tl.window() * FOLLOW_AT;
        if a > at || a < tl.start {
            tl.start = a - tl.window() * FOLLOW_AT;
            tl.clamp(len, live);
        }
    }
}

/// The bar: name and length on the left, the view controls on the right.
#[allow(clippy::too_many_arguments)]
fn bar(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    f: &Frame,
    compact: bool,
    live: bool,
    axis: &mut Axis,
    actions: &mut Vec<StudioAction>,
) {
    let mut right = ui.new_child(
        UiBuilder::new()
            .id_salt("timeline-bar-right")
            .max_rect(f.bar)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right.spacing_mut().item_spacing.x = space::XS;
    let text = !compact && f.bar.width() > 1340.0;
    let len = axis.len();
    if kit::tool_button(&mut right, pal, Some(Icon::Fit), "Zoom to fit", text, None)
        .on_hover_text(format!(
            "The whole take across the width{}",
            keymap::hint_paren(view, KeyAction::ViewZoomFit)
        ))
        .clicked()
    {
        command(view, TimelineCmd::ZoomFit);
    }
    if kit::tool_button(&mut right, pal, Some(Icon::ZoomIn), "Zoom in", false, None)
        .on_hover_text(zoom_in_tip(view))
        .clicked()
    {
        command(view, TimelineCmd::ZoomIn);
    }
    if kit::tool_button(
        &mut right,
        pal,
        Some(Icon::ZoomOut),
        "Zoom out",
        false,
        None,
    )
    .on_hover_text(format!(
        "Zoom out{}",
        keymap::hint_paren(view, KeyAction::ViewZoomOut)
    ))
    .clicked()
    {
        command(view, TimelineCmd::ZoomOut);
    }
    if !compact
        && look::tool_button_tipped(
            &mut right,
            pal,
            Some(Icon::Magnifier),
            None,
            "Zoom to selection",
            None,
            view.selection.is_some(),
            kit::HEADER,
            Some(&format!(
                "{}{}",
                if view.selection.is_some() {
                    "The selection across the width"
                } else {
                    "Drag across the tracks to select first"
                },
                keymap::hint_paren(view, KeyAction::ViewZoomSelection)
            )),
        )
        .clicked()
    {
        command(view, TimelineCmd::ZoomSelection);
    }
    if !compact {
        kit::group_line(&mut right, pal);
        row_height_pair(&mut right, view, pal);
    }
    kit::group_line(&mut right, pal);
    let snap = view.timeline.snap;
    if kit::tool_button(
        &mut right,
        pal,
        Some(Icon::Magnet),
        "Snap",
        text,
        Some(snap),
    )
    .on_hover_text("Snap to markers, parts and cut edges, and to the quiet next to a cut. Hold Alt to drag freely.")
    .clicked()
    {
        view.timeline.snap = !snap;
    }
    right.add_space(space::XS);
    // Original or Edited: one control, as the export dialog has (F8).
    let mut sel = usize::from(view.timeline.edited);
    let seg = right
        .scope_builder(
            UiBuilder::new()
                .accessibility_role(Role::RadioGroup)
                .accessibility_label("Original or edited"),
            // Named apart from the export dialog's radio buttons of the same words.
            |ui| {
                widgets::segmented_wide_named(
                    ui,
                    pal,
                    &mut sel,
                    &["Original", "Edited"],
                    &["Original view", "Edited view"],
                    true,
                    0.0,
                )
            },
        )
        .inner
        .on_hover_text(
            "Original: the whole take, with the cut time hatched. \
             Edited: the cut time left out; each cut is a thin seam.",
        );
    if seg.changed() {
        set_edited(view, sel == 1, axis, live);
    }
    let used = right.min_rect().width();

    // Second row (`f.tools`): editing tools on the left, chapters and live enhancement on the right.
    let mut right_tools = ui.new_child(
        UiBuilder::new()
            .id_salt("timeline-tools-right")
            .max_rect(f.tools)
            .layout(Layout::right_to_left(Align::Center)),
    );
    right_tools.spacing_mut().item_spacing.x = space::XS;
    // Right to left: Listen enhanced | Chapters (F8), then Follow when it is wanted.
    let tl = &view.timeline;
    let show_follow = !tl.follow && (live || tl.shuttle != 0);
    // --- listen enhanced --- (live voice enhancement during playback, D17.37)
    let listen_on = view.listen_enhanced
        && view.shown_take().is_some()
        && view.listen_enhanced_take.as_deref() == view.shown_take();
    let listen_blocked = live || view.is_live() || view.take.is_none();
    let listen_text = !compact && !show_follow && f.tools.width() > 960.0;
    let listen_resp = right_tools
        .add_enabled_ui(!listen_blocked, |ui| {
            kit::tool_button(
                ui,
                pal,
                Some(Icon::Shine),
                "Listen enhanced",
                listen_text,
                Some(listen_on),
            )
        })
        .inner
        .on_hover_text(if live || view.is_live() {
            "Stop recording before listening with Enhance."
        } else {
            "Listen enhanced: audition voice enhancement live during playback without changing take files"
        });
    if listen_resp.clicked() {
        actions.push(StudioAction::ListenEnhanced(!listen_on));
    }
    kit::group_line(&mut right_tools, pal);
    // --- chapters --- (Chapters drawer toggle, Add chapter)
    super::chapters::bar_controls(&mut right_tools, view, pal, f.tools.width(), actions);
    if show_follow {
        kit::group_line(&mut right_tools, pal);
        if kit::tool_button(
            &mut right_tools,
            pal,
            Some(Icon::Follow),
            "Follow",
            true,
            Some(false),
        )
        .on_hover_text(format!(
            "Follow the recording again{}",
            keymap::hint_paren(view, KeyAction::ViewFollowPlayhead)
        ))
        .clicked()
        {
            command(view, TimelineCmd::Follow);
        }
    }
    kit::group_line(&mut right_tools, pal);
    let tools_used = right_tools.min_rect().width();
    let left_tools_rect = Rect::from_min_max(
        f.tools.min,
        pos2(
            (f.tools.right() - tools_used - space::SM).max(f.tools.left()),
            f.tools.bottom(),
        ),
    );
    let mut left_tools = ui.new_child(
        UiBuilder::new()
            .id_salt("timeline-tools-left")
            .max_rect(left_tools_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left_tools.set_clip_rect(left_tools_rect.intersect(ui.clip_rect()));
    left_tools.spacing_mut().item_spacing.x = space::XS;
    // --- edit --- (Play, Cut, Cut before/after playhead, Split, Undo, Redo, History)
    super::edit::tools(&mut left_tools, view, pal, f.tools.width(), actions);

    // The name, the length, the selection and the note, in what is left (labels, so a screen
    // reader hears them too).
    let left_rect = Rect::from_min_max(
        f.bar.min,
        pos2(
            (f.bar.right() - used - space::SM).max(f.bar.left()),
            f.bar.bottom(),
        ),
    );
    let mut left = ui.new_child(
        UiBuilder::new()
            .id_salt("timeline-bar-left")
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left.set_clip_rect(left_rect.intersect(ui.clip_rect()));
    left.spacing_mut().item_spacing.x = space::SM;
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let rate = f64::from(take.summary.rate.max(1));
    let time_text = look_pro::duration(len as f64 / rate);
    let time_w = left
        .painter()
        .layout_no_wrap(time_text.clone(), small.clone(), pal.text_dim)
        .size()
        .x;
    let note_w = super::edit::note_width(&left, view, pal);
    let name_max_w = (left_rect.width() - time_w - space::SM - note_w).max(24.0);
    take_menu(&mut left, view, pal, take, name_max_w, actions);
    left.label(
        RichText::new(time_text)
            .font(small.clone())
            .color(pal.text_dim),
    );
    if let Some(s) = view.selection.as_ref().filter(|_| !view.edit.refused()) {
        left.add_space(space::XS);
        // What is heard of it, in the view's own time, to the millisecond (F13).
        let at = |raw: u64| look_pro::precise(axis.to_axis(raw as f64) / rate);
        let heard = look_pro::precise(axis.frames(s.from, s.to) as f64 / rate);
        left.add(
            Label::new(
                RichText::new(format!(
                    "Selected {heard} ({}\u{2013}{})",
                    at(s.from),
                    at(s.to),
                ))
                .font(small.clone())
                .color(pal.text),
            )
            .truncate(),
        );
    }
    let has_listen_warn = view
        .listen_enhanced_warning
        .as_deref()
        .filter(|_| listen_on)
        .is_some();
    if let Some(warn) = view
        .listen_enhanced_warning
        .as_deref()
        .filter(|_| listen_on)
    {
        left.add_space(space::XS);
        left.label(
            RichText::new("Playing original")
                .font(small.clone())
                .color(pal.warning),
        )
        .on_hover_text(warn);
    }
    if let Some(note) = view.timeline.note {
        left.add_space(space::XS);
        left.label(RichText::new(note).font(small.clone()).color(pal.text_dim));
    }
    // --- edit --- (why editing is off, what was cut or undone)
    super::edit::note(&mut left, view, pal, actions);
    if view.selection.is_none()
        && !has_listen_warn
        && view.timeline.note.is_none()
        && view.edit.note.is_none()
        && super::edit::blocked(view).is_none()
    {
        left.add_space(space::XS);
        left.add(
            Label::new(
                RichText::new("Drag across the tracks to select. Delete cuts it.")
                    .font(small)
                    .color(pal.text_dim),
            )
            .truncate(),
        );
    }
}

/// The take's name as a menu (F8, F9; night decision 16): Takes…, Continue this take and
/// Delete take… (still one click away, D39). Renaming a take needs the service first.
fn take_menu(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    max_w: f32,
    actions: &mut Vec<StudioAction>,
) {
    let name = take.summary.name.as_str();
    let font = look_pro::font(ui.ctx(), Weight::SemiBold, size::TITLE);
    const CHEVRON: f32 = 14.0;
    let pad = space::SM;
    let mut job = eframe::egui::text::LayoutJob::simple_singleline(name.to_owned(), font, pal.text);
    job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(
        (max_w - CHEVRON - 2.0 * pad).max(24.0),
    );
    let galley = ui.painter().layout_job(job);
    let w = galley.size().x + CHEVRON + 2.0 * pad;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, kit::HEADER), Sense::click());
    let id = eframe::egui::Popup::default_response_id(&resp);
    let open = eframe::egui::Popup::is_id_open(ui.ctx(), id);
    if ui.is_rect_visible(rect) {
        if resp.hovered() || open {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(RADIUS_SM), pal.hover);
        }
        let text_at = pos2(rect.left() + pad, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(text_at, galley, pal.text);
        let c = pos2(rect.right() - pad - CHEVRON / 2.0, rect.center().y);
        ui.painter().add(Shape::convex_polygon(
            vec![
                c + vec2(-4.0, -2.0),
                c + vec2(4.0, -2.0),
                c + vec2(0.0, 3.0),
            ],
            if resp.hovered() || open {
                pal.text
            } else {
                pal.text_dim
            },
            Stroke::NONE,
        ));
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{name}, take menu")));
    let resp = resp.on_hover_text("Takes, Rename, Continue this take, Delete take");
    let stopped = !view.is_live() && !live_here(view);
    let summary = take.summary.clone();
    let edited = !take.edits.cuts.is_empty()
        || view
            .takes
            .iter()
            .find(|t| t.id == summary.id)
            .is_some_and(|t| t.has_edits);
    eframe::egui::Popup::menu(&resp).show(|ui| {
        ui.set_min_width(200.0);
        let takes_open = view.sheet == Some(super::Sheet::Takes);
        if kit::tool_button(ui, pal, None, "Takes\u{2026}", true, Some(takes_open))
            .on_hover_text("Browse, open and manage saved takes")
            .clicked()
        {
            view.sheet = if takes_open {
                None
            } else {
                Some(super::Sheet::Takes)
            };
            ui.close();
        }
        let r = ui
            .add_enabled_ui(stopped, |ui| {
                kit::tool_button(
                    ui,
                    pal,
                    Some(Icon::Record),
                    "Continue this take",
                    true,
                    None,
                )
            })
            .inner;
        let r = if stopped {
            r.on_hover_text(if edited {
                "Record more at the end of this take. It has edits; they stay as they are."
            } else {
                "Record more at the end of this take, as one file with a pause mark"
            })
        } else {
            r.on_disabled_hover_text("Stop the recording first.")
        };
        if r.clicked() {
            actions.push(StudioAction::ContinueTake {
                take: summary.id.clone(),
                allow_edited: edited,
            });
            ui.close();
        }
        let r = ui
            .add_enabled_ui(stopped, |ui| {
                kit::tool_button(ui, pal, None, "Rename\u{2026}", true, None)
            })
            .inner;
        let r = if stopped {
            r.on_hover_text("Give this take a new name; its folder and files stay as they are")
        } else {
            r.on_disabled_hover_text("Stop the recording first.")
        };
        if r.clicked() {
            view.takes_ui.open_rename(&summary);
            ui.close();
        }
        ui.separator();
        if kit::tool_button(
            ui,
            pal,
            Some(Icon::Delete),
            "Delete take\u{2026}",
            true,
            None,
        )
        .on_hover_text("Move this take to Trash; it can be undone for a while")
        .clicked()
        {
            view.takes_ui.open_confirm(&summary);
            ui.close();
        }
    });
}

/// The track height as one pair of icons (F8): ⇕ with − and +, the height in the tips.
fn row_height_pair(ui: &mut Ui, view: &mut StudioView, pal: &Palette) {
    let row_h = row_height_of(view);
    let range = format!("{row_h:.0} px, range {TRACK_ROW_MIN:.0}\u{2013}{TRACK_ROW_MAX:.0} px");
    let taller_tip = format!("Taller tracks ({range})");
    if look::tool_button_tipped(
        ui,
        pal,
        None,
        Some("+"),
        "Taller tracks",
        None,
        row_h < TRACK_ROW_MAX - 0.5,
        kit::HEADER,
        Some(&taller_tip),
    )
    .clicked()
    {
        view.timeline.row_height = (row_h + TRACK_ROW_STEP).min(TRACK_ROW_MAX);
        view.prefs_dirty = true;
    }
    let shorter_tip = format!("Shorter tracks ({range})");
    if look::tool_button_tipped(
        ui,
        pal,
        None,
        Some("\u{2212}"),
        "Shorter tracks",
        None,
        row_h > TRACK_ROW_MIN + 0.5,
        kit::HEADER,
        Some(&shorter_tip),
    )
    .clicked()
    {
        view.timeline.row_height = (row_h - TRACK_ROW_STEP).max(TRACK_ROW_MIN);
        view.prefs_dirty = true;
    }
    // A small ⇕ that says what the pair is about (drawn: not every font has the arrow).
    let (r, resp) = ui.allocate_exact_size(vec2(12.0, kit::HEADER), Sense::hover());
    if ui.is_rect_visible(r) {
        let c = r.center();
        let stroke = Stroke::new(1.25, pal.text_dim);
        let p = ui.painter();
        p.line_segment([c + vec2(0.0, -6.0), c + vec2(0.0, 6.0)], stroke);
        for dir in [-1.0, 1.0] {
            let tip = c + vec2(0.0, 6.0 * dir);
            p.line_segment([tip, tip + vec2(-3.0, -3.0 * dir)], stroke);
            p.line_segment([tip, tip + vec2(3.0, -3.0 * dir)], stroke);
        }
    }
    resp.on_hover_text("Track height");
}

/// Switches Original and Edited, keeping the middle of the view where it was.
fn set_edited(view: &mut StudioView, edited: bool, axis: &mut Axis, live: bool) {
    let tl = &mut view.timeline;
    if tl.edited == edited {
        return;
    }
    let mid = axis.to_raw(tl.start + tl.window() * 0.5);
    tl.edited = edited;
    axis.edited = edited;
    tl.start = axis.to_axis(mid) - tl.window() * 0.5;
    tl.clamp(axis.len(), live);
    tl.axis = axis.clone();
}

/// Nothing lies over this layer at the pointer.
pub(super) fn wheel_here(ui: &Ui) -> bool {
    let at = ui.input(|i| i.pointer.hover_pos());
    at.is_some_and(|p| ui.ctx().layer_id_at(p).is_none_or(|l| l == ui.layer_id()))
}

/// The wheel and pinch over the timeline: Ctrl zooms around the pointer, Shift scrolls in time,
/// the plain wheel scrolls the tracks when they overflow and in time otherwise. The events are
/// taken, so nothing else scrolls with them.
fn wheel(ui: &mut Ui, view: &mut StudioView, f: &Frame, axis: &Axis, live: bool) {
    let body = f.bar.union(f.scrollbar);
    let Some(p) = ui.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    if !body.contains(p) || !ui.is_rect_visible(body) {
        return;
    }
    let line = ui.ctx().options(|o| o.input_options.line_scroll_speed);
    let mut evs = Vec::new();
    ui.input_mut(|i| {
        i.events.retain(|e| match e {
            Event::MouseWheel { .. } | Event::Zoom(_) => {
                evs.push(e.clone());
                false
            }
            _ => true,
        });
    });
    let len = axis.len();
    let overflow = tracks_overflow(view, f);
    let tl = &mut view.timeline;
    for e in evs {
        match e {
            Event::Zoom(factor) => tl.zoom_wheel(f64::from(factor), p.x, len, live),
            Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } => {
                let (d, steps) = match unit {
                    MouseWheelUnit::Point => (delta, (delta.x + delta.y) / POINTS_PER_ZOOM_STEP),
                    MouseWheelUnit::Line => (delta * line, delta.x + delta.y),
                    MouseWheelUnit::Page => (
                        delta * vec2(tl.lane.width(), f.tracks.height()),
                        (delta.x + delta.y) * 4.0,
                    ),
                };
                if modifiers.command || modifiers.ctrl {
                    tl.zoom_wheel(WHEEL_ZOOM.powf(f64::from(steps)), p.x, len, live);
                } else if modifiers.shift {
                    tl.scroll_by(d.x + d.y, len, live);
                } else {
                    tl.scroll_by(d.x, len, live);
                    if d.y != 0.0 {
                        if overflow > 0.0 && f.tracks.contains(p) {
                            tl.scroll_y = (tl.scroll_y - d.y).clamp(0.0, overflow);
                            tl.scroll_y_sync = true;
                        } else {
                            tl.scroll_by(d.y, len, live);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The tracks shown, in order (one when a track is shown alone).
fn shown_tracks(view: &StudioView, take: &StudioTakeDetail) -> Vec<String> {
    let all: Vec<String> = take.summary.tracks.iter().map(|t| t.name.clone()).collect();
    match &view.timeline.alone {
        Some(a) if all.contains(a) => vec![a.clone()],
        _ => all,
    }
}

/// How far the tracks reach past the bottom of their area, in points (0 when they fit).
fn tracks_overflow(view: &StudioView, f: &Frame) -> f32 {
    let Some(take) = view.take.as_ref() else {
        return 0.0;
    };
    let content: f32 = track_heights(view, take, f.tracks.height())
        .iter()
        .map(|(_, h)| h + CARD_GAP)
        .sum();
    (content - CARD_GAP - f.tracks.height()).max(0.0)
}

/// The height of each shown track: the one shown alone fills the region; tracks the person sized
/// keep their height; the others use the fixed row height zoom (without stretching to fill).
fn track_heights(view: &StudioView, take: &StudioTakeDetail, area_h: f32) -> Vec<(String, f32)> {
    let names = shown_tracks(view, take);
    let tl = &view.timeline;
    if tl.alone.is_some() && names.len() == 1 {
        return names
            .into_iter()
            .map(|n| (n, area_h.max(TRACK_MIN_H)))
            .collect();
    }
    let default = row_height_of(view);
    names
        .into_iter()
        .map(|n| {
            let h = tl.height_set(&n).unwrap_or(default);
            (n, h)
        })
        .collect()
}

/// The overview of the whole take: the mix's waveform, the view as a frame, the playhead.
fn overview(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    f: &Frame,
    axis: &Axis,
    live: bool,
) {
    let lane = Rect::from_x_y_ranges(
        f.overview.left() + f.header_w..=f.overview.right(),
        f.overview.y_range(),
    );
    let len = axis.len().max(1) as f64;
    let per_x = len / f64::from(lane.width().max(1.0));
    let to_x = |a: f64| lane.left() + (a / per_x) as f32;
    let at_x = |x: f32| f64::from(x - lane.left()) * per_x;
    let id = ui.scope_id().with("timeline-overview");
    let resp = ui.interact(lane, id, Sense::click_and_drag());
    let tl = &mut view.timeline;
    let w = tl.window();
    if let Some(p) = resp.interact_pointer_pos() {
        let t = at_x(p.x);
        if resp.drag_started() {
            // Held where the press was, not where the drag was noticed.
            let o = ui
                .input(|i| i.pointer.press_origin())
                .map_or(t, |o| at_x(o.x));
            let inside = o >= tl.start && o <= tl.start + w;
            tl.grab = Some(if inside { o - tl.start } else { w * 0.5 });
        }
        if resp.dragged()
            && let Some(g) = tl.grab
        {
            tl.start = t - g;
            tl.follow = false;
            tl.fitted = false;
            tl.clamp(axis.len(), live);
        }
        if resp.clicked() && !(t >= tl.start && t <= tl.start + w) {
            tl.start = t - w * 0.5;
            tl.follow = false;
            tl.clamp(axis.len(), live);
        }
    }
    if resp.drag_stopped() {
        tl.grab = None;
    }
    if resp.double_clicked() {
        tl.fitted = true;
        tl.clamp(axis.len(), live);
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            );
        });
        let (l, r) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(Modifiers::NONE, Key::ArrowRight),
            )
        });
        let page = tl.lane.width() * 0.9;
        if l {
            tl.scroll_by(page, axis.len(), live);
        }
        if r {
            tl.scroll_by(-page, axis.len(), live);
        }
    }
    let rate = f64::from(tl.rate);
    let (a, b) = (tl.start / rate, (tl.start + tl.window()) / rate);
    let total_secs = (axis.len() as f64 / rate).max(0.0);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ScrollBar, true, "Overview");
        info.value = Some(a);
        info.current_text_value = Some(format!(
            "{} to {}",
            look_pro::duration(a),
            look_pro::duration(b)
        ));
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(total_secs);
    });

    if !ui.is_rect_visible(f.overview) {
        return;
    }
    let p = ui.painter_at(f.overview);
    p.text(
        pos2(f.overview.left(), f.overview.center().y),
        Align2::LEFT_CENTER,
        "Whole take",
        look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION),
        pal.text_faint,
    );
    let r = CornerRadius::same(RADIUS_SM / 2);
    p.rect_filled(lane, r, pal.well);
    // The mix, or the first track.
    let track = take
        .summary
        .tracks
        .iter()
        .find(|t| t.name == "Mix")
        .or(take.summary.tracks.first());
    if let Some(track) = track {
        let n = lane.width().ceil().max(1.0) as usize;
        let src = Source {
            take: &take.summary.id,
            track: &track.name,
            level: waveform::level_for(per_x),
            shift: 0,
        };
        let cols = waveform::columns(&tl.cache, &src, axis, 0.0, per_x, n);
        let ink = Ink {
            peak: pal.text_faint,
            rms: Some(pal.text_dim),
        };
        p.add(Shape::mesh(waveform::column_mesh(
            &cols,
            lane.shrink2(vec2(0.0, 2.0)),
            lane.left(),
            1.0,
            ink,
        )));
        if tl.cache.building(&take.summary.id, &track.name)
            && let Some(gap) = widest_gap(&cols, (0.0, per_x), axis.len(), lane)
        {
            building_note(&p, pal, gap, lane);
        }
    }
    if !axis.edited {
        // Many cuts share a point at this scale: each point is filled once.
        let mut filled = f32::NEG_INFINITY;
        for &(c0, c1) in axis.cuts_in(0, axis.len()) {
            let (x0, x1) = (to_x(c0 as f64), to_x(c1 as f64).max(to_x(c0 as f64) + 1.0));
            if x1 <= filled {
                continue;
            }
            let cr = Rect::from_x_y_ranges(x0.max(filled)..=x1, lane.y_range());
            p.rect_filled(cr, 0.0, pal.card.gamma_multiply(0.7));
            filled = x1;
        }
    }
    for m in &take.markers {
        let x = to_x(axis.to_axis(m.frame as f64));
        p.vline(
            x,
            lane.bottom() - 4.0..=lane.bottom(),
            Stroke::new(1.0, marker_colour(m.kind, pal)),
        );
    }
    let frame_rect = Rect::from_x_y_ranges(
        to_x(tl.start)..=to_x(tl.start + tl.window()).max(to_x(tl.start) + 3.0),
        lane.y_range(),
    );
    p.rect_filled(frame_rect, r, pal.hover.gamma_multiply(0.45));
    let whole = tl.last_start(axis.len(), live) <= 0.0;
    let edge = match (resp.hovered() || resp.dragged(), whole) {
        (true, _) => pal.text,
        (false, false) => pal.text_dim,
        (false, true) => pal.hairline,
    };
    p.rect_stroke(
        frame_rect,
        r,
        Stroke::new(1.0, edge),
        eframe::egui::StrokeKind::Inside,
    );
    let px = to_x(axis.to_axis(tl.playhead as f64));
    p.vline(px, lane.y_range(), Stroke::new(1.0, pal.text));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(if resp.dragged() {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Grab
        });
    }
    widgets::focus_ring(ui, pal, lane, RADIUS_SM / 2, &resp);
    resp.on_hover_text("The whole take. Drag the frame to move along it, or click to jump there.");
}

/// The scrollbar under the tracks: the same view as the overview's frame, where people look for it.
/// Zoomed all the way out the thumb fills it.
fn scrollbar(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    f: &Frame,
    axis: &Axis,
    live: bool,
) {
    let tl = &mut view.timeline;
    let lane = Rect::from_x_y_ranges(tl.lane.x_range(), f.scrollbar.y_range());
    let last = tl.last_start(axis.len(), live);
    let part = tl.window() / (last + tl.window()).max(1.0);
    let thumb_w = (lane.width() * part as f32).clamp(SCROLLBAR_MIN.min(lane.width()), lane.width());
    let travel = if last > 0.0 {
        lane.width() - thumb_w
    } else {
        0.0
    };
    let left_of = |start: f64| {
        let along = if last > 0.0 { start / last } else { 0.0 };
        lane.left() + travel * along as f32
    };
    let id = ui.scope_id().with("timeline-scrollbar");
    let resp = ui.interact(lane, id, Sense::click_and_drag());
    if let Some(p) = resp.interact_pointer_pos()
        && travel > 0.0
    {
        // A press beside the thumb brings its middle there.
        let held = |x: f32| {
            let in_thumb = x - left_of(tl.start);
            if (0.0..=thumb_w).contains(&in_thumb) {
                in_thumb
            } else {
                thumb_w * 0.5
            }
        };
        if resp.drag_started() {
            let o = ui.input(|i| i.pointer.press_origin());
            tl.bar_grab = Some(held(o.map_or(p.x, |o| o.x)));
        }
        let grab = match tl.bar_grab {
            Some(g) if resp.dragged() => Some(g),
            _ if resp.clicked() => Some(held(p.x)),
            _ => None,
        };
        if let Some(g) = grab {
            tl.start = f64::from((p.x - g - lane.left()) / travel) * last;
            tl.follow = false;
            tl.clamp(axis.len(), live);
        }
    }
    if resp.drag_stopped() {
        tl.bar_grab = None;
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            let arrows = EventFilter {
                horizontal_arrows: true,
                ..Default::default()
            };
            m.set_focus_lock_filter(resp.id, arrows);
        });
        let (l, r) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(Modifiers::NONE, Key::ArrowRight),
            )
        });
        let by = f32::from(l) - f32::from(r);
        tl.scroll_by(by * lane.width() * 0.1, axis.len(), live);
    }
    let rate = f64::from(tl.rate);
    let (a, b) = (tl.start / rate, (tl.start + tl.window()) / rate);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ScrollBar, true, "Scroll the timeline");
        info.value = Some(a);
        info.current_text_value = Some(format!(
            "{} to {}",
            look_pro::duration(a),
            look_pro::duration(b)
        ));
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(last / rate);
    });
    if !ui.is_rect_visible(lane) {
        return;
    }
    let r = CornerRadius::same((SCROLLBAR_THUMB * 0.5) as u8);
    let row = Rect::from_center_size(lane.center(), vec2(lane.width(), SCROLLBAR_THUMB));
    ui.painter().rect_filled(row, r, pal.well);
    let thumb = Rect::from_min_size(
        pos2(left_of(tl.start), row.top()),
        vec2(thumb_w, SCROLLBAR_THUMB),
    );
    // Easy to find when there is somewhere to go, and quiet when there is not.
    let colour = if travel <= 0.0 {
        look::color(pal.scrollbar_style().thumb_rest)
    } else if resp.hovered() || resp.dragged() {
        pal.text
    } else {
        pal.text_dim
    };
    ui.painter().rect_filled(thumb, r, colour);
    widgets::focus_ring(ui, pal, row, RADIUS_SM / 2, &resp);
    if travel <= 0.0 {
        resp.on_hover_text("The whole take is in view. Zoom in with Ctrl and the wheel.");
    }
}

/// The colour of a marker of `kind`.
fn marker_colour(kind: StudioMarkerKind, pal: &Palette) -> Color32 {
    match kind {
        StudioMarkerKind::User => pal.text_dim,
        StudioMarkerKind::Mistake => pal.warning,
        StudioMarkerKind::TxDropped | StudioMarkerKind::Dropout => pal.danger,
        StudioMarkerKind::TxBack => pal.success,
        StudioMarkerKind::Pause => pal.text_faint,
        // The soundboard's sounds stand out from your own marks (soundboard.md F4): the accent,
        // as a playing pad has on the Soundboard tab.
        StudioMarkerKind::Soundboard => pal.accent,
        // A split point cuts through every track, so it is drawn as strongly as the text.
        StudioMarkerKind::Split => pal.text,
    }
}

/// The raw frame under `x`, snapped to a landmark within [`SNAP_PX`] when Snap is on and Alt is
/// not held. The playhead is a landmark too unless it is what moves (`playhead` false).
/// (`pub(super)` for the chapters in `chapters.rs`.)
pub(super) fn raw_at(
    ui: &Ui,
    view: &StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    x: f32,
    playhead: bool,
) -> u64 {
    landmark_at(ui, view, take, axis, x, playhead).unwrap_or_else(|| frame_under(view, axis, x))
}

fn frame_under(view: &StudioView, axis: &Axis, x: f32) -> u64 {
    axis.frame_at(view.timeline.axis_at(x))
}

/// Snap is on and not held off with Alt.
fn snapping(ui: &Ui, view: &StudioView) -> bool {
    view.timeline.snap && !ui.input(|i| i.modifiers.alt)
}

/// The landmark nearest `x` within reach, when snapping. The playhead is one too, unless it is
/// what moves (`playhead` false).
fn landmark_at(
    ui: &Ui,
    view: &StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    x: f32,
    playhead: bool,
) -> Option<u64> {
    if !snapping(ui, view) {
        return None;
    }
    let tl = &view.timeline;
    let mut best: Option<(f32, u64)> = None;
    for m in landmarks(take)
        .into_iter()
        .chain(playhead.then_some(tl.playhead))
    {
        let d = (tl.x_of(axis.to_axis(m as f64)) - x).abs();
        if d <= SNAP_PX && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, m));
        }
    }
    // In Edited what lies in a cut is at its seam: the frame heard there.
    best.map(|(_, m)| {
        if axis.edited {
            axis.frame_at(axis.to_axis(m as f64))
        } else {
            m
        }
    })
}

/// [`raw_at`] for the end of a selection or the edge of a cut: with Snap on and no landmark near,
/// the quietest spot right next to it (the waveform on screen knows), so a cut falls between
/// words. `track`: the one track it is for. Alt holds it free.
/// (`pub(super)` for the cut edges in `edit.rs`.)
pub(super) fn edge_at(
    ui: &Ui,
    view: &StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    x: f32,
    track: Option<&str>,
) -> u64 {
    if let Some(m) = landmark_at(ui, view, take, axis, x, true) {
        return m;
    }
    let a = view.timeline.axis_at(x).clamp(0.0, axis.len() as f64);
    snapping(ui, view)
        .then(|| quiet_at(view, take, axis, a, track))
        .flatten()
        .map_or_else(|| frame_under(view, axis, x), |q| axis.frame_at(q))
}

/// The quiet spot next to axis position `a`, if there is one worth moving to.
fn quiet_at(
    view: &StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    a: f64,
    track: Option<&str>,
) -> Option<f64> {
    let tl = &view.timeline;
    let ms = f64::from(tl.rate) / 1000.0;
    let reach = (f64::from(SNAP_PX) * tl.spp).min(QUIET_REACH_MS * ms);
    let win = (QUIET_WINDOW_MS * ms).max(2.0 * tl.spp);
    let sources: Vec<Source> = tl
        .drawn
        .iter()
        .filter(|d| track.is_none_or(|t| t == d.track))
        .map(|d| Source {
            take: &take.summary.id,
            track: &d.track,
            level: waveform::level_for(tl.spp),
            shift: shift_of(take, &d.track),
        })
        .collect();
    waveform::quiet_near(&tl.cache, &sources, axis, a, reach, win)
}

/// How far `track` is nudged, in samples.
fn shift_of(take: &StudioTakeDetail, track: &str) -> i64 {
    take.edits
        .shifts
        .iter()
        .find(|s| s.track == track)
        .map_or(0, |s| s.samples)
}

/// The ruler: parts on top, ticks and labels, marker flags; click moves the playhead, drag
/// scrubs audio in 40 ms varispeed slices.
#[allow(clippy::too_many_arguments)]
fn ruler(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    f: &Frame,
    axis: &Axis,
    seen: &Seen,
    rec_head: Option<u64>,
    actions: &mut Vec<StudioAction>,
) {
    let lane = Rect::from_x_y_ranges(view.timeline.lane.x_range(), f.ruler.y_range());
    let band = super::chapters::ruler_bands(ui, view, pal, take, lane, axis, actions);
    let ticks_lane = Rect::from_x_y_ranges(lane.x_range(), band.bottom()..=lane.bottom());
    let id = ui.scope_id().with("timeline-ruler");
    let resp = ui.interact(ticks_lane, id, Sense::click_and_drag());
    let now = ui.input(|i| i.time);
    if resp.drag_started() {
        let start_raw =
            ui.input(|i| i.pointer.press_origin())
                .map_or(view.timeline.playhead, |o| {
                    raw_at(
                        ui,
                        view,
                        take,
                        axis,
                        o.x.clamp(lane.left(), lane.right()),
                        false,
                    )
                });
        let start_edited = to_edited_frame(take, axis.total_raw, start_raw);
        view.timeline.scrub = Some(ScrubState {
            last_frame: start_edited,
            last_at: now,
            sent_frame: None,
            sent_at: now - SCRUB_INTERVAL,
            active: false,
        });
    }
    if (resp.clicked() || resp.dragged())
        && let Some(p) = resp.interact_pointer_pos()
    {
        let raw = raw_at(
            ui,
            view,
            take,
            axis,
            p.x.clamp(lane.left(), lane.right()),
            false,
        );
        view.timeline.playhead = raw;
        view.timeline.note = None;
        view.timeline.shuttle = 0;
        view.timeline.shuttle_jog = false;
        view.timeline.shuttle_jog_key = None;
        if resp.clicked() && view.edit.play.is_some() {
            actions.push(StudioAction::EditCmd(EditCmd::Stop));
        }
        if resp.dragged() {
            // Near an end the view goes on, faster the closer (and beyond) the pointer is.
            let past = (p.x - (lane.right() - EDGE_PX)).max(0.0)
                - ((lane.left() + EDGE_PX) - p.x).max(0.0);
            if past != 0.0 {
                let dt = ui.input(|i| i.stable_dt).min(0.1);
                let speed = (past / EDGE_PX).clamp(-1.0, 1.0) * EDGE_SPEED * lane.width();
                let before = view.timeline.start;
                let live = live_here(view);
                view.timeline.scroll_by(-speed * dt, axis.len(), live);
                if view.timeline.start != before {
                    ui.ctx().request_repaint();
                }
            }
            let edited_frame = to_edited_frame(take, axis.total_raw, raw);
            let rate = f64::from(view.timeline.rate.max(1));
            if let Some(sc) = view.timeline.scrub.as_mut() {
                let due = sc.sent_frame.is_none() || now - sc.sent_at >= SCRUB_INTERVAL;
                let moved = Some(edited_frame) != sc.sent_frame && edited_frame != sc.last_frame;
                if due && moved {
                    let dt = (now - sc.last_at).max(1.0 / 60.0);
                    let df = edited_frame as f64 - sc.last_frame as f64;
                    let raw_speed = df / (dt * rate);
                    let speed =
                        (raw_speed.signum() * raw_speed.abs().clamp(MIN_SCRUB_SPEED, 4.0)) as f32;
                    sc.sent_frame = Some(edited_frame);
                    sc.sent_at = now;
                    sc.active = true;
                    actions.push(StudioAction::Scrub {
                        frame: edited_frame,
                        speed,
                    });
                }
                if edited_frame != sc.last_frame {
                    sc.last_frame = edited_frame;
                    sc.last_at = now;
                }
            }
        }
    }
    if resp.drag_stopped()
        && let Some(sc) = view.timeline.scrub.take()
        && sc.active
    {
        actions.push(StudioAction::EditCmd(EditCmd::Stop));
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
        let (l, r, sl, sr) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(Modifiers::NONE, Key::ArrowRight),
                i.consume_key(Modifiers::SHIFT, Key::ArrowLeft),
                i.consume_key(Modifiers::SHIFT, Key::ArrowRight),
            )
        });
        if l {
            command(view, TimelineCmd::MovePlayhead(-1000));
        }
        if r {
            command(view, TimelineCmd::MovePlayhead(1000));
        }
        if sl {
            command(view, TimelineCmd::MovePlayhead(-10_000));
        }
        if sr {
            command(view, TimelineCmd::MovePlayhead(10_000));
        }
    }
    let tl = &view.timeline;
    let rate = f64::from(tl.rate);
    let ph = axis.to_axis(tl.playhead as f64) / rate;
    let total_secs = (axis.len() as f64 / rate).max(0.0);
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Slider, true, "Playhead");
        info.value = Some(ph);
        info.current_text_value = Some(look_pro::format_time(ph, 3));
        info
    });
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(total_secs);
    });
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if !ui.is_rect_visible(f.ruler) {
        return;
    }

    // The playhead's time in the header column, with a quiet "Playhead" over it so it is not
    // taken for the take's length (F13): the clock, to the millisecond when zoomed in close.
    let p = ui.painter_at(f.ruler);
    let readout = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);
    let caption_font = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);
    p.text(
        pos2(f.ruler.left(), f.ruler.top() + 7.0),
        Align2::LEFT_CENTER,
        "Playhead",
        caption_font,
        pal.text_faint,
    );
    let shown = if tl.window() / rate < 10.0 {
        look_pro::precise(ph)
    } else {
        look_pro::clock(ph)
    };
    look_pro::paint_tabular(
        &p,
        pos2(f.ruler.left(), f.ruler.top() + 23.0),
        Align::Min,
        &shown,
        &readout,
        pal.text,
    );
    let p = ui.painter_at(lane);
    p.hline(
        lane.x_range(),
        lane.bottom() - 0.5,
        Stroke::new(1.0, pal.hairline),
    );
    let caption = look_pro::font(ui.ctx(), Weight::Regular, size::CAPTION);

    // Ticks.
    let pps = rate / tl.spp;
    let (major, minor) = tick_steps(pps);
    let (t0, t1) = (tl.start / rate, (tl.start + tl.window()) / rate);
    let bottom = lane.bottom();
    let first = (t0 / minor).floor() as i64;
    let last = (t1 / minor).ceil() as i64;
    let ratio = (major / minor).round() as i64;
    for k in first..=last {
        let t = k as f64 * minor;
        let x = tl.x_of(t * rate);
        if x < lane.left() - 1.0 || x > lane.right() + 1.0 {
            continue;
        }
        let is_major = ratio > 0 && k.rem_euclid(ratio) == 0;
        let h = if is_major { 7.0 } else { 3.0 };
        let colour = if is_major {
            pal.text_faint
        } else {
            pal.hairline
        };
        p.vline(
            x.round() + 0.5,
            bottom - h..=bottom,
            Stroke::new(1.0, colour),
        );
        if is_major {
            let text = tick_label(t, major);
            let label_w = look_pro::tabular_width(ui.ctx(), &caption, &text);
            let label_y = (bottom - 14.0).max(band.bottom() + 7.5);
            if x + 3.0 + label_w <= lane.right() {
                look_pro::paint_tabular(
                    &p,
                    pos2(x + 3.0, label_y),
                    Align::Min,
                    &text,
                    &caption,
                    pal.text_dim,
                );
            }
        }
    }

    // Selection on the ruler.
    if let Some(s) = &view.selection {
        let (x0, x1) = (
            tl.x_of(axis.to_axis(s.from as f64)),
            tl.x_of(axis.to_axis(s.to as f64)),
        );
        let r = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), bottom - 4.0..=bottom);
        p.rect_filled(r, 0.0, pal.accent.gamma_multiply(0.6));
    }

    // Markers as flags at the bottom (hidden inside a cut in Edited).
    for m in &take.markers {
        if axis.edited && axis.hidden(m.frame) {
            continue;
        }
        let x = tl.x_of(axis.to_axis(m.frame as f64));
        if !lane.x_range().contains(x) {
            continue;
        }
        let y = bottom - 1.0;
        if m.kind == StudioMarkerKind::Split {
            p.vline(
                x,
                band.bottom()..=bottom,
                Stroke::new(2.0, marker_colour(m.kind, pal)),
            );
            continue;
        }
        p.add(Shape::convex_polygon(
            vec![pos2(x - 4.0, y - 7.0), pos2(x + 4.0, y - 7.0), pos2(x, y)],
            marker_colour(m.kind, pal),
            Stroke::NONE,
        ));
    }

    // Seams in Edited.
    for &s in seen.seams {
        let x = tl.x_of(s);
        if lane.x_range().contains(x) {
            p.vline(x, band.bottom()..=bottom, Stroke::new(1.0, pal.text_dim));
        }
    }

    // The playhead's head, and the recording head.
    let x = tl.x_of(axis.to_axis(tl.playhead as f64));
    if lane.x_range().contains(x) {
        p.add(Shape::convex_polygon(
            vec![
                pos2(x - 5.0, band.bottom() + 1.0),
                pos2(x + 5.0, band.bottom() + 1.0),
                pos2(x, band.bottom() + 7.0),
            ],
            pal.text,
            Stroke::NONE,
        ));
    }
    if let Some(h) = rec_head {
        let x = tl.x_of(axis.to_axis(h as f64));
        if lane.x_range().contains(x) {
            p.vline(x, lane.y_range(), Stroke::new(1.5, pal.recording));
        }
    }
    widgets::focus_ring(ui, pal, lane, RADIUS_SM / 2, &resp);
}

/// The track cards: a vertically scrollable list (for a screen reader), each with its header and
/// lane.
#[allow(clippy::too_many_arguments)]
fn tracks(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    f: &Frame,
    axis: &Axis,
    seen: &Seen,
    actions: &mut Vec<StudioAction>,
) {
    let area = f.tracks;
    let overflow = tracks_overflow(view, f);
    let clamped = view.timeline.scroll_y.clamp(0.0, overflow);
    if (clamped - view.timeline.scroll_y).abs() > 0.1 {
        view.timeline.scroll_y = clamped;
        view.timeline.scroll_y_sync = true;
    }
    let heights = track_heights(view, take, area.height());
    let alone = view.timeline.alone.is_some() && heights.len() == 1;
    let clip = area.intersect(ui.clip_rect());
    view.timeline.drawn.clear();
    let header_font = look_pro::font(ui.ctx(), Weight::Medium, size::LABEL);

    let mut draw_list = |ui: &mut Ui, view: &mut StudioView| {
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("timeline-tracks")
                .layout(Layout::top_down(Align::Min))
                .accessibility_role(Role::List)
                .accessibility_label("Tracks"),
            |list| {
                list.spacing_mut().item_spacing.y = CARD_GAP;
                for (name, h) in &heights {
                    let h = *h;
                    let (card, _) = list.allocate_exact_size(vec2(area.width(), h), Sense::hover());
                    let mut item = list.new_child(
                        UiBuilder::new()
                            .id_salt(("timeline-track", name.as_str()))
                            .max_rect(card)
                            .layout(Layout::left_to_right(Align::Min))
                            .accessibility_role(Role::ListItem)
                            .accessibility_label(name.as_str()),
                    );
                    widgets::group_bounds(&item, card);
                    item.set_clip_rect(
                        Rect::from_min_max(card.min, pos2(card.right(), card.bottom() + CARD_GAP))
                            .intersect(clip),
                    );
                    track_card(
                        &mut item,
                        view,
                        pal,
                        take,
                        name,
                        card,
                        f.header_w,
                        axis,
                        seen,
                        &header_font,
                        alone,
                        actions,
                    );
                }
            },
        );
    };

    if overflow > 0.0 {
        let mut host = ui.new_child(
            UiBuilder::new()
                .id_salt("timeline-tracks-host")
                .max_rect(area)
                .layout(Layout::top_down(Align::Min)),
        );
        host.set_clip_rect(clip);
        // Keep the vertical scrollbar floating so track lanes stay pixel-aligned with the ruler above.
        host.style_mut().spacing.scroll = eframe::egui::style::ScrollStyle::floating();
        let mut scroll = eframe::egui::ScrollArea::vertical()
            .id_salt("timeline-tracks-scroll")
            .max_height(area.height())
            .auto_shrink([false, false])
            .scroll_bar_visibility(
                eframe::egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
            );
        if std::mem::take(&mut view.timeline.scroll_y_sync) {
            scroll = scroll.vertical_scroll_offset(view.timeline.scroll_y);
        }
        let out = scroll.show(&mut host, |ui| {
            draw_list(ui, view);
        });
        view.timeline.scroll_y = out.state.clamped_offset().y.clamp(0.0, overflow);
        // A track cut by the edge fades out, so it reads as "more below", not as broken (F19).
        let y = view.timeline.scroll_y;
        if y < overflow - 0.5 {
            fade(ui, pal, area, true);
        }
        if y > 0.5 {
            fade(ui, pal, area, false);
        }
    } else {
        view.timeline.scroll_y = 0.0;
        view.timeline.scroll_y_sync = false;
        let mut host = ui.new_child(
            UiBuilder::new()
                .id_salt("timeline-tracks-host")
                .max_rect(area)
                .layout(Layout::top_down(Align::Min)),
        );
        host.set_clip_rect(clip);
        draw_list(&mut host, view);
    }
}

/// How high the fade over a track cut by the edge of the tracks is.
const FADE_H: f32 = 28.0;

/// A fade into the card at the bottom (or top) of `area`.
fn fade(ui: &Ui, pal: &Palette, area: Rect, bottom: bool) {
    let h = FADE_H.min(area.height() / 3.0);
    let r = if bottom {
        Rect::from_min_max(pos2(area.left(), area.bottom() - h), area.max)
    } else {
        Rect::from_min_max(area.min, pos2(area.right(), area.top() + h))
    };
    let (clear, solid) = (Color32::TRANSPARENT, pal.card);
    let (top, low) = if bottom {
        (clear, solid)
    } else {
        (solid, clear)
    };
    let mut mesh = eframe::egui::Mesh::default();
    mesh.colored_vertex(r.left_top(), top);
    mesh.colored_vertex(r.right_top(), top);
    mesh.colored_vertex(r.left_bottom(), low);
    mesh.colored_vertex(r.right_bottom(), low);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 2, 3);
    ui.painter()
        .with_clip_rect(area.intersect(ui.clip_rect()))
        .add(Shape::mesh(mesh));
}

/// One track: header (name, mute, solo, show alone), the lane with its waveform, cuts, markers
/// and the selection, and the height handle under it.
#[allow(clippy::too_many_arguments)]
fn track_card(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    name: &str,
    card: Rect,
    header_w: f32,
    axis: &Axis,
    seen: &Seen,
    font: &FontId,
    alone: bool,
    actions: &mut Vec<StudioAction>,
) {
    let header = Rect::from_min_max(card.min, pos2(card.left() + header_w, card.bottom()));
    let lane = Rect::from_min_max(pos2(card.left() + header_w, card.top()), card.max);
    let channel = view
        .mixer
        .channels
        .iter()
        .find(|c| c.label == name || c.channel == name)
        .cloned();
    let muted = channel.as_ref().is_some_and(|c| c.mute);
    let soloed = channel.as_ref().is_some_and(|c| c.solo);
    let any_solo = view.mixer.channels.iter().any(|c| c.solo);
    let quiet = muted || (any_solo && !soloed && channel.is_some());

    // The lane: click moves the playhead, drag selects (Ctrl: this track only), Shift extends.
    let id = ui.scope_id().with("lane");
    let resp = ui.interact(lane, id, Sense::click_and_drag());
    resp.widget_info(|| WidgetInfo::labeled(Role::Canvas, true, format!("{name} waveform")));
    // --- edit --- (a click on a cut, a seam or an end of the selection picks it)
    if !super::edit::lane(ui, view, take, axis, name, &resp, actions) {
        lane_input(ui, view, take, axis, name, &resp, actions);
    }
    let sel_rect = view.selection.as_ref().filter(|s| s.covers(name)).map(|s| {
        let tl = &view.timeline;
        let (x0, x1) = (
            tl.x_of(axis.to_axis(s.from as f64)),
            tl.x_of(axis.to_axis(s.to as f64)),
        );
        Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lane.y_range()).intersect(lane)
    });
    super::edit::selection_context_menu(view, pal, name, &resp, sel_rect, actions);

    let visible = ui.is_rect_visible(card);
    if visible {
        let p = ui.painter();
        // Header.
        p.with_clip_rect(header.shrink2(vec2(0.0, 0.0)).intersect(ui.clip_rect()))
            .text(
                pos2(header.left(), header.top() + 12.0),
                Align2::LEFT_CENTER,
                name,
                font.clone(),
                if quiet { pal.text_dim } else { pal.text },
            );
        // Lane.
        let r = CornerRadius::same(RADIUS_SM);
        p.rect_filled(lane, r, pal.well);
        let tl = &view.timeline;
        if let Some(s) = view.selection.as_ref().filter(|s| s.covers(name)) {
            let (x0, x1) = (
                tl.x_of(axis.to_axis(s.from as f64)),
                tl.x_of(axis.to_axis(s.to as f64)),
            );
            let sr = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lane.y_range()).intersect(lane);
            // The accent at a fifth, so a selection is seen on a busy waveform (F20, D39).
            p.rect_filled(sr, 0.0, pal.accent.gamma_multiply(SELECTION_FILL));
        }
        // The waveform.
        let (cols, verts, building) = draw_waveform(
            &p.with_clip_rect(lane.intersect(ui.clip_rect())),
            view,
            pal,
            take,
            name,
            lane,
            axis,
            quiet,
        );
        view.timeline.drawn.push(DrawnTrack {
            track: name.to_owned(),
            columns: cols,
            vertices: verts,
            lane,
            building,
        });
        let tl = &view.timeline;
        let lp = p.with_clip_rect(lane.intersect(ui.clip_rect()));
        // Cut time: hatched in Original, a seam in Edited.
        if axis.edited {
            for &s in seen.seams {
                seam(&lp, lane, tl.x_of(s), pal.text_dim);
            }
        } else {
            for &(c0, c1) in seen.cuts {
                let (x0, x1) = (tl.x_of(c0 as f64), tl.x_of(c1 as f64));
                if x1 < lane.left() || x0 > lane.right() {
                    continue;
                }
                let cr = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lane.y_range());
                lp.rect_filled(cr, 0.0, pal.card.gamma_multiply(0.72));
                hatch(&lp.with_clip_rect(cr.intersect(lane)), cr, pal.text_faint);
            }
        }
        // The selection's edges, handles and length over the waveform (F20).
        if let Some(s) = view.selection.as_ref().filter(|s| s.covers(name)) {
            let rate = f64::from(tl.rate.max(1));
            let first = take
                .summary
                .tracks
                .iter()
                .map(|t| t.name.as_str())
                .find(|t| s.covers(t) && shown_tracks(view, take).iter().any(|n| n == t));
            let heard = axis.frames(s.from, s.to) as f64 / rate;
            selection_over(
                &lp,
                ui.ctx(),
                pal,
                lane,
                tl.x_of(axis.to_axis(s.from as f64)),
                tl.x_of(axis.to_axis(s.to as f64)),
                (first == Some(name)).then_some(heard),
            );
        }
        // Silenced stretches of this track.
        for s in take.edits.silences.iter().filter(|s| s.track == name) {
            let (x0, x1) = (
                tl.x_of(axis.to_axis(s.from as f64)),
                tl.x_of(axis.to_axis(s.to as f64)),
            );
            let sr = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lane.y_range());
            lp.rect_filled(sr, 0.0, pal.card.gamma_multiply(0.5));
        }
        // Lowered stretches of this track: a faint band, and the change ("−6 dB") when it fits.
        gain_bands(&lp, ui.ctx(), pal, lane, take, name, tl, axis);
        // Chapter boundaries and markers as faint lines; pause seams dashed.
        super::chapters::track_boundaries(&lp, lane, take, tl, axis, pal);
        for m in &take.markers {
            if m.kind == StudioMarkerKind::Pause || (axis.edited && axis.hidden(m.frame)) {
                continue;
            }
            let x = tl.x_of(axis.to_axis(m.frame as f64));
            // A split point is a clear cut through every track (D17.47); markers stay faint.
            let stroke = if m.kind == StudioMarkerKind::Split {
                Stroke::new(2.0, marker_colour(m.kind, pal))
            } else {
                Stroke::new(1.0, marker_colour(m.kind, pal).gamma_multiply(0.5))
            };
            lp.vline(x, lane.y_range(), stroke);
        }
        for pause in &take.pauses {
            let x = tl.x_of(axis.to_axis(pause.at_frame as f64));
            lp.extend(Shape::dashed_line(
                &[pos2(x, lane.top()), pos2(x, lane.bottom())],
                Stroke::new(1.0, pal.text_faint),
                3.0,
                3.0,
            ));
        }
    }
    // --- soundboard --- (the sounds played into the take, on its own track)
    if soundboard_track(take) == Some(name) {
        let small = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
        hit_blocks(ui, view, pal, take, lane, axis, &small, actions);
    }

    // Mute, solo and show alone under the name.
    let row = Rect::from_min_size(
        pos2(header.left(), header.top() + 24.0),
        vec2(header.width() - space::SM, 20.0),
    );
    let fits = row.bottom() <= card.bottom() + 0.5;
    let mut x = row.left();
    if let Some(c) = channel.as_ref() {
        let r = Rect::from_min_size(pos2(x, row.top()), vec2(22.0, 18.0));
        let label = format!("Mute {name} track");
        if flag(ui, pal, r, "M", &label, c.mute, pal.warning, fits).clicked() {
            actions.push(StudioAction::MixerControl {
                channel: c.channel.clone(),
                fader_db: None,
                pan: None,
                mute: Some(!c.mute),
                solo: None,
            });
        }
        x += 26.0;
        let r = Rect::from_min_size(pos2(x, row.top()), vec2(22.0, 18.0));
        let label = format!("Solo {name} track");
        if flag(ui, pal, r, "S", &label, c.solo, pal.accent, fits).clicked() {
            actions.push(StudioAction::MixerControl {
                channel: c.channel.clone(),
                fader_db: None,
                pan: None,
                mute: None,
                solo: Some(!c.solo),
            });
        }
        x += 26.0;
    }
    let r = Rect::from_min_size(pos2(x, row.top()), vec2(22.0, 18.0));
    let label = if alone {
        "Show all tracks".to_owned()
    } else {
        format!("Show {name} alone")
    };
    if eye(ui, pal, r, &label, alone, fits).clicked() {
        view.timeline.alone = if alone { None } else { Some(name.to_owned()) };
        view.timeline.scroll_y = 0.0;
        view.timeline.scroll_y_sync = true;
    }

    // The height handle in the gap under the card.
    if !alone {
        height_handle(ui, view, pal, name, card);
    }
}

/// The level changes on `track` ("Reduce breaths", "Fix pops"): a faint band over each stretch
/// and a small "−6 dB" chip in its top corner when there is room. The wave itself is drawn
/// lower by [`waveform::apply_gains`]; the band says why.
#[allow(clippy::too_many_arguments)]
fn gain_bands(
    p: &Painter,
    ctx: &eframe::egui::Context,
    pal: &Palette,
    lane: Rect,
    take: &StudioTakeDetail,
    track: &str,
    tl: &TimelineView,
    axis: &Axis,
) {
    let font = look_pro::font(ctx, Weight::Medium, size::SMALL);
    for g in take.edits.gains.iter().filter(|g| g.applies_to(track)) {
        let (x0, x1) = (
            tl.x_of(axis.to_axis(g.from_frame as f64)),
            tl.x_of(axis.to_axis(g.to_frame as f64)),
        );
        if x1 < lane.left() || x0 > lane.right() {
            continue;
        }
        let band = Rect::from_x_y_ranges(x0..=x1.max(x0 + 1.0), lane.y_range()).intersect(lane);
        p.rect_filled(band, 0.0, pal.text_faint.gamma_multiply(0.10));
        let text = gain_label(g.gain_db);
        let w = look_pro::tabular_width(ctx, &font, &text);
        if band.width() < w + 2.0 * space::XS + 4.0 || lane.height() < 36.0 {
            continue;
        }
        let chip = Rect::from_min_size(
            pos2(
                band.left() + 2.0,
                lane.bottom() - size::SMALL - 6.0 - space::XS,
            ),
            vec2(w + 2.0 * space::XS, size::SMALL + 6.0),
        );
        p.rect_filled(chip, CornerRadius::same(RADIUS_SM), pal.card);
        look_pro::paint_tabular(
            p,
            pos2(chip.left() + space::XS, chip.center().y),
            Align::Min,
            &text,
            &font,
            pal.text_dim,
        );
    }
}

/// "−6 dB" (a real minus sign), "+3 dB", or "−4.5 dB".
pub fn gain_label(db: f32) -> String {
    let r = (db * 10.0).round() / 10.0;
    let sign = if r < 0.0 { "\u{2212}" } else { "+" };
    let v = r.abs();
    if (v - v.round()).abs() < 0.05 {
        format!("{sign}{} dB", v.round() as i32)
    } else {
        format!("{sign}{v:.1} dB")
    }
}

/// How much of the accent fills a selection (ux.md F20: 18 to 22 %).
const SELECTION_FILL: f32 = 0.20;

/// A selection's edges over the waveform: 1 px accent lines, a handle at the top of each, and
/// its length (`look_pro::precise`) in the top corner when `length` is given and it fits.
fn selection_over(
    p: &Painter,
    ctx: &eframe::egui::Context,
    pal: &Palette,
    lane: Rect,
    x0: f32,
    x1: f32,
    length: Option<f64>,
) {
    let x1 = x1.max(x0 + 1.0);
    for x in [x0, x1] {
        if !lane.x_range().contains(x) {
            continue;
        }
        let x = x.round() + 0.5;
        p.vline(x, lane.y_range(), Stroke::new(1.0, pal.accent));
        let handle = Rect::from_center_size(pos2(x, lane.top() + 5.0), vec2(7.0, 10.0));
        p.rect_filled(handle, CornerRadius::same(2), pal.accent);
    }
    let Some(secs) = length else {
        return;
    };
    let font = look_pro::font(ctx, Weight::Medium, size::SMALL);
    let text = look_pro::precise(secs);
    let w = look_pro::tabular_width(ctx, &font, &text);
    let (l, r) = (x0.max(lane.left()), x1.min(lane.right()));
    if r - l < w + 2.0 * space::SM + 8.0 || lane.height() < 36.0 {
        return;
    }
    let chip = Rect::from_min_size(
        pos2(l + space::SM + 4.0, lane.top() + space::XS),
        vec2(w + 2.0 * space::XS, size::SMALL + 6.0),
    );
    p.rect_filled(chip, CornerRadius::same(RADIUS_SM), pal.accent);
    look_pro::paint_tabular(
        p,
        pos2(chip.left() + space::XS, chip.center().y),
        Align::Min,
        &text,
        &font,
        pal.on_accent,
    );
}

/// A seam in Edited: a line with a small notch at the top and bottom, so it is seen (and found to
/// bring the cut back) on a busy waveform.
fn seam(p: &Painter, lane: Rect, x: f32, colour: Color32) {
    p.vline(x, lane.y_range(), Stroke::new(1.0, colour));
    for (y, dir) in [(lane.top(), 1.0), (lane.bottom(), -1.0)] {
        p.add(Shape::convex_polygon(
            vec![pos2(x - 5.0, y), pos2(x + 5.0, y), pos2(x, y + 7.0 * dir)],
            colour,
            Stroke::NONE,
        ));
    }
}

/// A short hatch over a cut, every 8 points.
fn hatch(p: &Painter, r: Rect, colour: Color32) {
    let stroke = Stroke::new(1.0, colour.gamma_multiply(0.6));
    let h = r.height();
    let mut x = ((r.left() - h) / 8.0).floor() * 8.0;
    while x < r.right() {
        p.line_segment([pos2(x, r.bottom()), pos2(x + h, r.top())], stroke);
        x += 8.0;
    }
}

/// The waveform of one track as one mesh. Returns the columns and the vertices drawn, and whether
/// "Building overview…" shows.
#[allow(clippy::too_many_arguments)]
fn draw_waveform(
    p: &Painter,
    view: &StudioView,
    pal: &Palette,
    take: &StudioTakeDetail,
    track: &str,
    lane: Rect,
    axis: &Axis,
    quiet: bool,
) -> (usize, usize, bool) {
    let tl = &view.timeline;
    let n = lane.width().ceil().max(1.0) as usize;
    let shift = shift_of(take, track);
    let src = Source {
        take: &take.summary.id,
        track,
        level: waveform::level_for(tl.spp),
        shift,
    };
    let inner = lane.shrink2(vec2(0.0, 3.0));
    let (peak, rms) = if quiet {
        (pal.text_faint.gamma_multiply(0.6), pal.text_faint)
    } else {
        (pal.text_faint, pal.text_dim)
    };
    let building = tl.cache.building(&take.summary.id, track);
    let mut gap = None;
    // Level changes ("Reduce breaths", "Fix pops") lower the wave where they apply.
    let gains = {
        let r0 = axis.to_raw(tl.start).max(0.0) as u64;
        let r1 = axis.to_raw(tl.start + tl.window()).ceil().max(0.0) as u64 + 1;
        waveform::gains_in(&take.edits.gains, track, r0, r1)
    };
    let mesh = if tl.spp < 2.0 {
        // Frames wider than half a column: a line through the samples.
        let pts: Vec<Pos2> =
            waveform::samples(&tl.cache, &src, axis, tl.start, tl.start + tl.window())
                .into_iter()
                .map(|(a, v)| {
                    let raw = axis.to_raw(a).max(0.0) as u64;
                    let v = v * waveform::gain_factor(&gains, raw, tl.rate);
                    pos2(
                        tl.x_of(a),
                        inner.center().y - v.clamp(-1.0, 1.0) * inner.height() * 0.5,
                    )
                })
                .collect();
        if building && pts.is_empty() {
            gap = Some(lane.x_range());
        }
        waveform::sample_mesh(&pts, 1.5, tl.spp <= 1.0 / 6.0, rms)
    } else {
        let mut cols = waveform::columns(&tl.cache, &src, axis, tl.start, tl.spp, n);
        waveform::apply_gains(&mut cols, &gains, axis, (tl.start, tl.spp), tl.rate);
        if building {
            gap = widest_gap(&cols, (tl.start, tl.spp), axis.len(), lane);
        }
        // Under 64 frames a column, an RMS bar would only mirror the samples.
        let rms_ink = (tl.spp >= 64.0).then_some(rms);
        let ink = Ink { peak, rms: rms_ink };
        waveform::column_mesh(&cols, inner, lane.left(), 1.0, ink)
    };
    let verts = mesh.vertices.len();
    p.add(Shape::mesh(mesh));
    // The middle line.
    p.hline(
        lane.x_range(),
        lane.center().y,
        Stroke::new(1.0, pal.hairline.gamma_multiply(0.5)),
    );
    let noted = gap.is_some_and(|g| building_note(p, pal, g, lane));
    (n, verts, noted)
}

/// The widest stretch of the take with no wave on screen, in x.
/// `cols` start at axis frame `start`, `spp` frames each.
fn widest_gap(
    cols: &[Option<waveform::ColumnPeak>],
    (start, spp): (f64, f64),
    len: u64,
    lane: Rect,
) -> Option<eframe::egui::Rangef> {
    // Only columns inside the take: past its end nothing is missing.
    let first = (-start / spp).ceil().max(0.0) as usize;
    let end = (((len as f64 - start) / spp).ceil().max(0.0) as usize).min(cols.len());
    let (mut best, mut run): (Option<(usize, usize)>, Option<usize>) = (None, None);
    for i in first..=end {
        let missing = i < end && cols.get(i).is_some_and(Option::is_none);
        match (missing, run) {
            (true, None) => run = Some(i),
            (false, Some(r)) => {
                if best.is_none_or(|(a, b)| i - r > b - a) {
                    best = Some((r, i));
                }
                run = None;
            }
            _ => {}
        }
    }
    best.map(|(a, b)| eframe::egui::Rangef::new(lane.left() + a as f32, lane.left() + b as f32))
}

/// "Building overview…", faint, in the middle of `gap` of `lane`, when it fits. True when shown.
fn building_note(p: &Painter, pal: &Palette, gap: eframe::egui::Rangef, lane: Rect) -> bool {
    const NOTE: &str = "Building overview\u{2026}";
    let font = look_pro::font(p.ctx(), Weight::Regular, size::CAPTION);
    let galley = p.layout_no_wrap(NOTE.to_owned(), font, pal.text_faint);
    if galley.size().x + 2.0 * space::SM > gap.span() || galley.size().y > lane.height() {
        return false;
    }
    let at = pos2(gap.center(), lane.center().y) - galley.size() / 2.0;
    p.galley(at, galley, pal.text_faint);
    true
}

/// What a press, drag or click in a lane does.
fn lane_input(
    ui: &Ui,
    view: &mut StudioView,
    take: &StudioTakeDetail,
    axis: &Axis,
    track: &str,
    resp: &Response,
    actions: &mut Vec<StudioAction>,
) {
    let (shift, ctrl) = ui.input(|i| (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl));
    if view.edit.blade && resp.hovered() {
        ui.ctx()
            .set_cursor_icon(eframe::egui::CursorIcon::Crosshair);
    }
    if resp.drag_started() {
        super::edit::clear_transient_note(view);
        let origin = ui
            .input(|i| i.pointer.press_origin())
            .or(resp.interact_pointer_pos());
        if let Some(o) = origin {
            let only = ctrl.then(|| track.to_owned());
            let at = edge_at(ui, view, take, axis, o.x, only.as_deref());
            let anchor = match (&view.selection, shift) {
                (Some(s), true) => (s.anchor, s.track.clone()),
                _ => (at, only),
            };
            view.timeline.anchor = Some(anchor);
        }
    }
    if resp.dragged()
        && let (Some((anchor, t)), Some(p)) =
            (view.timeline.anchor.clone(), resp.interact_pointer_pos())
    {
        let at = edge_at(ui, view, take, axis, p.x, t.as_deref());
        view.selection = selection(axis, anchor, at, t);
    }
    if resp.drag_stopped() {
        view.timeline.anchor = None;
    }
    if resp.clicked()
        && let Some(p) = resp.interact_pointer_pos()
    {
        super::edit::clear_transient_note(view);
        if shift {
            let (from, t) = match &view.selection {
                Some(s) => (s.anchor, s.track.clone()),
                None => (view.timeline.playhead, None),
            };
            let at = edge_at(ui, view, take, axis, p.x, t.as_deref());
            view.selection = selection(axis, from, at, t);
        } else if view.edit.blade && super::edit::blocked(view).is_none() {
            // Blade mode: a split point where the click is (D17.47).
            let at = raw_at(ui, view, take, axis, p.x, false);
            actions.push(StudioAction::EditCmd(EditCmd::SplitAt(at)));
        } else {
            let at = raw_at(ui, view, take, axis, p.x, false);
            view.timeline.playhead = at;
            view.timeline.note = None;
            view.timeline.shuttle = 0;
            view.timeline.shuttle_jog = false;
            view.timeline.shuttle_jog_key = None;
            // With split points a click picks the piece it lands in, as in a video editor:
            // Delete or Backspace then takes it out and closes the gap.
            let limit = super::edit::editable_frames(view);
            view.selection = super::edit::piece_at(take, at, limit)
                .and_then(|(from, to)| selection(axis, from, to, None));
            if view.edit.play.is_some() {
                actions.push(StudioAction::EditCmd(EditCmd::Stop));
            }
        }
    }
}

/// A small borderless toggle in a track header ("M", "S"): `on` lights it in `colour`.
#[allow(clippy::too_many_arguments)]
fn flag(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    text: &str,
    label: &str,
    on: bool,
    colour: Color32,
    shown: bool,
) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with(label), Sense::click());
    if shown && ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bs = pal.button_style(ButtonRole::Tool);
        let fill = if on {
            Some(pal.soft(colour))
        } else if resp.hovered() {
            Some(look::color(bs.hover_fill))
        } else {
            bs.rest_fill.map(look::color)
        };
        if let Some(fill) = fill {
            p.rect_filled(rect, CornerRadius::same(4), fill);
        }
        let text_colour = if on {
            colour
        } else if resp.hovered() {
            look::color(bs.text_hover)
        } else {
            look::color(bs.text)
        };
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            look_pro::font(ui.ctx(), Weight::SemiBold, size::CAPTION),
            text_colour,
        );
    }
    widgets::focus_ring(ui, pal, rect, 4, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, on, label));
    resp.on_hover_text(label)
}

/// The "show alone" toggle in a track header.
fn eye(ui: &mut Ui, pal: &Palette, rect: Rect, label: &str, on: bool, shown: bool) -> Response {
    let resp = ui.interact(rect, ui.scope_id().with("alone"), Sense::click());
    if shown && ui.is_rect_visible(rect) {
        let fill = if on {
            pal.raised
        } else if resp.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
        let colour = if on { pal.accent } else { pal.text_dim };
        let icon = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
        Icon::Eye.image_as(14.0, colour, on).paint_at(ui, icon);
    }
    widgets::focus_ring(ui, pal, rect, 4, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, on, label));
    resp.on_hover_text(label)
}

/// The handle under a track: drag to change its height, arrows when focused, double-click to
/// fold to [`TRACK_MIN_H`] and back.
fn height_handle(ui: &mut Ui, view: &mut StudioView, pal: &Palette, name: &str, card: Rect) {
    let rect = Rect::from_x_y_ranges(
        card.x_range(),
        card.bottom() - 2.0..=card.bottom() + CARD_GAP,
    );
    let id = ui.scope_id().with("height");
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    let default_h = row_height_of(view);
    let h = card.height();
    if resp.dragged() {
        view.timeline.set_height(name, h + resp.drag_delta().y);
    }
    if resp.double_clicked() {
        let to = if h > TRACK_MIN_H {
            TRACK_MIN_H
        } else {
            default_h
        };
        view.timeline.set_height(name, to);
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let (up, down) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
            )
        });
        if up {
            view.timeline.set_height(name, h - 8.0);
        }
        if down {
            view.timeline.set_height(name, h + 8.0);
        }
    }
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
        ui.painter().hline(
            card.x_range(),
            card.bottom() + CARD_GAP * 0.5,
            Stroke::new(1.0, pal.text_dim),
        );
    }
    widgets::focus_ring(ui, pal, rect, 2, &resp);
    let now = view.timeline.height_set(name).unwrap_or(card.height());
    resp.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::Splitter, true, format!("{name} height"));
        info.value = Some(f64::from(now));
        info
    });
}

/// The playhead through the tracks.
fn lines_over(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    f: &Frame,
    axis: &Axis,
    rec_head: Option<u64>,
) {
    let tl = &view.timeline;
    let lanes = Rect::from_x_y_ranges(tl.lane.x_range(), f.tracks.y_range());
    if !ui.is_rect_visible(lanes) {
        return;
    }
    let p = ui.painter_at(lanes);
    let x = tl.x_of(axis.to_axis(tl.playhead as f64));
    p.vline(x, lanes.y_range(), Stroke::new(1.0, pal.text));
    if let Some(h) = rec_head {
        let x = tl.x_of(axis.to_axis(h as f64));
        p.vline(x, lanes.y_range(), Stroke::new(1.5, pal.recording));
    }
}

/// The exact time at the pointer on the ruler with a thin line down the tracks, and what is
/// dragged: the end that moves and how long the selection or the cut gets. Drawn with the frames
/// the pointer causes anyway.
fn pointer_time(ui: &Ui, view: &StudioView, pal: &Palette, f: &Frame, axis: &Axis) {
    let tl = &view.timeline;
    let area = Rect::from_min_max(
        pos2(tl.lane.left(), f.ruler.top()),
        pos2(tl.lane.right(), f.tracks.bottom()),
    );
    let Some(p) = ui.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let rate = f64::from(tl.rate);
    let time = |axis_frame: f64| look_pro::precise(axis_frame / rate);
    let length = |from: u64, to: u64| {
        let secs = axis.frames(from, to) as f64 / rate;
        if secs < 60.0 {
            format!("{secs:.3} s")
        } else {
            time(secs * rate)
        }
    };
    let (x, text) = if let Some((from, to, at)) = view.edit.dragged() {
        let a = axis.to_axis(at as f64);
        (
            tl.x_of(a),
            format!("{} \u{00b7} {}", time(a), length(from, to)),
        )
    } else if let (Some((anchor, _)), Some(s)) = (&tl.anchor, &view.selection) {
        let end = if s.from.abs_diff(*anchor) < s.to.abs_diff(*anchor) {
            s.to
        } else {
            s.from
        };
        let a = axis.to_axis(end as f64);
        (
            tl.x_of(a),
            format!("{} \u{00b7} {}", time(a), length(s.from, s.to)),
        )
    } else {
        let over = view.edit.drawer.is_some_and(|r| r.contains(p));
        let a = tl.axis_at(p.x).round();
        if over || a > axis.len() as f64 || !area.contains(p) || !ui.rect_contains_pointer(area) {
            return;
        }
        (p.x, time(a))
    };
    if !ui.is_rect_visible(area) {
        return;
    }
    let x = x.clamp(area.left(), area.right());
    let painter = ui.painter_at(area);
    painter.vline(
        x,
        f.ruler.bottom()..=area.bottom(),
        Stroke::new(1.0, pal.text_faint.gamma_multiply(0.6)),
    );
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::CAPTION);
    let w = look_pro::tabular_width(ui.ctx(), &font, &text) + 2.0 * space::XS + 2.0;
    let left = (x - w / 2.0).clamp(area.left(), (area.right() - w).max(area.left()));
    let chip = Rect::from_min_size(pos2(left, f.ruler.bottom() - 18.0), vec2(w, 16.0));
    painter.rect(
        chip,
        CornerRadius::same(4),
        pal.raised,
        Stroke::new(1.0, pal.hairline),
        eframe::egui::StrokeKind::Inside,
    );
    look_pro::paint_tabular(
        &painter,
        pos2(chip.left() + space::XS + 1.0, chip.center().y),
        Align::Min,
        &text,
        &font,
        pal.text,
    );
}

/// Which way the view moves by itself: 1 forward (playing, the shuttle, recording), -1 back,
/// 0 standing.
fn moving(view: &StudioView) -> i8 {
    if let Some(p) = view.edit.play.as_ref().filter(|p| !p.paused) {
        return if p.speed < 0.0 { -1 } else { 1 };
    }
    if live_here(view) {
        return 1;
    }
    view.timeline.shuttle.signum()
}

/// Asks for the peaks that show and are not here yet: each visible track at the level for the
/// zoom, and the overview's track. Only asks up to the peak frames known from `StudioPeaksGrew`
/// or the take summary (never past EOF). Ahead of need (ytelse.md F3): while the view scrolls or
/// plays, one chunk on each side of it and one more the way it moves, and while the wheel or a
/// pinch zooms, the next level over the view as it will be when the zoom gets there. The answers come later and wake
/// the window themselves: nothing here waits or asks for a frame.
fn ask_peaks(
    view: &mut StudioView,
    take: &StudioTakeDetail,
    f: &Frame,
    axis: &Axis,
    actions: &mut Vec<StudioAction>,
) {
    let zooming = view.timeline.zooming.take();
    let id = &take.summary.id;
    let track_frames = take
        .summary
        .tracks
        .iter()
        .map(|t| t.frames)
        .max()
        .unwrap_or(0);
    let total = take
        .summary
        .frames
        .max(track_frames)
        .max(view.timeline.cache.known_frames(id));
    if total == 0 {
        return;
    }
    let dir = moving(view);
    let live = live_here(view);
    let tl = &mut view.timeline;
    // Scrolled (or moved by the playhead) since: the same zoom, another place.
    let scrolled = tl
        .asked_view
        .replace((tl.start, tl.spp))
        .is_some_and(|(start, spp)| spp == tl.spp && start != tl.start);
    let tl = &view.timeline;
    let level = waveform::level_for(tl.spp);
    // What to have, as (level, axis from, axis to).
    let mut spans = Vec::with_capacity(2);
    let (a0, a1) = (tl.start, tl.start + tl.window());
    match zooming {
        // Standing still after a zoom or as the take opens: only what shows.
        None if dir == 0 && !scrolled => spans.push((level, a0, a1)),
        None => {
            let side = waveform::chunk_span(level) as f64;
            let (back, ahead) = match dir {
                1 => (1.0, 2.0),
                -1 => (2.0, 1.0),
                _ => (1.0, 1.0),
            };
            spans.push((level, a0 - side * back, a1 + side * ahead));
        }
        Some(z) => {
            // While zooming the sides would mostly go unseen.
            spans.push((level, a0, a1));
            let (_, most) = tl.limits(axis.len(), live);
            if let Some(next) = waveform::next_level(level, z.closer) {
                // The level changes at this many frames per point.
                let spp = waveform::bin_frames(if z.closer { level } else { next }) as f64;
                if spp <= most {
                    let w = tl.width() * spp;
                    spans.push((next, z.at - z.frac * w, z.at + (1.0 - z.frac) * w));
                }
            }
        }
    }
    let visible: Vec<(String, i64)> = tl
        .drawn
        .iter()
        .filter(|d| d.lane.intersects(f.tracks))
        .map(|d| (d.track.clone(), shift_of(take, &d.track)))
        .collect();
    let tl = &mut view.timeline;
    tl.cache.know_frames(id, total);
    let mut asks = Vec::new();
    let mut segs = Vec::new();
    for (lvl, s0, s1) in spans {
        axis.raw_segments(s0.max(0.0), s1.min(axis.len() as f64), &mut segs);
        for (track, shift) in &visible {
            for &(r0, r1) in &segs {
                let from = (r0 - *shift as f64).max(0.0) as u64;
                let to = (r1 - *shift as f64).max(0.0).ceil() as u64;
                asks.extend(tl.cache.want(id, track, lvl, (from, to), total));
            }
        }
    }
    // The overview: the whole known range, kept whatever else the cache lets go.
    let ov_w = f64::from((f.overview.width() - f.header_w).max(1.0));
    let ov_level = waveform::level_for(axis.len().max(1) as f64 / ov_w);
    if let Some(track) = take
        .summary
        .tracks
        .iter()
        .find(|t| t.name == "Mix")
        .or(take.summary.tracks.first())
    {
        tl.cache.pin(&track.name, ov_level);
        axis.raw_segments(0.0, axis.len().min(total) as f64, &mut segs);
        for &(r0, r1) in &segs {
            asks.extend(tl.cache.want(
                id,
                &track.name,
                ov_level,
                (r0 as u64, r1.ceil() as u64),
                total,
            ));
        }
    }
    let generation = tl.cache.generation();
    actions.extend(asks.into_iter().map(|a| {
        StudioAction::Waveform(WaveformAsk {
            generation,
            take: id.clone(),
            track: a.track,
            from_frame: a.from,
            to_frame: a.to,
            points: a.points,
            // While a take is open the window draws on its timer anyway.
            wake: !live,
        })
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundboard_markers_stand_out_from_pauses() {
        let pal = Palette::of(&nv_look::Look::default().pack.tokens());
        let sb = marker_colour(StudioMarkerKind::Soundboard, &pal);
        assert_eq!(sb, pal.accent);
        assert_ne!(sb, marker_colour(StudioMarkerKind::Pause, &pal));
        assert_ne!(sb, pal.text_faint);
        assert!(SoundboardHits::default().of("t1").is_empty());
    }

    #[test]
    fn a_change_of_the_mix_is_followed_from_start_to_end() {
        let mut sb = SoundboardHits::default();
        sb.started("t1");
        assert_eq!(sb.busy("t1"), Some(0.0));
        assert_eq!(sb.busy("t2"), None);
        sb.job_started("hits-1".into());
        sb.progress("hits-9", 0.5);
        assert_eq!(
            sb.busy("t1"),
            Some(0.0),
            "another job's progress is not ours"
        );
        sb.progress("hits-1", 0.5);
        assert_eq!(sb.busy("t1"), Some(0.5));
        sb.refused_unless_started();
        assert!(sb.busy("t1").is_some(), "a started job stays");
        sb.done("hits-1");
        assert_eq!(sb.busy("t1"), None);
        // Refused: never started, so nothing is left running.
        sb.started("t1");
        sb.refused_unless_started();
        assert_eq!(sb.job, None);
    }

    #[test]
    fn ticks_suit_every_zoom_from_ten_ms_to_the_whole_take() {
        for width in [440.0, 1280.0, 1920.0] {
            let mut secs = 0.010;
            while secs <= 3.0 * 3600.0 {
                let pps = width / secs;
                let (major, minor) = tick_steps(pps);
                assert!(
                    major * pps >= MAJOR_PX,
                    "{secs} s over {width}: labels too close"
                );
                assert!(
                    major * pps < MAJOR_PX * 3.5 || major == 7200.0,
                    "{secs} s over {width}: labels too far apart ({major} s)"
                );
                assert!(minor <= major && minor * pps >= MINOR_PX);
                let ratio = major / minor;
                assert!((ratio - ratio.round()).abs() < 1e-9, "{major}/{minor}");
                // Neighbouring labels differ.
                let a = tick_label(12.0 * major, major);
                let b = tick_label(13.0 * major, major);
                assert_ne!(a, b, "{secs} s: {a} twice");
                secs *= 1.37;
            }
        }
        assert_eq!(tick_label(65.0, 10.0), "1:05");
        assert_eq!(tick_label(3725.0, 60.0), "1:02:05");
        assert_eq!(tick_label(1.25, 0.05), "0:01.25");
        assert_eq!(tick_label(0.003, 0.001), "0:00.003");
    }

    #[test]
    fn the_zoom_stays_between_ten_ms_and_the_whole_take() {
        let mut tl = TimelineView {
            lane: Rect::from_min_size(pos2(100.0, 0.0), vec2(1000.0, 100.0)),
            ..TimelineView::default()
        };
        let len = 48_000 * 600;
        tl.clamp(len, false);
        assert!(
            (tl.window() - len as f64).abs() < 1.0,
            "fitted: the whole take"
        );
        for _ in 0..200 {
            tl.zoom_around(WHEEL_ZOOM, 600.0, len, false);
        }
        assert!(
            (tl.window() - 480.0).abs() < 1e-6,
            "10 ms at 48 kHz: {}",
            tl.window()
        );
        for _ in 0..400 {
            tl.zoom_around(1.0 / WHEEL_ZOOM, 600.0, len, false);
        }
        assert!((tl.window() - len as f64).abs() < 1.0);
        assert_eq!(tl.start, 0.0);
    }

    #[test]
    fn zooming_keeps_the_time_under_the_pointer() {
        let mut tl = TimelineView {
            lane: Rect::from_min_size(pos2(160.0, 0.0), vec2(1600.0, 100.0)),
            ..TimelineView::default()
        };
        let len = 48_000 * 2467;
        tl.clamp(len, false);
        let x = 777.0;
        for factor in [1.25, 1.25, 2.0, 8.0, 0.8, 1.25] {
            let t = tl.axis_at(x);
            tl.zoom_around(factor, x, len, false);
            assert!((tl.x_of(t) - x).abs() <= 1.0, "{factor}");
        }
    }

    fn cut(from: u64, to: u64) -> nv_ipc::StudioCut {
        nv_ipc::StudioCut {
            id: format!("c{from}"),
            from,
            to,
            why: "you".into(),
            by: nv_ipc::StudioCaller::User,
            step: 1,
        }
    }

    /// The count-in (3 s) and a cut mid-take in a take of a minute.
    const CUTS: [(u64, u64); 2] = [(0, 144_000), (1_000_001, 1_300_007)];

    fn cut_axis(edited: bool) -> Axis {
        Axis::new(&CUTS.map(|(a, b)| cut(a, b)), 48_000 * 60, edited)
    }

    #[test]
    fn the_frame_under_the_pointer_is_the_frame_there_at_every_zoom() {
        for edited in [false, true] {
            let axis = cut_axis(edited);
            let mut tl = TimelineView {
                lane: Rect::from_min_size(pos2(160.0, 0.0), vec2(1000.0, 100.0)),
                ..TimelineView::default()
            };
            tl.clamp(axis.len(), false);
            // Zoom in around each seam (and a plain spot), all the way to 10 ms across.
            for about in [0.0, axis.to_axis(1_000_001.0), 2_000_000.0] {
                tl.fitted = true;
                tl.clamp(axis.len(), false);
                for _ in 0..50 {
                    let near = tl.x_of(about).clamp(tl.lane.left(), tl.lane.right());
                    tl.zoom_around(WHEEL_ZOOM, near, axis.len(), false);
                    for px in (160..=1160).step_by(7) {
                        let x = px as f32;
                        let raw = axis.frame_at(tl.axis_at(x));
                        let off = (tl.x_of(axis.to_axis(raw as f64)) - x).abs();
                        let frame = (1.0 / tl.spp) as f32;
                        assert!(off <= 0.5 * frame + 0.01, "{off} px off at {} spp", tl.spp);
                        if edited {
                            let cut = CUTS.iter().any(|&(a, b)| a <= raw && raw < b);
                            assert!(!cut, "{raw} is cut: nothing is heard there");
                        }
                    }
                }
                assert!((tl.window() - 480.0).abs() < 1e-6, "10 ms across");
            }
        }
    }

    #[test]
    fn a_selection_in_edited_ends_at_the_seam_not_behind_the_cut() {
        let axis = cut_axis(true);
        let seam = axis.frame_at(axis.to_axis(1_000_001.0));
        assert_eq!(seam, 1_300_007, "the frame heard at the seam");
        let s = selection(&axis, 900_000, seam, None).unwrap();
        assert_eq!((s.from, s.to, s.anchor), (900_000, 1_000_001, 900_000));
        assert_eq!(axis.frames(s.from, s.to), 100_001);
        let s = selection(&axis, seam, 1_400_000, None).unwrap();
        assert_eq!((s.from, s.to), (1_300_007, 1_400_000));
        let s = selection(&axis, 0, 200_000, None).unwrap();
        assert_eq!((s.from, s.to), (144_000, 200_000), "the count-in stays out");
        assert_eq!(selection(&axis, 1_000_001, 1_300_007, None), None);
        // Over the cut: all of it, heard without the cut.
        let s = selection(&axis, 900_000, 1_400_000, None).unwrap();
        assert_eq!(axis.frames(s.from, s.to), 500_000 - 300_006);
    }

    #[test]
    fn a_new_cut_leaves_the_view_where_it_was() {
        let before = Axis::new(&[cut(0, 144_000)], 48_000 * 60, true);
        let mut tl = TimelineView {
            lane: Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 100.0)),
            fitted: false,
            spp: 48.0,
            start: 1_500_000.0,
            ..TimelineView::default()
        };
        tl.hold_place(&before, false);
        let raw = before.frame_at(tl.start);
        // A cut before the view: the same sound stays at the left edge.
        let after = Axis::new(&[cut(0, 144_000), cut(500_000, 600_000)], 48_000 * 60, true);
        tl.hold_place(&after, false);
        assert_eq!(after.frame_at(tl.start), raw);
        // The left edge itself was cut: the seam is in view.
        let gone = Axis::new(
            &[cut(0, 144_000), cut(500_000, raw + 10_000)],
            48_000 * 60,
            true,
        );
        tl.hold_place(&gone, false);
        let x = tl.x_of(gone.to_axis(500_000.0));
        assert!((90.0..=110.0).contains(&x), "{x}");
    }

    #[test]
    fn a_selection_spans_either_way_and_extends_from_its_anchor() {
        assert_eq!(Selection::span(5, 5, None), None);
        let s = Selection::span(100, 40, None).unwrap();
        assert_eq!((s.from, s.to, s.anchor), (40, 100, 100));
        let e = selection(&cut_axis(false), s.anchor, 300, None).unwrap();
        assert_eq!((e.from, e.to), (100, 300));
        let t = Selection::span(1, 9, Some("TX1".into())).unwrap();
        assert!(t.covers("TX1") && !t.covers("Mix"));
        assert!(s.covers("Mix"));
    }

    #[test]
    fn playhead_sits_on_click_peaks_across_zooms_rates_cuts_and_between_playback_updates() {
        use crate::look::Palette;
        use crate::studio::edit;
        use crate::studio::state::StudioView;
        use nv_ipc::{
            Event, PlaybackState, PlaybackStatus, StudioCaller, StudioCut, StudioTakeDetail,
            StudioTakeState, StudioTakeSummary, StudioTrackInfo, WaveformBin,
        };

        let ctx = eframe::egui::Context::default();
        let pal = Palette::of(&nv_look::Look::default().pack.tokens());

        for &(rate, edited, cut_span) in &[
            (48_000u32, false, None),
            (48_000, true, Some((12_000u64, 36_000u64))),
            (44_100, false, None),
            (44_100, true, Some((11_025u64, 33_075u64))),
        ] {
            let total_frames = u64::from(rate) * 3;
            let click_raw = (u64::from(rate) * 3) / 2; // 1.50 s raw
            let cuts = cut_span.map_or_else(Vec::new, |(from, to)| {
                vec![StudioCut {
                    id: "c1".into(),
                    from,
                    to,
                    why: "you".into(),
                    by: StudioCaller::User,
                    step: 1,
                }]
            });
            let axis = Axis::new(&cuts, total_frames, edited);
            let edited_len = Axis::new(&cuts, total_frames, true).len();

            let mut view = StudioView::default();
            let dir = std::path::PathBuf::from("/tmp/sync-test-take");
            view.take = Some(StudioTakeDetail {
                summary: StudioTakeSummary {
                    id: "sync-test".into(),
                    name: "SyncTest".into(),
                    path: dir.clone(),
                    started_iso: "2026-12-14T09:00:00".into(),
                    stopped_iso: Some("2026-12-14T09:00:03".into()),
                    duration_secs: 3.0,
                    frames: total_frames,
                    rate,
                    edited_frames: edited_len,
                    edited_duration_secs: edited_len as f64 / f64::from(rate),
                    channels: 2,
                    tracks: vec![StudioTrackInfo {
                        name: "Mix".into(),
                        file: "Mix.wav".into(),
                        channels: 2,
                        sample_format: "f32".into(),
                        frames: total_frames,
                        size_bytes: total_frames * 8,
                        exists: true,
                    }],
                    state: StudioTakeState::Complete,
                    size_bytes: total_frames * 8,
                    marker_count: 0,
                    pause_count: 0,
                    has_edits: !cuts.is_empty(),
                    edits_version: Some(1),
                },
                markers: Vec::new(),
                pauses: Vec::new(),
                edits: nv_ipc::StudioEditState {
                    version: 1,
                    edited_frames: edited_len,
                    cuts: cuts.clone(),
                    silences: Vec::new(),
                    parts: Vec::new(),
                    shifts: Vec::new(),
                    gains: Vec::new(),
                },
                script_parts: Vec::new(),
                line_takes: Vec::new(),
                room_tone: None,
                early_speech: None,
            });
            view.timeline.edited = edited;
            view.timeline.rate = rate;

            for &window_secs in &[0.010f64, 0.100, 1.000, 3.000] {
                let t_report = 10.0;
                let click_axis = axis.to_axis(click_raw as f64);
                let raw_in = eframe::egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 600.0))),
                    time: Some(t_report),
                    ..Default::default()
                };
                // Prime lane rect first so target_spp matches real rendered lane width.
                let mut out0 = ctx.run_ui(raw_in, |ui| {
                    let mut actions = Vec::new();
                    show(ui, &mut view, &pal, &mut actions);
                });
                out0.textures_delta.clear();

                let real_lane_w = view.timeline.width();
                let (min_spp, max_spp) = view.timeline.limits(axis.len(), false);
                let real_spp =
                    (window_secs * f64::from(rate) / real_lane_w).clamp(min_spp, max_spp);
                let real_level = waveform::level_for(real_spp);
                let real_bf = waveform::bin_frames(real_level);
                let real_span = waveform::CHUNK_BINS * real_bf;
                let real_chunk = click_raw / real_span;
                let (rc_from, rc_to_raw) = waveform::chunk_range(real_level, real_chunk);
                let rc_to = rc_to_raw.min(total_frames);
                let rn_bins = (rc_to - rc_from).div_ceil(real_bf) as usize;
                let mut rbins = vec![
                    WaveformBin {
                        min: 0.0,
                        max: 0.0,
                        rms: 0.0,
                    };
                    rn_bins
                ];
                rbins[((click_raw - rc_from) / real_bf) as usize] = if real_level == 0 {
                    WaveformBin {
                        min: 0.95,
                        max: 0.95,
                        rms: 0.95,
                    }
                } else {
                    WaveformBin {
                        min: 0.0,
                        max: 0.95,
                        rms: 0.95,
                    }
                };
                view.timeline.cache.want(
                    "sync-test",
                    "Mix",
                    real_level,
                    (click_raw, click_raw + 1),
                    total_frames,
                );
                view.timeline
                    .cache
                    .arrived("sync-test", "Mix", rc_from, rc_to, &rbins);

                view.timeline.fitted = false;
                view.timeline.follow = false;
                view.timeline.spp = real_spp;
                view.timeline.start = (click_axis - view.timeline.window() * 0.5).max(0.0);
                view.timeline.clamp(axis.len(), false);

                // Emit PlaybackState 110 ms BEFORE the click (halfway through a 220 ms IPC interval),
                // then draw the UI at `t_click = t_report + 0.110` without another IPC message!
                let click_edited = Axis::new(&cuts, total_frames, true)
                    .to_axis(click_raw as f64)
                    .round() as u64;
                let lead_frames = (0.110 * f64::from(rate)).round() as u64;
                let reported_ed = click_edited - lead_frames;
                let t_click = t_report + (lead_frames as f64 / f64::from(rate));
                edit::heard_event(
                    &mut view,
                    &Event::PlaybackState {
                        state: Box::new(PlaybackState {
                            state: PlaybackStatus::Playing,
                            dir: Some(dir.clone()),
                            frame: reported_ed,
                            total_frames: edited_len,
                            rate,
                            range_from: Some(0),
                            range_to: Some(edited_len),
                            raw: false,
                            error: None,
                            warnings: Vec::new(),
                        }),
                    },
                    t_report,
                );
                let raw_at_click = eframe::egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 600.0))),
                    time: Some(t_click),
                    ..Default::default()
                };
                let mut out1 = ctx.run_ui(raw_at_click, |ui| {
                    let mut actions = Vec::new();
                    show(ui, &mut view, &pal, &mut actions);
                });
                out1.textures_delta.clear();
                let repaint_playing =
                    out1.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay;
                assert!(
                    repaint_playing <= std::time::Duration::from_millis(20),
                    "active playback must schedule <= 20 ms repaint, got {repaint_playing:?}"
                );

                let src = Source {
                    take: "sync-test",
                    track: "Mix",
                    level: waveform::level_for(view.timeline.spp),
                    shift: 0,
                };
                let peak_x = if view.timeline.spp < 2.0 {
                    let pts = waveform::samples(
                        &view.timeline.cache,
                        &src,
                        &axis,
                        view.timeline.start,
                        view.timeline.start + view.timeline.window(),
                    );
                    let best = pts
                        .iter()
                        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                        .unwrap();
                    view.timeline.x_of(best.0)
                } else {
                    let cols = waveform::columns(
                        &view.timeline.cache,
                        &src,
                        &axis,
                        view.timeline.start,
                        view.timeline.spp,
                        view.timeline.lane.width().ceil() as usize,
                    );
                    let best_col = cols
                        .iter()
                        .enumerate()
                        .filter_map(|(i, c)| c.map(|p| (i, p.max.abs().max(p.min.abs()))))
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                        .map(|(i, _)| i)
                        .unwrap();
                    view.timeline.lane.left() + best_col as f32 + 0.5
                };

                let playhead_x = view
                    .timeline
                    .x_of(axis.to_axis(view.timeline.playhead as f64));
                let px_err = (playhead_x - peak_x).abs();
                let ms_err = (view.timeline.playhead as f64 - click_raw as f64).abs() * 1000.0
                    / f64::from(rate);
                assert!(
                    px_err <= 1.0 && ms_err <= 20.0,
                    "rate={rate} edited={edited} win={window_secs}: peak_x={peak_x} playhead_x={playhead_x} px_err={px_err} ms_err={ms_err}"
                );

                // Stop playback and verify zero idle repaints (Duration::MAX).
                edit::heard_event(
                    &mut view,
                    &Event::PlaybackState {
                        state: Box::new(PlaybackState {
                            state: PlaybackStatus::Stopped,
                            dir: Some(dir.clone()),
                            frame: click_edited,
                            total_frames: edited_len,
                            rate,
                            range_from: None,
                            range_to: None,
                            raw: false,
                            error: None,
                            warnings: Vec::new(),
                        }),
                    },
                    t_click,
                );
                for step in 0..3 {
                    let raw_stopped = eframe::egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 600.0))),
                        time: Some(t_click + 0.05 + step as f64 * 0.02),
                        ..Default::default()
                    };
                    let mut out2 = ctx.run_ui(raw_stopped, |ui| {
                        let mut actions = Vec::new();
                        show(ui, &mut view, &pal, &mut actions);
                    });
                    out2.textures_delta.clear();
                    if step == 2 {
                        assert_eq!(
                            out2.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay,
                            std::time::Duration::MAX,
                            "stopped timeline must request zero idle repaints (causes: {:?})",
                            ctx.repaint_causes()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gain_chips_read_like_the_level_change() {
        assert_eq!(gain_label(-6.0), "\u{2212}6 dB");
        assert_eq!(gain_label(-10.0), "\u{2212}10 dB");
        assert_eq!(gain_label(-4.5), "\u{2212}4.5 dB");
        assert_eq!(gain_label(3.0), "+3 dB");
    }
}
