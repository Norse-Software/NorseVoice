//! Headless tests of the Live tab's drawing (egui_kittest, nothing on any screen): what each
//! control asks for, how the tiles behave from the pointer and the keyboard, what is said about
//! Disguise and PodMic USB, how an effect that is off but remembered and one that failed look,
//! how often a drag goes out, and what the Norse Voice Mix section shows.

use super::*;
use crate::backend::Backend;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use nv_ipc::{Request, VoiceFxFault};
use nv_look::Pack;

const POD: &str = "sim-podmic-usb";
const TX1: &str = "sim-wireless-micro/tx1";

/// What the harness draws and what the tab asked for.
struct S {
    view: LiveView,
    mix: VoiceMixStatus,
    up: bool,
    out: Vec<LiveAction>,
}

/// The tab with two microphones and the effects the service has (the demo gives the same list).
fn view(a: Availability) -> LiveView {
    let mut v = LiveView::new(a);
    let mut demo = DemoBackend::new(DemoSetup::default()).with_voice_fx();
    for req in [
        Request::VoiceFxStatus { channel: None },
        Request::VoiceFxList,
    ] {
        v.fx.on_answer(demo.call(req).unwrap(), None);
    }
    v.fx.availability = a;
    v.fx.status.channels.truncate(2);
    v.fx.name_channels(|id| (id == "sim-wireless-micro").then(|| "Wireless Micro".into()));
    v
}

/// The effect `id` on channel `i`, as the service would say it.
fn put(v: &mut LiveView, i: usize, id: &str, on: bool) {
    let label =
        v.fx.effects
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.amount_label.clone());
    let c = &mut v.fx.status.channels[i];
    c.effect = Some(id.into());
    c.on = on;
    c.amount_label = label;
    c.latency_ms = if on { 25.0 } else { 0.0 };
    c.monitor_latency_ms = c.latency_ms;
}

fn select(channel: &str, effect: &str) -> FxAction {
    FxAction::Select {
        channel: channel.into(),
        effect: effect.into(),
    }
}

fn harness(view: LiveView, mix: VoiceMixStatus) -> Harness<'static, S> {
    let pal = Palette::of(&Pack::Seidr.tokens());
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 1000.0))
        .build_ui_state(
            move |ui, s: &mut S| {
                crate::icons::install(ui.ctx());
                crate::look_pro::install_fonts(ui.ctx());
                let names = |id: &str| match id {
                    "sim-podmic-usb" => Some("PodMic USB".to_owned()),
                    _ => None,
                };
                let env = Env {
                    mix: &s.mix,
                    service_up: s.up,
                    device_name: &names,
                };
                egui::ScrollArea::vertical().show(ui, |ui| {
                    show(ui, &mut s.view, &pal, env, &mut s.out);
                });
            },
            S {
                view,
                mix,
                up: true,
                out: Vec::new(),
            },
        );
    h.run();
    h
}

fn has(h: &Harness<'_, S>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn click(h: &mut Harness<'_, S>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.get_by_role_and_label(role, label).click();
    h.run();
}

fn fx_out(h: &Harness<'_, S>) -> Vec<FxAction> {
    h.state()
        .out
        .iter()
        .filter_map(|a| match a {
            LiveAction::Fx(f) => Some(f.clone()),
            _ => None,
        })
        .collect()
}

fn chosen(h: &Harness<'_, S>, label: &str) -> bool {
    h.get_by_role_and_label(Role::RadioButton, label)
        .accesskit_node()
        .toggled()
        == Some(egui::accesskit::Toggled::True)
}

#[test]
fn every_channel_has_a_radio_group_with_every_effect_and_off_is_chosen() {
    let h = harness(view(Availability::Demo), VoiceMixStatus::default());
    for label in ["PodMic USB", "Wireless Micro TX1"] {
        h.get_by_role_and_label(Role::RadioGroup, &format!("Voice effect for {label}"));
        let tiles = h.state().view.fx.tiles().to_vec();
        assert_eq!(tiles.len(), 14, "Off, 11 ready-made, 1 saved and Custom");
        for t in tiles {
            assert_eq!(
                chosen(&h, &tile_name(label, &t.name)),
                t.id == OFF,
                "{label}: {t:?}"
            );
        }
    }
}

