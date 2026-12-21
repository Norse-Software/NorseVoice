//! Headless tests of "New recording", "Clear…" and split points (D17.47, egui_kittest, the demo
//! backend): New recording asks about the shown take, keeps it (with a new name) or moves it to
//! Trash with Undo, and leaves an empty studio that stays empty until Record; Clear… clears the
//! selection, before or after the playhead, or everything, each one undoable step, and is off
//! while recording; Split at playhead (button, Ctrl+\, blade mode) sets split points, a click
//! picks the piece between two, and Delete or Backspace takes it out and closes the gap.

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::edit::{EditCmd, split_points};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::StudioTransportState as T;
use std::time::Duration;

const RATE: f64 = 48_000.0;
type H = Harness<'static, NorseVoiceApp>;

fn f(secs: f64) -> u64 {
    (secs * RATE).round() as u64
}

fn studio(fake: &FakeSystem, size: egui::Vec2) -> H {
    let guard = GuardBuilder::new("nv-app-fresh-test")
        .testkit(fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(size)
        .with_step_dt(1.0 / 30.0)
        .build_eframe(move |cc| {
            let backend = DemoBackend::with_guard(guard, DemoSetup::default());
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    assert_eq!(name(&h).as_deref(), Some("Episode 13"));
    h
}

fn settle(h: &mut H) {
    if h.state().studio.is_live() || h.state().studio.edit.play.is_some() {
        h.run_steps(12);
        return;
    }
    for _ in 0..120 {
        h.step();
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
    panic!("the window keeps asking to be drawn");
}

fn name(h: &H) -> Option<String> {
    h.state()
        .studio
        .take
        .as_ref()
        .map(|t| t.summary.name.clone())
}

fn click(h: &mut H, label: &str) {
    h.get_by_role_and_label(Role::Button, label).click();
    settle(h);
}

fn disabled(h: &H, label: &str) -> bool {
    h.get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

fn shows(h: &H, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

fn act(h: &mut H, a: StudioAction) {
    h.state_mut().studio_act(a);
    settle(h);
}

fn idle(h: &mut H, context: &str) {
    assert!(h.try_run().is_ok(), "{context}: kept drawing");
    h.step();
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX,
        "{context}: drew on a timer in idle"
    );
}

fn edited_frames(h: &H) -> u64 {
    h.state().studio.take.as_ref().unwrap().edits.edited_frames
}

/// A click on the first track's lane at raw `secs` (Original view).
fn click_lane(h: &mut H, secs: f64) {
    let tl = &h.state().studio.timeline;
    let at = egui::pos2(tl.x_of(secs * RATE), tl.drawn[0].lane.center().y);
    h.hover_at(at);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    settle(h);
}

#[test]
fn new_recording_keeps_the_take_with_a_new_name_and_the_studio_stays_empty_until_record() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio(&fake, size);
        let takes = h.state().studio.takes.len();
        click(&mut h, "New recording");
        h.get_by_role_and_label(Role::Group, "New recording");
        assert!(shows(&h, "Keep it as"));
        assert!(shows(&h, "Delete it"));
        idle(&mut h, &format!("dialog {size:?}"));

        // A name the service would refuse cannot be kept.
        h.state_mut().studio.fresh.dialog.as_mut().unwrap().name = "a\tb".into();
        settle(&mut h);
        assert!(disabled(&h, "Keep \u{201c}a\tb\u{201d}"));
        h.state_mut().studio.fresh.dialog.as_mut().unwrap().name = "Intro, first try".into();
        settle(&mut h);
        click(&mut h, "Keep \u{201c}Intro, first try\u{201d}");
        settle(&mut h);

        let v = &h.state().studio;
        assert!(v.fresh.dialog.is_none(), "{size:?}: the dialog closed");
        assert!(v.fresh.blank, "{size:?}: the studio is empty");
        assert!(v.take.is_none(), "{size:?}: no take is shown");
        assert_eq!(v.takes.len(), takes, "{size:?}: no take was made or lost");
        assert!(
            v.takes.iter().any(|t| t.name == "Intro, first try"),
            "{size:?}: the take kept its new name"
        );
        assert!(shows(&h, "Press Record"), "{size:?}: ready for Record");
        assert!(!disabled(&h, "Record"));
        assert!(
            !shows(&h, "Continue this take"),
            "{size:?}: the old take is put away"
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "Takes\u{2026}")
                .is_some()
        );
        // It stays empty: news from the service does not open a take by itself.
        act(&mut h, StudioAction::Refresh);
        assert!(h.state().studio.take.is_none(), "{size:?}: still empty");
        idle(&mut h, &format!("empty studio {size:?}"));

        // Record makes the new take, and shows it.
        act(
            &mut h,
            StudioAction::Record {
                name: Some("Episode 14".into()),
                count_in_secs: None,
            },
        );
        assert_eq!(h.state().studio.status.state, T::Recording);
        assert!(!h.state().studio.fresh.blank);
        assert!(
            disabled(&h, "New recording"),
            "{size:?}: off while recording"
        );
        act(&mut h, StudioAction::Stop);
        settle(&mut h);
        assert_eq!(name(&h).as_deref(), Some("Episode 14"));
        assert_eq!(h.state().studio.takes.len(), takes + 1);
    }
}

#[test]
fn new_recording_can_move_the_take_to_trash_with_undo_or_be_cancelled() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let id = h.state().studio.take.as_ref().unwrap().summary.id.clone();

    // Ctrl+N asks; Cancel changes nothing.
    h.key_press_modifiers(Modifiers::COMMAND, Key::N);
    settle(&mut h);
    assert!(h.state().studio.fresh.dialog.is_some(), "Ctrl+N asks");
    click(&mut h, "Cancel");
    assert!(h.state().studio.fresh.dialog.is_none());
    assert_eq!(name(&h).as_deref(), Some("Episode 13"));
    assert!(!h.state().studio.fresh.blank);

    click(&mut h, "New recording");
    click(&mut h, "Delete it");
    settle(&mut h);
    let v = &h.state().studio;
    assert!(v.take.is_none() && v.fresh.blank, "empty studio");
    assert!(
        !v.takes.iter().any(|t| t.id == id),
        "the take went to Trash"
    );
    assert!(shows(&h, "Moved to Trash"));

    click(&mut h, "Undo move to Trash");
    settle(&mut h);
    assert!(h.state().studio.takes.iter().any(|t| t.id == id), "back");
    assert_eq!(name(&h).as_deref(), Some("Episode 13"), "and shown again");
    assert!(!h.state().studio.fresh.blank);
}

#[test]
fn clear_menu_clears_each_way_as_one_undoable_step_and_is_off_while_recording() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let all = edited_frames(&h);

    click(&mut h, "Clear\u{2026}");
    assert!(disabled(&h, "Clear selection"), "nothing selected");
    assert!(shows(
        &h,
        "Drag across the tracks to select a stretch first."
    ));
    assert!(shows(&h, "Nothing is deleted from disk."));
    click(&mut h, "Clear everything");
    assert_eq!(edited_frames(&h), 0, "Edited is empty");
    assert!(h.state().studio.take.is_some(), "the take itself stays");
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    assert_eq!(edited_frames(&h), all, "Undo brings it back");

    h.state_mut().studio.timeline.playhead = f(60.0);
    settle(&mut h);
    click(&mut h, "Clear\u{2026}");
    click(&mut h, "Clear before playhead");
    assert!(edited_frames(&h) < all);
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    assert_eq!(edited_frames(&h), all);

    h.state_mut().studio.selection = crate::studio::state::Selection::span(f(10.0), f(20.0), None);
    settle(&mut h);
    click(&mut h, "Clear\u{2026}");
    click(&mut h, "Clear selection");
    assert_eq!(edited_frames(&h), all - f(10.0));
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    assert_eq!(edited_frames(&h), all);

    act(
        &mut h,
        StudioAction::Record {
            name: None,
            count_in_secs: None,
        },
    );
    assert!(disabled(&h, "Clear\u{2026}"), "off while recording");
    act(&mut h, StudioAction::Stop);
}

