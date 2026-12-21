//! Headless tests of the Soundboard tab (egui_kittest, the demo backend; D17.33, SB6): Ctrl+3
//! opens it on an empty board with one test tone; a pad plays from the pointer, the keyboard and
//! the keymap, Stop all and Esc stop it; the inspector sends what it changes; "Cue only" and the
//! preview play in the headphones only; sounds come in through the built-in file browser and by
//! dropping files, and refusals show in plain words; the own window is opaque and closes back to
//! the tab; the assistant switch is off until turned on; the names are unique in the window; and
//! nothing draws while nothing plays.

use super::ui_tests::{window, window_fx};
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::soundboard::state::Browse;
use crate::soundboard::state::PadChange;
use crate::soundboard::{Env, SbAction, window as sb_window};
use egui::{ViewportClass, accesskit::Toggled};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{SoundboardPadTint, SoundboardPlayMode as Mode, StudioCaller};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The window on the Soundboard tab at `size`, opened with Ctrl+3.
pub(super) fn board(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    opened(window(fake), size)
}

/// [`board`] with voice effects switched on (D17.58).
pub(super) fn board_fx(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    opened(window_fx(fake), size)
}

fn opened(
    mut h: Harness<'static, NorseVoiceApp>,
    size: egui::Vec2,
) -> Harness<'static, NorseVoiceApp> {
    h.set_size(size);
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    assert_eq!(h.state().tab, Tab::Soundboard, "Ctrl+3 opens the tab");
    h
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// Clicks a control, scrolled into view first (the inspector scrolls when it is taller than the
/// window), and lets the window settle.
pub(super) fn pick(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.get_by_role_and_label(role, label).click();
    h.run();
}

/// Focuses a control, scrolled into view first.
fn focus(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.get_by_role_and_label(role, label).focus();
    h.run();
}

pub(super) fn has(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

/// The pad of the shown bank in `slot` (0-based).
pub(super) fn pad_at(h: &Harness<'_, NorseVoiceApp>, slot: u8) -> Option<nv_ipc::SoundboardPad> {
    h.state().soundboard.pad_at(slot).cloned()
}

/// The pads that play, by id.
pub(super) fn playing(h: &Harness<'_, NorseVoiceApp>) -> Vec<String> {
    h.state()
        .soundboard
        .status
        .active_pads
        .iter()
        .map(|v| v.pad_id.clone())
        .collect()
}

/// Makes the test tone a loop (it plays until stopped, so the clock of the demo does not matter).
fn make_loop(h: &mut Harness<'static, NorseVoiceApp>) {
    h.state_mut().soundboard_act(SbAction::Configure(PadChange {
        mode: Some(Mode::Loop),
        ..PadChange::of("test-tone")
    }));
    h.run();
    assert_eq!(pad_at(h, 0).unwrap().mode, Mode::Loop);
}

/// A fresh temporary folder, removed again when dropped (also when the test fails).
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("nv-soundboard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// A file dropped from the desktop.
#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// Drops `files` with the pointer over `target` (an accessible name).
fn drop_on(h: &mut Harness<'static, NorseVoiceApp>, target: &str, files: &[PathBuf]) {
    h.get_by_role_and_label(Role::Button, target).hover();
    h.run();
    for f in files {
        h.input_mut()
            .dropped_files
            .push(Arc::new(Dropped(f.clone())));
    }
    h.run();
}

#[test]
fn ctrl_3_opens_an_empty_board_with_one_test_tone() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    assert!(
        !h.state().soundboard.loaded,
        "nothing is read before the tab opens"
    );
    pick(&mut h, Role::Tab, "Soundboard");
    assert_eq!(h.state().tab, Tab::Soundboard, "the tab is clickable");
    pick(&mut h, Role::Tab, "Device");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    assert_eq!(h.state().tab, Tab::Soundboard);
    let s = &h.state().soundboard;
    assert!(s.loaded, "the board is read as the tab opens");
    assert_eq!(s.banks.len(), 1);
    // D17.33: an empty board with one test tone, and a short hint.
    h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone");
    for slot in 2..=16 {
        h.get_by_role_and_label(Role::Button, &format!("Empty pad {slot}"));
    }
    assert!(has(&h, "Drop sound files on a pad"), "the empty-state hint");
    h.get_by_role_and_label(Role::Tab, "Bank 1, Default");
    for name in ["Pads", "Add sounds", "Soundboard mix"] {
        h.get_by_role_and_label(Role::Group, name);
    }
    // The service keeps a playback-only lease while the tab shows, and lets it go after.
    assert!(h.state().soundboard.status.surface_open);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    assert!(
        !h.state().soundboard.status.surface_open,
        "closed with the tab"
    );
}

#[test]
fn a_click_plays_a_pad_and_stop_all_or_esc_stop_it() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    make_loop(&mut h);
    h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone")
        .click();
    h.run();
    assert_eq!(
        playing(&h),
        vec!["test-tone"],
        "the click sent the play request"
    );
    assert_eq!(
        h.state().soundboard.selected,
        Some(0),
        "and selected the pad"
    );
    let pad = h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone");
    assert_eq!(
        pad.accesskit_node().toggled(),
        Some(Toggled::True),
        "a loop is toggled on"
    );
    pick(&mut h, Role::Button, "Stop all");
    assert!(playing(&h).is_empty(), "Stop all");
    // A playing loop stops when it is clicked again.
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    assert!(playing(&h).is_empty(), "the second click stops the loop");
    // Esc stops everything while something plays.
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    assert!(!playing(&h).is_empty());
    h.key_press(Key::Escape);
    h.run();
    assert!(playing(&h).is_empty(), "Esc stops what plays");
}

