//! Headless tests of the studio's timeline (egui_kittest, the demo backend, phase S7): zoom
//! around the pointer, scrolling with Shift and the plain wheel, the overview, the 10 ms limit,
//! following while recording, the small mesh, Edited and Original, the selection, the keys,
//! names for a screen reader, and nothing asked or drawn while idle.

use super::ui_tests::{pick, window};
use super::*;
use crate::backend::{MeterStream, WaveformAsk};
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::state::{Selection, TimelineCmd};
use egui::{MouseWheelSource, MouseWheelUnit, PointerButton, TouchPhase};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{Event, PlaybackState, PlaybackStatus, StudioTransportState as T};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The demo's rate.
const RATE: f64 = 48_000.0;

struct Counting {
    inner: DemoBackend,
    log: Log,
}

impl Backend for Counting {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }

    fn meter_tick(&self) -> Option<Duration> {
        self.inner.meter_tick()
    }

    fn waveform(&mut self, ask: WaveformAsk) -> Option<Incoming> {
        self.log.lock().unwrap().push(ask.request());
        self.inner.waveform(ask)
    }

    fn set_waker(&mut self, ctx: egui::Context) {
        self.inner.set_waker(ctx);
    }
}

type Log = Arc<Mutex<Vec<Request>>>;

fn studio_logged(fake: &FakeSystem, size: egui::Vec2) -> (Harness<'static, NorseVoiceApp>, Log) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    let mut h = Harness::builder()
        .with_size(size)
        .with_step_dt(1.0 / 30.0)
        .build_eframe(move |cc| {
            let backend = Counting {
                inner: DemoBackend::with_guard(guard, DemoSetup::default()),
                log: l,
            };
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    assert_eq!(
        h.state()
            .studio
            .take
            .as_ref()
            .map(|t| t.summary.name.as_str()),
        Some("Episode 13")
    );
    log.lock().unwrap().clear();
    (h, log)
}

fn sent(log: &Log) -> Vec<Request> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// [`studio_as_it_opens`] in Original, where the axis is raw time and the numbers are plain.
fn studio(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = studio_as_it_opens(fake, size);
    pick(&mut h, Role::RadioButton, "Original view");
    settle(&mut h);
    h
}

/// The window on the studio tab at `size`, Episode 13 shown and its peaks in.
fn studio_as_it_opens(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    assert_eq!(
        h.state()
            .studio
            .take
            .as_ref()
            .map(|t| t.summary.name.as_str()),
        Some("Episode 13")
    );
    h
}

/// Steps until the window stops asking to be drawn at once (egui smooths a wheel over a few
/// frames). While a take records the window draws on its timer, so then a few frames do.
fn settle(h: &mut Harness<'_, NorseVoiceApp>) {
    if h.state().studio.is_live() || h.state().studio.edit.play.is_some() {
        h.run_steps(12);
        return;
    }
    for _ in 0..120 {
        h.step();
        if h.state().studio.edit.play.is_some() {
            h.run_steps(12);
            return;
        }
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
    panic!(
        "the window keeps asking to be drawn: {:?}",
        h.ctx.repaint_causes()
    );
}

fn wheel(h: &mut Harness<'_, NorseVoiceApp>, at: egui::Pos2, delta: egui::Vec2, mods: Modifiers) {
    h.hover_at(at);
    h.event(egui::Event::MouseWheel {
        unit: MouseWheelUnit::Line,
        delta,
        phase: TouchPhase::Move,
        source: MouseWheelSource::Wheel,
        modifiers: mods,
    });
    settle(h);
}

/// A point inside the first track's lane, `frac` across.
fn in_track(h: &Harness<'_, NorseVoiceApp>, frac: f32) -> egui::Pos2 {
    let l = h.state().studio.timeline.drawn[0].lane;
    egui::pos2(l.left() + l.width() * frac, l.center().y)
}

fn window_frames(h: &Harness<'_, NorseVoiceApp>) -> f64 {
    h.state().studio.timeline.window()
}

fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

fn act(h: &mut Harness<'_, NorseVoiceApp>, cmd: TimelineCmd) {
    h.state_mut().studio_act(StudioAction::Timeline(cmd));
    settle(h);
}

fn click_at(h: &mut Harness<'_, NorseVoiceApp>, at: egui::Pos2, mods: Modifiers) {
    h.event(egui::Event::ModifiersChanged(mods));
    h.hover_at(at);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: mods,
        });
    }
    settle(h);
    h.event(egui::Event::ModifiersChanged(Modifiers::NONE));
    settle(h);
}

fn drag(h: &mut Harness<'_, NorseVoiceApp>, from: egui::Pos2, to: egui::Pos2) {
    h.hover_at(from);
    h.drag_at(from);
    settle(h);
    for i in 1..=4 {
        h.hover_at(from + (to - from) * (i as f32 / 4.0));
        settle(h);
    }
    h.drop_at(to);
    settle(h);
}

#[test]
fn the_tracks_are_a_list_and_the_playhead_has_its_time() {
    let fake = FakeSystem::new();
    let h = studio(&fake, vec2(1280.0, 720.0));
    let list = h.get_by_role_and_label(Role::List, "Tracks");
    let items: Vec<String> = list
        .children()
        .filter(|n| n.accesskit_node().role() == Role::ListItem)
        .filter_map(|n| n.accesskit_node().label())
        .collect();
    assert_eq!(
        items,
        ["PodMic USB", "TX1", "Mix"],
        "one item per track, the mix last"
    );
    let ph = h.get_by_role_and_label(Role::Slider, "Playhead");
    assert_eq!(ph.accesskit_node().numeric_value(), Some(0.0));
    assert_eq!(ph.accesskit_node().value().as_deref(), Some("00:00:00.000"));
    let ov = h.get_by_role_and_label(Role::ScrollBar, "Overview");
    assert!(
        ov.accesskit_node()
            .value()
            .is_some_and(|v| v.contains(" to "))
    );
    for name in [
        "Zoom in",
        "Zoom out",
        "Zoom to fit",
        "Snap",
        "Mute PodMic USB track",
        "Solo TX1 track",
    ] {
        h.get_by_role_and_label(Role::Button, name);
    }
    for name in ["Original view", "Edited view"] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    h.get_by_role_and_label(Role::Splitter, "PodMic USB height");
    assert!(
        h.query_by_role_and_label(Role::Button, "Follow").is_none(),
        "nothing to follow while nothing records"
    );
}

