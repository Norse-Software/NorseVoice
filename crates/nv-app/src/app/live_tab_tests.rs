//! Headless tests of the Live tab in the window (egui_kittest, the demo backend; D17.57): it sits
//! between Soundboard and Profiles and opens with Ctrl+6, the studio's Live badge and Settings'
//! pointer open it, the demo's effects work in the window and say nothing is heard, the demo
//! refuses Norse Voice Mix in plain words, the service's answers and events are followed (an
//! effect on, off but remembered, failed and muted, a refusal, a drag, a restart), "Open the microphone test" goes to the studio's test,
//! nothing draws while nothing changes, and (with `NV_SNAPSHOT_DIR`) pictures for a review.

use super::design_review_tests::on_canvas;
use super::ui_tests::{pick, window_fx as window};
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use crate::live::fx::Availability;
use crate::live::tile_name;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{VoiceFxOnFault, VoiceMixStatus};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The window on the Live tab at `size`, opened with Ctrl+6.
fn live(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num6);
    h.run();
    assert_eq!(h.state().tab, Tab::Live, "Ctrl+6 opens the tab");
    h
}

fn has(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn click(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.get_by_role_and_label(role, label).click();
    h.run();
}

fn tab_names(h: &Harness<'_, NorseVoiceApp>) -> Vec<String> {
    h.query_all_by_role(Role::Tab)
        .map(|n| n.accesskit_node().label().unwrap_or_default())
        .filter(|l| {
            [
                "Device",
                "Recording studio",
                "Soundboard",
                "Live",
                "Profiles",
                "Settings",
            ]
            .contains(&l.as_str())
        })
        .collect()
}

#[test]
fn live_sits_between_soundboard_and_profiles_and_has_its_key() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = window(&fake);
        h.set_size(size);
        h.run();
        assert_eq!(
            tab_names(&h),
            [
                "Device",
                "Recording studio",
                "Soundboard",
                "Live",
                "Profiles",
                "Settings"
            ],
            "{size:?}"
        );
        let rects: Vec<Rect> = [
            "Device",
            "Recording studio",
            "Soundboard",
            "Live",
            "Profiles",
            "Settings",
        ]
        .iter()
        .map(|l| h.get_by_role_and_label(Role::Tab, l).rect())
        .collect();
        for w in rects.windows(2) {
            assert!(
                w[0].right() <= w[1].left() + 0.5,
                "{size:?}: one row, in order"
            );
        }
        assert!(
            rects.last().unwrap().right() <= size.x,
            "{size:?}: every tab fits: {rects:?}"
        );
        // Ctrl+4 and Ctrl+5 keep Profiles and Settings (D17.36).
        h.key_press_modifiers(Modifiers::COMMAND, Key::Num4);
        h.run();
        assert_eq!(h.state().tab, Tab::Profiles);
        h.key_press_modifiers(Modifiers::COMMAND, Key::Num6);
        h.run();
        assert_eq!(h.state().tab, Tab::Live);
        pick(&mut h, Role::Tab, "Device");
        pick(&mut h, Role::Tab, "Live");
        assert_eq!(h.state().tab, Tab::Live, "the tab is clickable");
    }
    // The tooltip names the key.
    let mut h = window(&fake);
    let rect = h.get_by_role_and_label(Role::Tab, "Live").rect();
    h.hover_at(rect.center());
    for _ in 0..8 {
        h.step();
    }
    assert!(has(&h, LIVE_KEY));
}

#[test]
fn the_demo_shows_every_microphone_and_its_effects_work_in_the_window() {
    let fake = FakeSystem::new();
    let mut h = live(&fake, vec2(1280.0, 1600.0));
    assert!(h.state().live.loaded, "read as the tab opened");
    assert!(has(&h, "nothing is heard"), "the demo never pretends");
    for label in ["PodMic USB", "Wireless Micro TX1", "Wireless Micro TX2"] {
        h.get_by_role_and_label(Role::RadioGroup, &format!("Voice effect for {label}"));
    }
    click(
        &mut h,
        Role::RadioButton,
        &tile_name("Wireless Micro TX1", "Deeper"),
    );
    let tx1 = h.state().live.fx.channels()[1].clone();
    assert_eq!((tx1.effect.as_deref(), tx1.on), (Some("deeper"), true));
    assert!(has(&h, "Deeper, adds 25 ms"), "every effect adds the same");
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Robot"));
    assert!(has(&h, "Robot, adds 25 ms"));
    assert!(has(&h, "one software step"), "PodMic USB: D17.56");
    click(&mut h, Role::Button, "All effects off");
    assert!(!h.state().live.fx.any_on());
    assert!(has(&h, "Off, Robot is remembered"));
}

