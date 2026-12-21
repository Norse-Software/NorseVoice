//! Headless tests of cutting and the edit history (egui_kittest, the demo backend, phase S9):
//! a cut is one `StudioEditApply` with the selection and one undo step, editing is off while
//! recording and on while paused, a selection on one track is silenced, Restore takes back
//! exactly that cut, Play around cut plays 2 s each side in edited time, a changed version is
//! read again and said in one line, the history says who made each step, Revert since sends that
//! step, Esc closes the drawer, Ctrl+Z goes to the region used last, the keyboard alone does it
//! all, names are unique, nothing is drawn in idle, and snapshots when asked.

use super::ui_tests::pick;
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::edit::{CHANGED, EditCmd, OFF_WHILE_RECORDING, Picked};
use crate::studio::state::{Selection, TimelineCmd};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{
    Event, PlaybackState, PlaybackStatus, StudioCaller, StudioEditOp, StudioTransportState as T,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The demo's rate.
const RATE: f64 = 48_000.0;

fn f(secs: f64) -> u64 {
    (secs * RATE).round() as u64
}

/// The demo backend, writing down every request the window sends.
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
}

type Log = Arc<Mutex<Vec<Request>>>;
type H = Harness<'static, NorseVoiceApp>;

/// [`studio_as_it_opens`] in Original, where the axis is raw time and the numbers are plain.
fn studio(fake: &FakeSystem, size: egui::Vec2) -> (H, Log) {
    let (mut h, log) = studio_as_it_opens(fake, size);
    pick(&mut h, Role::RadioButton, "Original view");
    settle(&mut h);
    log.lock().unwrap().clear();
    (h, log)
}

/// The window on the studio tab at `size` with Episode 13 shown, and its request log.
fn studio_as_it_opens(fake: &FakeSystem, size: egui::Vec2) -> (H, Log) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    // Short frames, so playback of a few seconds outlasts a few of them.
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
    assert_eq!(take(&h).summary.name, "Episode 13");
    log.lock().unwrap().clear();
    (h, log)
}

/// Steps until the window stops asking to be drawn at once. While a take records (or plays) the
/// window draws on its timer, so then a few frames do.
fn settle(h: &mut H) {
    if h.state().studio.is_live() || h.state().studio.edit.play.is_some() {
        h.run_steps(12);
        return;
    }
    for _ in 0..120 {
        h.step();
        if h.state().studio.edit.play.is_some() {
            // Playback started in this frame: it draws on its clock now.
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

fn take(h: &H) -> &nv_ipc::StudioTakeDetail {
    h.state().studio.take.as_ref().expect("a take is shown")
}

/// The requests sent since the last call, and the log emptied.
fn sent(log: &Log) -> Vec<Request> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn applies(reqs: &[Request]) -> Vec<&Request> {
    reqs.iter()
        .filter(|r| matches!(r, Request::StudioEditApply { .. }))
        .collect()
}

fn act(h: &mut H, a: StudioAction) {
    h.state_mut().studio_act(a);
    settle(h);
}

fn edit(h: &mut H, c: EditCmd) {
    act(h, StudioAction::EditCmd(c));
}

fn select(h: &mut H, from: f64, to: f64, track: Option<&str>) {
    h.state_mut().studio.selection = Selection::span(f(from), f(to), track.map(str::to_owned));
    settle(h);
}

/// Zooms the view onto `from..to` seconds.
fn zoom_to(h: &mut H, from: f64, to: f64) {
    select(h, from, to, None);
    act(h, StudioAction::Timeline(TimelineCmd::ZoomSelection));
    h.state_mut().studio.selection = None;
    settle(h);
}

/// The point on the first track's lane at raw `secs` (Original view).
fn at_raw(h: &H, secs: f64) -> egui::Pos2 {
    let tl = &h.state().studio.timeline;
    egui::pos2(tl.x_of(secs * RATE), tl.drawn[0].lane.center().y)
}

/// A click on the first track's lane at raw `secs`.
fn click_raw(h: &mut H, secs: f64, mods: Modifiers) {
    let at = at_raw(h, secs);
    click_at(h, at, mods);
}

fn click_at(h: &mut H, at: egui::Pos2, mods: Modifiers) {
    h.event(egui::Event::ModifiersChanged(mods));
    h.hover_at(at);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: mods,
        });
    }
    settle(h);
    h.event(egui::Event::ModifiersChanged(Modifiers::NONE));
    settle(h);
}

/// What the timeline bar says (the edit note).
fn note(h: &H) -> Option<String> {
    h.state().studio.edit.note.clone()
}

