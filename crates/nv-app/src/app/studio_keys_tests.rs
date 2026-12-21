//! Headless tests of the person's keys (S4, D17.27, D17.29) with egui_kittest and the demo
//! backend: the key editor (opened from Settings) is named for a screen reader and works with the
//! keyboard alone; "Press a key" takes a foot pedal's F13; conflicts are per state; "Reset all"
//! can be undone; the studio's keys come from the keymap; Esc never stops a recording; nothing
//! fires while typing; and the editor draws nothing while it sits still.

use super::ui_tests::{pick, window};
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::keymap::Keys;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::StudioTransportState;
use nv_keys::{Action as KeyAction, Key as K, KeyCombo, KeyStore, Keymap, Preset};
use std::time::Duration;

/// The window with the key editor opened from Settings.
fn editor(fake: &FakeSystem) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.run();
    pick(&mut h, Role::Tab, "Settings");
    pick(&mut h, Role::Button, "Edit keys\u{2026}");
    assert!(h.state().studio.keys.editor.is_open(), "Settings opens it");
    h
}

/// Shows only the actions matching `text`, typed into the search field.
fn search(h: &mut Harness<'static, NorseVoiceApp>, text: &str) {
    h.get_by_role_and_label(Role::TextInput, "Search keys")
        .click();
    h.run();
    h.get_by_role_and_label(Role::TextInput, "Search keys")
        .type_text(text);
    h.run();
}

/// The window on the studio tab.
fn studio(fake: &FakeSystem) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(vec2(1280.0, 720.0));
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h
}

fn press(h: &mut Harness<'static, NorseVoiceApp>, key: Key) {
    h.key_press(key);
    h.run();
}

fn state(h: &Harness<'_, NorseVoiceApp>) -> StudioTransportState {
    h.state().studio.status.state
}

fn has_text(h: &Harness<'_, NorseVoiceApp>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

#[test]
fn the_editor_opens_from_settings_and_its_parts_have_names() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    h.get_by_role_and_label(Role::Group, "Keys");
    h.get_by_role_and_label(Role::TextInput, "Search keys");
    for name in ["Norse Voice", "Like a DAW"] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    for name in [
        "Import keys",
        "Export keys",
        "Reset all",
        "Close",
        "Add key for Start recording",
        "R for Start recording",
    ] {
        h.get_by_role_and_label(Role::Button, name);
    }
    // The app's own keys are shown, not offered for change.
    assert!(
        h.query_by_role_and_label(Role::Button, "Add key for Go to Recording studio tab")
            .is_none()
    );
    // Commands for desktop shortcuts, and the foot pedal hint.
    assert!(has_text(&h, "Global: norse-voice-ctl studio pause"));
    assert!(has_text(
        &h,
        "norse-voice-ctl studio record (asks here first)"
    ));
    assert!(has_text(&h, "Foot pedals that send keys"));
    // Esc closes it.
    press(&mut h, Key::Escape);
    assert!(!h.state().studio.keys.editor.is_open());
}

#[test]
fn press_a_key_then_f13_binds_f13_with_the_keyboard_alone() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "Next line");
    h.get_by_role_and_label(Role::Button, "Add key for Next line")
        .focus();
    h.run();
    press(&mut h, Key::Enter);
    assert!(has_text(&h, "Press a key for \"Next line\". Esc cancels."));
    press(&mut h, Key::F13);
    // The usual keymap gives F13 to soundboard pad 1; the editor says so and offers to move it.
    assert!(has_text(&h, "F13 already means \"Play soundboard pad 1\""));
    h.get_by_role_and_label(Role::Button, "Use it for \"Next line\" instead")
        .focus();
    h.run();
    press(&mut h, Key::Enter);
    let f13 = KeyCombo::plain(K::F13);
    assert!(
        h.state()
            .studio
            .keys
            .map
            .keys_for(KeyAction::PrompterNext)
            .contains(&f13)
    );
    h.get_by_role_and_label(Role::Button, "F13 for Next line");
    assert!(has_text(&h, "F13 now means \"Next line\"."));
    // Esc cancels the next capture and leaves the dialog open.
    h.get_by_role_and_label(Role::Button, "Add key for Next line")
        .click();
    h.run();
    press(&mut h, Key::Escape);
    let e = &h.state().studio.keys.editor;
    assert!(e.capture.is_none() && e.is_open());
}