#[test]
fn a_tile_asks_for_its_effect_and_the_chosen_one_asks_for_nothing() {
    let mut h = harness(view(Availability::Demo), VoiceMixStatus::default());
    click(&mut h, Role::RadioButton, "PodMic USB: Robot");
    click(&mut h, Role::RadioButton, "PodMic USB: Off");
    assert_eq!(
        fx_out(&h),
        [select(POD, "robot")],
        "Off was chosen already: nothing is sent for it"
    );
}

#[test]
fn the_arrows_move_between_tiles_and_space_chooses() {
    let mut h = harness(view(Availability::Demo), VoiceMixStatus::default());
    h.get_by_role_and_label(Role::RadioButton, "Wireless Micro TX1: Off")
        .focus();
    h.run();
    h.key_press(egui::Key::ArrowRight);
    h.run();
    h.run();
    assert!(
        h.get_by_role_and_label(Role::RadioButton, "Wireless Micro TX1: Deeper")
            .is_focused()
    );
    h.key_press(egui::Key::Space);
    h.run();
    assert_eq!(fx_out(&h), [select(TX1, "deeper")]);
}

#[test]
fn an_older_service_is_said_and_the_tiles_do_nothing() {
    let mut h = harness(view(Availability::NotConnected), VoiceMixStatus::default());
    assert!(has(&h, "older than this window"));
    let tile = h.get_by_role_and_label(Role::RadioButton, "PodMic USB: Robot");
    assert!(tile.accesskit_node().is_disabled());
    tile.click();
    h.run();
    assert!(fx_out(&h).is_empty());
    // Norse Voice Mix still works.
    click(&mut h, Role::Switch, voice_mix::SWITCH);
    assert_eq!(h.state().out, [LiveAction::SetVoiceMix(true)]);
}

#[test]
fn all_effects_off_works_only_while_one_is_on() {
    let mut h = harness(view(Availability::Demo), VoiceMixStatus::default());
    assert!(
        h.get_by_role_and_label(Role::Button, "All effects off")
            .accesskit_node()
            .is_disabled()
    );
    put(&mut h.state_mut().view, 1, "echo", true);
    h.run();
    click(&mut h, Role::Button, "All effects off");
    assert_eq!(fx_out(&h), [FxAction::AllOff]);
}

#[test]
fn disguise_is_honest_and_podmic_says_the_effect_is_its_one_software_step() {
    let mut v = view(Availability::Demo);
    put(&mut v, 0, "disguise", true);
    let mut h = harness(v, VoiceMixStatus::default());
    assert!(has(&h, "not a privacy tool"));
    assert!(has(&h, "one software step Voice adds"));
    assert!(
        has(&h, "plays your normal voice"),
        "PodMic's own monitoring"
    );
    assert!(has(&h, "Disguise, adds 25 ms"));
    assert!(has(&h, LISTEN));
    click(&mut h, Role::Button, "Open the microphone test");
    assert_eq!(h.state().out, [LiveAction::OpenMonitoring]);
}

#[test]
fn the_amount_goes_out_from_the_keyboard_and_custom_points_to_its_editor() {
    let mut v = view(Availability::Demo);
    put(&mut v, 0, "robot", true);
    let mut h = harness(v, VoiceMixStatus::default());
    h.get_by_role_and_label(Role::Slider, "Tone for PodMic USB")
        .focus();
    h.run();
    h.key_press(egui::Key::ArrowRight);
    h.run();
    assert_eq!(
        fx_out(&h),
        [FxAction::Amount {
            channel: POD.into(),
            amount: 51.0,
        }]
    );
    // Nothing chosen: no slider that does nothing.
    assert_eq!(h.query_all_by_role(Role::Slider).count(), 1);
    put(&mut h.state_mut().view, 1, CUSTOM, true);
    h.run();
    click(&mut h, Role::Button, "Edit custom effect");
    assert!(h.state().view.custom_open);
    assert_eq!(
        h.state().view.custom_target().unwrap().channel,
        "sim-wireless-micro/tx1"
    );
}