#[test]
fn ctrl_wheel_zooms_around_the_pointer() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let before = window_frames(&h);
    for frac in [0.3, 0.71, 0.5, 0.05, 0.93] {
        let at = in_track(&h, frac);
        let t = h.state().studio.timeline.axis_at(at.x);
        wheel(&mut h, at, vec2(0.0, 1.0), Modifiers::COMMAND);
        let x = h.state().studio.timeline.x_of(t);
        assert!(
            (x - at.x).abs() <= 1.0,
            "{frac}: {t} moved from {} to {x}",
            at.x
        );
    }
    let after = window_frames(&h);
    assert!(
        (before / after - 1.25f64.powi(5)).abs() < 0.01,
        "five notches, 1.25 each: {before} to {after}"
    );
    // The other way zooms out, also around the pointer.
    let at = in_track(&h, 0.4);
    let t = h.state().studio.timeline.axis_at(at.x);
    wheel(&mut h, at, vec2(0.0, -1.0), Modifiers::COMMAND);
    assert!((h.state().studio.timeline.x_of(t) - at.x).abs() <= 1.0);
}

#[test]
fn shift_wheel_and_a_sideways_swipe_scroll_in_time() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    act(&mut h, TimelineCmd::ZoomIn);
    act(&mut h, TimelineCmd::ZoomIn);
    let at = in_track(&h, 0.5);
    let (s0, spp) = {
        let tl = &h.state().studio.timeline;
        (tl.start, tl.spp)
    };
    // Content moves left: later time.
    wheel(&mut h, at, vec2(0.0, -2.0), Modifiers::SHIFT);
    let tl = &h.state().studio.timeline;
    assert!(tl.start > s0, "Shift+wheel scrolls in time");
    assert_eq!(tl.spp, spp, "and does not zoom");
    let s1 = tl.start;
    wheel(&mut h, at, vec2(2.0, 0.0), Modifiers::NONE);
    assert!(h.state().studio.timeline.start < s1, "a sideways swipe too");
    assert_eq!(h.state().studio.timeline.spp, spp);
}

#[test]
fn the_plain_wheel_scrolls_the_tracks_when_they_overflow_and_time_when_they_fit() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    for t in ["PodMic USB", "TX1", "Mix"] {
        h.state_mut()
            .studio
            .timeline
            .heights
            .push((t.into(), 200.0));
    }
    act(&mut h, TimelineCmd::ZoomIn);
    settle(&mut h);
    let at = in_track(&h, 0.5);
    let s0 = h.state().studio.timeline.start;
    wheel(&mut h, at, vec2(0.0, -2.0), Modifiers::NONE);
    let tl = &h.state().studio.timeline;
    assert!(tl.scroll_y > 0.0, "the tracks moved up");
    assert_eq!(tl.start, s0, "not in time");
    // One track alone fits: the wheel scrolls in time.
    pick(&mut h, Role::Button, "Show TX1 alone");
    assert_eq!(h.state().studio.timeline.alone.as_deref(), Some("TX1"));
    let items = h
        .get_by_role_and_label(Role::List, "Tracks")
        .children()
        .filter(|n| n.accesskit_node().role() == Role::ListItem)
        .count();
    assert_eq!(items, 1, "the others step aside");
    let at = in_track(&h, 0.5);
    wheel(&mut h, at, vec2(0.0, -2.0), Modifiers::NONE);
    assert!(h.state().studio.timeline.start > s0);
    pick(&mut h, Role::Button, "Show all tracks");
    assert_eq!(h.state().studio.timeline.alone, None);
}

/// The scrollbar under the tracks: the thumb follows the pointer, a press beside it goes there,
/// and it reaches both ends.
#[test]
fn the_scrollbar_under_the_tracks_moves_the_view() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let bar = h
        .get_by_role_and_label(Role::ScrollBar, "Scroll the timeline")
        .rect();
    let ov = h.get_by_role_and_label(Role::ScrollBar, "Overview").rect();
    assert_eq!(bar.x_range(), ov.x_range());
    assert!(bar.top() > ov.bottom() + 100.0, "under the tracks");
    // All the way out there is nowhere to go.
    drag(&mut h, bar.center(), bar.center() + vec2(200.0, 0.0));
    assert_eq!(h.state().studio.timeline.start, 0.0);

    for _ in 0..8 {
        act(&mut h, TimelineCmd::ZoomIn);
    }
    h.state_mut().studio.timeline.start = 0.0;
    h.run_steps(2);
    let len = h.state().studio.take.as_ref().unwrap().summary.frames as f64;
    let tl = &h.state().studio.timeline;
    let (window, spp) = (tl.window(), tl.spp);
    // A press in the middle brings the view there, and a drag from there follows the pointer.
    drag(&mut h, bar.center(), bar.center() + vec2(100.0, 0.0));
    let seen = h.state().studio.timeline.start / (len - window);
    let pointer = f64::from(0.5 + 100.0 / bar.width());
    assert!((seen - pointer).abs() < 0.05, "{seen} and {pointer}");
    // Past both ends it stops at the ends of the take, and the zoom is as it was.
    let y = bar.center().y;
    let at = egui::pos2(bar.center().x + 100.0, y);
    drag(&mut h, at, at + vec2(900.0, 0.0));
    let tl = &h.state().studio.timeline;
    assert!(tl.start + tl.window() >= len - 1.0);
    drag(&mut h, egui::pos2(bar.right() - 4.0, y), egui::pos2(0.0, y));
    let tl = &h.state().studio.timeline;
    assert_eq!(tl.start, 0.0);
    assert_eq!(tl.spp, spp);
}