/// What the test tells the fake service.
#[derive(Default)]
struct Control {
    /// Every voice effect request, in order.
    log: Vec<Request>,
    /// The effect on this channel fails before the next frame; with the reason the fuse goes too.
    fail: Option<(String, Option<String>)>,
    /// It is older than voice effects.
    old: bool,
    /// The connection breaks before the next frame.
    lose: bool,
}

/// A service with voice effects: the demo's devices and answers, behind `Mode::Service`.
struct FakeService {
    inner: DemoBackend,
    control: Arc<Mutex<Control>>,
}

impl Backend for FakeService {
    fn mode(&self) -> Mode {
        Mode::Service
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn experimental(&self) -> nv_ipc::Experimental {
        // One from before the switch says nothing about it (D17.58).
        nv_ipc::Experimental {
            voice_fx: !self.control.lock().unwrap().old,
        }
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        let mine = matches!(
            req,
            Request::VoiceFxStatus { .. }
                | Request::VoiceFxList
                | Request::VoiceFxSet { .. }
                | Request::VoiceFxSave { .. }
                | Request::VoiceFxDelete { .. }
                | Request::VoiceFxSettings { .. }
                | Request::VoiceFxRetry
        );
        if mine {
            let mut c = self.control.lock().unwrap();
            if c.old {
                return Err(BackendError::Refused("unknown request".into()));
            }
            c.log.push(req.clone());
        }
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        let mut c = self.control.lock().unwrap();
        if std::mem::take(&mut c.lose) {
            return vec![Incoming::Lost];
        }
        if let Some((channel, why)) = c.fail.take() {
            self.inner.fail_voice_fx(&channel, why.as_deref());
        }
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }
}

/// The window on the fake service, on the Live tab, and what the test controls.
fn on_service(
    fake: &FakeSystem,
    old: bool,
) -> (Harness<'static, NorseVoiceApp>, Arc<Mutex<Control>>) {
    let guard = GuardBuilder::new("nv-app-live-test")
        .testkit(fake)
        .start_detached();
    let control = Arc::new(Mutex::new(Control {
        old,
        ..Control::default()
    }));
    let c = control.clone();
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 1700.0))
        .build_eframe(move |cc| {
            let backend = FakeService {
                inner: DemoBackend::with_guard(guard, DemoSetup::default()).with_voice_fx(),
                control: c,
            };
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    if !old {
        pick(&mut h, Role::Tab, "Live");
        control.lock().unwrap().log.clear();
    }
    (h, control)
}

fn sent(c: &Arc<Mutex<Control>>) -> Vec<serde_json::Value> {
    std::mem::take(&mut c.lock().unwrap().log)
        .iter()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect()
}

const POD: &str = "sim-podmic-usb";

#[test]
fn the_service_gets_the_choice_and_its_answer_is_shown() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    assert_eq!(h.state().live.fx.availability, Availability::Ready);
    assert!(!has(&h, "nothing is heard"), "that is the demo's line");
    let robot = tile_name("PodMic USB", "Robot");
    click(&mut h, Role::RadioButton, &robot);
    assert_eq!(
        sent(&c),
        [
            serde_json::json!({"op": "voice-fx-set", "channel": POD, "effect": "robot",
                            "on": true, "by": "you"})
        ]
    );
    assert!(has(&h, "Robot, adds 25 ms"));
    // Off, and on again with one click: the choice is remembered.
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Off"));
    assert!(has(&h, "Off, Robot is remembered"));
    click(&mut h, Role::RadioButton, &robot);
    assert!(has(&h, "Robot, adds 25 ms"));
    assert_eq!(sent(&c).len(), 2);
    // Another program changes it: the event is followed without a question.
    let mut status = h.state().live.fx.status.clone();
    status.channels[0].on = false;
    assert!(h.state_mut().live_event(&Event::VoiceFxChanged {
        status,
        by: None,
        step_id: None,
    }));
    h.run();
    assert!(has(&h, "Off, Robot is remembered") && sent(&c).is_empty());
}