#[test]
fn the_keyboard_alone_reaches_and_plays_the_pads() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    make_loop(&mut h);
    h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone")
        .focus();
    h.run();
    h.key_press(Key::Space);
    h.run();
    assert_eq!(
        playing(&h),
        vec!["test-tone"],
        "Space plays the focused pad"
    );
    h.key_press(Key::ArrowRight);
    h.run();
    assert!(
        h.get_by_role_and_label(Role::Button, "Empty pad 2")
            .is_focused(),
        "the arrows move between pads"
    );
    h.key_press(Key::ArrowDown);
    h.run();
    assert!(
        h.get_by_role_and_label(Role::Button, "Empty pad 6")
            .is_focused()
    );
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(
        h.state().soundboard.selected,
        Some(5),
        "Enter selects an empty pad"
    );
    h.key_press(Key::Escape);
    h.run();
    assert!(playing(&h).is_empty());
}

#[test]
fn the_soundboard_keys_from_the_keymap_work_in_the_tab_and_on_other_tabs() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    make_loop(&mut h);
    // "Play soundboard pad 1" is F13 by default (a foot pedal).
    h.key_press(Key::F13);
    h.run();
    assert_eq!(playing(&h), vec!["test-tone"], "F13 plays pad 1");
    // "Stop all soundboard sounds" is Ctrl+Shift+Backspace.
    h.key_press_modifiers(
        Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::NONE
        },
        Key::Backspace,
    );
    h.run();
    assert!(playing(&h).is_empty(), "Ctrl+Shift+Backspace stops all");
    // The pad shows its key in the inspector once "More" is expanded.
    h.state_mut().soundboard.selected = Some(0);
    h.run();
    pick(&mut h, Role::Button, "More");
    assert!(has(&h, "F13"));

    // A second bank, then the bank keys (none by default; set here as the editor would).
    pick(&mut h, Role::Button, "New bank");
    h.get_by_role_and_label(Role::TextInput, "Bank name")
        .type_text("Stream");
    h.run();
    pick(&mut h, Role::Button, "Save");
    assert_eq!(h.state().soundboard.banks.len(), 2);
    assert_eq!(
        h.state().soundboard.shown_bank().unwrap().name,
        "Stream",
        "the new bank is shown"
    );
    h.get_by_role_and_label(Role::Tab, "Bank 2, Stream");
    {
        let map = &mut h.state_mut().studio.keys.map;
        map.set_keys(
            nv_keys::Action::SoundboardBank1,
            vec![nv_keys::KeyCombo::plain(nv_keys::Key::F9)],
        )
        .unwrap();
        map.set_keys(
            nv_keys::Action::SoundboardBankNext,
            vec![nv_keys::KeyCombo::plain(nv_keys::Key::F10)],
        )
        .unwrap();
    }
    h.key_press(Key::F9);
    h.run();
    assert_eq!(h.state().soundboard.shown_bank().unwrap().id, "default");
    h.key_press(Key::F10);
    h.run();
    assert_eq!(h.state().soundboard.shown_bank().unwrap().name, "Stream");
    h.key_press(Key::F9);
    h.run();

    // On another tab F13 still plays pad 1 of the shown bank (the actions are global).
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    h.key_press(Key::F13);
    h.run();
    assert_eq!(playing(&h), vec!["test-tone"], "F13 on the Device tab");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    pick(&mut h, Role::Button, "Stop all");
}

