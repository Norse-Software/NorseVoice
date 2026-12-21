//! Headless tests of the tidied Tracks region (ux.md F6, F8, F9, F13, F15, F19, F20; night
//! decisions 15, 16 and 20): the take menu, Original | Edited as one control, the drawers under
//! the toolbar with one ✕, the Playhead label, whole tracks, and the prompter in place of the
//! tracks in Compact. With `NV_SNAPSHOT_DIR` set it also renders the region at three sizes.

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::Sheet;
use crate::studio::state::Selection;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;

/// The demo's rate.
const RATE: f64 = 48_000.0;

fn studio(fake: &FakeSystem, size: egui::Vec2, wgpu: bool) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let b = Harness::builder()
        .with_size(size)
        .with_max_steps(64)
        .with_step_dt(1.0 / 30.0);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, DemoSetup::default());
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    h
}

fn settle(h: &mut Harness<'_, NorseVoiceApp>) {
    for _ in 0..120 {
        h.step();
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
}

fn fold(h: &mut Harness<'_, NorseVoiceApp>) {
    if h.query_by_role_and_label(Role::Button, "Fold").is_some() {
        pick(h, Role::Button, "Fold");
    }
    settle(h);
}

#[test]
fn snapshots_of_the_tracks_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    let tag_of = std::env::var("NV_SNAPSHOT_TAG").unwrap_or_else(|_| "after".into());
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio(&fake, size, true);
        let tag = format!("{}x{}-{tag_of}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            settle(h);
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "tracks-main");
        fold(&mut h);
        save(&mut h, "tracks-folded");
        h.state_mut().studio.timeline.playhead = (745.0 * RATE) as u64;
        h.state_mut().studio.selection =
            Selection::span((700.0 * RATE) as u64, (790.0 * RATE) as u64, None);
        crate::studio::timeline::command(
            &mut h.state_mut().studio,
            crate::studio::state::TimelineCmd::ZoomSelection,
        );
        h.state_mut().studio.selection =
            Selection::span((712.5 * RATE) as u64, (731.25 * RATE) as u64, None);
        save(&mut h, "tracks-selection");
        h.state_mut().studio.selection = None;
        crate::studio::timeline::command(
            &mut h.state_mut().studio,
            crate::studio::state::TimelineCmd::ZoomFit,
        );
        h.state_mut().studio.sheet = Some(Sheet::Cleanup);
        save(&mut h, "tracks-cleanup");
        h.state_mut().studio.sheet = Some(Sheet::Takes);
        save(&mut h, "tracks-takes");
        h.state_mut().studio.sheet = None;
        h.state_mut().studio.edit.history_open = true;
        save(&mut h, "tracks-history");
        h.state_mut().studio.edit.history_open = false;
        h.state_mut().studio.chapters.open = true;
        save(&mut h, "tracks-chapters");
        h.state_mut().studio.chapters.open = false;
        settle(&mut h);
        let has_menu = h
            .query_all_by_label_contains(", take menu")
            .next()
            .is_some();
        if has_menu {
            h.query_all_by_label_contains(", take menu")
                .next()
                .unwrap()
                .click();
            h.run();
            save(&mut h, "tracks-take-menu");
            h.key_press(egui::Key::Escape);
            settle(&mut h);
        }
        let summary = h.state().studio.take.as_ref().unwrap().summary.clone();
        h.state_mut().studio.takes_ui.open_confirm(&summary);
        save(&mut h, "tracks-delete-dialog");
        h.state_mut().studio.takes_ui.confirm = None;
        settle(&mut h);
        h.key_press_modifiers(Modifiers::COMMAND, egui::Key::T);
        save(&mut h, "tracks-prompter");
        if h.state().studio.breakpoint == Some(crate::studio::layout::Breakpoint::Compact) {
            h.state_mut().studio.layout.compact_prompter = true;
            save(&mut h, "tracks-prompter-full");
        }
    }
}