#[test]
fn the_custom_editor_shows_the_services_values_and_saves_loads_and_deletes_by_name() {
    let mut h = harness(view(Availability::Ready), VoiceMixStatus::default());
    assert!(has(&h, "Save it under a name"), "closed: one line");
    click(&mut h, Role::Button, "Edit");
    assert!(h.state().view.custom_open);
    assert!(has(&h, "gives PodMic USB a Custom effect"));
    assert!(has(&h, "stays off until you turn it on"));
    let params = h.state().view.fx.params.clone();
    assert_eq!(params.len(), 24, "every value the engine has");
    for p in &params {
        h.get_by_label(&format!("{} for PodMic USB", p.label));
        assert!(fx::param_about(&p.key).is_some(), "{} has a tooltip", p.id);
    }
    for group in ["PITCH", "CHARACTER", "TONE", "SPACE", "OUTPUT"] {
        assert!(has(&h, group), "{group}");
    }
    h.get_by_label("Pitch for PodMic USB").focus();
    h.run();
    h.key_press(egui::Key::ArrowUp);
    h.run();
    assert_eq!(
        fx_out(&h),
        [FxAction::Param {
            channel: POD.into(),
            param: "voice-fx.pitch".into(),
            value: 0.5,
        }],
        "the service's step"
    );
    h.state_mut().out.clear();
    // The other channel, from the channel choice.
    click(&mut h, Role::RadioButton, "Wireless Micro TX1");
    assert_eq!(h.state().view.custom_target().unwrap().channel, TX1);
    let save = |name: &str, replace| FxAction::Save {
        channel: TX1.into(),
        name: name.into(),
        replace,
    };
    let name = |h: &mut Harness<'_, S>, text: &str| {
        h.state_mut().view.save_name = text.into();
        h.run();
        click(h, Role::Button, "Save");
    };
    name(&mut h, "Night caller");
    assert_eq!(fx_out(&h), [save("Night caller", false)]);
    h.state_mut().out.clear();
    // A name that is taken is asked about; a tile's name is not possible.
    name(&mut h, "announcer");
    assert!(has(&h, "is saved already") && fx_out(&h).is_empty());
    click(&mut h, Role::Button, "Replace it");
    assert_eq!(fx_out(&h), [save("announcer", true)]);
    h.state_mut().out.clear();
    name(&mut h, "Robot");
    assert!(has(&h, "is a ready-made effect") && fx_out(&h).is_empty());
    // The saved one: Load puts it on, Delete asks first.
    h.get_by_label("Saved custom effects");
    click(&mut h, Role::Button, "Load");
    assert_eq!(fx_out(&h), [select(TX1, "announcer")]);
    h.state_mut().out.clear();
    click(&mut h, Role::Button, "Delete");
    assert!(has(&h, "cannot be brought back") && fx_out(&h).is_empty());
    click(&mut h, Role::Button, "Cancel");
    click(&mut h, Role::Button, "Delete");
    click(&mut h, Role::Button, "Delete it");
    assert_eq!(
        fx_out(&h),
        [FxAction::Delete {
            id: "announcer".into()
        }]
    );
    click(&mut h, Role::Button, "Close editor");
    assert!(!h.state().view.custom_open);
}

#[test]
fn an_effect_that_is_remembered_but_off_turns_on_with_one_click() {
    let mut v = view(Availability::Ready);
    put(&mut v, 0, "robot", false);
    let mut h = harness(v, VoiceMixStatus::default());
    assert!(has(&h, "Off, Robot is remembered"));
    assert!(chosen(&h, "PodMic USB: Off") && !chosen(&h, "PodMic USB: Robot"));
    // Its slider works while it is off, and does not turn it on.
    h.get_by_role_and_label(Role::Slider, "Tone for PodMic USB")
        .focus();
    h.run();
    h.key_press(egui::Key::ArrowRight);
    h.run();
    click(&mut h, Role::RadioButton, "PodMic USB: Robot");
    assert_eq!(
        fx_out(&h),
        [
            FxAction::Amount {
                channel: POD.into(),
                amount: 51.0
            },
            select(POD, "robot")
        ]
    );
}

fn failed(muted: bool) -> VoiceFxFault {
    VoiceFxFault {
        reason: "a value was not a number".into(),
        muted,
        message: "Voice effect stopped. Your channel is muted.".into(),
    }
}

