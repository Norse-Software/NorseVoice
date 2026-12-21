//! The window while the service has voice effects switched off (D17.58), as in the public alpha:
//! no Live tab or key, no effect in Clean up, the soundboard or Settings, and nothing asked of the
//! service about them. Norse Voice Mix is in the heading of the studio's mixer. The demo follows
//! the same switch; the tests of the effects themselves have it on.

use super::studio_soundboard_tests::{board, pad_at};
use super::ui_tests::{pick, window};
use super::*;
use crate::backend::{Backend, Incoming, MeterStream};
use crate::demo::{DemoBackend, DemoSetup};
use crate::soundboard::SbAction;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{SoundboardVoiceFx, StudioCaller, VoiceMixStatus};
use std::sync::{Arc, Mutex};

type H = Harness<'static, NorseVoiceApp>;

fn has(h: &H, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn tabs(h: &H) -> Vec<String> {
    h.query_all_by_role(Role::Tab)
        .take(6)
        .map(|n| n.accesskit_node().label().unwrap_or_default())
        .collect()
}

/// A service whose switch the test turns; it takes effect when the window next connects.
#[derive(Default)]
struct Control {
    on: bool,
    lose: bool,
    log: Vec<Request>,
}

struct Switched {
    inner: DemoBackend,
    c: Arc<Mutex<Control>>,
}

impl Backend for Switched {
    fn mode(&self) -> Mode {
        Mode::Service
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.set_voice_fx(self.c.lock().unwrap().on);
        Ok(())
    }

    fn experimental(&self) -> nv_ipc::Experimental {
        self.inner.experimental()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.c.lock().unwrap().log.push(req.clone());
        // The real service answers this one; the demo has no audio.
        if let Request::VoiceMixSet { on } = req {
            return Ok(Response::VoiceMix {
                status: VoiceMixStatus {
                    on,
                    active: on,
                    ..VoiceMixStatus::default()
                },
            });
        }
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        if std::mem::take(&mut self.c.lock().unwrap().lose) {
            return vec![Incoming::Lost];
        }
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }
}

/// The window on such a service, with what `prepare` did to it while effects were on.
fn on_service(
    on: bool,
    prepare: impl FnOnce(&mut DemoBackend) + 'static,
) -> (H, Arc<Mutex<Control>>) {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-app-fx-off-test")
        .testkit(&fake)
        .start_detached();
    let c = Arc::new(Mutex::new(Control {
        on,
        ..Control::default()
    }));
    let control = c.clone();
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 900.0))
        .build_eframe(move |cc| {
            let mut inner = DemoBackend::with_guard(guard, DemoSetup::default()).with_voice_fx();
            prepare(&mut inner);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(Switched { inner, c: control }), None)
        });
    h.run();
    (h, c)
}

fn asked_about_effects(c: &Arc<Mutex<Control>>) -> Vec<Request> {
    let log = std::mem::take(&mut c.lock().unwrap().log);
    log.into_iter().filter(Request::is_voice_fx).collect()
}

const WITHOUT_LIVE: [&str; 5] = [
    "Device",
    "Recording studio",
    "Soundboard",
    "Profiles",
    "Settings",
];

#[test]
fn there_is_no_live_tab_and_its_key_does_nothing() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = window(&fake);
        h.set_size(size);
        h.run();
        assert_eq!(tabs(&h)[..5], WITHOUT_LIVE, "{size:?}");
        h.key_press_modifiers(Modifiers::COMMAND, Key::Num6);
        h.run();
        assert_eq!(h.state().tab, Tab::Device);
        // The other keys are as they were.
        h.key_press_modifiers(Modifiers::COMMAND, Key::Num5);
        h.run();
        assert_eq!(h.state().tab, Tab::Settings);
        assert!(h.query_all_by_label("Live").next().is_none());
    }
}

