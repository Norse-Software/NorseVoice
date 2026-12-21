//! Headless tests of the export dialog in the whole window (egui_kittest, the demo backend): it
//! opens from the tracks, its controls have roles and names, "Each part" makes one file per part
//! with nv-export's names, picking a folder tells the service the assistant may use it
//! (D17.29), and an open dialog draws nothing while idle (D17.13). The dialog's own logic is
//! tested in `studio/export/tests.rs`.

use super::ui_tests::{pick, window};
use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::time::Duration;

/// The window on the studio tab with the export dialog open.
fn dialog(
    fake: &norse_rustguard::testkit::FakeSystem,
    size: egui::Vec2,
) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Export\u{2026}");
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Export));
    // Let the sheet settle (the presets arrive and the form grows) before anything is clicked.
    h.run_steps(4);
    h
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nv-app-export-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create");
    dir.canonicalize().expect("canonical")
}

#[test]
fn the_dialog_opens_from_the_tracks_with_named_controls() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = dialog(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::Group, "Export");
    for name in [
        "Whole take",
        "One file per chapter",
        "Edited",
        "Original",
        "Mix",
        "Each track",
    ] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    h.get_by_label("Preset");
    h.get_by_label("Format");
    h.get_by_label("Loudness");
    h.get_by_label("File name");
    h.get_by_role_and_label(Role::Button, "Export 1 file");
    assert!(
        h.query_by_label_contains("Episode 13.wav").is_some(),
        "the file name preview"
    );
    // Esc closes it.
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(h.state().studio.sheet, None);
}

#[test]
fn each_part_exports_one_file_per_part_with_its_loudness() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = dialog(&fake, vec2(1280.0, 900.0));
    pick(&mut h, Role::RadioButton, "One file per chapter");
    for n in [
        "Episode 13 - 01 Intro.wav",
        "Episode 13 - 02 Setup.wav",
        "Episode 13 - 03 First test.wav",
    ] {
        assert!(h.query_by_label_contains(n).is_some(), "{n} is listed");
    }
    pick(&mut h, Role::Switch, "Chapter timestamps (.txt)");
    pick(&mut h, Role::Button, "Export 3 files");
    let s = &h.state().studio;
    let job = s.exports.last().expect("a job");
    assert_eq!(job.state, nv_ipc::ExportJobState::Done);
    assert_eq!(s.export_ui.watching.as_deref(), Some(job.job_id.as_str()));
    let made: Vec<String> = job
        .files
        .iter()
        .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        made,
        [
            "Episode 13 - 01 Intro.wav",
            "Episode 13 - 02 Setup.wav",
            "Episode 13 - 03 First test.wav"
        ]
    );
    assert_eq!(
        job.chapter_timestamps_file
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        Some("Episode 13 - chapters.txt".to_owned())
    );
    assert!(
        h.query_all_by_label_contains("Episode 13 - chapters.txt")
            .count()
            >= 1
    );
    assert!(
        h.query_by_label_contains("Export finished: 3 files saved")
            .is_some()
    );
    assert_eq!(h.query_all_by_label("Meets target").count(), 3);
}