#[test]
fn a_failed_effect_mutes_the_channel_and_try_again_brings_it_back() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Giant"));
    c.lock().unwrap().fail = Some((POD.into(), Some("it failed three times.".into())));
    h.run();
    sent(&c);
    assert!(has(&h, "Voice effect stopped. Your channel is muted."));
    assert!(has(&h, "The last one: it failed three times."));
    // The studio's strip says so too.
    assert!(h.state().studio.voice_fx[0].muted);
    click(&mut h, Role::Button, "Try again");
    let ops: Vec<String> = sent(&c)
        .iter()
        .map(|r| r["op"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ops, ["voice-fx-retry", "voice-fx-set"]);
    assert!(has(&h, "Giant, adds 25 ms") && !has(&h, "is muted"));
    // Muted again, and the normal voice instead.
    c.lock().unwrap().fail = Some((POD.into(), None));
    h.run();
    click(&mut h, Role::Button, "Use my normal voice");
    assert!(has(&h, "Off, Giant is remembered"));
    assert!(h.state().studio.voice_fx.is_empty());
}

/// The folded mixer (the smallest window) says it too, also when the effect failed.
#[test]
fn the_folded_mixer_has_the_badge_too() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Robot"));
    h.set_size(vec2(640.0, 440.0));
    pick(&mut h, Role::Tab, "Recording studio");
    let on = "Voice effect Robot is on for PodMic USB. Open the Live tab";
    h.get_by_role_and_label(Role::Button, on);
    h.get_by_role_and_label(Role::Button, "Mute PodMic USB");
    c.lock().unwrap().fail = Some((POD.into(), None));
    h.run();
    let muted = "PodMic USB is muted: its voice effect stopped. Open the Live tab";
    h.get_by_role_and_label(Role::Button, muted).click();
    h.run();
    assert_eq!(h.state().tab, Tab::Live);
}

#[test]
fn if_an_effect_fails_opens_its_card_in_settings() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    h.set_size(vec2(1280.0, 720.0));
    c.lock().unwrap().fail = Some((POD.into(), None));
    h.run();
    click(&mut h, Role::Button, "If an effect fails…");
    h.run();
    assert_eq!(h.state().tab, Tab::Settings);
    let r = h
        .get_by_role_and_label(Role::RadioButton, "Play my normal voice")
        .rect();
    assert!(r.top() > 50.0 && r.bottom() < 720.0, "in view: {r:?}");
    assert!(!h.state().live.reveal_settings, "once");
}

#[test]
fn a_refused_change_is_said_and_never_shown_as_made() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    c.lock().unwrap().fail = Some((POD.into(), Some("it failed.".into())));
    h.run();
    // The window has not heard of it (an event on its way).
    h.state_mut().live.fx.status.available = true;
    h.run();
    click(
        &mut h,
        Role::RadioButton,
        &tile_name("Wireless Micro TX1", "Cave"),
    );
    assert!(has(&h, "Couldn't change the voice effect."));
    assert!(!h.state().live.fx.any_on());
    assert!(!h.state().live.fx.status.available, "read again");
}

#[test]
fn an_older_service_counts_as_off_until_the_window_connects_to_a_newer_one() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, true);
    assert!(!tab_names(&h).contains(&"Live".to_owned()));
    assert!(sent(&c).is_empty(), "it is asked for nothing about effects");
    assert!(!has(&h, "Couldn't"), "not a problem");
    c.lock().unwrap().old = false;
    h.run();
    assert!(sent(&c).is_empty(), "nothing asks on a timer");
    c.lock().unwrap().lose = true;
    h.run();
    h.state_mut().reconnect();
    h.run();
    pick(&mut h, Role::Tab, "Live");
    assert_eq!(h.state().live.fx.availability, Availability::Ready);
}

#[test]
fn after_a_restart_the_choice_is_read_again_and_nothing_stale_is_shown() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Robot"));
    assert_eq!(h.state().studio.voice_fx.len(), 1);
    c.lock().unwrap().lose = true;
    h.run();
    assert!(h.state().service_down.is_some());
    assert!(h.state().studio.voice_fx.is_empty() && !h.state().live.fx.enabled());
    sent(&c);
    h.state_mut().reconnect();
    h.run();
    assert!(!sent(&c).is_empty(), "read as it connects");
    assert_eq!(
        h.state().live.fx.channels()[0].effect.as_deref(),
        Some("robot")
    );
}