#[test]
fn the_inspector_sends_what_it_changes() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    pick(&mut h, Role::RadioButton, "Toggle");
    assert_eq!(pad_at(&h, 0).unwrap().mode, Mode::Toggle, "play mode");
    focus(&mut h, Role::Slider, "Pad gain");
    h.key_press(Key::ArrowDown);
    h.run();
    assert!((pad_at(&h, 0).unwrap().gain_db + 0.1).abs() < 1e-4, "gain");
    // The name goes when the field is left with Enter.
    focus(&mut h, Role::TextInput, "Pad name");
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_role_and_label(Role::TextInput, "Pad name")
        .type_text("Beep");
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(pad_at(&h, 0).unwrap().label, "Beep", "name");
    h.get_by_role_and_label(Role::Button, "Pad 1, Beep");
    // Expand "More" to access colour, loudness, fade, trim, cue only and remove.
    pick(&mut h, Role::Button, "More");
    pick(&mut h, Role::RadioButton, "Colour Red");
    assert_eq!(
        pad_at(&h, 0).unwrap().tint,
        Some(SoundboardPadTint::Danger),
        "colour"
    );
    pick(&mut h, Role::Switch, "Normalise loudness");
    assert!(!pad_at(&h, 0).unwrap().normalize, "loudness");
    pick(&mut h, Role::Switch, "Cue only");
    assert!(pad_at(&h, 0).unwrap().cue_only, "cue only");
    // A number field steps with the arrows; each step is one change.
    focus(&mut h, Role::Slider, "Fade out");
    h.key_press(Key::ArrowUp);
    h.run();
    assert_eq!(pad_at(&h, 0).unwrap().fade_out_ms, 151, "fade out");
    focus(&mut h, Role::Slider, "Trim start");
    h.key_press(Key::ArrowUp);
    h.run();
    assert_eq!(pad_at(&h, 0).unwrap().trim_start_ms, 1, "trim start");
    // Remove asks twice.
    pick(&mut h, Role::Button, "Remove pad");
    assert!(pad_at(&h, 0).is_some(), "not on the first press");
    pick(&mut h, Role::Button, "Remove now");
    assert!(pad_at(&h, 0).is_none(), "removed");
}

#[test]
fn cue_only_and_the_preview_play_in_the_headphones_only() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    make_loop(&mut h);
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    pick(&mut h, Role::Button, "Stop all");
    pick(&mut h, Role::Button, "More");
    pick(&mut h, Role::Button, "Preview in headphones");
    let v = &h.state().soundboard.status.active_pads;
    assert!(v.len() == 1 && v[0].cue_only, "the preview is cue only");
    pick(&mut h, Role::Button, "Stop all");
    // A right click on a pad is the same.
    h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone")
        .click_secondary();
    h.run();
    assert!(
        h.state().soundboard.status.active_pads[0].cue_only,
        "right click"
    );
    pick(&mut h, Role::Button, "Stop all");
    // The pad's own Cue only makes every play cue only.
    pick(&mut h, Role::Switch, "Cue only");
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    assert!(h.state().soundboard.status.active_pads[0].cue_only);
    pick(&mut h, Role::Button, "Stop all");
    // "Headphones only" sets it for the whole soundboard.
    pick(&mut h, Role::Button, "Headphones only");
    assert!(h.state().soundboard.status.cue_only);
}

#[test]
fn a_sound_comes_in_through_the_file_browser() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("browse");
    let dir = tmp.0.clone();
    std::fs::write(dir.join("applause_long.wav"), b"RIFF").unwrap();
    // The browser counts folder items on a thread of its own; settle with fixed steps.
    let settle = |h: &mut Harness<'_, NorseVoiceApp>| h.run_steps(12);
    h.get_by_role_and_label(Role::Button, "Empty pad 2").click();
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Add sound\u{2026}")
        .click();
    settle(&mut h);
    assert_eq!(
        h.state().soundboard.browsing(),
        Some(&Browse::Add(1)),
        "it opens"
    );
    // Start the browser in the test folder (the button starts in the last folder or home).
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::Add(1), Some(dir.clone()), &pal);
    settle(&mut h);
    let row = h
        .query_all_by_label_contains("applause_long.wav")
        .find(|n| n.accesskit_node().role() == Role::ListBoxOption)
        .expect("the sound is listed");
    row.click();
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Open").click();
    settle(&mut h);
    assert!(
        h.state().soundboard.browsing().is_none(),
        "it closes on Open"
    );
    let p = pad_at(&h, 1).expect("the sound is on pad 2");
    assert_eq!(p.label, "Applause long");
    h.get_by_role_and_label(Role::Button, "Pad 2, Applause long");
}