#[test]
fn split_points_pick_a_piece_and_delete_or_backspace_close_the_gap() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::RadioButton, "Original view");
    settle(&mut h);
    let all = edited_frames(&h);

    // The button splits at the playhead, Ctrl+\ too.
    h.state_mut().studio.timeline.playhead = f(100.0);
    settle(&mut h);
    click(&mut h, "Split at playhead");
    h.state_mut().studio.timeline.playhead = f(200.0);
    settle(&mut h);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Backslash);
    settle(&mut h);
    let take = h.state().studio.take.clone().unwrap();
    assert_eq!(split_points(&take), [f(100.0), f(200.0)]);
    assert_eq!(edited_frames(&h), all, "a split cuts nothing");

    // A click between them picks the piece; Delete takes it out and Edited closes the gap.
    click_lane(&mut h, 150.0);
    let s = h
        .state()
        .studio
        .selection
        .clone()
        .expect("the piece is picked");
    assert_eq!((s.from, s.to), (f(100.0), f(200.0)));
    h.key_press(Key::Delete);
    settle(&mut h);
    assert_eq!(edited_frames(&h), all - f(100.0), "the piece is gone");

    // Backspace does the same on the piece after it (to the take's next split point or end).
    click_lane(&mut h, 50.0);
    let s = h.state().studio.selection.clone().expect("the first piece");
    assert_eq!((s.from, s.to), (0, f(100.0)));
    h.key_press(Key::Backspace);
    settle(&mut h);
    assert!(edited_frames(&h) < all - f(100.0));

    // One undo each brings them back, and one more takes the last split point away.
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    assert_eq!(edited_frames(&h), all);
    act(&mut h, StudioAction::EditCmd(EditCmd::Undo));
    let take = h.state().studio.take.clone().unwrap();
    assert_eq!(split_points(&take), [f(100.0)]);

    // Blade mode: B, then a click on the tracks splits there; Esc ends it.
    h.key_press(Key::B);
    settle(&mut h);
    assert!(h.state().studio.edit.blade, "B turns blade mode on");
    click_lane(&mut h, 300.0);
    let take = h.state().studio.take.clone().unwrap();
    let points = split_points(&take);
    assert_eq!(points.len(), 2, "{points:?}");
    assert!(points[1].abs_diff(f(300.0)) < f(1.0), "{points:?}");
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(!h.state().studio.edit.blade, "Esc ends blade mode");
    idle(&mut h, "after splitting");
}