fn rect_of(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> egui::Rect {
    h.get_by_role_and_label(role, label).rect()
}

#[test]
fn the_tracks_heading_keeps_four_things_and_the_take_menu_has_the_rest() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    // The heading: Transcript, Lines (when a script is in), Clean up and Export (F8, T2).
    for name in ["Export\u{2026}", "Clean up", "Transcript"] {
        h.get_by_role_and_label(Role::Button, name);
    }
    for gone in ["Takes", "Delete take\u{2026}", "Row +", "Row \u{2212}"] {
        assert!(
            h.query_by_role_and_label(Role::Button, gone).is_none(),
            "{gone} left the heading"
        );
    }
    // Original | Edited is one control, named apart from the export dialog's words.
    h.get_by_role_and_label(Role::RadioGroup, "Original or edited");
    h.get_by_role_and_label(Role::RadioButton, "Original view");
    h.get_by_role_and_label(Role::RadioButton, "Edited view");
    // The track height pair keeps its names.
    h.get_by_role_and_label(Role::Button, "Taller tracks");
    h.get_by_role_and_label(Role::Button, "Shorter tracks");

    // The take menu: Takes…, Continue this take and Delete take… (still easy to find, D39).
    super::studio_takes_tests::take_menu_pick(&mut h, "Takes\u{2026}");
    assert_eq!(h.state().studio.sheet, Some(Sheet::Takes));
    h.key_press(egui::Key::Escape);
    settle(&mut h);
    assert_eq!(h.state().studio.sheet, None);
    super::studio_takes_tests::take_menu_pick(&mut h, "Delete take\u{2026}");
    assert!(h.state().studio.takes_ui.confirm.is_some());
    // A dialog has Cancel and its main button, nothing in its head (F15).
    assert!(
        h.query_by_role_and_label(Role::Button, "Close delete take dialog")
            .is_none()
    );
    pick(&mut h, Role::Button, "Cancel");
    assert!(h.state().studio.takes_ui.confirm.is_none());
    h.query_all_by_label_contains(", take menu")
        .next()
        .unwrap()
        .click();
    h.run();
    // In the menu, beside the transport's own after Stop.
    assert!(
        h.query_all_by_role_and_label(Role::Button, "Continue this take")
            .count()
            >= 1
    );
}

#[test]
fn every_drawer_starts_under_the_toolbar_and_closes_with_one_cross() {
    let fake = FakeSystem::new();
    for size in [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(640.0, 440.0),
    ] {
        let mut h = studio(&fake, size, false);
        fold(&mut h);
        let export = rect_of(&h, Role::Button, "Export\u{2026}");
        let clean = rect_of(&h, Role::Button, "Clean up");
        let snap = rect_of(&h, Role::Button, "Snap");
        let history = h
            .query_by_role_and_label(Role::Button, "History")
            .map(|n| n.rect());
        let chapters = h
            .query_by_role_and_label(Role::Button, "Chapters")
            .map(|n| n.rect());
        let mut seen = Vec::new();
        for (name, close) in [
            ("Clean up", "Close"),
            ("Takes", "Close"),
            ("Edit history", "Close history"),
            ("Chapters", "Close chapters"),
        ] {
            {
                let s = &mut h.state_mut().studio;
                match name {
                    "Clean up" => s.sheet = Some(Sheet::Cleanup),
                    "Takes" => s.sheet = Some(Sheet::Takes),
                    "Edit history" => s.edit.history_open = true,
                    _ => s.chapters.open = true,
                }
            }
            settle(&mut h);
            let drawer = rect_of(&h, Role::Group, name);
            seen.push(drawer);
            let at = format!("{size:?} {name}");
            // Never over the heading's buttons (Export, Clean up) …
            for b in [export, clean] {
                assert!(!drawer.intersects(b.shrink(1.0)), "{at}: over {b:?}");
            }
            // … and, with room, not over the first toolbar row (Snap, the take menu) nor the
            // button that opened it.
            if size.y >= 720.0 {
                assert!(!drawer.intersects(snap.shrink(1.0)), "{at}: over Snap");
                let opener = match name {
                    "Edit history" => history,
                    "Chapters" => chapters,
                    _ => None,
                };
                if let Some(b) = opener {
                    assert!(!drawer.intersects(b.shrink(1.0)), "{at}: over its button");
                }
            }
            // One ✕, its tip says Esc.
            let x = h.get_by_role_and_label(Role::Button, close);
            assert!(
                drawer.contains_rect(x.rect()),
                "{at}: the ✕ is in the drawer"
            );
            x.click();
            h.run();
            settle(&mut h);
            assert!(
                h.query_by_role_and_label(Role::Group, name).is_none(),
                "{at}: closed by its ✕"
            );
        }
        // One place for Clean up, Takes and History; Chapters keeps its own button's row free.
        assert!(
            seen[..3]
                .windows(2)
                .all(|w| (w[0].top() - w[1].top()).abs() < 0.5),
            "{size:?}: {seen:?}"
        );
        assert!(seen[3].top() >= seen[0].top() - 0.5, "{size:?}: {seen:?}");
    }
}