#[test]
fn files_dropped_on_the_board_become_pads_and_refusals_say_why() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("drop");
    let (a, b, notes) = (
        tmp.0.join("intro.flac"),
        tmp.0.join("outro.mp3"),
        tmp.0.join("notes.txt"),
    );
    for f in [&a, &b, &notes] {
        std::fs::write(f, b"x").unwrap();
    }
    drop_on(&mut h, "Empty pad 3", &[a, b]);
    assert_eq!(
        pad_at(&h, 2).map(|p| p.label),
        Some("Intro".into()),
        "on the pad"
    );
    assert_eq!(
        pad_at(&h, 3).map(|p| p.label),
        Some("Outro".into()),
        "the next slot"
    );
    // A file on a pad with a sound replaces its clip.
    let c = tmp.0.join("chime.ogg");
    std::fs::write(&c, b"x").unwrap();
    drop_on(&mut h, "Pad 3, Intro", std::slice::from_ref(&c));
    let p = pad_at(&h, 2).unwrap();
    assert_eq!(
        p.clip.original_name.as_deref(),
        Some("chime.ogg"),
        "replaced"
    );
    // The service's refusal shows in plain words.
    drop_on(&mut h, "Empty pad 8", &[notes]);
    assert!(pad_at(&h, 7).is_none());
    assert!(has(&h, "Couldn't import notes.txt."), "what");
    assert!(
        has(&h, "supported audio extension"),
        "why, in the service's words"
    );
    pick(&mut h, Role::Button, "Dismiss");
    assert!(!has(&h, "Couldn't import notes.txt."));
}

#[test]
fn the_own_window_is_opaque_and_closes_back_to_the_tab() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Pop out");
    assert!(h.state().soundboard.popout);
    h.get_by_role_and_label(Role::Group, "Soundboard window");
    h.get_by_role_and_label(Role::Button, "Bring the soundboard back");
    assert!(
        h.query_by_role_and_label(Role::Group, "Pads").is_none(),
        "the tab gives its pads to the window"
    );
    // The window keeps the lease (and the tab lets its own go).
    assert!(h.state().soundboard.status.surface_open);
    assert_eq!(h.state().soundboard.surfaces_sent, (false, true));
    // Its pads play.
    make_loop(&mut h);
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    assert_eq!(playing(&h), vec!["test-tone"]);
    pick(&mut h, Role::Button, "Stop all");
    // It stays open on other tabs.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    h.get_by_role_and_label(Role::Group, "Soundboard window");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    pick(&mut h, Role::Button, "Back to tab");
    assert!(!h.state().soundboard.popout, "closed");
    h.get_by_role_and_label(Role::Group, "Pads");
    assert_eq!(h.state().soundboard.surfaces_sent, (true, false));

    // Opaque: the card colour covers the whole window before anything else of it is painted.
    let size = sb_window::EMBEDDED;
    let w = window_alone(&h, size, false);
    let pal = h.state().pal;
    let opaque = w.output().shapes.iter().any(|s| match &s.shape {
        egui::Shape::Rect(r) => {
            r.fill == pal.card
                && r.fill.a() == 255
                && r.rect
                    .contains_rect(Rect::from_min_size(pos2(0.0, 0.0), size))
        }
        _ => false,
    });
    assert!(opaque, "the window is opaque");
    assert_eq!(
        sb_window::builder().title.as_deref(),
        Some(sb_window::TITLE)
    );
    assert_eq!(sb_window::builder().transparent, Some(false));
}

/// The own window's content alone, in a harness of its own, from the view of `h`.
fn window_alone(
    h: &Harness<'_, NorseVoiceApp>,
    size: egui::Vec2,
    wgpu: bool,
) -> Harness<
    'static,
    (
        crate::soundboard::SoundboardView,
        crate::studio::keymap::Keys,
    ),
> {
    let view = h.state().soundboard.clone();
    let keys = h.state().studio.keys.clone();
    let pal = h.state().pal;
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut w = b.build_ui_state(
        move |ui, (view, keys): &mut (crate::soundboard::SoundboardView, _)| {
            crate::icons::install(ui.ctx());
            crate::look_pro::install_fonts(ui.ctx());
            let mut asked = Vec::new();
            let now = ui.input(|i| i.time);
            let env = Env {
                keys,
                recording: false,
                now,
            };
            sb_window::body(ui, ViewportClass::Immediate, view, &pal, &env, &mut asked);
        },
        (view, keys),
    );
    w.run();
    w
}