#[test]
fn nothing_about_effects_is_asked_or_shown_on_any_tab() {
    let (mut h, c) = on_service(false, |_| {});
    h.set_size(vec2(1280.0, 2600.0));
    for tab in WITHOUT_LIVE {
        pick(&mut h, Role::Tab, tab);
        h.run();
        for words in ["oice effect", "ffects", "Live tab", "Open the Live"] {
            assert!(!has(&h, words), "{tab}: {words}");
        }
    }
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Clean up");
    assert!(has(&h, "Enhance"), "Clean up is open");
    assert!(!has(&h, "Apply voice effect") && !has(&h, "Voice effect"));
    // An event about them changes nothing either (no service sends one, but it costs no more).
    let id = h.state().devices[0].id.clone();
    assert!(
        !h.state_mut()
            .live_event(&nv_ipc::Event::VoiceFxEffectsChanged {
                effects: Vec::new()
            })
    );
    h.state_mut().live_read();
    assert!(!id.is_empty() && h.state().studio.voice_fx.is_empty());
    assert_eq!(asked_about_effects(&c), []);
}

#[test]
fn settings_has_no_card_for_them_and_points_to_the_mixer() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    pick(&mut h, Role::Tab, "Settings");
    assert!(!has(&h, "Voice effects"));
    assert!(has(
        &h,
        "Norse Voice Mix is off. Its switch is in the Recording studio, at the top of the mixer."
    ));
    let b = h.get_by_role_and_label(Role::Button, "Open the Recording studio");
    b.scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Open the Recording studio");
    assert_eq!(h.state().tab, Tab::Studio);
}

#[test]
fn norse_voice_mix_is_switched_in_the_mixers_heading() {
    let (mut h, c) = on_service(false, |_| {});
    pick(&mut h, Role::Tab, "Recording studio");
    h.run();
    assert!(
        !h.query_all_by_role(Role::Button).any(|n| n
            .accesskit_node()
            .label()
            .is_some_and(|l| l.starts_with(crate::studio::LIVE_BADGE))),
        "no Live badge"
    );
    let toggled = |h: &H, name: &str| {
        h.get_by_role_and_label(Role::Button, name)
            .accesskit_node()
            .toggled()
    };
    let (off, on) = ("Norse Voice Mix: off", "Norse Voice Mix: on");
    assert_eq!(toggled(&h, off), Some(egui::accesskit::Toggled::False));
    pick(&mut h, Role::Button, off);
    assert!(has(&h, "with your processed voice and the soundboard"));
    assert!(has(&h, crate::studio::voice_mix::IN_USE));
    c.lock().unwrap().log.clear();
    pick(&mut h, Role::Switch, crate::studio::voice_mix::SWITCH);
    assert_eq!(
        c.lock().unwrap().log,
        [Request::VoiceMixSet { on: true }],
        "the switch asks the service"
    );
    h.run();
    assert_eq!(toggled(&h, on), Some(egui::accesskit::Toggled::True));

    // Its status, with a problem in it, in the same place.
    h.state_mut().studio.voice_mix = VoiceMixStatus {
        on: true,
        error: Some("The audio engine is off.".into()),
        ..VoiceMixStatus::default()
    };
    h.run();
    assert!(has(&h, "Norse Voice Mix: problem"));
    assert!(has(&h, "The audio engine is off."));
    h.state_mut().studio.voice_mix = VoiceMixStatus {
        on: true,
        active: true,
        devices: vec!["sim-podmic-usb".into()],
        ..VoiceMixStatus::default()
    };
    h.run();
    assert!(has(&h, "In it: PodMic USB."));
    h.key_press(Key::Escape);
    h.run();

    // The folded and the compact mixer have it too, and it fits.
    for size in [vec2(1280.0, 720.0), vec2(1000.0, 640.0), vec2(640.0, 440.0)] {
        h.set_size(size);
        for folded in [false, true] {
            h.state_mut().studio.layout.mixer_folded = folded;
            h.run();
            let r = h.get_by_role_and_label(Role::Button, on).rect();
            assert!(r.left() >= 0.0 && r.right() <= size.x, "{size:?}: {r:?}");
            for other in ["Test mic", "Show prompter"] {
                let o = h.get_by_role_and_label(Role::Button, other).rect();
                assert!(
                    !o.shrink(0.5).intersects(r.shrink(0.5)),
                    "{size:?}: {other}"
                );
            }
        }
    }
}