#[test]
fn selection_split_at_pauses_and_custom_name_export_through_demo_backend() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = dialog(&fake, vec2(1280.0, 900.0));
    // Episode 13 has a pause at 1680s; select [1600s..1800s) and split at pauses.
    h.state_mut().studio.selection =
        studio::state::Selection::span(48_000 * 1600, 48_000 * 1800, None);
    h.run();
    pick(&mut h, Role::RadioButton, "Selection");
    pick(&mut h, Role::Switch, "Split at pauses");
    h.get_by_role_and_label(Role::Button, "Export 2 files")
        .click();
    h.run_steps(8);
    let job = h.state().studio.exports.last().expect("split job");
    assert_eq!(job.state, nv_ipc::ExportJobState::Done);
    assert_eq!(job.files_planned.len(), 2);
    assert_eq!(job.files.len(), 2);
    assert!(
        h.query_by_label_contains("Export finished: 2 files saved")
            .is_some()
    );

    // Whole take with a custom base name and loudness override.
    h.get_by_role_and_label(Role::RadioButton, "Whole take")
        .click();
    h.run_steps(8);
    h.get_by_role_and_label(Role::Switch, "Split at pauses")
        .click();
    h.run_steps(8);
    let field = h.get_by_label("File name");
    field.focus();
    h.run_steps(4);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(4);
    h.get_by_label("File name").type_text("Episode 13 final");
    h.run_steps(4);
    h.state_mut().studio.export_ui.loudness = Some(nv_ipc::StudioLoudnessTarget::Lufs {
        integrated_lufs: -14.0,
        mono_lufs: None,
        tolerance_lu: 1.0,
        true_peak_max_db: -1.0,
    });
    h.run_steps(4);
    // After a finished export, Close is the main button and exporting again is the other one.
    assert!(h.query_by_role_and_label(Role::Button, "Close").is_some());
    h.get_by_role_and_label(Role::Button, "Export 1 file again")
        .click();
    h.run_steps(8);
    let job = h.state().studio.exports.last().expect("named job");
    assert_eq!(
        job.files_planned[0].file_name().unwrap().to_string_lossy(),
        "Episode 13 final.wav"
    );
    assert_eq!(job.files[0].loudness.unwrap().target_lufs, -14.0);
    h.step();
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX,
        "zero idle repaints after export completes"
    );
}

#[test]
fn a_picked_folder_is_allowed_for_the_assistant() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let dir = scratch("allow");
    let mut h = dialog(&fake, vec2(1280.0, 900.0));
    // The browser counts folder items on a thread of its own, which asks for frames when it
    // likes; settle with fixed steps instead of `run` while it is open.
    h.get_by_role_and_label(Role::Button, "Choose folder\u{2026}")
        .click();
    h.run_steps(12);
    assert!(h.state().studio.export_ui.browsing());
    // Go to the temp folder by typing its path, then choose it.
    h.get_by_label("Folder path").focus();
    h.run_steps(12);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_label("Folder path")
        .type_text(&dir.display().to_string());
    h.run_steps(12);
    h.key_press(Key::Enter);
    h.run_steps(12);
    h.get_by_role_and_label(Role::Button, "Choose").click();
    h.run_steps(12);
    let s = &h.state().studio;
    assert!(!s.export_ui.browsing(), "back in the dialog");
    assert_eq!(s.export_ui.dir.as_ref(), Some(&dir));
    assert!(
        s.export_dirs.contains(&dir),
        "the service knows the folder: {:?}",
        s.export_dirs
    );
    assert_eq!(
        s.sheet,
        Some(studio::Sheet::Export),
        "the dialog stays open"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_open_dialog_asks_for_no_repaints() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = dialog(&fake, size);
        if let Err(e) = h.try_run() {
            panic!("{size:?}: the export dialog keeps asking for repaints: {e}");
        }
        h.step();
        assert_eq!(
            h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::MAX,
            "{size:?}: no timer"
        );
    }
}