fn shows(h: &H, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

fn disabled(h: &H, label: &str) -> bool {
    h.get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

fn as_assistant(h: &mut H, req: Request) {
    h.state_mut().backend.call(req).expect("the demo answers");
    settle(h);
}

fn agent_cut(take: &str, label: &str, from: f64, to: f64, version: Option<u64>) -> Request {
    Request::StudioEditApply {
        take: take.into(),
        ops: vec![StudioEditOp::Cut {
            from: f(from),
            to: f(to),
            why: "pause".into(),
        }],
        by: StudioCaller::Agent,
        label: label.into(),
        expect_version: version,
    }
}

fn steps(h: &H) -> Vec<String> {
    h.get_by_role_and_label(Role::List, "Edit steps")
        .children()
        .filter(|n| n.accesskit_node().role() == Role::ListItem)
        .filter_map(|n| n.accesskit_node().label())
        .collect()
}

fn repaint_delay(h: &H) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

// ---------------------------------------------------------------------------------------------

/// The shown axis, as the timeline draws it.
fn axis(h: &H) -> crate::studio::waveform::Axis {
    let v = &h.state().studio;
    crate::studio::waveform::Axis::new(
        &take(h).edits.cuts,
        take(h).summary.frames,
        v.timeline.edited,
    )
}

#[test]
fn every_way_to_cut_takes_the_sound_away_at_once_and_undo_brings_it_back() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    assert!(
        h.state().studio.timeline.edited,
        "Edited is how a take opens"
    );
    type Way = (&'static str, fn(&mut H));
    let ways: [Way; 5] = [
        ("Delete", |h| h.key_press(Key::Delete)),
        ("Backspace", |h| h.key_press(Key::Backspace)),
        ("Ctrl+X", |h| {
            h.key_press_modifiers(Modifiers::COMMAND, Key::X)
        }),
        ("the button", |h| pick(h, Role::Button, "Cut")),
        ("the menu", |h| {
            let tl = &h.state().studio.timeline;
            let at = tl.x_of(axis(h).to_axis(301.5 * RATE));
            let pos = egui::pos2(at, tl.drawn[0].lane.center().y);
            h.hover_at(pos);
            for pressed in [true, false] {
                h.event(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Secondary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            settle(h);
            h.query_all_by_role_and_label(Role::Button, "Cut")
                .last()
                .unwrap()
                .click();
        }),
    ];
    for (name, cut) in ways {
        select(&mut h, 290.0, 320.0, None);
        act(&mut h, StudioAction::Timeline(TimelineCmd::ZoomSelection));
        select(&mut h, 300.0, 303.0, None);
        let (len, seams, left) = (
            axis(&h).len(),
            axis(&h).seams().len(),
            h.state().studio.timeline.start,
        );
        cut(&mut h);
        settle(&mut h);
        let now = axis(&h);
        assert_eq!(len - now.len(), f(3.0), "{name}: gone from the drawing");
        assert_eq!(now.seams().len(), seams + 1, "{name}: a seam is left");
        let tl = &h.state().studio.timeline;
        let seam = now.to_axis(300.0 * RATE);
        assert!(now.seams().contains(&seam));
        assert_eq!(
            now.to_axis(tl.playhead as f64),
            seam,
            "{name}: the playhead is at the seam"
        );
        assert!((tl.start - left).abs() < 1.0, "{name}: the view stays put");
        assert!(h.state().studio.selection.is_none());
        assert!(shows(&h, "Cut 3.0 s \u{00b7}"), "{name}");
        pick(&mut h, Role::Button, "Undo");
        settle(&mut h);
        assert_eq!(axis(&h).len(), len, "{name}: undo");
        assert_eq!(axis(&h).seams().len(), seams, "{name}: undo");
    }
}

#[test]
fn a_cut_is_brought_back_from_its_seam() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    select(&mut h, 299.0, 306.0, None);
    act(&mut h, StudioAction::Timeline(TimelineCmd::ZoomSelection));
    let len = axis(&h).len();
    select(&mut h, 300.0, 303.0, None);
    h.key_press(Key::Delete);
    settle(&mut h);
    let tl = &h.state().studio.timeline;
    let seam = egui::pos2(
        tl.x_of(axis(&h).to_axis(300.0 * RATE)),
        tl.drawn[0].lane.center().y,
    );
    click_at(&mut h, seam, Modifiers::NONE);
    h.get_by_role_and_label(Role::Group, "Picked cut");
    pick(&mut h, Role::Button, "Restore cut");
    settle(&mut h);
    assert_eq!(axis(&h).len(), len);
}

#[test]
fn a_drag_up_to_a_seam_cuts_only_what_is_seen() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    // The demo's cut from 740.0 to 751.2 s is a seam here.
    select(&mut h, 737.0, 754.0, None);
    act(&mut h, StudioAction::Timeline(TimelineCmd::ZoomSelection));
    h.state_mut().studio.selection = None;
    settle(&mut h);
    let tl = &h.state().studio.timeline;
    let y = tl.drawn[0].lane.center().y;
    let from = egui::pos2(tl.x_of(axis(&h).to_axis(738.0 * RATE)), y);
    let to = egui::pos2(tl.x_of(axis(&h).to_axis(740.0 * RATE)) + 3.0, y);
    h.event(egui::Event::ModifiersChanged(Modifiers::NONE));
    h.hover_at(from);
    for (pos, pressed) in [(from, true), (to, false)] {
        h.hover_at(pos);
        h.step();
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    settle(&mut h);
    let s = h.state().studio.selection.clone().expect("a selection");
    assert_eq!(s.to, f(740.0), "up to the seam, not over the hidden cut");
    sent(&log);
    h.key_press(Key::Delete);
    settle(&mut h);
    let reqs = sent(&log);
    assert!(matches!(
        applies(&reqs)[..],
        [Request::StudioEditApply { ops, .. }]
            if matches!(ops[..], [StudioEditOp::Cut { from, to, .. }]
                if from == s.from && to == f(740.0))
    ));
}

#[test]
fn a_refused_cut_is_said_as_a_warning_and_the_selection_stays() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_as_it_opens(&fake, vec2(1280.0, 720.0));
    // Nothing selected.
    h.key_press(Key::Delete);
    settle(&mut h);
    assert!(applies(&sent(&log)).is_empty());
    assert!(shows(&h, "Select a stretch first: drag across the tracks."));
    assert!(h.state().studio.edit.note_warn);
    // All of it is cut already.
    select(&mut h, 742.0, 745.0, None);
    h.key_press(Key::Delete);
    settle(&mut h);
    assert!(shows(&h, "That stretch is cut already."));
    // The service says no: the edits changed under the window.
    let id = take(&h).summary.id.clone();
    select(&mut h, 300.0, 302.0, None);
    h.state_mut()
        .backend
        .call(agent_cut(&id, "Tighten pauses", 1500.0, 1501.0, None))
        .unwrap();
    h.state_mut()
        .studio_act(StudioAction::EditCmd(EditCmd::Cut));
    settle(&mut h);
    assert!(shows(&h, CHANGED));
    assert!(h.state().studio.edit.note_warn);
    let s = h.state().studio.selection.clone().expect("still selected");
    assert_eq!((s.from, s.to), (f(300.0), f(302.0)));
    // One more press does it.
    h.key_press(Key::Delete);
    settle(&mut h);
    assert!(shows(&h, "Cut 2.0 s \u{00b7}"));
    assert!(!h.state().studio.edit.note_warn);
}

#[test]
fn a_cut_is_one_apply_with_the_selection_and_one_undo_step() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    let before = take(&h).edits.clone();
    let cursor = h.state().studio.history.as_ref().unwrap().cursor;
    select(&mut h, 100.0, 103.5, None);
    assert!(!disabled(&h, "Cut"));
    h.key_press(Key::Delete);
    settle(&mut h);
    let reqs = sent(&log);
    let a = applies(&reqs);
    assert_eq!(a.len(), 1, "one apply: {reqs:?}");
    let Request::StudioEditApply {
        ops,
        by,
        label,
        expect_version,
        ..
    } = a[0]
    else {
        unreachable!()
    };
    assert_eq!(
        ops,
        &[StudioEditOp::Cut {
            from: f(100.0),
            to: f(103.5),
            why: "you".into()
        }]
    );
    assert_eq!(*by, StudioCaller::User);
    assert_eq!(label, "Cut 1:40.000\u{2013}1:43.500");
    assert_eq!(*expect_version, Some(before.version), "the version read");
    let now = take(&h).edits.clone();
    assert_eq!(now.cuts.len(), before.cuts.len() + 1);
    assert_eq!(now.version, before.version + 1);
    assert!(h.state().studio.selection.is_none(), "the cut is gone");
    let hist = h.state().studio.history.as_ref().unwrap();
    assert_eq!(hist.cursor, cursor + 1, "one step");

    // Ctrl+Z takes it back in one go, and the bar says what.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h);
    let reqs = sent(&log);
    let undos: Vec<_> = reqs
        .iter()
        .filter(|r| matches!(r, Request::StudioEditUndo { .. }))
        .collect();
    assert_eq!(undos.len(), 1);
    assert!(matches!(
        undos[0],
        Request::StudioEditUndo { expect_version: Some(v), .. } if *v == before.version + 1
    ));
    assert_eq!(take(&h).edits.cuts, before.cuts);
    assert_eq!(
        note(&h).as_deref(),
        Some("Undid: Cut 1:40.000\u{2013}1:43.500")
    );
    assert!(shows(&h, "Undid: Cut 1:40.000"));
    // And Ctrl+Shift+Z brings it again.
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    settle(&mut h);
    assert_eq!(take(&h).edits.cuts.len(), before.cuts.len() + 1);
    assert!(note(&h).is_some_and(|n| n.starts_with("Redid: Cut")));
}

#[test]
fn editing_is_off_while_recording_and_on_while_paused() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    act(
        &mut h,
        StudioAction::Record {
            name: Some("Episode 14".into()),
            count_in_secs: None,
        },
    );
    h.run_steps(8);
    assert_eq!(h.state().studio.status.state, T::Recording);
    sent(&log);
    select(&mut h, 0.0, 0.5, None);
    edit(&mut h, EditCmd::Cut);
    assert!(applies(&sent(&log)).is_empty(), "nothing sent");
    assert_eq!(note(&h).as_deref(), Some(OFF_WHILE_RECORDING));
    assert!(shows(&h, OFF_WHILE_RECORDING), "the bar says why");
    for b in [
        "Cut",
        "Cut before playhead",
        "Cut after playhead",
        "Split at playhead",
    ] {
        assert!(disabled(&h, b), "{b} is off while recording");
    }
    // Paused: what is recorded so far can be cut.
    act(&mut h, StudioAction::Pause);
    assert_eq!(h.state().studio.status.state, T::Paused);
    let rec = crate::studio::edit::editable_frames(&h.state().studio);
    assert!(rec > 0);
    h.state_mut().studio.selection = Selection::span(0, rec / 2, None);
    settle(&mut h);
    assert!(!disabled(&h, "Cut"));
    edit(&mut h, EditCmd::Cut);
    assert_eq!(applies(&sent(&log)).len(), 1);
    assert_eq!(take(&h).edits.cuts.len(), 1, "cut while paused");
    assert!(!shows(&h, OFF_WHILE_RECORDING));
    act(&mut h, StudioAction::Stop);
}