/// The playhead dragged to the end of the ruler takes the view along.
#[test]
fn dragging_the_playhead_to_the_edge_scrolls_on() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    for _ in 0..8 {
        act(&mut h, TimelineCmd::ZoomIn);
    }
    h.state_mut().studio.timeline.start = 0.0;
    h.run_steps(2);
    let ruler = h.get_by_role_and_label(Role::Slider, "Playhead").rect();
    let from = egui::pos2(ruler.center().x, ruler.bottom() - 6.0);
    let edge = egui::pos2(ruler.right() - 2.0, from.y);
    h.hover_at(from);
    h.drag_at(from);
    h.run_steps(2);
    h.hover_at(edge);
    h.run_steps(10);
    let tl = &h.state().studio.timeline;
    let (start, playhead) = (tl.start, tl.playhead);
    assert!(start > 0.0, "the view goes on");
    h.run_steps(10);
    let tl = &h.state().studio.timeline;
    assert!(tl.start > start && tl.playhead > playhead, "and still does");
    h.drop_at(edge);
    h.run_steps(5);
    let stopped = h.state().studio.timeline.start;
    h.run_steps(10);
    assert_eq!(h.state().studio.timeline.start, stopped);
}

#[test]
fn dragging_the_overview_moves_the_view_and_a_click_jumps() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    for _ in 0..4 {
        act(&mut h, TimelineCmd::ZoomIn);
    }
    let ov = h.get_by_role_and_label(Role::ScrollBar, "Overview").rect();
    let len = h.state().studio.take.as_ref().unwrap().summary.frames as f64;
    let per_x = len / f64::from(ov.width());
    let tl = &h.state().studio.timeline;
    let (s0, w) = (tl.start, tl.window());
    // Grab the frame by its middle and move it 100 points right.
    let mid = ov.left() + ((s0 + w / 2.0) / per_x) as f32;
    let from = egui::pos2(mid, ov.center().y);
    drag(&mut h, from, from + vec2(100.0, 0.0));
    let s1 = h.state().studio.timeline.start;
    let moved = (s1 - s0) / per_x;
    assert!(
        (moved - 100.0).abs() < 2.0,
        "the frame followed the pointer: {moved}"
    );
    assert!(
        (h.state().studio.timeline.window() - w).abs() < 1.0,
        "same zoom"
    );
    // A click outside the frame centres the view there.
    let x = ov.left() + ov.width() * 0.9;
    click_at(&mut h, egui::pos2(x, ov.center().y), Modifiers::NONE);
    let tl = &h.state().studio.timeline;
    let centre = (tl.start + tl.window() / 2.0) / per_x;
    assert!((centre - f64::from(x - ov.left())).abs() < 2.0, "{centre}");
}

#[test]
fn the_closest_zoom_is_ten_ms_across_the_width() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let at = in_track(&h, 0.5);
    for _ in 0..12 {
        wheel(&mut h, at, vec2(0.0, 10.0), Modifiers::COMMAND);
    }
    let w = window_frames(&h);
    assert!((w - 0.010 * RATE).abs() < 1e-6, "10 ms across: {w} frames");
    // The samples show as a line, still within 8 vertices a column.
    for d in &h.state().studio.timeline.drawn {
        assert!(d.vertices > 0, "{} has its samples", d.track);
        assert!(d.vertices <= 8 * d.columns, "{}", d.track);
    }
    act(&mut h, TimelineCmd::ZoomFit);
    let w = window_frames(&h);
    let len = h.state().studio.take.as_ref().unwrap().summary.frames as f64;
    assert!((w - len).abs() < 1.0, "Fit shows the whole take");
}

#[test]
fn following_stops_when_you_scroll_and_follow_brings_it_back() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Episode 14".into()),
        count_in_secs: None,
    });
    h.run();
    settle(&mut h);
    assert_eq!(h.state().studio.status.state, T::Recording);
    let tl = &h.state().studio.timeline;
    assert!(tl.follow);
    assert!(
        (tl.window() - 60.0 * RATE).abs() < 1.0,
        "60 s across while recording"
    );
    assert!(h.query_by_role_and_label(Role::Button, "Follow").is_none());
    let at = in_track(&h, 0.5);
    wheel(&mut h, at, vec2(0.0, 2.0), Modifiers::SHIFT);
    assert!(
        !h.state().studio.timeline.follow,
        "scrolling stops following"
    );
    pick(&mut h, Role::Button, "Follow");
    assert!(h.state().studio.timeline.follow);
    assert!(h.query_by_role_and_label(Role::Button, "Follow").is_none());
    // End follows again too, from the keymap.
    wheel(&mut h, at, vec2(0.0, 2.0), Modifiers::SHIFT);
    h.key_press(Key::End);
    settle(&mut h);
    assert!(h.state().studio.timeline.follow);
    // Esc never stops the recording, even with a selection there.
    h.state_mut().studio.selection = Selection::span(0, 100, None);
    h.key_press(Key::Escape);
    settle(&mut h);
    assert_eq!(h.state().studio.status.state, T::Recording);
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn the_mesh_has_at_most_eight_vertices_per_column_per_track() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio(&fake, size);
        let check = |h: &mut Harness<'_, NorseVoiceApp>, what: &str| {
            settle(h);
            let drawn = &h.state().studio.timeline.drawn;
            assert!(!drawn.is_empty(), "{size:?} {what}");
            for d in drawn {
                assert!(d.vertices > 0, "{size:?} {what}: {} drew nothing", d.track);
                assert!(
                    d.vertices <= 8 * d.columns,
                    "{size:?} {what}: {} has {} vertices over {} columns",
                    d.track,
                    d.vertices,
                    d.columns
                );
            }
        };
        check(&mut h, "whole take");
        for _ in 0..10 {
            act(&mut h, TimelineCmd::ZoomIn);
        }
        check(&mut h, "zoomed in to seconds");
        for _ in 0..8 {
            act(&mut h, TimelineCmd::ZoomIn);
        }
        check(&mut h, "zoomed in to samples");
    }
}

