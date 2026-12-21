//! Headless tests of the "Voice effect" pad (VX8, egui_kittest, the demo backend): a Toggle pad
//! switches its effect on and off and shows it, also when the effect was switched on elsewhere; a
//! Hold pad puts back what it found when the pointer is let go, when the window loses the
//! keyboard and with Stop all; the editor offers the effect, amount, channel and mode from the
//! service; the pad makes no sound.

use super::studio_soundboard_tests::{board_fx as board, has, pad_at, pick, playing};
use super::*;
use crate::soundboard::SbAction;
use crate::soundboard::state::FxChange;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{SoundboardPlayMode as Mode, SoundboardVoiceFx, StudioCaller};
use std::path::PathBuf;

/// A board with a voice effect pad in `slot` (0-based) and the effect list read.
fn with_fx(slot: u8, effect: &str, mode: Mode) -> Harness<'static, NorseVoiceApp> {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    h.state_mut().soundboard_act(SbAction::FxRefresh);
    add(&mut h, slot, effect, mode);
    h
}

fn add(h: &mut Harness<'static, NorseVoiceApp>, slot: u8, effect: &str, mode: Mode) {
    h.state_mut().soundboard_act(SbAction::VoiceFx(FxChange {
        pad_id: None,
        slot: Some(slot),
        label: Some(effect.to_owned()),
        mode,
        voice_fx: SoundboardVoiceFx {
            effect: effect.to_owned(),
            amount: 50.0,
            channel: None,
        },
    }));
    h.run();
}

/// What the demo's one microphone channel does now: (on, effect).
fn mic(h: &mut Harness<'static, NorseVoiceApp>) -> (bool, Option<String>) {
    let r = h
        .state_mut()
        .backend
        .call(Request::VoiceFxStatus { channel: None })
        .unwrap();
    match r {
        Response::VoiceFx { status, .. } => {
            let c = &status.channels[0];
            (c.on, c.effect.clone())
        }
        other => panic!("{other:?}"),
    }
}

fn set_mic(h: &mut Harness<'static, NorseVoiceApp>, effect: &str, on: bool) {
    h.state_mut()
        .backend
        .call(Request::VoiceFxSet {
            channel: None,
            effect: Some(effect.to_owned()),
            amount: None,
            params: Default::default(),
            on: Some(on),
            by: StudioCaller::User,
        })
        .unwrap();
    h.state_mut().soundboard_refresh();
    h.run();
}

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

const PAD: &str = "Pad 2, robot";

fn toggled(h: &Harness<'_, NorseVoiceApp>, name: &str) -> Option<egui::accesskit::Toggled> {
    h.get_by_role_and_label(Role::Button, name)
        .accesskit_node()
        .toggled()
}

#[test]
fn a_toggle_pad_switches_the_effect_on_and_off_and_shows_it_without_a_sound() {
    let mut h = with_fx(1, "robot", Mode::Toggle);
    assert_eq!(pad_at(&h, 1).unwrap().voice_fx.unwrap().effect, "robot");
    assert_eq!(mic(&mut h), (false, None));
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::False));
    pick(&mut h, Role::Button, PAD);
    assert_eq!(mic(&mut h), (true, Some("robot".into())), "press = on");
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::True));
    assert_eq!(playing(&h), vec![pad_at(&h, 1).unwrap().id]);
    pick(&mut h, Role::Button, PAD);
    assert!(!mic(&mut h).0, "press again = off");
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::False));
    assert!(playing(&h).is_empty(), "off again");
}

#[test]
fn a_pad_shows_an_effect_that_was_switched_on_from_somewhere_else() {
    let mut h = with_fx(1, "robot", Mode::Toggle);
    set_mic(&mut h, "robot", true);
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::True));
    assert!(pad_at(&h, 1).unwrap().playing);
    // Another effect on the same channel: this pad is not on.
    set_mic(&mut h, "giant", true);
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::False));
    set_mic(&mut h, "robot", false);
    assert_eq!(toggled(&h, PAD), Some(egui::accesskit::Toggled::False));
}

#[test]
fn a_hold_pad_is_on_while_the_pointer_is_down_and_puts_things_back_on_release() {
    let mut h = with_fx(1, "robot", Mode::Hold);
    // The person had another effect on before.
    set_mic(&mut h, "giant", true);
    let at = h.get_by_role_and_label(Role::Button, PAD).rect().center();
    h.hover_at(at);
    h.run();
    h.event(button(at, true));
    h.run();
    assert_eq!(mic(&mut h), (true, Some("robot".into())), "on while held");
    assert!(h.state().soundboard.held.is_some());
    h.event(button(at, false));
    h.run();
    assert!(h.state().soundboard.held.is_none());
    assert_eq!(
        mic(&mut h),
        (true, Some("giant".into())),
        "back to what was there"
    );
}

#[test]
fn a_hold_pad_that_found_nothing_on_switches_off_again() {
    let mut h = with_fx(1, "robot", Mode::Hold);
    let at = h.get_by_role_and_label(Role::Button, PAD).rect().center();
    h.hover_at(at);
    h.run();
    h.event(button(at, true));
    h.run();
    assert!(mic(&mut h).0);
    h.event(button(at, false));
    h.run();
    assert!(!mic(&mut h).0);
}