#[test]
fn a_selection_on_one_track_is_silenced_not_cut() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    let cuts = take(&h).edits.cuts.len();
    select(&mut h, 200.0, 201.0, Some("TX1"));
    assert!(h.query_by_role_and_label(Role::Button, "Cut").is_none());
    pick(&mut h, Role::Button, "Silence on TX1");
    settle(&mut h);
    let reqs = sent(&log);
    let a = applies(&reqs);
    assert_eq!(a.len(), 1);
    assert!(matches!(
        a[0],
        Request::StudioEditApply { ops, .. } if matches!(
            ops.as_slice(),
            [StudioEditOp::Silence { track, from, to, fill: nv_ipc::StudioSilenceFill::RoomTone }]
                if track == "TX1" && *from == f(200.0) && *to == f(201.0)
        )
    ));
    let e = &take(&h).edits;
    assert_eq!(e.cuts.len(), cuts, "no cut: the tracks stay in sync");
    assert_eq!(e.silences.len(), 1);
}

#[test]
fn restore_takes_back_exactly_that_cut() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    zoom_to(&mut h, 735.0, 757.0);
    let cuts = take(&h).edits.cuts.clone();
    let target = cuts.iter().find(|c| c.from == f(740.0)).unwrap().clone();
    // Click the hatched stretch: it is picked and its menu shows.
    click_raw(&mut h, 748.0, Modifiers::NONE);
    assert!(matches!(
        h.state().studio.edit.picked,
        Some(Picked::Cut { from, to, .. }) if from == target.from && to == target.to
    ));
    h.get_by_role_and_label(Role::Group, "Picked cut");
    assert!(shows(&h, "Cut 12:20.000\u{2013}12:31.200"));
    sent(&log);
    pick(&mut h, Role::Button, "Restore cut");
    settle(&mut h);
    let reqs = sent(&log);
    let a = applies(&reqs);
    assert_eq!(a.len(), 1);
    assert!(matches!(
        a[0],
        Request::StudioEditApply { ops, .. }
            if ops == &[StudioEditOp::Restore { id: target.id.clone() }]
    ));
    let left: Vec<_> = take(&h).edits.cuts.iter().map(|c| c.id.clone()).collect();
    let want: Vec<_> = cuts
        .iter()
        .filter(|c| c.id != target.id)
        .map(|c| c.id.clone())
        .collect();
    assert_eq!(left, want, "only that cut came back");
    assert!(h.state().studio.edit.picked.is_none());
    assert!(
        h.query_by_role_and_label(Role::Group, "Picked cut")
            .is_none()
    );
}