#[test]
fn a_failed_effect_says_the_channel_is_muted_and_offers_the_ways_out() {
    let mut v = view(Availability::Ready);
    put(&mut v, 0, "robot", false);
    v.fx.status.channels[0].fault = Some(failed(true));
    v.custom_open = true;
    let mut h = harness(v, VoiceMixStatus::default());
    h.get_by_label("Muted");
    assert!(has(&h, "Your channel is muted."), "the service's words");
    // Nothing is chosen, so Off takes a click too.
    assert!(!chosen(&h, "PodMic USB: Off") && !chosen(&h, "PodMic USB: Robot"));
    click(&mut h, Role::Button, "Try again");
    click(&mut h, Role::Button, "Use my normal voice");
    click(&mut h, Role::RadioButton, "PodMic USB: Off");
    click(&mut h, Role::RadioButton, "PodMic USB: Robot");
    click(&mut h, Role::Button, "All effects off");
    assert_eq!(
        fx_out(&h),
        [
            FxAction::TryAgain {
                channel: POD.into()
            },
            select(POD, OFF),
            select(POD, OFF),
            select(POD, "robot"),
            FxAction::AllOff,
        ]
    );
    // Any other change would unmute the normal voice: the slider and the editor wait.
    let disabled =
        |h: &Harness<'_, S>, label: &str| h.get_by_label(label).accesskit_node().is_disabled();
    assert!(disabled(&h, "Tone for PodMic USB"));
    assert!(has(&h, "is muted because its voice effect stopped"));
    h.state_mut().out.clear();
    h.get_by_label("Pitch for PodMic USB").focus();
    h.run();
    h.key_press(egui::Key::ArrowUp);
    h.run();
    assert!(fx_out(&h).is_empty());
    click(&mut h, Role::Button, "If an effect fails…");
    assert_eq!(h.state().out, [LiveAction::OpenSettings]);
    // With "Play my normal voice" the channel is not muted.
    h.state_mut().view.fx.status.channels[0].fault = Some(failed(false));
    h.run();
    h.get_by_label("Stopped");
    h.get_by_role_and_label(Role::Button, "Dismiss");
}

#[test]
fn switched_off_after_repeated_failures_only_off_and_allowing_them_again_work() {
    let mut v = view(Availability::Ready);
    v.fx.status.available = false;
    v.fx.status.reason = Some("they failed three times.".into());
    put(&mut v, 0, "robot", true);
    let mut h = harness(v, VoiceMixStatus::default());
    assert!(has(&h, "The last one: they failed three times."));
    let off = |label: &str| {
        h.get_by_role_and_label(Role::RadioButton, label)
            .accesskit_node()
            .is_disabled()
    };
    assert!(off("PodMic USB: Giant") && !off("PodMic USB: Off"));
    click(&mut h, Role::RadioButton, "PodMic USB: Off");
    click(&mut h, Role::Button, "Allow voice effects again");
    assert_eq!(fx_out(&h), [select(POD, OFF), FxAction::Retry]);
}

fn amounts(out: &[LiveAction]) -> Vec<f32> {
    out.iter()
        .filter_map(|a| match a {
            LiveAction::Fx(FxAction::Amount { amount, .. }) => Some(*amount),
            _ => None,
        })
        .collect()
}

#[test]
fn a_drag_sends_about_ten_values_a_second_and_always_the_last() {
    let mut v = view(Availability::Ready);
    let mut out = Vec::new();
    for ms in 0..=1000 {
        let t = f64::from(ms) / 1000.0;
        v.turn(POD, Knob::Amount, ms as f32 / 10.0, t, &mut out);
    }
    let sent = amounts(&out);
    assert!((10..=11).contains(&sent.len()), "{sent:?}");
    assert_eq!(v.shown(POD, &Knob::Amount, 7.0), 100.0, "shown at once");
    assert_eq!(v.shown(TX1, &Knob::Amount, 7.0), 7.0, "only there");
    v.turn(POD, Knob::Amount, 50.0, 1.5, &mut out);
    v.turn(POD, Knob::Amount, 42.0, 1.51, &mut out);
    let wait = v.wait(1.51).expect("held back");
    assert!(wait > 0.0 && wait <= DRAG_INTERVAL);
    assert_eq!(
        v.release(),
        Some(FxAction::Amount {
            channel: POD.into(),
            amount: 42.0
        })
    );
    assert_eq!(v.release(), None, "sent once");
    assert_eq!(v.wait(9.0), None, "nothing waits: no repaint");
    // Another knob: what was held back for the first goes out before it.
    out.clear();
    v.turn(POD, Knob::Amount, 1.0, 2.0, &mut out);
    v.turn(POD, Knob::Amount, 2.0, 2.01, &mut out);
    let pitch = Knob::Param("voice-fx.pitch".into());
    v.turn(POD, pitch, 3.0, 2.02, &mut out);
    assert_eq!(amounts(&out), [1.0, 2.0]);
    assert_eq!(out.len(), 3);
}