#[test]
fn the_edited_view_hides_a_cut_and_original_shows_it() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    assert!(
        h.query_all_by_label("41:07").next().is_some(),
        "Original: the whole take"
    );
    // Episode 13 has a cut from 740.0 to 751.2 s. Select across it and zoom to the selection.
    let sel = Selection::span((739.0 * RATE) as u64, (752.0 * RATE) as u64, None);
    h.state_mut().studio.selection = sel;
    act(&mut h, TimelineCmd::ZoomSelection);
    let orig = window_frames(&h);
    assert!((orig / RATE - 13.0 * 1.1).abs() < 0.05, "{}", orig / RATE);
    pick(&mut h, Role::RadioButton, "Edited view");
    assert!(h.state().studio.timeline.edited);
    // 2467 s less the two cuts (11.2 s and 5.5 s).
    assert!(
        h.query_all_by_label("40:50").next().is_some(),
        "Edited: the cut time is gone"
    );
    act(&mut h, TimelineCmd::ZoomSelection);
    let edited = window_frames(&h);
    assert!(
        (edited / RATE - 1.8 * 1.1).abs() < 0.05,
        "only the kept 1.8 s show: {}",
        edited / RATE
    );
    // The playhead inside the cut sits at the seam: 740 s raw is 734.5 s edited (the 5.5 s retake
    // cut comes before it).
    h.state_mut().studio.timeline.playhead = (745.0 * RATE) as u64;
    settle(&mut h);
    let v = h
        .get_by_role_and_label(Role::Slider, "Playhead")
        .accesskit_node()
        .numeric_value()
        .unwrap();
    assert!((v - 734.5).abs() < 1e-6, "{v}");
    pick(&mut h, Role::RadioButton, "Original view");
    assert!(!h.state().studio.timeline.edited);
}

#[test]
fn a_click_moves_the_playhead_a_drag_selects_and_shift_click_extends() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    act(&mut h, TimelineCmd::ZoomIn);
    act(&mut h, TimelineCmd::ZoomIn);
    // Snap would catch the playhead itself; turn it off for exact numbers.
    pick(&mut h, Role::Button, "Snap");
    assert!(!h.state().studio.timeline.snap);
    let p = in_track(&h, 0.2);
    click_at(&mut h, p, Modifiers::NONE);
    let ph = h.state().studio.timeline.playhead;
    let expect = h.state().studio.timeline.axis_at(p.x);
    assert!((ph as f64 - expect).abs() <= h.state().studio.timeline.spp + 1.0);
    // Drag from 30 % to 50 %: a selection on every track.
    let (a, b) = (in_track(&h, 0.3), in_track(&h, 0.5));
    drag(&mut h, a, b);
    let s = h.state().studio.selection.clone().expect("a selection");
    assert_eq!(s.track, None);
    let tl = &h.state().studio.timeline;
    assert!((tl.x_of(s.from as f64) - a.x).abs() <= 1.5);
    assert!((tl.x_of(s.to as f64) - b.x).abs() <= 1.5);
    // Shift+click at 80 % extends it from where it started.
    let c = in_track(&h, 0.8);
    click_at(&mut h, c, Modifiers::SHIFT);
    let e = h
        .state()
        .studio
        .selection
        .clone()
        .expect("still a selection");
    assert_eq!(e.from, s.from);
    assert!((h.state().studio.timeline.x_of(e.to as f64) - c.x).abs() <= 1.5);
    // Esc clears it.
    h.key_press(Key::Escape);
    settle(&mut h);
    assert_eq!(h.state().studio.selection, None);
}