#[test]
fn play_around_a_cut_plays_two_seconds_each_side_in_edited_time() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    zoom_to(&mut h, 735.0, 757.0);
    click_raw(&mut h, 745.0, Modifiers::NONE);
    sent(&log);
    pick(&mut h, Role::Button, "Play around cut");
    settle(&mut h);
    // The seam of the cut at 740 s is 734.5 s edited (the 5.5 s retake before it is out).
    let reqs = sent(&log);
    let play: Vec<_> = reqs
        .iter()
        .filter(|r| matches!(r, Request::StudioPlay { .. }))
        .collect();
    assert_eq!(play.len(), 1);
    assert_eq!(
        play[0],
        &Request::StudioPlay {
            take: take(&h).summary.id.clone(),
            from_frame: Some(f(732.5)),
            to_frame: Some(f(736.5)),
            speed: None,
            raw: false,
        }
    );
    assert!(h.state().studio.edit.play.is_some(), "playing");
    pick(&mut h, Role::Button, "Stop playback");
    settle(&mut h);
    assert!(
        sent(&log)
            .iter()
            .any(|r| matches!(r, Request::StudioPlayStop))
    );
    assert!(h.state().studio.edit.play.is_none());

    // Shift and a click on the seam in Edited does the same.
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(
        h.state().studio.edit.picked.is_none(),
        "Esc lets go of the cut"
    );
    pick(&mut h, Role::RadioButton, "Edited view");
    settle(&mut h);
    let tl = &h.state().studio.timeline;
    let seam = egui::pos2(tl.x_of(734.5 * RATE), tl.drawn[0].lane.center().y);
    sent(&log);
    click_at(&mut h, seam, Modifiers::SHIFT);
    let reqs = sent(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioPlay { from_frame: Some(a), to_frame: Some(b), .. }
            if *a == f(732.5) && *b == f(736.5)
    )));
    edit(&mut h, EditCmd::Stop);
}

#[test]
fn playback_draws_only_while_it_runs_and_moves_the_playhead() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio(&fake, vec2(1280.0, 720.0));
    h.step();
    assert!(!h.ctx.has_requested_repaint(), "idle: nothing drawn");
    assert_eq!(repaint_delay(&h), Duration::MAX);
    h.state_mut().studio.timeline.playhead = f(10.0);
    h.key_press(Key::Space);
    h.run_steps(3);
    assert!(h.state().studio.edit.play.is_some());
    let d = repaint_delay(&h);
    assert!(
        d <= Duration::from_millis(40),
        "about 30 frames a second: {d:?}"
    );
    h.run_steps(8);
    // The demo plays from 10 s raw, which is 4.5 s edited; the playhead runs on.
    assert!(h.state().studio.timeline.playhead > f(10.0));
    h.key_press(Key::Space);
    settle(&mut h);
    assert!(h.state().studio.edit.play.is_none(), "Space stops");
    h.step();
    assert!(!h.ctx.has_requested_repaint(), "stopped: nothing drawn");
}

#[test]
fn playback_state_response_and_event_sync_playhead_and_stop_cleanly_in_idle() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio(&fake, vec2(1280.0, 720.0));
    let dir = take(&h).summary.path.clone();
    let len = take(&h).edits.edited_frames;

    // Response::PlaybackState(Playing) at 734.5 s edited moves playhead to 751.2 s raw (after the
    // 5.5 s retake cut and 11.2 s cut at 740..751.2 s).
    let now = h.ctx.input(|i| i.time);
    h.state_mut().studio.apply(
        Response::PlaybackState {
            state: PlaybackState {
                state: PlaybackStatus::Playing,
                dir: Some(dir.clone()),
                frame: f(734.5),
                total_frames: len,
                rate: RATE as u32,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            },
        },
        now,
    );
    assert_eq!(h.state().studio.timeline.playhead, f(751.2));

    // Event::PlaybackState(Paused) updates playhead and keeps edit.play paused.
    // 30.0 s edited is after the 5.5 s cut (24.0..29.5 s), so raw is 35.5 s.
    let now = h.ctx.input(|i| i.time);
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(PlaybackState {
                state: PlaybackStatus::Paused,
                dir: Some(dir.clone()),
                frame: f(30.0),
                total_frames: len,
                rate: RATE as u32,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }),
        },
        now,
    );
    assert_eq!(h.state().studio.timeline.playhead, f(35.5));
    assert!(
        h.state()
            .studio
            .edit
            .play
            .as_ref()
            .is_some_and(|p| p.paused)
    );

    // Event::PlaybackState(Stopped) with final frame syncs playhead and stops repaints.
    let now = h.ctx.input(|i| i.time);
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: Some(dir),
                frame: f(32.0),
                total_frames: len,
                rate: RATE as u32,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }),
        },
        now,
    );
    settle(&mut h);
    assert_eq!(h.state().studio.timeline.playhead, f(37.5));
    assert!(h.state().studio.edit.play.is_none());
    h.step();
    assert!(!h.ctx.has_requested_repaint());
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn a_changed_version_is_read_again_and_said_in_one_line() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    let id = take(&h).summary.id.clone();
    let v = take(&h).edits.version;
    select(&mut h, 300.0, 302.0, None);
    // The assistant cuts while the window has not drawn yet: its version is old.
    h.state_mut()
        .backend
        .call(agent_cut(&id, "Tighten pauses", 1500.0, 1501.0, None))
        .unwrap();
    sent(&log);
    h.state_mut()
        .studio_act(StudioAction::EditCmd(EditCmd::Cut));
    let reqs = sent(&log);
    assert!(matches!(
        applies(&reqs)[..],
        [Request::StudioEditApply { expect_version: Some(x), .. }] if *x == v
    ));
    assert!(
        reqs.iter()
            .any(|r| matches!(r, Request::StudioEditHistory { .. })),
        "read again"
    );
    settle(&mut h);
    assert_eq!(note(&h).as_deref(), Some(CHANGED));
    assert!(h.state().problem.is_none(), "one line, no notice");
    assert_eq!(take(&h).edits.version, v + 1, "the new version is in");
    assert!(take(&h).edits.cuts.iter().any(|c| c.from == f(1500.0)));
    // Once more works.
    select(&mut h, 300.0, 302.0, None);
    edit(&mut h, EditCmd::Cut);
    assert_eq!(take(&h).edits.version, v + 2);
    assert_eq!(note(&h).as_deref(), Some("Cut 2.0 s"));
    assert!(h.state().studio.edit.note_undo);
    assert!(shows(&h, "Cut 2.0 s \u{00b7}"));
}