#[test]
fn dragging_the_slider_with_the_pointer_is_throttled_and_ends_on_the_last_value() {
    let mut v = view(Availability::Ready);
    put(&mut v, 0, "robot", true);
    let mut h = harness(v, VoiceMixStatus::default());
    let r = h
        .get_by_role_and_label(Role::Slider, "Tone for PodMic USB")
        .rect();
    let at = |f: f32| pos2(r.left() + 8.0 + f * (r.width() - 16.0), r.center().y);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(at(0.5)));
    h.event(button(at(0.5), true));
    h.step();
    let from = h.ctx.input(|i| i.time);
    for i in 0..=60 {
        h.event(egui::Event::PointerMoved(at(0.2 + 0.01 * i as f32)));
        h.step();
    }
    let secs = h.ctx.input(|i| i.time) - from;
    let during = amounts(&h.state().out).len();
    assert!(
        during as f64 <= secs / DRAG_INTERVAL + 2.0 && during >= 2,
        "{during} values in {secs} s"
    );
    h.event(button(at(0.8), false));
    h.step();
    h.run();
    let sent = amounts(&h.state().out);
    assert_eq!(sent.last(), Some(&80.0), "{sent:?}");
    assert!(sent.len() <= during + 1);
    assert!(h.state().view.drag.is_none());
    assert_eq!(
        h.state().view.fx.channels()[0].amount,
        50.0,
        "what the service said stands until it answers"
    );
}

#[test]
fn the_settings_card_has_the_two_choices_and_follows_the_service() {
    let pal = Palette::of(&Pack::Seidr.tokens());
    let mut h = Harness::builder()
        .with_size(vec2(700.0, 400.0))
        .build_ui_state(
            move |ui, s: &mut (LiveFxModel, Vec<LiveAction>)| {
                settings_card(ui, &pal, &s.0, &mut s.1);
            },
            (view(Availability::Ready).fx, Vec::new()),
        );
    h.run();
    h.get_by_role_and_label(Role::RadioButton, "Play my normal voice")
        .click();
    h.run();
    h.get_by_role_and_label(Role::CheckBox, ASSISTANT_LIVE)
        .click();
    h.run();
    assert_eq!(
        h.state().1,
        [
            LiveAction::Fx(FxAction::OnFault(nv_ipc::VoiceFxOnFault::PlainVoice)),
            LiveAction::Fx(FxAction::AssistantLive(true)),
        ]
    );
    h.state_mut().0.status.allow_assistant_live = true;
    h.run();
    let on = h
        .get_by_role_and_label(Role::CheckBox, ASSISTANT_LIVE)
        .accesskit_node()
        .toggled();
    assert_eq!(on, Some(egui::accesskit::Toggled::True));
}

#[test]
fn the_mix_section_shows_its_state_members_and_counters_only_when_not_zero() {
    let off = harness(view(Availability::Demo), VoiceMixStatus::default());
    assert!(has(&off, HOLDS));
    assert!(has(&off, voice_mix::IN_USE), "the microphone stays in use");
    assert!(!has(&off, "ran dry") && !has(&off, "dropped"));
    let on = VoiceMixStatus {
        on: true,
        active: true,
        node: Some(nv_ipc::VOICE_MIX_NODE.into()),
        devices: vec!["sim-podmic-usb".into(), "pw:other".into()],
        underruns: 2,
        ..VoiceMixStatus::default()
    };
    assert_eq!(mix_badge(&on), ("On", Tone::Success));
    let h = harness(view(Availability::Demo), on);
    assert!(has(
        &h,
        "choose it as the microphone in OBS, Discord or Audacity"
    ));
    assert_eq!(
        h.query_all_by_label_contains("in OBS, Discord or Audacity")
            .count(),
        1,
        "where to choose it is said once"
    );
    assert!(has(&h, DEFAULT_KEPT));
    assert!(has(&h, "In it: PodMic USB, pw:other."));
    assert!(has(&h, "ran dry 2 times"));
    assert!(!has(&h, "frames were dropped"), "zero is not shown");
    let broken = VoiceMixStatus {
        on: true,
        error: Some("Norse Voice Mix is not available: the audio engine is off.".into()),
        ..VoiceMixStatus::default()
    };
    assert_eq!(mix_badge(&broken).0, "Problem");
    assert_eq!(mix_badge(&VoiceMixStatus::default()).0, "Off");
}