#[test]
fn the_assistant_switch_is_off_until_turned_on_and_its_plays_are_marked() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let label = "Allow the assistant to trigger soundboard clips";
    let switch = h.get_by_role_and_label(Role::Switch, label);
    assert_eq!(
        switch.accesskit_node().toggled(),
        Some(Toggled::False),
        "off by default"
    );
    assert!(!h.state().soundboard.status.allow_agent_soundboard);
    assert!(
        has(&h, "It can always stop them."),
        "a line says what it means"
    );
    // While a take is recorded the assistant may not play pads.
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Episode 14".into()),
        count_in_secs: None,
    });
    h.run();
    make_loop(&mut h);
    let agent_play = |h: &mut Harness<'static, NorseVoiceApp>| {
        h.state_mut().backend.call(Request::SoundboardPlay {
            bank_id: None,
            pad_id: "test-tone".into(),
            cue_only: false,
            by: StudioCaller::Agent,
        })
    };
    assert!(agent_play(&mut h).is_err(), "refused while recording");
    pick(&mut h, Role::Switch, label);
    assert!(
        h.state().soundboard.status.allow_agent_soundboard,
        "the setting was sent"
    );
    assert!(agent_play(&mut h).is_ok());
    h.state_mut().soundboard_refresh();
    h.run();
    assert!(has(&h, "Assistant plays Test Tone"), "marked Assistant");
    pick(&mut h, Role::Button, "Stop all");
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn pads_work_while_recording_and_the_tab_says_they_are_recorded() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    assert!(!has(&h, "On the recording"));
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Episode 14".into()),
        count_in_secs: None,
    });
    h.run();
    assert!(has(&h, "On the recording"), "the soundboard track records");
    make_loop(&mut h);
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    assert_eq!(playing(&h), vec!["test-tone"], "pads still work");
    // Esc stops the pads, never the recording.
    h.key_press(Key::Escape);
    h.run();
    assert!(playing(&h).is_empty());
    assert!(h.state().studio.is_live(), "the take goes on");
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
    assert!(!has(&h, "On the recording"));
}

#[test]
fn every_control_has_a_unique_name_in_the_window() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(640.0, 440.0)] {
        for expanded in [false, true] {
            let mut h = board(&fake, size);
            pick(&mut h, Role::Button, "Pad 1, Test Tone");
            if size.x < 900.0 {
                pick(&mut h, Role::Button, "Edit pad");
            }
            if expanded {
                pick(&mut h, Role::Button, "More");
            }
            let interactive = [
                Role::Button,
                Role::RadioButton,
                Role::Switch,
                Role::Slider,
                Role::Tab,
                Role::TextInput,
                Role::CheckBox,
            ];
            let mut seen: HashMap<(Role, String), usize> = HashMap::new();
            for n in h.query_all_by(|n| interactive.contains(&n.role())) {
                let node = n.accesskit_node();
                let label = node.label().unwrap_or_default();
                assert!(
                    !label.is_empty(),
                    "{size:?} (expanded={expanded}): a {:?} without a name",
                    node.role()
                );
                *seen.entry((node.role(), label)).or_default() += 1;
            }
            let twice: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
            assert!(
                twice.is_empty(),
                "{size:?} (expanded={expanded}): names used twice: {twice:?}"
            );
        }
    }
}