#[test]
fn the_history_says_who_made_each_step_and_reverts_the_assistant() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 900.0));
    let id = take(&h).summary.id.clone();
    // A Clean up tool run by the person, then the assistant twice.
    h.state_mut()
        .backend
        .call(Request::StudioEditApply {
            take: id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: f(400.0),
                to: f(401.0),
                why: "pause".into(),
            }],
            by: StudioCaller::User,
            label: "Tighten pauses (3)".into(),
            expect_version: None,
        })
        .unwrap();
    as_assistant(&mut h, agent_cut(&id, "Cut the cough", 500.0, 501.0, None));
    as_assistant(
        &mut h,
        agent_cut(&id, "Cut the false start", 600.0, 602.0, None),
    );
    pick(&mut h, Role::Button, "History");
    settle(&mut h);
    h.get_by_role_and_label(Role::Group, "Edit history");
    let s = steps(&h);
    assert_eq!(
        s,
        [
            "Step 6: Cut the false start, Assistant, 11:26, now",
            "Step 5: Cut the cough, Assistant, 11:25",
            "Step 4: Tighten pauses (3), Tighten pauses, 11:24",
            "Step 3: Retake line 2, You, 11:23",
            "Step 2: Split into parts, You, 11:22",
            "Step 1: Cut 12:20.0\u{2013}12:31.2, You, 11:21",
            "Before any edits",
        ],
        "newest first, with who and when"
    );
    // Revert on the first assistant step: one request for that step, the person's steps stay.
    sent(&log);
    pick(&mut h, Role::Button, "Revert assistant since step 5");
    settle(&mut h);
    let reqs = sent(&log);
    let step5 = h.state().studio.history.as_ref().unwrap().steps[4].id;
    let reverts: Vec<_> = reqs
        .iter()
        .filter(|r| matches!(r, Request::StudioEditRevertAgentSince { .. }))
        .collect();
    assert_eq!(reverts.len(), 1);
    assert!(matches!(
        reverts[0],
        Request::StudioEditRevertAgentSince { since_step, expect_version: Some(_), .. }
            if *since_step == step5
    ));
    let froms: Vec<u64> = take(&h).edits.cuts.iter().map(|c| c.from).collect();
    assert!(froms.contains(&f(400.0)), "the person's Clean up stays");
    assert!(!froms.contains(&f(500.0)) && !froms.contains(&f(600.0)));
    assert!(steps(&h)[0].starts_with("Step 7: Revert assistant since step 5, You"));
    assert!(
        steps(&h)
            .iter()
            .any(|l| l == "Step 5: Cut the cough, Assistant, 11:25, reverted"),
        "the reverted step stays in the history marked reverted: {:?}",
        steps(&h)
    );
    assert!(
        h.query_by_role_and_label(Role::Button, "Revert assistant since step 5")
            .is_none(),
        "reverted assistant steps hide the Revert button"
    );
}

#[test]
fn clicking_a_step_goes_back_one_undo_at_a_time() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 900.0));
    let v = take(&h).edits.version;
    edit(&mut h, EditCmd::History(true));
    sent(&log);
    pick(
        &mut h,
        Role::ListItem,
        "Step 1: Cut 12:20.0\u{2013}12:31.2, You, 11:21",
    );
    settle(&mut h);
    let reqs = sent(&log);
    let undos: Vec<Option<u64>> = reqs
        .iter()
        .filter_map(|r| match r {
            Request::StudioEditUndo { expect_version, .. } => Some(*expect_version),
            _ => None,
        })
        .collect();
    assert_eq!(undos, [Some(v), Some(v + 1)], "two undos, each on the last");
    assert_eq!(h.state().studio.history.as_ref().unwrap().cursor, 1);
    assert_eq!(take(&h).edits.cuts.len(), 1);
    assert_eq!(note(&h).as_deref(), Some("Back to step 1."));
    assert!(steps(&h)[0].ends_with(", undone"));
    // And forward again to the newest.
    pick(
        &mut h,
        Role::ListItem,
        "Step 3: Retake line 2, You, 11:23, undone",
    );
    settle(&mut h);
    assert_eq!(h.state().studio.history.as_ref().unwrap().cursor, 3);
    assert_eq!(take(&h).edits.cuts.len(), 2);
}