#[test]
fn snapshots_of_the_export_dialog_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let dir = scratch("snap");
    for f in ["Episode 13 - 01 Intro.wav", "Episode 13 - 02 Setup.wav"] {
        std::fs::write(dir.join(f), b"x").unwrap();
    }
    std::fs::create_dir(dir.join("Season 2")).unwrap();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = norse_rustguard::GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .wgpu()
            .build_eframe(move |cc| {
                let backend =
                    crate::demo::DemoBackend::with_guard(guard, crate::demo::DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h.state_mut().studio.export_ui.dir = Some(dir.clone());
        pick(&mut h, Role::Button, "Export\u{2026}");
        pick(&mut h, Role::RadioButton, "One file per chapter");
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(out.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "export-taken");
        h.get_by_role_and_label(Role::Button, "Replace 2 files")
            .scroll_to_me();
        h.run();
        pick(&mut h, Role::Button, "Replace 2 files");
        save(&mut h, "export-replace-armed");
        h.get_by_role_and_label(Role::Button, "Choose folder\u{2026}")
            .scroll_to_me();
        h.run();
        h.get_by_role_and_label(Role::Button, "Choose folder\u{2026}")
            .click();
        h.run_steps(12);
        save(&mut h, "export-browser");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A take recorded with a script: one small file per line, numbered as in the script, and without
/// chapters of its own the script's headings are its chapters.
#[test]
fn script_lines_become_files_and_headings_become_chapters() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = dialog(&fake, vec2(1280.0, 900.0));
    pick(&mut h, Role::RadioButton, "One file per line");
    for n in [
        "Episode 13 - 01 Plug the mic into a USB port.wav",
        "Episode 13 - 02 Then open Voice and pick the Recording.wav",
        "Episode 13 - 03 It shows the mixer at the top and your.wav",
    ] {
        assert!(h.query_by_label_contains(n).is_some(), "{n} is listed");
    }
    pick(&mut h, Role::Button, "Export 3 files");
    let job = h.state().studio.exports.last().expect("a job").clone();
    assert_eq!(job.what, nv_ipc::ExportWhat::Lines);
    assert_eq!(job.files.len(), 3);
    let planned: Vec<_> = job.files.iter().map(|f| f.path.clone()).collect();
    assert_eq!(planned, job.files_planned);

    let take = h.state_mut().studio.take.as_mut().unwrap();
    take.edits.parts.clear();
    h.run();
    let chapters = |h: &Harness<'_, NorseVoiceApp>| {
        h.get_by_role_and_label(Role::RadioButton, "One file per chapter")
            .accesskit_node()
            .is_disabled()
    };
    assert!(chapters(&h), "no chapters and no headings");
    let part = |at, name: &str| nv_ipc::StudioPart {
        at,
        name: name.into(),
        plays_at: None,
    };
    let take = h.state_mut().studio.take.as_mut().unwrap();
    take.script_parts = vec![part(0, "Hello"), part(48_000 * 600, "World")];
    h.run();
    assert!(!chapters(&h));
    pick(&mut h, Role::RadioButton, "One file per chapter");
    assert!(
        h.query_by_label_contains("Episode 13 - 02 World.wav")
            .is_some()
    );
}

/// The wheel over the dialog scrolls the dialog, and the timeline behind it stays.
#[test]
fn the_wheel_over_a_dialog_leaves_the_timeline_alone() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = window(&fake);
    h.set_size(vec2(1280.0, 720.0));
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    for _ in 0..6 {
        pick(&mut h, Role::Button, "Zoom in");
    }
    let lane = h.state().studio.timeline.lane.center();
    let wheel = |h: &mut Harness<'_, NorseVoiceApp>| {
        h.hover_at(lane);
        h.run();
        let tl = &h.state().studio.timeline;
        let before = (tl.start, tl.spp, tl.scroll_y);
        for modifiers in [egui::Modifiers::NONE, egui::Modifiers::SHIFT] {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0.0, -2.0),
                phase: egui::TouchPhase::Move,
                modifiers,
                source: egui::MouseWheelSource::Wheel,
            });
            h.run();
        }
        let tl = &h.state().studio.timeline;
        before != (tl.start, tl.spp, tl.scroll_y)
    };
    assert!(wheel(&mut h), "the wheel moves the timeline");
    pick(&mut h, Role::Button, "Export\u{2026}");
    assert!(!wheel(&mut h), "behind the export dialog it stays");
    pick(&mut h, Role::Button, "Choose folder\u{2026}");
    assert!(h.state().studio.export_ui.browsing());
    assert!(!wheel(&mut h), "behind the file browser it stays");
}