#[test]
fn inspector_more_collapses_details_persists_per_session_and_shows_scrollbar_when_needed() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    assert!(
        !h.state().soundboard.inspector_more,
        "More starts closed by default"
    );
    pick(&mut h, Role::Button, "Pad 1, Test Tone");

    // Always-visible controls: Pad name, Pad gain, Play mode, and More toggle.
    h.get_by_role_and_label(Role::TextInput, "Pad name");
    h.get_by_role_and_label(Role::Slider, "Pad gain");
    h.get_by_role_and_label(Role::RadioGroup, "Play mode");
    h.get_by_role_and_label(Role::Button, "More");

    // Details are hidden while collapsed.
    for hidden in [
        (Role::RadioGroup, "Pad colour"),
        (Role::Switch, "Normalise loudness"),
        (Role::Slider, "Trim start handle"),
        (Role::Slider, "Fade in"),
        (Role::Slider, "Fade out"),
        (Role::Switch, "Cue only"),
        (Role::Button, "Change keys\u{2026}"),
        (Role::Button, "Preview in headphones"),
        (Role::Button, "Replace clip\u{2026}"),
        (Role::Button, "Remove pad"),
    ] {
        assert!(
            h.query_by_role_and_label(hidden.0, hidden.1).is_none(),
            "{hidden:?} must be tucked under More when collapsed"
        );
    }

    // Compact view fits without scrolling at 1280x720.
    let inspector_rect = h.get_by_role_and_label(Role::Group, "Inspector").rect();
    let inspector_scrollbars = |h: &Harness<'_, NorseVoiceApp>, area: Rect| -> usize {
        h.query_all_by_role(Role::ScrollBar)
            .filter(|n| area.expand(2.0).contains_rect(n.rect()))
            .count()
    };
    assert_eq!(
        inspector_scrollbars(&h, inspector_rect),
        0,
        "collapsed inspector fits cleanly at 1280x720 without a scrollbar"
    );

    // Keyboard toggle opens More and reveals all details + scrollbar when overflowing.
    focus(&mut h, Role::Button, "More");
    h.key_press(Key::Enter);
    h.run();
    assert!(h.state().soundboard.inspector_more);
    h.get_by_role_and_label(Role::Button, "Less");
    for shown in [
        (Role::RadioGroup, "Pad colour"),
        (Role::Switch, "Normalise loudness"),
        (Role::Slider, "Trim start handle"),
        (Role::Slider, "Fade in"),
        (Role::Slider, "Fade out"),
        (Role::Switch, "Cue only"),
        (Role::Button, "Change keys\u{2026}"),
        (Role::Button, "Preview in headphones"),
        (Role::Button, "Replace clip\u{2026}"),
        (Role::Button, "Remove pad"),
    ] {
        h.get_by_role_and_label(shown.0, shown.1);
    }
    assert_eq!(
        inspector_scrollbars(&h, inspector_rect),
        1,
        "expanded inspector at 1280x720 overflows and shows its vertical scrollbar"
    );
    h.step();
    assert_eq!(
        repaint_delay(&h),
        Duration::MAX,
        "expanded overflowing inspector asks for zero idle repaints"
    );

    // Session persistence across tab switches and narrow/wide transitions.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    assert!(
        h.state().soundboard.inspector_more,
        "More state survives switching tabs"
    );
    h.get_by_role_and_label(Role::Button, "Less");
    h.get_by_role_and_label(Role::Switch, "Cue only");

    // Narrow window also remembers expanded state and shows scrollbar when overflowing.
    h.set_size(vec2(640.0, 440.0));
    h.run();
    pick(&mut h, Role::Button, "Edit pad");
    let small_inspector = h.get_by_role_and_label(Role::Group, "Inspector").rect();
    assert_eq!(
        inspector_scrollbars(&h, small_inspector),
        1,
        "expanded inspector at 640x440 shows vertical scrollbar"
    );

    // Wide tall window (1920x1080) fits expanded inspector without scrollbar.
    h.set_size(vec2(1920.0, 1080.0));
    h.run();
    let large_inspector = h.get_by_role_and_label(Role::Group, "Inspector").rect();
    assert_eq!(
        inspector_scrollbars(&h, large_inspector),
        0,
        "expanded inspector fits at 1920x1080 without a scrollbar"
    );

    // Collapsing via keyboard persists across tab switches too.
    focus(&mut h, Role::Button, "Less");
    h.key_press(Key::Space);
    h.run();
    assert!(!h.state().soundboard.inspector_more);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    assert!(!h.state().soundboard.inspector_more);
    h.get_by_role_and_label(Role::Button, "More");
}

#[test]
fn nothing_draws_while_nothing_plays() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = board(&fake, size);
        if let Err(e) = h.try_run() {
            panic!("{size:?}: the idle soundboard keeps asking for repaints: {e}");
        }
        h.step();
        assert_eq!(
            repaint_delay(&h),
            Duration::MAX,
            "{size:?}: no timer at rest"
        );
        assert!(!h.ctx.has_requested_repaint());
    }
    // A pad that plays draws its progress on a timer, and stops with it.
    let mut h = board(&fake, vec2(1280.0, 720.0));
    make_loop(&mut h);
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    h.step();
    let d = repaint_delay(&h);
    assert!(
        d <= Duration::from_millis(40),
        "progress while it plays ({d:?})"
    );
    // Not while the soundboard can't be seen.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX, "another tab");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
    h.run();
    pick(&mut h, Role::Button, "Stop all");
    h.step();
    assert_eq!(
        repaint_delay(&h),
        Duration::MAX,
        "idle again after Stop all"
    );
    // The own window at rest.
    pick(&mut h, Role::Button, "Pop out");
    h.run();
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX, "the own window at rest");
}