#[test]
fn keys_alone_move_the_playhead_zoom_select_and_shuttle() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let ph = |h: &Harness<'_, NorseVoiceApp>| h.state().studio.timeline.playhead;
    h.key_press(Key::ArrowRight);
    settle(&mut h);
    assert_eq!(ph(&h), 48_000, "Right: one second");
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    settle(&mut h);
    assert_eq!(ph(&h), 11 * 48_000, "Shift+Right: ten more");
    h.key_press(Key::Period);
    settle(&mut h);
    assert_eq!(ph(&h), 11 * 48_000 + 480, ". nudges 10 ms");
    h.key_press(Key::End);
    settle(&mut h);
    let total = h.state().studio.take.as_ref().unwrap().summary.frames;
    assert_eq!(ph(&h), total);
    h.key_press(Key::Home);
    settle(&mut h);
    assert_eq!(ph(&h), 0);
    // Alt+Right: the next marker or part (the retake cut at 24 s comes first).
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowRight);
    settle(&mut h);
    assert_eq!(ph(&h), 24 * 48_000);
    // The value a screen reader hears follows.
    let v = h
        .get_by_role_and_label(Role::Slider, "Playhead")
        .accesskit_node()
        .numeric_value();
    assert_eq!(v, Some(24.0));
    let w = window_frames(&h);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Equals);
    settle(&mut h);
    assert!(
        (window_frames(&h) - w / 2.0).abs() < 1.0,
        "Ctrl+= is twice as close"
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num0);
    settle(&mut h);
    assert!((window_frames(&h) - w).abs() < 1.0, "Ctrl+0 fits");
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    settle(&mut h);
    assert_eq!(
        h.state().studio.selection.as_ref().map(|s| (s.from, s.to)),
        Some((0, total))
    );
    h.key_press(Key::Escape);
    settle(&mut h);
    assert_eq!(h.state().studio.selection, None);
    // J and L shuttle with varispeed playback; K stops.
    let before_shuttle = ph(&h);
    h.key_press(Key::L);
    settle(&mut h);
    assert!(h.state().studio.edit.play.is_some(), "L starts playback");
    assert!(ph(&h) > before_shuttle, "playhead advances forward");
    h.key_press(Key::L);
    settle(&mut h);
    assert_eq!(h.state().studio.timeline.shuttle, 2, "2x forward");
    let before_rev = ph(&h);
    h.key_press(Key::J);
    settle(&mut h);
    assert_eq!(h.state().studio.timeline.shuttle, -1, "-1x reverse");
    assert!(ph(&h) < before_rev, "playhead moves backward");
    h.key_press(Key::K);
    settle(&mut h);
    assert!(h.state().studio.edit.play.is_none(), "K stops playback");
    assert_eq!(h.state().studio.timeline.shuttle, 0);
    // M puts a marker on the saved take at the playhead.
    let at_m = ph(&h);
    let before = h.state().studio.take.as_ref().unwrap().markers.len();
    h.key_press(Key::M);
    settle(&mut h);
    let t = h.state().studio.take.as_ref().unwrap();
    assert_eq!(t.markers.len(), before + 1);
    assert!(t.markers.iter().any(|m| m.frame == at_m));
}

#[test]
fn the_ruler_scrubs_the_playhead_and_snaps_to_markers() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let ruler = h.get_by_role_and_label(Role::Slider, "Playhead").rect();
    let y = ruler.center().y;
    let (a, b) = (
        egui::pos2(ruler.left() + 40.0, y),
        egui::pos2(ruler.left() + 400.0, y),
    );
    drag(&mut h, a, b);
    let tl = &h.state().studio.timeline;
    assert!(
        (tl.x_of(tl.playhead as f64) - b.x).abs() <= 1.0,
        "the playhead followed"
    );
    // The marker at 300 s ("Setup") catches a click 5 points away.
    let x = h.state().studio.timeline.x_of(300.0 * RATE);
    click_at(&mut h, egui::pos2(x + 5.0, y), Modifiers::NONE);
    assert_eq!(h.state().studio.timeline.playhead, 300 * 48_000);
}

#[test]
fn ruler_drag_moves_playhead_and_track_drag_selects_in_both_views() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));

    for edited in [false, true] {
        pick(
            &mut h,
            Role::RadioButton,
            if edited {
                "Edited view"
            } else {
                "Original view"
            },
        );
        settle(&mut h);
        h.state_mut().studio.selection = None;
        h.state_mut().studio.timeline.playhead = 0;
        settle(&mut h);

        // 1. Dragging in the ruler moves the playhead and never creates a selection (even if the
        //    pointer moves vertically down into the tracks while dragging).
        let ruler = h.get_by_role_and_label(Role::Slider, "Playhead").rect();
        let track_y = h.state().studio.timeline.drawn[0].lane.center().y;
        let r_from = egui::pos2(ruler.left() + 60.0, ruler.center().y);
        let r_to = egui::pos2(ruler.left() + 360.0, track_y);
        drag(&mut h, r_from, r_to);
        assert!(
            h.state().studio.timeline.playhead > 0,
            "edited={edited}: ruler drag must move playhead"
        );
        assert_eq!(
            h.state().studio.selection,
            None,
            "edited={edited}: ruler drag must never create a track selection"
        );

        // 2. Dragging across a track creates a selection without losing it when pointer moves up
        //    over the ruler.
        let ph_before = h.state().studio.timeline.playhead;
        let t_from = in_track(&h, 0.25);
        let t_to = egui::pos2(
            h.state().studio.timeline.lane.left() + h.state().studio.timeline.lane.width() * 0.55,
            ruler.center().y,
        );
        drag(&mut h, t_from, t_to);
        assert!(
            h.state().studio.selection.is_some(),
            "edited={edited}: track drag must create a selection"
        );
        assert_eq!(
            h.state().studio.timeline.playhead,
            ph_before,
            "edited={edited}: track drag must not move playhead"
        );
    }
}

#[test]
fn the_idle_timeline_asks_for_nothing_and_draws_nothing() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1920.0, 1080.0)] {
        let mut h = studio(&fake, size);
        let sent = h.state().studio.timeline.cache.sent;
        assert!(sent > 0, "the peaks were asked for once");
        for _ in 0..5 {
            h.step();
        }
        assert_eq!(
            h.state().studio.timeline.cache.sent,
            sent,
            "{size:?}: none while idle"
        );
        assert_eq!(repaint_delay(&h), Duration::MAX, "{size:?}: no timer");
        assert!(!h.ctx.has_requested_repaint());
        // Zooming in to the next level (4× closer) asks for the chunks that come into view,
        // once.
        for _ in 0..3 {
            act(&mut h, TimelineCmd::ZoomIn);
        }
        let more = h.state().studio.timeline.cache.sent;
        assert!(more > sent);
        for _ in 0..5 {
            h.step();
        }
        assert_eq!(h.state().studio.timeline.cache.sent, more);
        assert!(!h.ctx.has_requested_repaint());
    }
}

/// The drawn height of a track's lane.
fn lane_height(h: &Harness<'_, NorseVoiceApp>, track: &str) -> f32 {
    h.state()
        .studio
        .timeline
        .drawn
        .iter()
        .find(|d| d.track == track)
        .map_or(0.0, |d| d.lane.height())
}

