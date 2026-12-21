//! Headless & wgpu snapshot tests for Recording Studio Takes list, `"Delete take…"`,
//! `"Moved to Trash · Undo"`, and Trash-unavailable permanent deletion (D17.39).

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{ExportFormatSpec, ExportJobState, ExportJobStatus, ExportWhat};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

fn studio_window(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-takes-test")
        .testkit(fake)
        .start_detached();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, DemoSetup::default());
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h
}

fn studio_window_no_trash(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-takes-no-trash-test")
        .testkit(fake)
        .start_detached();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, DemoSetup::default())
            .with_trash_unavailable("Trash folder is read-only on this filesystem.");
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h
}

fn check_a11y_and_idle(h: &mut Harness<'static, NorseVoiceApp>, context: &str) {
    let mut seen: HashMap<(Role, String), usize> = HashMap::new();
    for node in h.query_all_by(|_| true) {
        let ak = node.accesskit_node();
        let role = ak.role();
        if let Some(label) = ak.label() {
            assert!(
                !label.trim().is_empty(),
                "{context}: empty AccessKit label for role {role:?}"
            );
            assert!(
                !label
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w == "AI"),
                "{context}: forbidden \"AI\" wording in AccessKit label {label:?}"
            );
            *seen.entry((role, label.to_owned())).or_insert(0) += 1;
        }
    }
    let dups: Vec<_> = seen.into_iter().filter(|(_, n)| *n > 1).collect();
    assert!(
        dups.is_empty(),
        "{context}: duplicate (Role, label) nodes: {dups:?}"
    );
    assert!(
        h.try_run().is_ok(),
        "{context}: window kept requesting repaints"
    );
    h.step();
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX,
        "{context}: expected Duration::MAX idle repaint delay"
    );
}

/// Opens the take menu on the take's name (night decision 16) and picks `item` from it.
pub(super) fn take_menu_pick(h: &mut Harness<'_, NorseVoiceApp>, item: &str) {
    h.query_all_by_label_contains(", take menu")
        .next()
        .expect("the take menu")
        .click();
    h.run_steps(8);
    h.get_by_role_and_label(Role::Button, item).click();
    h.run_steps(8);
}

fn shows(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn disabled(h: &Harness<'_, NorseVoiceApp>, label: &str) -> bool {
    h.get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

fn pick_scrolled(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).focus();
    // The list scrolls it into view (an animation in a short drawer).
    h.run_steps(12);
    h.get_by_role_and_label(role, label).click();
    h.run_steps(8);
}

#[test]
fn takes_drawer_lists_takes_newest_first_opens_and_deletes_with_undo() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2560.0, 1440.0),
    ] {
        let mut h = studio_window(&fake, size);
        check_a11y_and_idle(&mut h, &format!("studio idle {size:?}"));

        // Open Takes drawer.
        take_menu_pick(&mut h, "Takes\u{2026}");
        assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Takes));
        h.get_by_role_and_label(Role::Group, "Takes");
        assert!(shows(&h, "Episode 13"));
        assert!(shows(&h, "Episode 12"));
        assert!(shows(&h, "Voice test"));
        check_a11y_and_idle(&mut h, &format!("Takes drawer {size:?}"));

        // Open another take from the list (focus scrolls into view at compact height).
        pick_scrolled(&mut h, Role::Button, "Open take \u{201c}Episode 12\u{201d}");
        assert_eq!(
            h.state()
                .studio
                .take
                .as_ref()
                .map(|t| t.summary.name.as_str()),
            Some("Episode 12")
        );

        // Click Delete take… on an item in the list -> dialog shows name, length, size on disk.
        pick_scrolled(
            &mut h,
            Role::Button,
            "Delete take \u{201c}Voice test\u{201d}\u{2026}",
        );
        h.get_by_role_and_label(Role::Group, "Delete take");
        assert!(shows(&h, "Size on disk"));
        assert!(shows(&h, "Length"));
        check_a11y_and_idle(&mut h, &format!("Delete dialog {size:?}"));

        // Confirm Move to Trash -> "Moved to Trash · Undo" banner appears, take removed.
        pick(&mut h, Role::Button, "Move to Trash");
        assert!(h.state().studio.takes_ui.confirm.is_none());
        assert!(
            !h.state()
                .studio
                .takes
                .iter()
                .any(|t| t.name == "Voice test")
        );
        assert!(shows(&h, "Moved to Trash \u{00b7} Undo"));
        check_a11y_and_idle(&mut h, &format!("Moved to Trash banner {size:?}"));

        // Undo restores the take from Trash cleanly.
        pick(&mut h, Role::Button, "Undo move to Trash");
        assert!(
            h.state()
                .studio
                .takes
                .iter()
                .any(|t| t.name == "Voice test")
        );
        assert!(!shows(&h, "Moved to Trash \u{00b7} Undo"));
        check_a11y_and_idle(&mut h, &format!("After undo {size:?}"));
    }
}

