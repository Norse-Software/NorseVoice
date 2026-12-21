//! End-to-end headless & wgpu snapshot tests for Recording Studio Chapters (D17.37):
//! - `"Add chapter"` toolbar button and `C` shortcut add a chapter at the playhead via
//!   `StudioEditApply` (`Split`).
//! - Named chapter bands in the timeline ruler (`"Chapter N: <title>"`) + draggable boundary
//!   handles (`"Move chapter boundary N: <title>"`).
//! - Chapters drawer (`"Chapters"`): Jump, Rename (inline + Save/Enter), Move to playhead,
//!   Delete, and `"Add at playhead"`.
//! - Every chapter mutation is undoable (`Ctrl+Z`) and redoable (`Ctrl+Shift+Z`) through `edits`.
//! - Global AccessKit uniqueness (`(Role, label)`), zero `"AI"` wording, zero idle repaints
//!   (`Duration::MAX`) across `640x440`, `1280x720`, `1920x1080`.
//! - Optional `NV_SNAPSHOT_DIR` wgpu PNG rendering of Chapters drawer + Export chapter options.

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use std::collections::HashMap;
use std::time::Duration;

fn studio_window(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-chapters-test")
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

#[test]
fn add_rename_move_delete_and_undo_redo_chapters_on_timeline_and_drawer() {
    let fake = FakeSystem::new();
    let mut h = studio_window(&fake, vec2(1280.0, 800.0));

    // Initial demo take "Episode 13" starts with 3 chapters (Intro, Setup, First test).
    assert_eq!(h.state().studio.take.as_ref().unwrap().edits.parts.len(), 3);
    h.get_by_role_and_label(Role::Group, "Timeline chapters");

    // 1. Move playhead inside Setup and press `C` shortcut to add Chapter 4.
    h.state_mut().studio.timeline.playhead = 48_000 * 600;
    h.run();
    h.key_press(Key::C);
    h.run();
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.parts.len(),
        4,
        "C shortcut should add a chapter at playhead"
    );

    // 2. Open Chapters drawer and use "Add at playhead" at another position.
    pick(&mut h, Role::Button, "Chapters");
    assert!(h.state().studio.chapters.open);
    check_a11y_and_idle(&mut h, "Chapters drawer open 1280x800");

    h.state_mut().studio.timeline.playhead = 48_000 * 900;
    h.run();
    pick(&mut h, Role::Button, "Add at playhead");
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.parts.len(),
        5,
        "Add at playhead should add a chapter"
    );

    // 3. Undo and Redo the last chapter addition cleanly via Ctrl+Z / Ctrl+Shift+Z.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run();
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.parts.len(),
        4,
        "Ctrl+Z should undo adding the chapter"
    );
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    h.run();
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.parts.len(),
        5,
        "Ctrl+Shift+Z should redo adding the chapter"
    );

    // 4. Rename chapter 3 (at 600s) inline in the Chapters drawer and Save.
    h.get_by_role_and_label(Role::Button, "Rename chapter 3")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Rename chapter 3");
    check_a11y_and_idle(&mut h, "Chapters inline rename");
    let field = h.get_by_label("Chapter 3 title");
    field.focus();
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run();
    h.get_by_label("Chapter 3 title").type_text("Deep Dive");
    h.run();
    h.get_by_role_and_label(Role::Button, "Save chapter 3")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Save chapter 3");
    assert!(
        h.state()
            .studio
            .take
            .as_ref()
            .unwrap()
            .edits
            .parts
            .iter()
            .any(|p| p.at == 48_000 * 600 && p.name == "Deep Dive")
    );
    h.get_by_role_and_label(Role::Button, "Jump to chapter 3: Deep Dive");

    // Undo rename, verify name reverts, then redo.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run();
    assert!(
        h.state()
            .studio
            .take
            .as_ref()
            .unwrap()
            .edits
            .parts
            .iter()
            .all(|p| p.name != "Deep Dive")
    );
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    h.run();
    assert!(
        h.state()
            .studio
            .take
            .as_ref()
            .unwrap()
            .edits
            .parts
            .iter()
            .any(|p| p.name == "Deep Dive")
    );

    // 5. Move chapter 3 ("Deep Dive" at 600s) to playhead (650s).
    h.state_mut().studio.timeline.playhead = 48_000 * 650;
    h.run();
    h.get_by_role_and_label(Role::Button, "Move chapter 3 to playhead")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Move chapter 3 to playhead");
    assert!(
        h.state()
            .studio
            .take
            .as_ref()
            .unwrap()
            .edits
            .parts
            .iter()
            .any(|p| p.at == 48_000 * 650 && p.name == "Deep Dive")
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run();
    assert!(
        h.state()
            .studio
            .take
            .as_ref()
            .unwrap()
            .edits
            .parts
            .iter()
            .any(|p| p.at == 48_000 * 600 && p.name == "Deep Dive")
    );

    // 6. Delete chapter 4 (at 900s), verify count drops, then Undo back.
    h.get_by_role_and_label(Role::Button, "Delete chapter 4")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Delete chapter 4");
    assert_eq!(h.state().studio.take.as_ref().unwrap().edits.parts.len(), 4);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run();
    assert_eq!(h.state().studio.take.as_ref().unwrap().edits.parts.len(), 5);

    // 7. Jump to chapter 2 moves playhead to Setup (300s).
    h.get_by_role_and_label(Role::Button, "Jump to chapter 2: Setup")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Jump to chapter 2: Setup");
    assert_eq!(h.state().studio.timeline.playhead, 48_000 * 300);

    // 8. Esc closes the Chapters drawer without changing transport state.
    h.key_press(Key::Escape);
    h.run();
    assert!(!h.state().studio.chapters.open);
    check_a11y_and_idle(&mut h, "Chapters closed");
}