/// Tab goes through a microphone's tiles in one step: to the chosen one, then the slider.
#[test]
fn a_group_of_tiles_is_one_stop_for_tab() {
    let mut v = view(Availability::Ready);
    put(&mut v, 0, "robot", true);
    let mut h = harness(v, VoiceMixStatus::default());
    let focused =
        |h: &Harness<'_, S>, role, label: &str| h.get_by_role_and_label(role, label).is_focused();
    h.get_by_role_and_label(Role::Button, "All effects off")
        .focus();
    h.run();
    h.key_press(egui::Key::Tab);
    h.run();
    assert!(focused(&h, Role::RadioButton, "PodMic USB: Robot"));
    h.key_press(egui::Key::ArrowLeft);
    h.run();
    assert!(focused(&h, Role::RadioButton, "PodMic USB: Tiny"));
    h.key_press(egui::Key::Tab);
    h.run();
    assert!(focused(&h, Role::Slider, "Tone for PodMic USB"));
    h.key_press(egui::Key::Tab);
    h.run();
    assert!(focused(&h, Role::RadioButton, "Wireless Micro TX1: Off"));
}

#[test]
fn a_saved_effect_has_its_own_tile_and_custom_opens_its_values() {
    let mut h = harness(view(Availability::Ready), VoiceMixStatus::default());
    click(&mut h, Role::RadioButton, "PodMic USB: Announcer");
    assert_eq!(fx_out(&h), [select(POD, "announcer")]);
    h.state_mut().out.clear();
    put(&mut h.state_mut().view, 0, CUSTOM, true);
    h.state_mut().view.fx.status.channels[0].custom = Some("announcer".into());
    h.run();
    assert!(chosen(&h, "PodMic USB: Announcer") && !chosen(&h, "PodMic USB: Custom"));
    click(&mut h, Role::RadioButton, "PodMic USB: Custom");
    assert!(
        fx_out(&h).is_empty(),
        "its values are custom values already"
    );
    assert!(h.state().view.custom_open);
    // Deleted meanwhile: the values stay, as Custom.
    h.state_mut().view.fx.status.channels[0].custom = Some("gone".into());
    h.run();
    assert!(chosen(&h, "PodMic USB: Custom"));
}

#[test]
fn opening_the_custom_editor_brings_it_into_view() {
    let mut v = view(Availability::Ready);
    put(&mut v, 0, CUSTOM, true);
    let mut h = harness(v, VoiceMixStatus::default());
    h.set_size(vec2(640.0, 440.0));
    h.run();
    click(&mut h, Role::Button, "Edit custom effect");
    let top = h
        .get_by_role_and_label(Role::Button, "Close editor")
        .rect()
        .top();
    assert!((0.0..200.0).contains(&top), "in the window: {top}");
    // Nothing in it is wider than the page.
    let delete = h.get_by_role_and_label(Role::Button, "Delete").rect();
    let card = h.get_by_role_and_label(Role::Group, "Custom effect").rect();
    let page = h.get_by_role_and_label(Role::Group, "Voice effects").rect();
    assert!(card.right() <= page.right() + 0.5, "{card:?} in {page:?}");
    assert!(delete.right() <= card.right(), "{delete:?} in {card:?}");
}

#[test]
fn the_state_line_says_off_what_is_remembered_or_the_services_delay() {
    let mut v = view(Availability::Ready);
    let line = |v: &LiveView| {
        let c = &v.fx.channels()[0];
        state_line(c, v.fx.name_of(c).as_deref())
    };
    assert_eq!(line(&v), "Off");
    put(&mut v, 0, "giant", true);
    assert_eq!(line(&v), "Giant, adds 25 ms");
    v.fx.status.channels[0].monitor_latency_ms = 27.4;
    assert_eq!(
        line(&v),
        "Giant, adds 25 ms (27 ms when you listen to yourself)"
    );
    put(&mut v, 0, "giant", false);
    assert_eq!(line(&v), "Off, Giant is remembered");
}

#[test]
fn losing_the_service_forgets_its_words_and_keeps_what_is_open() {
    let mut v = view(Availability::Ready);
    v.custom_open = true;
    v.save_name = "Low".into();
    v.forget();
    assert!(!v.fx.enabled() && v.fx.channels().is_empty());
    assert!(v.custom_open && v.save_name == "Low");
}