#[test]
fn snapshots_of_the_soundboard_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let tmp = temp_dir("snap");
    let names = [
        "intro_theme.flac",
        "applause.wav",
        "censor_beep.wav",
        "transition.ogg",
        "bed_music.mp3",
        "drum_roll.wav",
        "laugh.wav",
        "outro.flac",
        "ding.wav",
        "rimshot.wav",
        "crowd.wav",
    ];
    let files: Vec<PathBuf> = names.iter().map(|n| tmp.0.join(n)).collect();
    for f in &files {
        std::fs::write(f, b"x").unwrap();
    }
    let fake = FakeSystem::new();
    for scale in [1.0_f32, 1.25, 2.0] {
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
                .with_pixels_per_point(scale)
                .wgpu()
                .build_eframe(move |cc| {
                    let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                    NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
                });
            h.run();
            h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
            h.run();
            let tag = format!("{}x{}-s{scale}", size.x, size.y);
            let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
                let img = h.render().expect("render with wgpu");
                super::design_review_tests::on_canvas(&img)
                    .save(dir.join(format!("{name}-{tag}.png")))
                    .unwrap();
            };
            if scale == 1.0 {
                save(&mut h, "soundboard-empty");
            }
            // A full bank, coloured, with one pad playing.
            for (i, f) in files.iter().enumerate() {
                h.state_mut().soundboard_act(SbAction::Import {
                    path: f.clone(),
                    slot: i as u8 + 1,
                });
            }
            let tints = [
                (1, SoundboardPadTint::Accent, Mode::Toggle),
                (2, SoundboardPadTint::Success, Mode::OneShot),
                (3, SoundboardPadTint::Danger, Mode::Hold),
                (5, SoundboardPadTint::Muted, Mode::Loop),
            ];
            for (slot, tint, mode) in tints {
                let id = pad_at(&h, slot).unwrap().id;
                h.state_mut().soundboard_act(SbAction::Configure(PadChange {
                    tint: Some(tint),
                    mode: Some(mode),
                    ..PadChange::of(&id)
                }));
            }
            h.run();
            if scale == 1.0 {
                let bed = pad_at(&h, 5).unwrap().id;
                h.state_mut().soundboard_act(SbAction::Play {
                    pad_id: bed,
                    cue_only: false,
                });
                h.state_mut().soundboard.selected = None;
                h.run_steps(3);
                save(&mut h, "soundboard-playing");
                h.state_mut().soundboard_act(SbAction::StopAll);
                h.run();
            }
            pick(&mut h, Role::Button, "Pad 2, Intro theme");
            pick(&mut h, Role::Button, "Stop all");
            if size.x < 900.0 {
                pick(&mut h, Role::Button, "Edit pad");
            }
            save(&mut h, "soundboard-inspector");
            pick(&mut h, Role::Button, "More");
            save(&mut h, "soundboard-inspector-more");
            if scale == 1.0 {
                if size.x < 900.0 {
                    pick(&mut h, Role::Button, "Back to pads");
                }
                let mut w = window_alone(&h, sb_window::EMBEDDED, true);
                let img = w.render().expect("render with wgpu");
                super::design_review_tests::on_canvas(&img)
                    .save(dir.join(format!("soundboard-window-{tag}.png")))
                    .unwrap();
            }
        }
    }
}

/// Makes `n` small sound files in `dir`.
fn sounds(dir: &Path, n: usize) -> Vec<PathBuf> {
    (0..n)
        .map(|i| {
            let p = dir.join(format!("sound_{i:02}.wav"));
            std::fs::write(&p, format!("sound {i}")).unwrap();
            p
        })
        .collect()
}

#[test]
fn try_again_shows_when_the_guard_switched_the_soundboard_off_and_asks_for_it_back() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    assert!(
        h.query_by_role_and_label(Role::Button, "Try again")
            .is_none()
    );
    h.state_mut().soundboard.status.available = false;
    h.state_mut().soundboard.status.reason = Some("clips failed three times".into());
    h.run();
    assert!(has(&h, "Playback is off: clips failed three times"));
    pick(&mut h, Role::Button, "Try again");
    assert!(
        h.state().soundboard.status.available,
        "the service said yes"
    );
    assert!(
        h.query_by_role_and_label(Role::Button, "Try again")
            .is_none()
    );
    assert!(!has(&h, "Playback is off"));
}

#[test]
fn try_again_is_in_the_own_window_too() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Pop out");
    h.state_mut().soundboard.status.available = false;
    h.state_mut().soundboard.status.reason = Some("it failed".into());
    h.run();
    pick(&mut h, Role::Button, "Try again");
    assert!(h.state().soundboard.status.available);
}

#[test]
fn a_pad_whose_file_is_gone_is_marked_and_comes_back_after_try_again() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1920.0, 1080.0));
    let tmp = temp_dir("gone");
    let f = sounds(&tmp.0, 1).remove(0);
    h.state_mut().soundboard_act(SbAction::Import {
        path: f.clone(),
        slot: 1,
    });
    h.run();
    std::fs::remove_file(&f).unwrap();
    pick(&mut h, Role::Button, "Pad 2, Sound 00");
    let why = pad_at(&h, 1).unwrap().unavailable_reason;
    assert!(
        why.is_some_and(|w| w.contains("missing")),
        "the pad says why"
    );
    assert!(has(&h, "Unavailable"), "the pad is marked");
    assert!(
        h.state().soundboard.status.available,
        "a missing file does not switch the soundboard off"
    );
    std::fs::write(&f, b"x").unwrap();
    h.state_mut().soundboard_act(SbAction::Retry);
    h.run();
    assert!(pad_at(&h, 1).unwrap().unavailable_reason.is_none());
}