#[test]
fn snapshots_of_new_recording_clear_and_splits_when_asked() {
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
        let guard = GuardBuilder::new("nv-app-fresh-shots")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h.run();
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut H, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "fresh-heading");
        h.state_mut().studio.timeline.playhead = f(600.0);
        h.run();
        act(&mut h, StudioAction::EditCmd(EditCmd::SplitAtPlayhead));
        h.state_mut().studio.timeline.playhead = f(1200.0);
        h.run();
        act(&mut h, StudioAction::EditCmd(EditCmd::SplitAtPlayhead));
        h.state_mut().studio.selection =
            crate::studio::state::Selection::span(f(600.0), f(1200.0), None);
        h.run();
        save(&mut h, "fresh-splits");
        h.get_by_role_and_label(Role::Button, "Clear\u{2026}")
            .click();
        h.run();
        save(&mut h, "fresh-clear-menu");
        h.key_press(Key::Escape);
        h.run();
        h.state_mut().studio.selection = None;
        h.get_by_role_and_label(Role::Button, "New recording")
            .click();
        h.run();
        save(&mut h, "fresh-dialog");
        h.get_by_role_and_label(Role::Button, "Keep \u{201c}Episode 13\u{201d}")
            .click();
        h.run();
        save(&mut h, "fresh-empty");
    }
}