#[test]
fn space_for_pause_or_resume_clashes_only_with_recording_with_prompter() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "Pause or resume");
    pick(&mut h, Role::Button, "Add key for Pause or resume");
    press(&mut h, Key::Space);
    let clash = h.state().studio.keys.editor.clash.clone().expect("a clash");
    let states: Vec<_> = clash
        .conflicts
        .iter()
        .map(|c| c.overlapping_states)
        .collect();
    assert_eq!(states, vec![nv_keys::StateSet::RECORDING_WITH_PROMPTER]);
    assert!(has_text(
        &h,
        "Space already means \"Next line\" in Recording with prompter."
    ));
    assert!(!has_text(&h, "Not recording."), "Space still plays there");
    pick(
        &mut h,
        Role::Button,
        "Use it for \"Pause or resume\" instead",
    );
    let map = &h.state().studio.keys.map;
    let space = KeyCombo::plain(K::Space);
    assert!(
        map.keys_for(KeyAction::TransportPauseResume)
            .contains(&space)
    );
    assert!(!map.keys_for(KeyAction::PrompterNext).contains(&space));
    assert!(map.all_collisions().is_empty());
}

#[test]
fn a_reserved_key_is_refused_with_the_reason() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "Add marker");
    pick(&mut h, Role::Button, "Add key for Add marker");
    press(&mut h, Key::F6);
    assert!(has_text(&h, "F6 is kept free for moving focus"));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run();
    assert!(has_text(&h, "Ctrl+1 to Ctrl+6 switch tabs."));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num5);
    h.run();
    assert!(has_text(&h, "Ctrl+1 to Ctrl+6 switch tabs."));
    assert_eq!(h.state().tab, Tab::Settings, "the tab did not change");
    assert_eq!(h.state().studio.keys.map, Keymap::default());
}

#[test]
fn reset_all_can_be_undone_and_the_keymap_can_be_switched() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "Next line");
    pick(&mut h, Role::Button, "Add key for Next line");
    press(&mut h, Key::F25);
    let mine = h.state().studio.keys.map.clone();
    assert!(mine.is_modified());
    pick(&mut h, Role::Button, "Reset all");
    assert_eq!(h.state().studio.keys.map, Keymap::default());
    assert!(has_text(&h, "Keys reset."));
    pick(&mut h, Role::Button, "Undo");
    assert_eq!(h.state().studio.keys.map, mine);
    pick(&mut h, Role::RadioButton, "Like a DAW");
    assert_eq!(h.state().studio.keys.map.base(), Preset::LikeADaw);
    pick(&mut h, Role::Button, "Undo");
    assert_eq!(h.state().studio.keys.map, mine);
}

#[test]
fn the_studio_keys_come_from_the_keymap() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake);
    // The default R records; take it away and give F25 the job instead.
    let mut map = Keymap::default();
    assert!(map.remove_key(KeyAction::TransportRecord, KeyCombo::plain(K::R)));
    map.add_key(KeyAction::TransportRecord, KeyCombo::plain(K::F25))
        .unwrap();
    h.state_mut().studio.keys.map = map;
    press(&mut h, Key::R);
    assert!(!h.state().studio.is_live(), "R means nothing now");
    press(&mut h, Key::F25);
    assert_eq!(state(&h), StudioTransportState::Recording, "F25 records");
    // Norse Voice: M marks, Space pauses with the prompter hidden, P resumes, S stops.
    let markers = |h: &Harness<'_, NorseVoiceApp>| {
        h.state()
            .studio
            .take
            .as_ref()
            .map_or(0, |t| t.markers.len())
    };
    let before = markers(&h);
    press(&mut h, Key::M);
    assert_eq!(markers(&h), before + 1, "M adds a marker");
    press(&mut h, Key::Space);
    assert_eq!(state(&h), StudioTransportState::Paused);
    press(&mut h, Key::P);
    assert_eq!(state(&h), StudioTransportState::Recording);
    press(&mut h, Key::S);
    assert_ne!(state(&h), StudioTransportState::Recording);
}

#[test]
fn esc_never_stops_a_recording_even_when_the_file_says_so() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake);
    press(&mut h, Key::R);
    assert_eq!(state(&h), StudioTransportState::Recording);
    // A hand-written keys.toml may put Esc on Stop (nv-keys allows it); the app ignores it.
    let mut map = Keymap::default();
    map.add_key(KeyAction::TransportStop, KeyCombo::plain(K::Escape))
        .unwrap();
    h.state_mut().studio.keys.map = map;
    press(&mut h, Key::Escape);
    assert_eq!(state(&h), StudioTransportState::Recording);
    press(&mut h, Key::P);
    assert_eq!(state(&h), StudioTransportState::Paused);
    press(&mut h, Key::Escape);
    assert_eq!(state(&h), StudioTransportState::Paused, "nor while paused");
}