#[test]
fn leaving_the_tab_in_a_drag_still_sends_the_last_value() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Robot"));
    sent(&c);
    let r = h
        .get_by_role_and_label(Role::Slider, "Tone for PodMic USB")
        .rect();
    let at = |f: f32| pos2(r.left() + 8.0 + f * (r.width() - 16.0), r.center().y);
    h.event(egui::Event::PointerMoved(at(0.5)));
    h.event(egui::Event::PointerButton {
        pos: at(0.6),
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.step();
    h.event(egui::Event::PointerMoved(at(0.7)));
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.step();
    h.step();
    assert_eq!(h.state().tab, Tab::Device);
    let last = sent(&c).pop().expect("sent");
    assert_eq!(last["amount"], 70.0);
}

#[test]
fn settings_has_what_a_failure_does_and_what_the_assistant_may() {
    let fake = FakeSystem::new();
    let (mut h, c) = on_service(&fake, false);
    pick(&mut h, Role::Tab, "Settings");
    click(&mut h, Role::RadioButton, "Play my normal voice");
    click(&mut h, Role::CheckBox, crate::live::ASSISTANT_LIVE);
    assert_eq!(
        sent(&c),
        [
            serde_json::json!({"op": "voice-fx-settings", "on_fault": "plain-voice"}),
            serde_json::json!({"op": "voice-fx-settings", "allow_assistant_live": true}),
        ]
    );
    let status = &h.state().live.fx.status;
    assert_eq!(status.on_fault, VoiceFxOnFault::PlainVoice);
    assert!(status.allow_assistant_live);
}

#[test]
fn the_studio_strip_has_a_badge_while_an_effect_is_on_and_it_opens_live() {
    let fake = FakeSystem::new();
    let (mut h, _c) = on_service(&fake, false);
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Robot"));
    pick(&mut h, Role::Tab, "Recording studio");
    let badge = "Voice effect Robot is on for PodMic USB. Open the Live tab";
    assert_eq!(
        h.query_all_by_label_contains("Voice effect").count(),
        1,
        "only on the strip that has one"
    );
    click(&mut h, Role::Button, badge);
    assert_eq!(h.state().tab, Tab::Live);
    click(&mut h, Role::Button, "All effects off");
    pick(&mut h, Role::Tab, "Recording studio");
    assert!(h.query_all_by_label(badge).next().is_none());
}

/// Against the real service with the fake audio engine: what the window sends is accepted, and
/// what it is told is what it shows.
#[test]
fn the_real_service_takes_the_windows_requests() {
    use crate::live::fx::{FxAction, LiveFxModel, OFF, asked_channel, requests_for};
    let config = "[experimental]\nvoice_fx = true\n";
    let Some((_service, _folder, socket)) = crate::studio::service_tests::serve_with(config) else {
        return;
    };
    // The window's own backend passes on what the service has switched on (D17.58).
    let mut backend = crate::ipc::IpcBackend::at(egui::Context::default(), socket.clone());
    assert!(backend.experimental().is_none());
    backend.connect().unwrap();
    assert!(backend.experimental().voice_fx);
    drop(backend);
    let mut client = nv_ipc::Client::connect_to(&socket, "window").unwrap();
    let mut m = LiveFxModel::new(Availability::NotConnected);
    for req in [
        Request::VoiceFxStatus { channel: None },
        Request::VoiceFxList,
    ] {
        m.on_answer(client.call(&req).unwrap(), None);
    }
    assert_eq!(m.availability, Availability::Ready);
    assert_eq!((m.tiles().len(), m.params.len()), (13, 24));
    let channel = m.channels()[0].channel.clone();
    let mut act = |m: &mut LiveFxModel, a: FxAction| {
        let reqs = requests_for(m, &a);
        assert!(!reqs.is_empty(), "{a:?}");
        for req in reqs {
            let r = client.call(&req).unwrap();
            assert!(!matches!(r, Response::Error { .. }), "{a:?}: {r:?}");
            m.on_answer(r, asked_channel(&req));
        }
    };
    let select = |effect: &str| FxAction::Select {
        channel: channel.clone(),
        effect: effect.into(),
    };
    act(&mut m, select("robot"));
    let c = m.channels()[0].clone();
    assert!(c.on && c.latency_ms == 25.0, "{c:?}");
    act(
        &mut m,
        FxAction::Amount {
            channel: channel.clone(),
            amount: 80.0,
        },
    );
    act(
        &mut m,
        FxAction::Param {
            channel: channel.clone(),
            param: "voice-fx.pitch".into(),
            value: -2.0,
        },
    );
    act(
        &mut m,
        FxAction::Save {
            channel: channel.clone(),
            name: "Bjørn i hi".into(),
            replace: false,
        },
    );
    let id = m.saved_named("bjørn i hi").expect("saved").id.clone();
    act(&mut m, select(OFF));
    act(&mut m, select(&id));
    let c = m.channels()[0].clone();
    assert!(c.on && c.params["voice-fx.pitch"] == -2.0);
    assert_eq!(m.name_of(&c).as_deref(), Some("Bjørn i hi"));
    act(
        &mut m,
        FxAction::TryAgain {
            channel: channel.clone(),
        },
    );
    act(&mut m, FxAction::OnFault(VoiceFxOnFault::PlainVoice));
    act(&mut m, FxAction::AssistantLive(true));
    assert!(m.status.allow_assistant_live && m.any_on());
    act(&mut m, FxAction::Retry);
    act(&mut m, FxAction::Delete { id });
    act(&mut m, FxAction::AllOff);
    assert!(!m.any_on() && m.saved().next().is_none());
    assert_eq!(m.channels()[0].effect.as_deref(), Some("custom"));
}

#[test]
fn the_demo_refuses_norse_voice_mix_in_plain_words() {
    let fake = FakeSystem::new();
    let mut h = live(&fake, vec2(1280.0, 1000.0));
    click(&mut h, Role::Switch, crate::studio::voice_mix::SWITCH);
    assert!(has(&h, "Couldn't switch Norse Voice Mix."));
    assert!(has(&h, "The demo has no audio"));
    assert!(!h.state().studio.voice_mix.on);
}

#[test]
fn the_studio_badge_opens_live_and_the_transport_has_no_mix_row() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.set_size(vec2(1280.0, 720.0));
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    assert!(!has(&h, "Mix out"), "the old toggle is gone");
    h.state_mut().studio.voice_mix = VoiceMixStatus {
        on: true,
        active: true,
        ..VoiceMixStatus::default()
    };
    h.run();
    assert!(
        !has(&h, "Turn off Norse Voice Mix"),
        "no row over the transport: the Live tab has it"
    );
    let badge = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .is_some_and(|l| l.starts_with(crate::studio::LIVE_BADGE))
        })
        .expect("the Live badge on the transport");
    assert_eq!(
        badge.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True),
        "lit while on"
    );
    badge.click();
    h.run();
    assert_eq!(h.state().tab, Tab::Live);
}