#[test]
fn a_hold_pad_is_let_go_when_the_window_loses_the_keyboard() {
    let mut h = with_fx(1, "robot", Mode::Hold);
    let at = h.get_by_role_and_label(Role::Button, PAD).rect().center();
    h.hover_at(at);
    h.run();
    h.event(button(at, true));
    h.run();
    assert!(mic(&mut h).0, "held");
    // The button-up goes to another window: this one never sees it.
    h.input_mut().focused = false;
    h.event(egui::Event::WindowFocused(false));
    h.run();
    h.run();
    assert!(h.state().soundboard.held.is_none(), "the hold is dropped");
    assert!(!mic(&mut h).0, "and the effect is not stuck on");
}

#[test]
fn stop_all_puts_a_held_effect_back_but_leaves_a_toggled_one() {
    let mut h = with_fx(1, "robot", Mode::Toggle);
    add(&mut h, 2, "giant", Mode::Hold);
    pick(&mut h, Role::Button, PAD);
    assert!(mic(&mut h).0);
    h.state_mut().soundboard_act(SbAction::StopAll);
    h.run();
    assert_eq!(mic(&mut h), (true, Some("robot".into())), "toggle stays");
    assert_eq!(
        playing(&h),
        vec![pad_at(&h, 1).unwrap().id],
        "only the toggled pad is on"
    );
}

#[test]
fn a_right_click_on_a_voice_effect_pad_does_not_play_anything() {
    let mut h = with_fx(1, "robot", Mode::Toggle);
    h.get_by_role_and_label(Role::Button, PAD).click_secondary();
    h.run();
    assert_eq!(mic(&mut h), (false, None));
}

#[test]
fn the_editor_adds_a_voice_effect_pad_and_changes_effect_amount_channel_and_mode() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 900.0));
    pick(&mut h, Role::Button, "Empty pad 5");
    pick(&mut h, Role::Button, "Add voice effect");
    let p = pad_at(&h, 4).expect("a pad on slot 5");
    let fx = p.voice_fx.expect("a voice effect pad");
    assert_eq!(p.mode, Mode::Toggle);
    assert_eq!(fx.channel, None);
    assert!(!fx.effect.is_empty());
    for name in ["Voice effect", "Voice effect channel"] {
        h.get_by_role_and_label(Role::ComboBox, name);
    }
    h.get_by_role_and_label(Role::RadioGroup, "Voice effect mode");
    assert!(has(&h, "Makes no sound"), "the kind is named");
    // Mode.
    pick(&mut h, Role::RadioButton, "Hold");
    assert_eq!(pad_at(&h, 4).unwrap().mode, Mode::Hold);
    // Channel: one microphone from the service.
    let first = match h
        .state_mut()
        .backend
        .call(Request::VoiceFxStatus { channel: None })
    {
        Ok(Response::VoiceFx { status, .. }) => status.channels[0].clone(),
        other => panic!("{other:?}"),
    };
    let (id, label) = (first.channel, first.label);
    h.get_by_role_and_label(Role::ComboBox, "Voice effect channel")
        .click();
    h.run();
    h.get_by_role_and_label(Role::Button, &label).click();
    h.run();
    assert_eq!(
        pad_at(&h, 4).unwrap().voice_fx.unwrap().channel.as_deref(),
        Some(id.as_str())
    );
    // Effect: names and descriptions come from the service.
    h.get_by_role_and_label(Role::ComboBox, "Voice effect")
        .click();
    h.run();
    h.get_by_role_and_label(Role::Button, "Giant").click();
    h.run();
    assert_eq!(pad_at(&h, 4).unwrap().voice_fx.unwrap().effect, "giant");
    // The sound-only controls are not there.
    for name in ["Preview in headphones", "Replace clip\u{2026}"] {
        assert!(h.query_by_label(name).is_none(), "{name} is hidden");
    }
}

#[test]
fn a_sound_pad_is_unchanged_and_has_no_voice_effect() {
    let fake = FakeSystem::new();
    let h = board(&fake, vec2(1280.0, 720.0));
    assert!(pad_at(&h, 0).unwrap().voice_fx.is_none());
}

#[test]
fn snapshots_of_the_voice_effect_pad_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (name, size) in [("wide", vec2(1280.0, 720.0)), ("small", vec2(640.0, 440.0))] {
        let fake = FakeSystem::new();
        let mut h = board(&fake, size);
        h.state_mut().soundboard_act(SbAction::FxRefresh);
        add(&mut h, 1, "robot", Mode::Toggle);
        add(&mut h, 2, "giant", Mode::Hold);
        add(&mut h, 3, "cave", Mode::Toggle);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, file: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{file}-{name}.png")))
                .unwrap();
        };
        h.state_mut().soundboard.selected = None;
        h.run();
        save(&mut h, "pads-off");
        set_mic(&mut h, "robot", true);
        save(&mut h, "pads-on");
        if size.x < 900.0 {
            pick(&mut h, Role::Button, "Pad 2, robot");
            pick(&mut h, Role::Button, "Edit pad");
        } else {
            h.state_mut().soundboard.selected = Some(1);
            h.run();
        }
        save(&mut h, "editor");
        if size.x >= 900.0 {
            h.state_mut().soundboard.selected = Some(9);
            h.run();
            save(&mut h, "empty-slot");
            h.state_mut().soundboard.selected = None;
            h.run();
            save(&mut h, "add-sounds");
        }
    }
}