#[test]
fn at_rest_the_transport_shows_the_playhead_and_the_length_quietly() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    h.state_mut().studio.timeline.playhead = (734.56 * RATE) as u64;
    settle(&mut h);
    let (at, len) = {
        let v = &h.state().studio;
        crate::studio::timeline::playhead_and_length(v, 0.0).expect("a take is shown")
    };
    let has =
        |h: &Harness<'_, NorseVoiceApp>, t: &str| h.query_all_by_label_contains(t).next().is_some();
    assert!(
        has(&h, &crate::look_pro::clock(at)),
        "{}",
        crate::look_pro::clock(at)
    );
    assert!(has(&h, &format!("/ {}", crate::look_pro::duration(len))));
    // The selection is written to the millisecond.
    h.state_mut().studio.selection =
        Selection::span((737.5 * RATE) as u64, (752.0 * RATE) as u64, None);
    settle(&mut h);
    let label = h
        .query_all_by_label_contains("Selected ")
        .next()
        .and_then(|n| {
            n.accesskit_node()
                .label()
                .or_else(|| n.accesskit_node().value())
        })
        .expect("the selection is described");
    // "Selected 0:14.500 (12:17.500–12:32.000)": m:ss.mmm throughout.
    let ms = |t: &str| {
        t.split('.')
            .nth(1)
            .is_some_and(|f| f.chars().take_while(char::is_ascii_digit).count() == 3)
    };
    for part in label
        .trim_start_matches("Selected ")
        .split(['(', '\u{2013}', ')'])
    {
        let part = part.trim();
        if !part.is_empty() {
            assert!(ms(part), "{part:?} in {label:?}");
        }
    }
}

#[test]
fn in_compact_the_prompter_can_take_the_tracks_place() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(640.0, 440.0), false);
    h.key_press_modifiers(Modifiers::COMMAND, egui::Key::T);
    settle(&mut h);
    assert!(h.state().studio.layout.prompter);
    let before = rect_of(&h, Role::Group, "Prompter");
    h.get_by_role_and_label(Role::Group, "Tracks");
    pick(&mut h, Role::RadioButton, "Prompter in the tracks' place");
    settle(&mut h);
    assert!(h.state().studio.layout.compact_prompter);
    let after = rect_of(&h, Role::Group, "Prompter");
    assert!(
        after.height() > before.height() + 40.0,
        "{before:?} -> {after:?}"
    );
    assert!(h.query_by_role_and_label(Role::Group, "Tracks").is_none());
    // The current sentence is there.
    assert!(
        h.query_all_by_label_contains("Plug the mic")
            .next()
            .is_some()
    );
    pick(&mut h, Role::RadioButton, "Tracks under the prompter");
    settle(&mut h);
    h.get_by_role_and_label(Role::Group, "Tracks");
}