#[test]
fn esc_and_close_shut_the_history() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio(&fake, vec2(1280.0, 900.0));
    h.key_press_modifiers(Modifiers::COMMAND, Key::H);
    settle(&mut h);
    assert!(h.state().studio.edit.history_open, "Ctrl+H opens it");
    h.get_by_role_and_label(Role::Group, "Edit history");
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(!h.state().studio.edit.history_open, "Esc closes it");
    assert!(
        h.query_by_role_and_label(Role::Group, "Edit history")
            .is_none()
    );
    pick(&mut h, Role::Button, "History");
    settle(&mut h);
    pick(&mut h, Role::Button, "Close history");
    settle(&mut h);
    assert!(!h.state().studio.edit.history_open);
    // Opening Clean up closes it, and the history closes Clean up.
    edit(&mut h, EditCmd::History(true));
    h.state_mut().studio.sheet = Some(crate::studio::Sheet::Cleanup);
    settle(&mut h);
    assert!(!h.state().studio.edit.history_open);
    edit(&mut h, EditCmd::History(true));
    assert_eq!(h.state().studio.sheet, None);
}

#[test]
fn undo_goes_to_the_region_used_last() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    act(&mut h, StudioAction::MixerUndo);
    sent(&log);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h);
    let reqs = sent(&log);
    assert!(
        reqs.iter()
            .any(|r| matches!(r, Request::StudioMixerUndo { .. })),
        "after the mixer: the mixer's undo, {reqs:?}"
    );
    assert!(
        !reqs
            .iter()
            .any(|r| matches!(r, Request::StudioEditUndo { .. }))
    );
    // Anything in the tracks makes it the edits' again.
    act(&mut h, StudioAction::Timeline(TimelineCmd::ZoomIn));
    sent(&log);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h);
    let reqs = sent(&log);
    assert!(
        reqs.iter()
            .any(|r| matches!(r, Request::StudioEditUndo { .. }))
    );
}

#[test]
fn cutting_works_with_the_keyboard_alone() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 900.0));
    let parts = take(&h).edits.parts.len();
    // Split at the playhead.
    h.state_mut().studio.timeline.playhead = f(1800.0);
    settle(&mut h);
    h.key_press_modifiers(Modifiers::COMMAND, Key::I);
    settle(&mut h);
    assert_eq!(take(&h).edits.parts.len(), parts + 1, "Ctrl+I splits");
    // Select with the keys, cut with Delete.
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    settle(&mut h);
    h.state_mut().studio.selection = Selection::span(f(100.0), f(101.0), None);
    settle(&mut h);
    h.key_press(Key::Delete);
    settle(&mut h);
    assert_eq!(applies(&sent(&log)).len(), 2);
    // Tab to the end of a cut in Original, and move it 10 ms with the arrows, then with `.`.
    zoom_to(&mut h, 735.0, 757.0);
    let mut found = false;
    for _ in 0..200 {
        h.key_press(Key::Tab);
        h.run();
        if h.query_by_role_and_label(Role::Splitter, "End of cut 3 at 12:31.200")
            .is_some_and(|n| n.accesskit_node().is_focused())
        {
            found = true;
            break;
        }
    }
    assert!(found, "the edge can be reached with Tab");
    sent(&log);
    h.key_press(Key::ArrowRight);
    settle(&mut h);
    let reqs = sent(&log);
    assert!(
        matches!(
            applies(&reqs)[..],
            [Request::StudioEditApply { ops, .. }] if matches!(
                ops.as_slice(),
                [StudioEditOp::Restore { .. }, StudioEditOp::Cut { from, to, .. }]
                    if *from == f(740.0) && *to == f(751.21)
            )
        ),
        "{reqs:?}"
    );
    h.key_press_modifiers(Modifiers::ALT, Key::Period);
    settle(&mut h);
    assert!(
        take(&h).edits.cuts.iter().any(|c| c.to == f(751.22)),
        "`Alt+.` moves the picked edge on"
    );
    // History by key, a step by Tab and Enter, Esc out.
    h.key_press_modifiers(Modifiers::COMMAND, Key::H);
    settle(&mut h);
    assert!(h.state().studio.edit.history_open);
    let first = steps(&h)[1].clone();
    h.get_by_role_and_label(Role::ListItem, &first).focus();
    h.run();
    h.key_press(Key::Enter);
    settle(&mut h);
    let hist = h.state().studio.history.as_ref().unwrap();
    assert_eq!(
        hist.cursor,
        hist.steps.len() - 1,
        "Enter on a step goes back"
    );
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(!h.state().studio.edit.history_open, "Esc closes it");
}

#[test]
fn names_are_unique_in_the_whole_window() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio(&fake, vec2(1920.0, 1080.0));
    let id = take(&h).summary.id.clone();
    as_assistant(&mut h, agent_cut(&id, "Cut the cough", 500.0, 501.0, None));
    zoom_to(&mut h, 735.0, 757.0);
    click_raw(&mut h, 745.0, Modifiers::NONE);
    edit(&mut h, EditCmd::History(true));
    for name in [
        "Cut",
        "Cut before playhead",
        "Cut after playhead",
        "Undo edit",
        "Redo edit",
        "History",
        "Split at playhead",
        "Play from playhead",
        "Restore cut",
        "Play around cut",
        "Picked cut",
        "Edit history",
        "Close history",
        "Edit steps",
        "Revert assistant since step 4",
        "Before any edits",
        "Start of cut 3 at 12:20.000",
        "End of cut 3 at 12:31.200",
    ] {
        let n = h.query_all_by_label(name).count();
        assert_eq!(n, 1, "{name} is there once, not {n} times");
    }
    let labels: Vec<String> = h
        .query_all_by_label_contains("Step ")
        .filter_map(|n| n.accesskit_node().label())
        .collect();
    let mut unique = labels.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(labels.len(), unique.len(), "steps are named apart");
    // Off controls say why.
    assert!(disabled(&h, "Cut"), "nothing selected");
}