#[test]
fn closing_the_app_closes_the_own_window_and_lets_the_lease_go() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Pop out");
    assert_eq!(h.state().soundboard.surfaces_sent, (false, true));
    h.input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    h.run();
    assert!(!h.state().soundboard.popout, "the own window is closed");
    assert_eq!(h.state().soundboard.surfaces_sent, (false, false));
    assert!(
        !h.state().soundboard.status.surface_open,
        "the lease is gone"
    );
}

#[test]
fn a_folder_dropped_on_the_board_goes_to_the_service_and_x_of_y_says_what_fit() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("folder");
    let folder = tmp.0.join("effects");
    std::fs::create_dir_all(folder.join("more")).unwrap();
    sounds(&folder, 20);
    std::fs::write(folder.join("readme.txt"), b"x").unwrap();
    drop_on(&mut h, "Empty pad 2", &[folder]);
    assert!(pad_at(&h, 15).is_some(), "the empty pads filled up");
    assert!(has(&h, "15 of 20 added."), "what fit, plainly");
    assert!(has(&h, "5 had no free pad."), "why the rest was left out");
    assert!(has(&h, "Add a bank?"), "and the way on");
    assert!(
        !has(&h, "Couldn't import"),
        "the folder never went to the service as a file"
    );
    pick(&mut h, Role::Button, "Not now");
    assert!(!has(&h, "15 of 20 added."));
    // A folder without sounds says so.
    let empty = tmp.0.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    drop_on(&mut h, "Pad 1, Test Tone", &[empty]);
    assert!(has(&h, "Nothing to add."));
}

#[test]
fn several_files_from_the_browser_fill_the_next_empty_pads() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("several");
    let files = sounds(&tmp.0, 3);
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::Add(4), Some(tmp.0.clone()), &pal);
    let actions = h.state_mut().soundboard.close_browser(files);
    assert_eq!(actions.len(), 3);
    for a in actions {
        h.state_mut().soundboard_act(a);
    }
    h.run();
    for (slot, label) in [(4, "Sound 00"), (5, "Sound 01"), (6, "Sound 02")] {
        assert_eq!(pad_at(&h, slot).map(|p| p.label), Some(label.into()));
    }
    assert!(h.state().soundboard.note.is_none(), "all fit: no note");
}

#[test]
fn the_inspector_shrinks_to_add_sounds_until_a_pad_is_selected() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1920.0, 1080.0));
    let pads = h.get_by_role_and_label(Role::Group, "Pads").rect();
    let add = h.get_by_role_and_label(Role::Group, "Add sounds").rect();
    assert!(
        add.height() < pads.height() / 2.0,
        "short: {add:?} vs {pads:?}"
    );
    h.get_by_role_and_label(Role::Button, "Add files\u{2026}");
    h.get_by_role_and_label(Role::Button, "Add a folder\u{2026}");
    pick(&mut h, Role::Button, "Pad 1, Test Tone");
    let insp = h.get_by_role_and_label(Role::Group, "Inspector").rect();
    assert!(insp.height() > add.height(), "full height with a pad");
    assert!(
        h.query_by_role_and_label(Role::Group, "Add sounds")
            .is_none()
    );
    // Add a folder opens the folder dialog.
    h.state_mut().soundboard.selected = None;
    h.run();
    pick(&mut h, Role::Button, "Add a folder\u{2026}");
    assert_eq!(h.state().soundboard.browsing(), Some(&Browse::Folder));
}

#[test]
fn the_pads_fill_the_height_of_a_tall_window() {
    let fake = FakeSystem::new();
    let h = board(&fake, vec2(1920.0, 1080.0));
    let first = h
        .get_by_role_and_label(Role::Button, "Pad 1, Test Tone")
        .rect();
    let last = h.get_by_role_and_label(Role::Button, "Empty pad 16").rect();
    let pads = h.get_by_role_and_label(Role::Group, "Pads").rect();
    assert!(first.height() > 132.0, "taller than the old cap: {first:?}");
    assert!(
        pads.bottom() - last.bottom() < 40.0,
        "the last row reaches the bottom of the panel"
    );
}

#[test]
fn the_own_window_shows_the_file_browser_it_opens() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Pop out");
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::Add(1), None, &pal);
    h.run_steps(8);
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(4);
    assert!(h.state().soundboard.browsing().is_none());
}

#[cfg(test)]
#[path = "studio_soundboard_library_tests.rs"]
mod library;

#[cfg(test)]
#[path = "studio_soundboard_generate_tests.rs"]
mod generate;