#[test]
fn delete_open_take_button_and_safety_guards_for_recording_playback_and_export() {
    let fake = FakeSystem::new();
    let mut h = studio_window(&fake, vec2(1280.0, 720.0));

    // Delete take… directly on the open take in the Tracks header.
    take_menu_pick(&mut h, "Delete take\u{2026}");
    h.get_by_role_and_label(Role::Group, "Delete take");
    assert!(shows(&h, "Episode 13"));
    assert!(!disabled(&h, "Move to Trash"));
    pick(&mut h, Role::Button, "Cancel");
    assert!(h.state().studio.takes_ui.confirm.is_none());

    // 1. Playback active on Episode 13 -> Delete dialog explains and disables Move to Trash.
    pick(&mut h, Role::Button, "Play take");
    assert!(h.state().studio.is_playing());
    take_menu_pick(&mut h, "Delete take\u{2026}");
    assert!(disabled(&h, "Move to Trash"));
    assert!(shows(&h, "Stop playback first"));
    pick(&mut h, Role::Button, "Cancel");
    pick(&mut h, Role::Button, "Stop playing");

    // 2. Running export on Episode 13 -> Delete dialog explains and disables Move to Trash.
    let ep13_id = h.state().studio.take.as_ref().unwrap().summary.id.clone();
    h.state_mut().studio.exports.push(ExportJobStatus {
        job_id: "job-test".into(),
        take: ep13_id,
        preset: None,
        format: Some(ExportFormatSpec::Wav { bits: 24 }),
        what: ExportWhat::Mix,
        target_dir: PathBuf::from("/tmp/exports"),
        edited: true,
        state: ExportJobState::Running,
        stage: None,
        fraction: 0.4,
        files_planned: Vec::new(),
        files: Vec::new(),
        chapter_timestamps_file: None,
        error: None,
    });
    take_menu_pick(&mut h, "Delete take\u{2026}");
    assert!(disabled(&h, "Move to Trash"));
    assert!(shows(&h, "Wait for the running export"));
    pick(&mut h, Role::Button, "Cancel");
    h.state_mut().studio.exports.clear();

    // 3. Recording active -> Delete dialog explains and disables Move to Trash.
    pick(&mut h, Role::Button, "Record");
    assert!(h.state().studio.is_live());
    take_menu_pick(&mut h, "Delete take\u{2026}");
    assert!(disabled(&h, "Move to Trash"));
    assert!(shows(&h, "Stop recording first"));
    pick(&mut h, Role::Button, "Cancel");
    pick(&mut h, Role::Button, "Stop recording");
}

#[test]
fn trash_unavailable_prompts_explicit_permanent_delete_only_after_confirm() {
    let fake = FakeSystem::new();
    let mut h = studio_window_no_trash(&fake, vec2(1280.0, 720.0));

    let ep13_id = h.state().studio.take.as_ref().unwrap().summary.id.clone();
    take_menu_pick(&mut h, "Delete take\u{2026}");
    pick(&mut h, Role::Button, "Move to Trash");

    // Dialog stays open, explains no Trash is available, and leaves the take untouched.
    assert!(
        h.state().studio.takes.iter().any(|t| t.id == ep13_id),
        "take must NOT be deleted before explicit permanent confirmation"
    );
    assert!(shows(&h, "no Trash available"));
    assert!(disabled(&h, "Delete permanently"));
    check_a11y_and_idle(&mut h, "Trash unavailable prompt");

    // Check explicit confirmation checkbox -> enables "Delete permanently".
    pick(
        &mut h,
        Role::CheckBox,
        "I understand this permanently deletes the take and cannot be undone.",
    );
    assert!(!disabled(&h, "Delete permanently"));
    pick(&mut h, Role::Button, "Delete permanently");

    assert!(h.state().studio.takes_ui.confirm.is_none());
    assert!(!h.state().studio.takes.iter().any(|t| t.id == ep13_id));
    assert!(
        !shows(&h, "Moved to Trash \u{00b7} Undo"),
        "permanent deletion must not show Trash undo banner"
    );
    check_a11y_and_idle(&mut h, "After permanent delete");
}

#[test]
fn snapshots_of_takes_and_delete_dialog_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let guard = GuardBuilder::new("nv-app-takes-snap")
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

        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(out.join(format!("{name}-{tag}.png")))
                .unwrap();
        };

        // 1. Takes drawer open.
        take_menu_pick(&mut h, "Takes\u{2026}");
        save(&mut h, "takes-drawer");

        // 2. Delete take… modal dialog.
        pick_scrolled(
            &mut h,
            Role::Button,
            "Delete take \u{201c}Voice test\u{201d}\u{2026}",
        );
        save(&mut h, "delete-take-dialog");

        // 3. Moved to Trash · Undo banner.
        pick(&mut h, Role::Button, "Move to Trash");
        save(&mut h, "moved-to-trash-undo");
    }

    // 4. Trash unavailable permanent-delete prompt (1280x720).
    let guard = GuardBuilder::new("nv-app-takes-snap-no-trash")
        .testkit(&fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .wgpu()
        .build_eframe(move |cc| {
            let backend = DemoBackend::with_guard(guard, DemoSetup::default())
                .with_trash_unavailable("Trash folder is read-only on this filesystem.");
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    take_menu_pick(&mut h, "Delete take\u{2026}");
    pick(&mut h, Role::Button, "Move to Trash");
    let img = h.render().expect("render with wgpu");
    super::design_review_tests::on_canvas(&img)
        .save(out.join("delete-take-trash-unavailable-1280x720.png"))
        .unwrap();
}