#[test]
fn nothing_is_drawn_in_idle_with_the_history_open() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    edit(&mut h, EditCmd::History(true));
    zoom_to(&mut h, 735.0, 757.0);
    click_raw(&mut h, 745.0, Modifiers::NONE);
    sent(&log);
    for _ in 0..3 {
        h.step();
        assert!(
            !h.ctx.has_requested_repaint(),
            "{:?}",
            h.ctx.repaint_causes()
        );
    }
    assert_eq!(repaint_delay(&h), Duration::MAX);
    assert!(sent(&log).is_empty(), "nothing asked in idle");
}

/// Snapshots for a person to look at: a take with three cuts in Original and Edited, a picked
/// cut, and the history with the assistant's steps, at three sizes. Only when `NV_SNAPSHOT_DIR`
/// is set (it needs a GPU adapter).
#[test]
fn snapshots_for_review() {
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
        pick(&mut h, Role::RadioButton, "Original view");
        if h.query_by_role_and_label(Role::Button, "Fold").is_some() {
            pick(&mut h, Role::Button, "Fold");
        }
        settle(&mut h);
        let id = take(&h).summary.id.clone();
        as_assistant(&mut h, agent_cut(&id, "Tighten pauses", 755.0, 756.5, None));
        as_assistant(
            &mut h,
            agent_cut(&id, "Cut the cough", 1500.0, 1503.0, None),
        );
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut H, name: &str| {
            settle(h);
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        zoom_to(&mut h, 730.0, 760.0);
        // 1. Empty selection hint above tracks.
        save(&mut h, "cut-bar-empty");
        // 2. Selection with length in bar and right-click context menu open.
        select(&mut h, 736.0, 739.0, None);
        let sel_pt = at_raw(&h, 737.5);
        h.hover_at(sel_pt);
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos: sel_pt,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        settle(&mut h);
        save(&mut h, "cut-bar-selection-menu");
        h.key_press(Key::Escape);
        settle(&mut h);
        // 3. After cutting: bar shows "Cut ... · Undo".
        select(&mut h, 736.0, 739.0, None);
        pick(&mut h, Role::Button, "Cut");
        settle(&mut h);
        save(&mut h, "cut-bar-after-cut");
        pick(&mut h, Role::Button, "Undo");
        settle(&mut h);
        // Existing edit snapshots.
        click_raw(&mut h, 742.0, Modifiers::NONE);
        save(&mut h, "edit-original");
        pick(&mut h, Role::RadioButton, "Edited view");
        settle(&mut h);
        save(&mut h, "edit-edited");
        h.state_mut().studio.edit.picked = None;
        // A refused cut, the pointer's time, and the waveform at the closest zoom.
        h.key_press(Key::Delete);
        save(&mut h, "edit-refused");
        let at = h.state().studio.timeline.drawn[0].lane.center();
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        h.hover_at(at + vec2(90.0, 0.0));
        h.step();
        save(&mut h, "edit-dragging");
        h.event(egui::Event::PointerButton {
            pos: at + vec2(90.0, 0.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        settle(&mut h);
        zoom_to(&mut h, 753.0, 753.1);
        save(&mut h, "edit-closer");
        zoom_to(&mut h, 753.0, 753.01);
        save(&mut h, "edit-closest");
        edit(&mut h, EditCmd::History(true));
        save(&mut h, "edit-history");
    }
}

#[test]
fn empty_selection_hint_selection_length_and_bar_undo_button() {
    let fake = FakeSystem::new();
    let (mut h, _log) = studio(&fake, vec2(1280.0, 720.0));

    // Empty selection: bar tells user how to select and cut.
    assert!(h.state().studio.selection.is_none());
    assert!(shows(
        &h,
        "Drag across the tracks to select. Delete cuts it."
    ));
    assert!(disabled(&h, "Cut"));

    // Selection: bar shows duration + range, Cut enables, empty hint hides.
    select(&mut h, 100.0, 103.0, None);
    assert!(!shows(
        &h,
        "Drag across the tracks to select. Delete cuts it."
    ));
    assert!(shows(&h, "Selected 0:03.000 (1:40.000\u{2013}1:43.000)"));
    assert!(!disabled(&h, "Cut"));

    // Clicking Cut applies one step and shows "Cut ... ·" + clickable "Undo" in the bar.
    let cuts_before = take(&h).edits.cuts.len();
    pick(&mut h, Role::Button, "Cut");
    settle(&mut h);
    assert_eq!(take(&h).edits.cuts.len(), cuts_before + 1);
    assert!(shows(&h, "Cut 3.0 s \u{00b7}"));
    h.get_by_role_and_label(Role::Button, "Undo");

    // Clicking the bar's Undo button undoes the cut and shows "Undid: Cut ...".
    pick(&mut h, Role::Button, "Undo");
    settle(&mut h);
    assert_eq!(take(&h).edits.cuts.len(), cuts_before);
    assert!(shows(&h, "Undid: Cut 1:40.000\u{2013}1:43.000"));
    assert!(h.query_by_role_and_label(Role::Button, "Undo").is_none());
}

#[test]
fn cut_before_and_after_playhead_work_with_buttons_keys_and_guards() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    let total = take(&h).summary.frames;

    // At frame 0: "Cut before playhead" is disabled and refuses cleanly; "Cut after playhead" is enabled.
    h.state_mut().studio.timeline.playhead = 0;
    settle(&mut h);
    assert!(disabled(&h, "Cut before playhead"));
    assert!(!disabled(&h, "Cut after playhead"));
    h.key_press_modifiers(Modifiers::COMMAND, Key::OpenBracket);
    settle(&mut h);
    assert!(applies(&sent(&log)).is_empty());
    assert_eq!(
        note(&h).as_deref(),
        Some("Nothing before the playhead to cut.")
    );

    // At the end: "Cut after playhead" is disabled and refuses cleanly.
    h.state_mut().studio.timeline.playhead = total;
    settle(&mut h);
    assert!(!disabled(&h, "Cut before playhead"));
    assert!(disabled(&h, "Cut after playhead"));
    h.key_press_modifiers(Modifiers::COMMAND, Key::CloseBracket);
    settle(&mut h);
    assert!(applies(&sent(&log)).is_empty());
    assert_eq!(
        note(&h).as_deref(),
        Some("Nothing after the playhead to cut.")
    );

    // Move playhead to 3.0 s and click "Cut before playhead".
    h.state_mut().studio.timeline.playhead = f(3.0);
    settle(&mut h);
    let cuts_before = take(&h).edits.cuts.len();
    sent(&log);
    pick(&mut h, Role::Button, "Cut before playhead");
    settle(&mut h);
    let reqs = sent(&log);
    assert!(matches!(
        applies(&reqs)[..],
        [Request::StudioEditApply { ops, by: StudioCaller::User, .. }]
            if ops == &[StudioEditOp::Cut { from: 0, to: f(3.0), why: "you".into() }]
    ));
    assert_eq!(take(&h).edits.cuts.len(), cuts_before + 1);
    assert!(shows(&h, "Cut 3.0 s \u{00b7}"));

    // Undo via bar button.
    pick(&mut h, Role::Button, "Undo");
    settle(&mut h);
    assert_eq!(take(&h).edits.cuts.len(), cuts_before);

    // Move playhead to (total - 5 s) and trigger "Cut after playhead" via Ctrl+].
    let cut_from = total - f(5.0);
    h.state_mut().studio.timeline.playhead = cut_from;
    settle(&mut h);
    sent(&log);
    h.key_press_modifiers(Modifiers::COMMAND, Key::CloseBracket);
    settle(&mut h);
    let reqs = sent(&log);
    assert!(matches!(
        applies(&reqs)[..],
        [Request::StudioEditApply { ops, by: StudioCaller::User, .. }]
            if ops == &[StudioEditOp::Cut { from: cut_from, to: total, why: "you".into() }]
    ));
    assert_eq!(take(&h).edits.cuts.len(), cuts_before + 1);
    assert!(h.state().studio.edit.note_undo);
}

#[test]
fn right_click_on_track_selection_opens_context_menu_with_all_four_actions() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    if h.query_by_role_and_label(Role::Button, "Fold").is_some() {
        pick(&mut h, Role::Button, "Fold");
        settle(&mut h);
    }

    let right_click = |h: &mut H, pos: egui::Pos2| {
        h.hover_at(pos);
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        settle(h);
    };

    // Right-clicking outside the selection does not open the menu.
    select(&mut h, 500.0, 520.0, None);
    let outside = at_raw(&h, 100.0);
    right_click(&mut h, outside);
    assert!(
        h.query_by_role_and_label(Role::Button, "Silence on this track")
            .is_none()
    );

    // Right-clicking inside the selection on TX1 opens the menu with all 4 items.
    let tx1_lane = h.state().studio.timeline.drawn[1].lane;
    assert_eq!(h.state().studio.timeline.drawn[1].track, "TX1");
    let tl_x = h.state().studio.timeline.x_of(510.0 * RATE);
    let inside_tx1 = egui::pos2(tl_x, tx1_lane.center().y);
    right_click(&mut h, inside_tx1);

    h.get_by_role_and_label(Role::Button, "Silence on this track");
    h.get_by_role_and_label(Role::Button, "Export selection");
    assert_eq!(
        h.query_all_by_role_and_label(Role::Button, "Cut").count(),
        2
    );
    assert_eq!(
        h.query_all_by_role_and_label(Role::Button, "Play selection")
            .count(),
        2
    );

    // 1. "Silence on this track" silences only TX1 without cutting all tracks.
    let cuts_before = take(&h).edits.cuts.len();
    sent(&log);
    pick(&mut h, Role::Button, "Silence on this track");
    settle(&mut h);
    let reqs = sent(&log);
    assert!(matches!(
        applies(&reqs)[..],
        [Request::StudioEditApply { ops, .. }] if matches!(
            ops.as_slice(),
            [StudioEditOp::Silence { track, from, to, .. }]
                if track == "TX1" && *from == f(500.0) && *to == f(520.0)
        )
    ));
    assert_eq!(take(&h).edits.cuts.len(), cuts_before);
    assert_eq!(take(&h).edits.silences.len(), 1);

    // 2. "Play selection" from the context menu.
    select(&mut h, 500.0, 520.0, None);
    let inside_tx1 = egui::pos2(
        h.state().studio.timeline.x_of(510.0 * RATE),
        tx1_lane.center().y,
    );
    right_click(&mut h, inside_tx1);
    sent(&log);
    h.query_all_by_role_and_label(Role::Button, "Play selection")
        .last()
        .unwrap()
        .click();
    settle(&mut h);
    assert!(
        sent(&log)
            .iter()
            .any(|r| matches!(r, Request::StudioPlay { .. }))
    );
    edit(&mut h, EditCmd::Stop);

    // 3. "Export selection" opens the Export sheet with Scope::Selection.
    right_click(&mut h, inside_tx1);
    pick(&mut h, Role::Button, "Export selection");
    settle(&mut h);
    assert_eq!(h.state().studio.sheet, Some(crate::studio::Sheet::Export));
    assert_eq!(
        h.state().studio.export_ui.scope,
        crate::studio::export::Scope::Selection
    );
    h.key_press(Key::Escape);
    settle(&mut h);

    // 4. "Cut" in the context menu cuts across all tracks even if selection was held to TX1.
    select(&mut h, 500.0, 520.0, Some("TX1"));
    let inside_tx1 = egui::pos2(
        h.state().studio.timeline.x_of(510.0 * RATE),
        tx1_lane.center().y,
    );
    right_click(&mut h, inside_tx1);
    sent(&log);
    h.query_all_by_role_and_label(Role::Button, "Cut")
        .last()
        .unwrap()
        .click();
    settle(&mut h);
    assert_eq!(take(&h).edits.cuts.len(), cuts_before + 1);
    assert!(h.state().studio.selection.is_none());
}