#[test]
fn settings_points_to_the_live_tab() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    pick(&mut h, Role::Tab, "Settings");
    assert!(has(
        &h,
        "Norse Voice Mix is off. It and the voice effects are on the Live tab"
    ));
    assert!(
        h.query_all_by_role_and_label(Role::Switch, crate::studio::voice_mix::SWITCH)
            .next()
            .is_none()
            && h.query_all_by_role_and_label(Role::CheckBox, crate::studio::voice_mix::SWITCH)
                .next()
                .is_none(),
        "one switch, on the Live tab"
    );
    click(&mut h, Role::Button, "Open the Live tab");
    assert_eq!(h.state().tab, Tab::Live);
}

#[test]
fn open_the_microphone_test_goes_to_the_studios_test() {
    let fake = FakeSystem::new();
    let mut h = live(&fake, vec2(1280.0, 1600.0));
    click(&mut h, Role::Button, "Open the microphone test");
    assert_eq!(h.state().tab, Tab::Studio);
    assert_eq!(h.state().studio.sheet, Some(crate::studio::Sheet::Tester));
}

#[test]
fn nothing_draws_while_nothing_changes_on_the_live_tab() {
    let fake = FakeSystem::new();
    let mut h = live(&fake, vec2(1280.0, 720.0));
    click(&mut h, Role::RadioButton, &tile_name("PodMic USB", "Echo"));
    h.try_run().expect("settles");
    h.step();
    let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert_eq!(delay, Duration::MAX, "no repaint while idle");
    assert!(!h.ctx.has_requested_repaint());
}

#[test]
fn the_live_tab_waits_for_the_service_like_the_others() {
    let fake = FakeSystem::new();
    let mut h = live(&fake, vec2(1280.0, 720.0));
    h.state_mut().service_down = Some("gone".into());
    h.run();
    assert!(
        h.query_all_by_role(Role::RadioButton).all(|n| !n
            .accesskit_node()
            .label()
            .unwrap_or_default()
            .contains(':')),
        "no tiles without the service"
    );
}