#[test]
fn track_heights_change_and_mute_reads_from_the_mixer() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    // With fixed 96 px rows, TX1's bottom handle sits below the 1280x720 viewport until scrolled.
    let at = in_track(&h, 0.5);
    wheel(&mut h, at, vec2(0.0, -4.0), Modifiers::NONE);
    assert!(
        h.state().studio.timeline.scroll_y > 0.0,
        "tracks scroll vertically when taller than viewport"
    );
    let before = lane_height(&h, "TX1");
    let handle = h.get_by_role_and_label(Role::Splitter, "TX1 height").rect();
    drag(&mut h, handle.center(), handle.center() + vec2(0.0, 40.0));
    settle(&mut h);
    let after = lane_height(&h, "TX1");
    assert!((after - before - 40.0).abs() < 2.0, "{before} to {after}");
    // Scroll back up so PodMic USB's mute button is visible in the tracks viewport.
    wheel(&mut h, at, vec2(0.0, 4.0), Modifiers::NONE);
    // Mute goes to the mixer, and the button shows what the mixer says.
    pick(&mut h, Role::Button, "Mute PodMic USB track");
    settle(&mut h);
    let muted = h
        .state()
        .studio
        .mixer
        .channels
        .iter()
        .find(|c| c.label == "PodMic USB")
        .is_some_and(|c| c.mute);
    assert!(muted, "the mixer muted the channel");
    let node = h.get_by_role_and_label(Role::Button, "Mute PodMic USB track");
    assert_eq!(
        node.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
}

#[test]
fn ruler_drag_sends_throttled_studio_scrub_and_stops_on_release() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1280.0, 720.0));
    let ruler = h.get_by_role_and_label(Role::Slider, "Playhead").rect();
    let y = ruler.center().y;
    let from = egui::pos2(ruler.left() + 40.0, y);
    let to = egui::pos2(ruler.left() + 440.0, y);

    // Drag across the ruler in 10 rapid steps (~333 ms total, throttled at 40 ms -> <= 9 scrubs).
    h.hover_at(from);
    h.drag_at(from);
    h.step();
    for i in 1..=10 {
        h.hover_at(from + (to - from) * (i as f32 / 10.0));
        h.step();
    }
    h.drop_at(to);
    settle(&mut h);

    let reqs = sent(&log);
    let scrubs: Vec<(u64, f32)> = reqs
        .iter()
        .filter_map(|r| match r {
            Request::StudioScrub { frame, speed, .. } => Some((*frame, *speed)),
            _ => None,
        })
        .collect();
    assert!(!scrubs.is_empty(), "ruler drag must send StudioScrub");
    assert!(
        scrubs.len() < 10,
        "scrub should be throttled (got {} for 10 drag steps)",
        scrubs.len()
    );
    assert!(
        scrubs.iter().all(|(_, s)| *s > 0.0 && *s <= 4.0),
        "forward drag has positive varispeed: {scrubs:?}"
    );
    assert!(
        reqs.iter().any(|r| matches!(r, Request::StudioPlayStop)),
        "releasing the drag stops scrub playback"
    );
    // Idle after scrub has zero repaints and no running Play timer.
    assert!(h.state().studio.edit.play.is_none());
    h.step();
    assert!(!h.ctx.has_requested_repaint());
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn jkl_shuttle_and_k_hold_jog_send_studio_play_with_speed_and_stop() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1280.0, 720.0));
    h.state_mut().studio.timeline.playhead = (100.0 * RATE) as u64;
    settle(&mut h);
    sent(&log);

    // L -> 1x, 2x, 4x
    let mut speeds = Vec::new();
    for _ in 0..4 {
        h.key_press(Key::L);
        settle(&mut h);
        for r in sent(&log) {
            if let Request::StudioPlay { speed: Some(s), .. } = r {
                speeds.push(s);
            }
        }
    }
    assert_eq!(speeds, vec![1.0, 2.0, 4.0, 4.0]);

    // J -> -1x, -2x, -4x
    speeds.clear();
    for _ in 0..3 {
        h.key_press(Key::J);
        settle(&mut h);
        for r in sent(&log) {
            if let Request::StudioPlay { speed: Some(s), .. } = r {
                speeds.push(s);
            }
        }
    }
    assert_eq!(speeds, vec![-1.0, -2.0, -4.0]);

    // K -> StudioPlayStop and zero repaints when stopped.
    h.key_press(Key::K);
    settle(&mut h);
    assert!(
        sent(&log)
            .iter()
            .any(|r| matches!(r, Request::StudioPlayStop))
    );
    assert!(h.state().studio.edit.play.is_none());
    h.step();
    assert!(!h.ctx.has_requested_repaint());
    assert_eq!(repaint_delay(&h), Duration::MAX);

    // Hold K + press L -> +0.25x jog; release K -> StudioPlayStop.
    h.key_down(Key::K);
    h.run_steps(2);
    sent(&log);
    h.key_press(Key::L);
    settle(&mut h);
    let jog_fwd = sent(&log);
    assert!(
        jog_fwd.iter().any(|r| matches!(
            r,
            Request::StudioPlay {
                speed: Some(s),
                to_frame: None,
                ..
            } if (*s - 0.25).abs() < 1e-4
        )),
        "K+L should jog at +0.25x: {jog_fwd:?}"
    );
    h.key_up(Key::K);
    settle(&mut h);
    assert!(
        sent(&log)
            .iter()
            .any(|r| matches!(r, Request::StudioPlayStop)),
        "releasing K stops +0.25x jog"
    );

    // Hold K + press J -> -0.25x jog; release K -> StudioPlayStop.
    h.key_down(Key::K);
    h.run_steps(2);
    sent(&log);
    h.key_press(Key::J);
    settle(&mut h);
    let jog_rev = sent(&log);
    assert!(
        jog_rev.iter().any(|r| matches!(
            r,
            Request::StudioPlay {
                speed: Some(s),
                to_frame: None,
                ..
            } if (*s + 0.25).abs() < 1e-4
        )),
        "K+J should jog at -0.25x: {jog_rev:?}"
    );
    h.key_up(Key::K);
    settle(&mut h);
    assert!(
        sent(&log)
            .iter()
            .any(|r| matches!(r, Request::StudioPlayStop)),
        "releasing K stops -0.25x jog"
    );
}