#[test]
fn typing_in_a_text_field_never_triggers_a_shortcut() {
    struct Typing {
        view: StudioView,
        text: String,
        asked: Vec<StudioAction>,
    }
    let pal = crate::look::Palette::of(&nv_look::Pack::Seidr.tokens());
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .build_ui_state(
            move |ui, s: &mut Typing| {
                if s.asked.is_empty() && s.text.is_empty() {
                    crate::look::apply(ui.ctx(), nv_look::Pack::Seidr);
                }
                ui.add(egui::TextEdit::singleline(&mut s.text).hint_text("Take name"));
                crate::studio::show(ui, &mut s.view, &pal, &mut s.asked);
            },
            Typing {
                view: StudioView::default(),
                text: String::new(),
                asked: Vec::new(),
            },
        );
    h.run();
    h.get_by_role(Role::TextInput).click();
    h.run();
    for key in [Key::R, Key::M, Key::Space] {
        h.key_press(key);
        h.run();
    }
    h.key_press_modifiers(Modifiers::SHIFT, Key::M);
    h.run();
    assert!(
        h.state().asked.is_empty(),
        "no shortcut while typing: {:?}",
        h.state().asked
    );
    // Out of the field, R records.
    h.key_press(Key::Escape);
    h.run();
    h.key_press(Key::R);
    h.run();
    assert!(matches!(
        h.state().asked.as_slice(),
        [StudioAction::Record { .. }]
    ));
}

#[test]
fn the_key_file_is_read_at_start_and_written_on_change() {
    let dir = std::env::temp_dir().join(format!("nv-app-keys-{}", std::process::id()));
    let path = dir.join("norse-voice").join("keys.toml");
    let mut start = Keymap::from_preset(Preset::LikeADaw);
    start
        .add_key(KeyAction::MarkersAdd, KeyCombo::plain(K::F26))
        .unwrap();
    KeyStore::new(&path).save(&start).unwrap();

    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(&fake)
        .start_detached();
    let store = KeyStore::new(&path);
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .build_eframe(move |cc| {
            let backend = DemoBackend::with_guard(guard, DemoSetup::default());
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None).with_keys(Some(store))
        });
    h.run();
    assert_eq!(h.state().studio.keys.map, start, "read once at start");
    pick(&mut h, Role::Tab, "Settings");
    assert!(has_text(&h, "Keymap: Like a DAW (changed)."));
    pick(&mut h, Role::Button, "Edit keys\u{2026}");
    pick(&mut h, Role::Button, "Reset all");
    let saved = Keymap::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved,
        Keymap::from_preset(Preset::LikeADaw),
        "saved at once"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_keys_outlive_a_lost_service() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake);
    let mut map = Keymap::default();
    map.add_key(KeyAction::MarkersAdd, KeyCombo::plain(K::F26))
        .unwrap();
    let mut keys = Keys::default();
    keys.map = map.clone();
    h.state_mut().studio.keys = keys;
    h.state_mut()
        .lost(&BackendError::Lost("the service stopped".into()));
    h.run();
    assert_eq!(h.state().studio.keys.map, map);
}

#[test]
fn the_open_editor_asks_for_no_repaints() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "Next line");
    pick(&mut h, Role::Button, "Add key for Next line");
    if let Err(e) = h.try_run() {
        panic!("the editor keeps asking for repaints: {e}");
    }
    h.step();
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX
    );
}

#[test]
fn snapshots_of_the_key_editor_when_asked() {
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
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        pick(&mut h, Role::Tab, "Settings");
        save(&mut h, "settings-keys");
        // The card may be below the fold in a small window: open the editor directly.
        pick(&mut h, Role::Tab, "Recording studio");
        h.state_mut().studio.keys.editor.open();
        h.run();
        save(&mut h, "keys");
        let keys = &mut h.state_mut().studio.keys;
        keys.editor.search = "pause".into();
        crate::keys_ui::start_capture(keys, KeyAction::TransportPauseResume, None);
        h.run();
        save(&mut h, "keys-press");
        press(&mut h, Key::Space);
        save(&mut h, "keys-clash");
    }
}