/// The Live tab in the demo at three sizes and two scales, in two colour packs, with the effects
/// off and on, Norse Voice Mix on, and the custom editor open; the studio's badge and Settings'
/// pointer. Only when `NV_SNAPSHOT_DIR` is set (never on a screen).
#[test]
fn snapshots_of_the_live_tab_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
        h.run();
        let img = h.render().expect("render with wgpu");
        on_canvas(&img)
            .save(dir.join(format!("{name}.png")))
            .unwrap();
    };
    let mix_on = VoiceMixStatus {
        on: true,
        active: true,
        node: Some(nv_ipc::VOICE_MIX_NODE.into()),
        description: nv_ipc::VOICE_MIX_DESCRIPTION.into(),
        devices: vec!["sim-podmic-usb".into(), "sim-wireless-micro".into()],
        ..VoiceMixStatus::default()
    };
    for (w, ht, scale) in [
        (640.0, 440.0, 1.0),
        (1280.0, 720.0, 1.0),
        (1920.0, 1080.0, 1.0),
        (1280.0, 720.0, 2.0),
    ] {
        for pack in [Pack::Seidr, Pack::Frost] {
            let tag = format!("{w}x{ht}@{scale}-{}", pack.key());
            let guard = GuardBuilder::new("nv-app-live-snapshots")
                .testkit(&fake)
                .start_detached();
            let mut h = Harness::builder()
                .with_size(vec2(w, ht))
                .with_pixels_per_point(scale)
                .wgpu()
                .build_eframe(move |cc| {
                    let backend =
                        DemoBackend::with_guard(guard, DemoSetup::default()).with_voice_fx();
                    NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
                });
            h.run();
            let ctx = h.ctx.clone();
            h.state_mut().act(&ctx, vec![Action::SetPack(pack)]);
            h.run();
            h.key_press_modifiers(Modifiers::COMMAND, Key::Num6);
            h.run();
            save(&mut h, &format!("live-off-{tag}"));
            for (label, e) in [
                ("PodMic USB", "Robot"),
                ("Wireless Micro TX1", "Deeper"),
                ("Wireless Micro TX2", "Disguise"),
            ] {
                let name = tile_name(label, e);
                h.get_by_role_and_label(Role::RadioButton, &name)
                    .scroll_to_me();
                h.run();
                h.get_by_role_and_label(Role::RadioButton, &name).click();
                h.run();
            }
            h.state_mut().studio.voice_mix = mix_on.clone();
            h.get_by_role_and_label(Role::Group, "Norse Voice Mix")
                .scroll_to_me();
            save(&mut h, &format!("live-on-{tag}"));
            h.state_mut().live.custom_open = true;
            h.state_mut().live.custom_channel = Some("sim-wireless-micro/tx1".into());
            h.run();
            h.get_by_role_and_label(Role::Button, "Close editor")
                .scroll_to_me();
            h.run();
            save(&mut h, &format!("live-custom-{tag}"));
            h.get_by_role_and_label(Role::Button, "Delete")
                .scroll_to_me();
            save(&mut h, &format!("live-custom-saved-{tag}"));
            h.state_mut().live.custom_open = false;
            if scale == 1.0 {
                // An effect that failed, and one that is off but remembered.
                let mut status = h.state().live.fx.status.clone();
                status.channels[0].on = false;
                status.channels[0].fault = Some(nv_ipc::VoiceFxFault {
                    reason: "the effect gave a value that is not a number".into(),
                    muted: true,
                    message: "Voice effect stopped. Your channel is muted. Switch the voice \
                              effect off or choose it again to hear your voice."
                        .into(),
                });
                status.channels[1].on = false;
                h.state_mut().live_event(&Event::VoiceFxChanged {
                    status,
                    by: None,
                    step_id: None,
                });
                h.run();
                h.get_by_role_and_label(Role::Button, "Try again")
                    .scroll_to_me();
                save(&mut h, &format!("live-fault-{tag}"));
            }
            if pack == Pack::Seidr && scale == 1.0 {
                pick(&mut h, Role::Tab, "Recording studio");
                save(&mut h, &format!("studio-live-badge-{tag}"));
                // The demo has no Norse Voice Mix: as the service would say it is on.
                h.state_mut().studio.voice_mix = mix_on.clone();
                save(&mut h, &format!("studio-live-badge-mix-on-{tag}"));
                pick(&mut h, Role::Tab, "Settings");
                if let Some(n) = h.query_all_by_label(crate::live::ASSISTANT_LIVE).next() {
                    n.scroll_to_me();
                }
                save(&mut h, &format!("settings-live-pointer-{tag}"));
            }
        }
    }
}