#[test]
fn peaks_grew_event_refreshes_tail_without_polling_past_eof() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1280.0, 720.0));
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Live take".into()),
        count_in_secs: None,
    });
    h.run_steps(4);
    assert_eq!(h.state().studio.status.state, T::Recording);
    let take_id = h.state().studio.shown_take().unwrap().to_owned();
    // Pause so DemoBackend stops advancing position and doesn't emit more StudioPeaksGrew.
    h.state_mut().studio_act(StudioAction::Pause);
    h.run_steps(4);
    let _ = sent(&log);

    // Even after many frames while paused (live), no waveform polling occurs without StudioPeaksGrew.
    h.run_steps(36);
    let polled: Vec<_> = sent(&log)
        .into_iter()
        .filter(|r| matches!(r, Request::StudioGetWaveform { .. }))
        .collect();
    assert!(
        polled.is_empty(),
        "must not poll waveform while idle/paused without StudioPeaksGrew: {polled:?}"
    );

    // Inject StudioPeaksGrew with grown frames -> triggers incremental refresh up to those frames.
    let before_known = h.state().studio.timeline.cache.known_frames(&take_id);
    let grown = before_known + 96_000;
    h.state_mut().studio.on_event(
        Event::StudioPeaksGrew {
            take: take_id.clone(),
            frames: grown,
        },
        10.0,
    );
    h.run_steps(4);
    let reqs = sent(&log);
    let wave_reqs: Vec<(u64, u64)> = reqs
        .iter()
        .filter_map(|r| match r {
            Request::StudioGetWaveform {
                from_frame,
                to_frame,
                ..
            } => Some((*from_frame, *to_frame)),
            _ => None,
        })
        .collect();
    assert!(
        !wave_reqs.is_empty(),
        "StudioPeaksGrew should trigger incremental waveform refresh"
    );
    assert!(
        wave_reqs.iter().all(|(_, to)| *to <= grown),
        "must never ask past grown frames ({grown}): {wave_reqs:?}"
    );

    // Subsequent frames without another StudioPeaksGrew ask nothing more.
    h.run_steps(20);
    let after: Vec<_> = sent(&log)
        .into_iter()
        .filter(|r| matches!(r, Request::StudioGetWaveform { .. }))
        .collect();
    assert!(after.is_empty(), "must not poll after refresh: {after:?}");
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn timeline_accesskit_names_are_unique_across_the_window() {
    let fake = FakeSystem::new();
    let h = studio(&fake, vec2(1280.0, 720.0));
    assert_eq!(
        h.query_all_by_role_and_label(Role::List, "Tracks").count(),
        1
    );
    for name in [
        "Playhead",
        "Overview",
        "Scroll the timeline",
        "Zoom in",
        "Zoom out",
        "Zoom to fit",
        "Shorter tracks",
        "Taller tracks",
        "Snap",
        "Original view",
        "Edited view",
        "Mute PodMic USB track",
        "Solo PodMic USB track",
        "Show PodMic USB alone",
        "PodMic USB height",
        "Mute TX1 track",
        "Solo TX1 track",
        "Show TX1 alone",
        "TX1 height",
        "Show Mix alone",
        "Mix height",
    ] {
        let count = h.query_all_by_label(name).count();
        assert_eq!(count, 1, "{name} should appear once, found {count}");
    }
}

#[test]
fn playback_state_events_sync_playhead() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio_logged(&fake, vec2(1280.0, 720.0));
    let dir = h.state().studio.take.as_ref().unwrap().summary.path.clone();
    // 100 s edited in Episode 13 (after the 5.5 s cut at 24..29.5 s) is 105.5 s raw.
    let edited_target = (100.0 * RATE) as u64;
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(PlaybackState {
                state: PlaybackStatus::Playing,
                dir: Some(dir),
                frame: edited_target,
                total_frames: (2400.0 * RATE) as u64,
                rate: RATE as u32,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }),
        },
        0.0,
    );
    assert_eq!(
        h.state().studio.timeline.playhead,
        (105.5 * RATE) as u64,
        "playhead converts edited PlaybackState frame to raw frame"
    );
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: None,
                frame: 0,
                total_frames: 0,
                rate: 0,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }),
        },
        0.0,
    );
    settle(&mut h);
    assert!(h.state().studio.edit.play.is_none());
    assert!(!h.ctx.has_requested_repaint());
}