/// The mixer's heading open, with its menu, and folded; only when `NV_SNAPSHOT_DIR` is set (never
/// on a screen).
#[test]
fn snapshots_of_the_mixers_heading_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (w, ht) in [(640.0, 440.0), (1280.0, 720.0), (1920.0, 1080.0)] {
        let fake = FakeSystem::new();
        let guard = GuardBuilder::new("nv-app-fx-off-snapshots")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(vec2(w, ht))
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        let save = |h: &mut H, name: &str| {
            h.run();
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("mixer-mix-{name}-{w}x{ht}.png")))
                .unwrap();
        };
        save(&mut h, "off");
        pick(&mut h, Role::Button, "Norse Voice Mix: off");
        save(&mut h, "off-menu");
        h.state_mut().studio.voice_mix = VoiceMixStatus {
            on: true,
            active: true,
            devices: vec!["sim-podmic-usb".into(), "sim-wireless-micro".into()],
            ..VoiceMixStatus::default()
        };
        save(&mut h, "on-menu");
        h.key_press(Key::Escape);
        h.state_mut().studio.layout.mixer_folded = true;
        save(&mut h, "on-folded");
    }
}

#[test]
fn a_new_pad_cannot_be_an_effect() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 900.0));
    pick(&mut h, Role::Button, "Empty pad 2");
    assert!(has(&h, "Generate a sound"), "the panel for an empty pad");
    assert!(!has(&h, "Add voice effect"));
    // Nor does the window ask for the list when something wants it read.
    h.state_mut().soundboard_act(SbAction::FxRefresh);
    assert!(h.state().soundboard.fx.effects.is_empty() && h.state().problem.is_none());
}

#[test]
fn a_pad_from_before_stays_in_the_bank_unavailable_and_does_nothing() {
    let (mut h, c) = on_service(false, |demo| {
        demo.call(Request::SoundboardConfigureVoiceFx {
            bank_id: "default".into(),
            pad_id: "fx-1".into(),
            slot: Some(1),
            label: Some("Robot".into()),
            tint: None,
            mode: Some(nv_ipc::SoundboardPlayMode::Toggle),
            voice_fx: SoundboardVoiceFx {
                effect: "robot".into(),
                amount: 50.0,
                channel: None,
            },
            by: StudioCaller::User,
        })
        .unwrap();
    });
    pick(&mut h, Role::Tab, "Soundboard");
    let pad = pad_at(&h, 1).expect("it is still there");
    assert_eq!(
        pad.unavailable_reason.as_deref(),
        Some(nv_ipc::VOICE_FX_PAD_OFF)
    );
    pick(&mut h, Role::Button, "Pad 2, Robot");
    assert!(!pad_at(&h, 1).unwrap().playing);
    assert!(h.state().soundboard.status.active_pads.is_empty());
    // Its panel says why, and has nothing about the effect to change.
    assert!(has(&h, nv_ipc::VOICE_FX_PAD_OFF));
    for label in ["Effect", "Amount", "Channel"] {
        assert!(h.query_all_by_label(label).next().is_none(), "{label}");
    }
    assert_eq!(asked_about_effects(&c), []);
}

#[test]
fn the_window_follows_the_service_when_it_connects_again() {
    let (mut h, c) = on_service(true, |_| {});
    pick(&mut h, Role::Tab, "Live");
    assert!(!asked_about_effects(&c).is_empty());
    let mut again = |on: bool| {
        {
            let mut c = c.lock().unwrap();
            c.on = on;
            c.lose = true;
        }
        h.run();
        h.state_mut().reconnect();
        h.run();
        (tabs(&h), h.state().tab, asked_about_effects(&c).len())
    };
    // The tab it was on is gone: the studio, where Norse Voice Mix now is.
    let (names, tab, asked) = again(false);
    assert_eq!(
        (names[..5].to_vec(), tab),
        (WITHOUT_LIVE.map(str::to_owned).to_vec(), Tab::Studio)
    );
    assert_eq!(asked, 0);
    let (names, tab, asked) = again(true);
    assert!(names.contains(&"Live".to_owned()) && tab == Tab::Studio && asked > 0);
}