#[test]
fn chapters_drawer_and_export_a11y_across_breakpoints() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio_window(&fake, size);
        pick(&mut h, Role::Button, "Chapters");
        check_a11y_and_idle(&mut h, &format!("Chapters drawer {size:?}"));

        pick(&mut h, Role::Button, "Export\u{2026}");
        pick(&mut h, Role::RadioButton, "One file per chapter");
        pick(&mut h, Role::Switch, "Chapter timestamps (.txt)");
        check_a11y_and_idle(&mut h, &format!("Export chapters {size:?}"));
    }
}

#[test]
fn snapshots_of_chapters_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = GuardBuilder::new("nv-app-chapters-snap")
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
        pick(&mut h, Role::Button, "Chapters");
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(out.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "chapters-drawer");

        pick(&mut h, Role::Button, "Export\u{2026}");
        pick(&mut h, Role::RadioButton, "One file per chapter");
        pick(&mut h, Role::Switch, "Chapter timestamps (.txt)");
        save(&mut h, "chapters-export");
    }
}

#[test]
fn script_headings_become_chapters_in_one_step() {
    let fake = norse_rustguard::testkit::FakeSystem::new();
    let mut h = super::ui_tests::window(&fake);
    h.set_size(vec2(1280.0, 800.0));
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    let take = h.state_mut().studio.take.as_mut().unwrap();
    take.edits.parts.clear();
    let part = |at, name: &str| nv_ipc::StudioPart {
        at,
        name: name.into(),
        plays_at: None,
    };
    take.script_parts = vec![part(0, "Hello"), part(48_000 * 600, "World")];
    pick(&mut h, Role::Button, "Chapters");
    pick(&mut h, Role::Button, "Use script headings");
    let parts = &h.state().studio.take.as_ref().unwrap().edits.parts;
    assert!(parts.iter().any(|p| p.name == "Hello") && parts.iter().any(|p| p.name == "World"));
    assert!(
        h.query_by_role_and_label(Role::Button, "Use script headings")
            .is_none()
    );
}