#[test]
fn spacebar_in_idle_plays_and_pauses_only_when_no_control_has_focus() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake);
    h.state_mut().studio.timeline.playhead = 48_000 * 10;
    h.run();

    // No widget has focus: Space starts playback.
    assert!(h.ctx.memory(|m| m.focused().is_none()));
    press(&mut h, Key::Space);
    assert!(h.state().studio.is_playing());
    h.run_steps(6);
    let advanced = h.state().studio.timeline.playhead;
    assert!(advanced > 48_000 * 10);

    // Space again pauses playback cleanly at the current playhead.
    press(&mut h, Key::Space);
    assert!(!h.state().studio.is_playing());
    assert!(h.state().studio.is_playback_paused());
    assert!(h.state().studio.timeline.playhead >= advanced);

    // Space again resumes playback.
    press(&mut h, Key::Space);
    assert!(h.state().studio.is_playing());

    // Stop returns playhead to start.
    pick(&mut h, Role::Button, "Stop playing");
    assert_eq!(h.state().studio.timeline.playhead, 48_000 * 10);

    // When Play take itself has focus, Space clicks it via focus activation; then Pause playback
    // can be focused and Space pauses.
    h.get_by_role_and_label(Role::Button, "Play take").focus();
    h.run();
    press(&mut h, Key::Space);
    assert!(h.state().studio.is_playing());
    h.get_by_role_and_label(Role::Button, "Pause playback")
        .focus();
    h.run();
    press(&mut h, Key::Space);
    assert!(!h.state().studio.is_playing());
    assert!(h.state().studio.is_playback_paused());
    pick(&mut h, Role::Button, "Stop playing");

    // When a TextInput in Studio (Search transcript) has focus, Space types instead of playing.
    pick(&mut h, Role::Button, "Transcript");
    h.get_by_role_and_label(Role::TextInput, "Search transcript")
        .click();
    h.run();
    press(&mut h, Key::Space);
    assert!(!h.state().studio.is_playing());
    h.get_by_role_and_label(Role::TextInput, "Search transcript")
        .type_text(" ");
    h.run();
    assert!(!h.state().studio.is_playing());
    assert_eq!(h.state().studio.transcript.search, " ");
    press(&mut h, Key::Escape);

    // When a slider has focus, Space does NOT trigger playback.
    h.get_by_role_and_label(Role::Slider, "Playhead").focus();
    h.run();
    press(&mut h, Key::Space);
    assert!(!h.state().studio.is_playing());

    // When a radio button has focus, Space does NOT trigger playback.
    h.get_by_role_and_label(Role::RadioButton, "Simple").focus();
    h.run();
    press(&mut h, Key::Space);
    assert!(!h.state().studio.is_playing());

    // When a button (Record) has focus, Space belongs to that button (starts recording, not Play).
    h.get_by_role_and_label(Role::Button, "Record").focus();
    h.run();
    press(&mut h, Key::Space);
    assert_eq!(state(&h), StudioTransportState::Recording);
    assert!(!h.state().studio.is_playing());
    pick(&mut h, Role::Button, "Stop recording");
    assert_eq!(state(&h), StudioTransportState::Stopped);
}

#[test]
fn cut_before_and_after_playhead_shortcuts_work_in_studio_and_appear_in_editor() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    search(&mut h, "playhead");
    h.get_by_role_and_label(Role::Button, "Ctrl+[ for Cut before playhead");
    h.get_by_role_and_label(Role::Button, "Ctrl+] for Cut after playhead");
    press(&mut h, Key::Escape);

    pick(&mut h, Role::Tab, "Recording studio");
    let cuts_before = h.state().studio.take.as_ref().unwrap().edits.cuts.len();
    h.state_mut().studio.timeline.playhead = 48_000 * 2;
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::OpenBracket);
    h.run();
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.cuts.len(),
        cuts_before + 1
    );
}

#[test]
fn numpad_pads_is_a_keymap_choice_and_the_keys_tab_explains_pads_without_a_key() {
    let fake = FakeSystem::new();
    let mut h = editor(&fake);
    // The default keys: F13 to F24 on pads 1 to 12, and pads 13 to 16 have none.
    search(&mut h, "Play soundboard pad 13");
    assert!(has_text(&h, "Pads 13 to 16 have no key."));
    assert!(has_text(&h, "Numpad pads"));
    // The tip is about the Soundboard keys, so other searches do not show it.
    search(&mut h, "Add marker");
    assert!(!has_text(&h, "Pads 13 to 16 have no key."));
    pick(&mut h, Role::RadioButton, "Numpad pads");
    let map = &h.state().studio.keys.map;
    assert_eq!(map.base(), Preset::NumpadPads);
    assert_eq!(
        map.keys_for(KeyAction::SoundboardSlot1),
        [KeyCombo::plain(K::Num1)]
    );
    assert_eq!(
        map.keys_for(KeyAction::SoundboardSlot10),
        [KeyCombo::plain(K::Num0)]
    );
    pick(&mut h, Role::Button, "Undo");
    assert_eq!(h.state().studio.keys.map, Keymap::default());
}