#[test]
fn tracks_keep_fixed_row_height_and_zoom_between_64_and_160_without_stretching() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(2560.0, 1440.0));
    // Even on a 2560x1440 window, tracks stay at TRACK_ROW_DEFAULT (96 px) instead of stretching.
    for track in ["PodMic USB", "TX1", "Mix"] {
        assert_eq!(
            lane_height(&h, track),
            studio::timeline::TRACK_ROW_DEFAULT,
            "{track} must not stretch vertically"
        );
    }

    // Zoom taller up to 160 px.
    for _ in 0..5 {
        if h.get_by_role_and_label(Role::Button, "Taller tracks")
            .accesskit_node()
            .is_disabled()
        {
            break;
        }
        pick(&mut h, Role::Button, "Taller tracks");
        settle(&mut h);
    }
    assert_eq!(
        h.state().studio.timeline.row_height,
        studio::timeline::TRACK_ROW_MAX
    );
    assert_eq!(lane_height(&h, "TX1"), 160.0);
    assert!(
        h.get_by_role_and_label(Role::Button, "Taller tracks")
            .accesskit_node()
            .is_disabled()
    );

    // Zoom shorter down to 64 px.
    for _ in 0..8 {
        if h.get_by_role_and_label(Role::Button, "Shorter tracks")
            .accesskit_node()
            .is_disabled()
        {
            break;
        }
        pick(&mut h, Role::Button, "Shorter tracks");
        settle(&mut h);
    }
    assert_eq!(
        h.state().studio.timeline.row_height,
        studio::timeline::TRACK_ROW_MIN
    );
    assert_eq!(lane_height(&h, "TX1"), 64.0);
    assert!(
        h.get_by_role_and_label(Role::Button, "Shorter tracks")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn snapshots_of_the_timeline_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .with_max_steps(64)
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        // Fold the mixer so the tracks have room (a compact window has it folded already).
        if h.query_by_role_and_label(Role::Button, "Fold").is_some() {
            pick(&mut h, Role::Button, "Fold");
        }
        settle(&mut h);
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            settle(h);
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "timeline-whole");
        // In to seconds around 12:20 (the cut at 740 s, hatched).
        h.state_mut().studio.timeline.playhead = (745.0 * RATE) as u64;
        h.state_mut().studio.selection =
            Selection::span((735.0 * RATE) as u64, (757.0 * RATE) as u64, None);
        act(&mut h, TimelineCmd::ZoomSelection);
        h.state_mut().studio.selection = None;
        save(&mut h, "timeline-seconds");
        h.state_mut().studio.selection =
            Selection::span((737.5 * RATE) as u64, (739.0 * RATE) as u64, None);
        save(&mut h, "timeline-selection");
        pick(&mut h, Role::RadioButton, "Edited view");
        save(&mut h, "timeline-edited");
        // In to milliseconds: the samples.
        for _ in 0..9 {
            act(&mut h, TimelineCmd::ZoomIn);
        }
        save(&mut h, "timeline-samples");
    }
}

#[test]
fn zooming_in_edited_keeps_the_frame_under_the_pointer() {
    let fake = FakeSystem::new();
    let mut h = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    assert!(h.state().studio.timeline.edited);
    let at = in_track(&h, 0.6);
    let t = h.state().studio.timeline.axis_at(at.x);
    for _ in 0..40 {
        wheel(&mut h, at, vec2(0.0, 1.0), Modifiers::COMMAND);
        let x = h.state().studio.timeline.x_of(t);
        assert!((x - at.x).abs() <= 1.0, "moved from {} to {x}", at.x);
    }
    // A click there puts the playhead on that frame, not a frame of a cut.
    pick(&mut h, Role::Button, "Snap");
    click_at(&mut h, at, Modifiers::NONE);
    let tl = &h.state().studio.timeline;
    let axis = crate::studio::waveform::Axis::new(
        &h.state().studio.take.as_ref().unwrap().edits.cuts,
        h.state().studio.take.as_ref().unwrap().summary.frames,
        true,
    );
    assert!((axis.to_axis(tl.playhead as f64) - t).abs() <= 1.0 + tl.spp);
}

#[test]
fn zoom_to_selection_has_a_button_and_a_key() {
    let fake = FakeSystem::new();
    for key in [false, true] {
        let mut h = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
        assert!(
            h.get_by_role_and_label(Role::Button, "Zoom to selection")
                .accesskit_node()
                .is_disabled()
        );
        h.state_mut().studio.selection = Selection::span(300 * 48_000, 302 * 48_000, None);
        settle(&mut h);
        if key {
            h.key_press_modifiers(Modifiers::COMMAND, Key::E);
        } else {
            pick(&mut h, Role::Button, "Zoom to selection");
        }
        settle(&mut h);
        assert!((window_frames(&h) / RATE - 2.2).abs() < 0.01);
    }
}

#[test]
fn the_pointer_shows_its_time_without_keeping_the_window_awake() {
    let fake = FakeSystem::new();
    let mut h = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    let at = in_track(&h, 0.4);
    h.hover_at(at);
    settle(&mut h);
    h.step();
    assert!(
        !h.ctx.has_requested_repaint(),
        "a still pointer draws nothing"
    );
}

/// Waveform requests in `reqs`.
fn waveform_asks(reqs: &[Request]) -> usize {
    reqs.iter()
        .filter(|r| matches!(r, Request::StudioGetWaveform { .. }))
        .count()
}

/// The whole of Episode 13 (41 min) down to 10 ms, one Ctrl+wheel notch (1.25×) at a time, three
/// tracks, a lane about 1600 points wide: how many waveform requests that takes, and the most in
/// one frame (ytelse.md F3, P5).
#[test]
fn a_whole_zoom_asks_for_few_chunks() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1800.0, 900.0));
    let at = in_track(&h, 0.5);
    let (mut total, mut most, mut notches) = (0, 0, 0);
    while window_frames(&h) > 0.010 * RATE + 1.0 && notches < 100 {
        h.hover_at(at);
        h.event(egui::Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: vec2(0.0, 1.0),
            phase: TouchPhase::Move,
            source: MouseWheelSource::Wheel,
            modifiers: Modifiers::COMMAND,
        });
        for _ in 0..120 {
            h.step();
            let n = waveform_asks(&sent(&log));
            total += n;
            most = most.max(n);
            if !h.ctx.has_requested_repaint() {
                break;
            }
        }
        notches += 1;
    }
    eprintln!("whole zoom: {notches} notches, {total} waveform requests, at most {most} a frame");
    assert!(notches > 40, "a real zoom: {notches}");
    // Measured 18 Dec 2026: 102 before (levels in steps of 2×, every one waited for), 86 with
    // steps of 4×, 96 with the next level asked ahead while zooming (none waited for).
    assert!(total > 0 && total <= 110, "{total} requests");
}
