//! Headless tests of the microphone test in the Recording studio (egui_kittest, the demo
//! backend): the sources (any PipeWire source, D17.30), meters with accessible values, a stream
//! only while the test is open (CONTRIBUTING.md), listening and its notes (D17.32 points 7 and 12),
//! the delay line (L2) and the loop measurement's view (L3).

use super::ui_tests::{pick, window};
use super::*;
use crate::demo::{DemoBackend, DemoSetup, loop_answer};
use crate::studio::state::LoopState;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use std::time::Duration;

const PODMIC: &str = "sim-podmic-usb";
const WIRELESS: &str = "sim-wireless-micro";
const BUILT_IN: &str = "pw:alsa_input.pci-0000_00_1f.3.analog-stereo";

/// The window on the studio tab at `size`, with the microphone test open and a reading in.
fn tester_at(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Test mic");
    // The first reading comes at once; one more frame draws it.
    h.run_steps(2);
    h
}

fn tester(fake: &FakeSystem) -> Harness<'static, NorseVoiceApp> {
    tester_at(fake, vec2(1280.0, 720.0))
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

fn shows(h: &Harness<'_, NorseVoiceApp>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// The idle window: no meter stream, no timer, nothing asked for.
fn assert_idle(h: &mut Harness<'_, NorseVoiceApp>, when: &str) {
    h.run();
    h.step();
    assert_eq!(h.state().studio.tester.stream, None, "{when}: no stream");
    assert!(
        h.state().backend.meter_tick().is_none(),
        "{when}: the backend's stream is closed"
    );
    assert_eq!(repaint_delay(h), Duration::MAX, "{when}: no timer");
    assert!(!h.ctx.has_requested_repaint(), "{when}: no repaint");
}

#[test]
fn the_meters_run_only_while_the_test_is_open() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    assert_idle(&mut h, "before the test opens");

    // Open: the sources are read, the first one is metered, and the window draws at the meter
    // rate.
    pick(&mut h, Role::Button, "Test mic");
    h.run_steps(2);
    let t = &h.state().studio.tester;
    assert!(t.loaded, "the sources are read as the test opens");
    assert_eq!(
        t.stream.as_deref(),
        Some(PODMIC),
        "the first device is metered"
    );
    assert!(!t.meters.is_empty(), "readings arrive");
    let tick = h
        .state()
        .backend
        .meter_tick()
        .expect("the demo's stream is open");
    assert!(
        repaint_delay(&h) <= tick + Duration::from_millis(1),
        "drawn at the meter rate while open ({:?})",
        repaint_delay(&h)
    );

    // Closing with the button, Esc, or the Test mic toggle stops it every time.
    h.get_by_role_and_label(Role::Group, "Microphone test");
    pick(&mut h, Role::Button, "Test mic");
    assert_idle(&mut h, "after Test mic again");
    pick(&mut h, Role::Button, "Test mic");
    h.run_steps(2);
    assert!(h.state().studio.tester.stream.is_some());
    h.key_press(Key::Escape);
    assert_idle(&mut h, "after Esc");

    // Leaving the tab stops it too, and coming back opens it again.
    pick(&mut h, Role::Button, "Test mic");
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    assert_eq!(h.state().tab, Tab::Device);
    assert_idle(&mut h, "on the Device tab");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(2);
    assert_eq!(h.state().studio.tester.stream.as_deref(), Some(PODMIC));
    h.key_press(Key::Escape);
    assert_idle(&mut h, "closed again");
}

#[test]
fn every_kind_of_source_is_offered_with_its_plain_name() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    for name in [
        "PodMic USB",
        "Wireless Micro",
        "Built-in Audio Analog Stereo",
        "Headset (Bluetooth)",
    ] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    // A device is offered once, though PipeWire lists it as a source too.
    assert_eq!(
        h.query_all_by_role_and_label(Role::RadioButton, "PodMic USB")
            .count(),
        1
    );
    assert!(shows(&h, "never changes your system's default microphone"));
    // Any PipeWire source can be tested (D17.30): the stream follows the pick.
    pick(&mut h, Role::RadioButton, "Built-in Audio Analog Stereo");
    h.run_steps(2);
    let t = &h.state().studio.tester;
    assert_eq!(t.selected.as_deref(), Some(BUILT_IN));
    assert_eq!(t.stream.as_deref(), Some(BUILT_IN));
    assert_eq!(t.meters.len(), 2, "a stereo input has two meters");
    h.get_by_role_and_label(Role::Meter, "Left level");
    h.get_by_role_and_label(Role::Meter, "Right level");
}

#[test]
fn meters_have_values_a_screen_reader_can_read() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    let m = h.get_by_role_and_label(Role::Meter, "Input level");
    let node = m.accesskit_node();
    let peak = node.numeric_value().expect("the peak as a number");
    assert!(peak <= 0.0, "{peak}");
    assert_eq!(node.min_numeric_value(), Some(-60.0));
    assert_eq!(node.max_numeric_value(), Some(0.0));
    let text = m.value().expect("the readings as text");
    assert!(
        text.contains("dBFS peak")
            && text.contains("LUFS short-term")
            && text.contains("dBTP true peak"),
        "{text}"
    );
    assert!(shows(&h, "Aim for about \u{2212}18 dBFS"));
    // The Wireless Micro's channels are its transmitters, each with a verdict.
    pick(&mut h, Role::RadioButton, "Wireless Micro");
    h.run_steps(2);
    for name in ["TX1 (left) level", "TX2 (right) level"] {
        h.get_by_role_and_label(Role::Meter, name);
    }
}

#[test]
fn the_verdict_says_too_low_for_a_quiet_transmitter() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    pick(&mut h, Role::RadioButton, "Wireless Micro");
    // Enough audio time for a phrase: the demo's clock is the wall clock.
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(35));
        h.step();
    }
    let tx2 = h
        .get_by_role_and_label(Role::Meter, "TX2 (right) level")
        .value()
        .unwrap_or_default();
    assert!(
        tx2.ends_with("Too low") || tx2.ends_with("No speech yet"),
        "{tx2}"
    );
}

#[test]
fn lower_delay_is_offered_only_with_real_time_priority() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    assert!(
        h.query_by_label("Lower delay").is_none(),
        "unknown priority: not offered"
    );
    assert!(shows(&h, "Not reported yet"));
    h.state_mut().studio.tester.timing.realtime = Some(false);
    h.run_steps(2);
    assert!(h.query_by_label("Lower delay").is_none(), "no priority");
    assert!(shows(&h, "audio may crackle under load"));
    h.state_mut().studio.tester.timing.realtime = Some(true);
    h.state_mut().studio.tester.timing.quantum = Some(256);
    h.run_steps(2);
    let sw = h.get_by_role_and_label(Role::Switch, "Lower delay");
    assert!(
        !sw.accesskit_node().is_disabled(),
        "offered and enabled when real-time priority is active"
    );
    assert!(shows(&h, "256 samples (5.3 ms)"));

    // MonitorStatus reporting requested 128 vs actual 256 shows both cleanly.
    h.state_mut().studio.on_event(
        nv_ipc::Event::MonitorStatus {
            status: Box::new(nv_ipc::MonitorStatus {
                device: PODMIC.into(),
                enabled: true,
                mode: nv_ipc::MonitorMode::ProcessedLowLatency,
                level_db: -20.0,
                headphones_confirmed: true,
                feedback_tripped: false,
                latency_ms: Some(5.3),
                output: None,
                warnings: Vec::new(),
                blocked_reason: None,
                requested_quantum: Some(128),
                actual_quantum: Some(256),
                realtime_priority: Some(true),
                lower_delay_available: Some(true),
            }),
        },
        0.0,
    );
    h.run_steps(2);
    assert!(shows(&h, "256 samples (5.3 ms; requested 128)"));
    assert!(shows(
        &h,
        "Lower delay (128 samples) was requested, but the graph is running at 256 samples."
    ));
}

#[test]
fn listening_switches_modes_lower_delay_and_resets_feedback() {
    let fake = FakeSystem::new();
    let mut h = tester_at(&fake, vec2(1280.0, 1200.0));
    let sheet = h.get_by_role_and_label(Role::Group, "Microphone test");
    for name in ["Off", "Direct", "Processed, low delay"] {
        let b = sheet.get_by_role_and_label(Role::RadioButton, name);
        assert!(!b.accesskit_node().is_disabled(), "{name} is enabled");
    }
    assert!(!shows(&h, "can't switch listening yet"));
    assert!(shows(&h, "listening stops by itself"), "the feedback guard");
    // PodMic USB: its own direct monitoring is the advice, no Bluetooth note.
    assert!(shows(&h, "PodMic USB's own direct monitoring"));
    assert!(!shows(&h, "Bluetooth adds"));

    // Switching to Processed, low delay updates MonitorStatus via MonitorSet.
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::RadioButton, "Processed, low delay")
        .click();
    h.run_steps(2);
    let mon = h
        .state()
        .studio
        .tester
        .monitor(PODMIC)
        .expect("monitor status arrived");
    assert!(mon.enabled);
    assert_eq!(mon.mode, nv_ipc::MonitorMode::ProcessedLowLatency);
    assert!(shows(&h, "256 samples (5.3 ms)"));
    assert!(shows(&h, "Yes"));

    // Toggle Lower delay (128 samples).
    h.get_by_role_and_label(Role::Switch, "Lower delay").click();
    h.run_steps(2);
    let mon = h.state().studio.tester.monitor(PODMIC).unwrap();
    assert_eq!(mon.requested_quantum, Some(128));
    assert_eq!(mon.actual_quantum, Some(128));
    assert!(shows(&h, "128 samples (2.7 ms)"));

    // Feedback tripped shows Reset feedback button and clears when clicked.
    let mut tripped = mon.clone();
    tripped.enabled = false;
    tripped.feedback_tripped = true;
    tripped.blocked_reason = Some("Feedback detected.".into());
    h.state_mut().studio.on_event(
        nv_ipc::Event::MonitorStatus {
            status: Box::new(tripped),
        },
        0.0,
    );
    h.run_steps(2);
    assert!(shows(&h, "Listening stopped: it sounded like feedback."));
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::Button, "Reset feedback")
        .click();
    h.run_steps(4);
    assert!(
        !h.state()
            .studio
            .tester
            .monitor(PODMIC)
            .unwrap()
            .feedback_tripped
    );

    // When the audio engine is unavailable, listening controls are disabled.
    let mut off_audio = h.state().studio.tester.audio.clone().unwrap();
    off_audio.available = false;
    off_audio.reason = Some("PipeWire stopped.".into());
    h.state_mut()
        .studio
        .on_event(nv_ipc::Event::AudioChanged { status: off_audio }, 0.0);
    h.run_steps(2);
    let sheet = h.get_by_role_and_label(Role::Group, "Microphone test");
    assert!(
        sheet
            .get_by_role_and_label(Role::RadioButton, "Direct")
            .accesskit_node()
            .is_disabled()
    );
    assert!(shows(&h, "audio engine is unavailable"));
}

#[test]
fn bluetooth_headphones_show_the_delay_and_are_not_blocked() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    pick(&mut h, Role::RadioButton, "Wireless Micro");
    h.run_steps(2);
    assert!(shows(
        &h,
        "Bluetooth adds about 150\u{2013}300 ms. Use wired headphones to hear yourself."
    ));
    assert!(shows(&h, "Delay about 184 ms"));
    assert!(shows(&h, "About 184 ms"), "the delay line says it too");
    assert!(!shows(&h, "PodMic USB's own direct monitoring"));
}

#[test]
fn the_delay_line_comes_from_the_chain() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    assert!(
        shows(&h, "None: it is processed in the microphone"),
        "PodMic USB (D17.6)"
    );
    pick(&mut h, Role::RadioButton, "Wireless Micro");
    // Noise reduction and Pop guard on the transmitter's strip.
    for c in &mut h.state_mut().studio.mixer.channels {
        if c.channel.starts_with(WIRELESS) {
            c.latency_ms = 26.5;
        }
    }
    h.run_steps(2);
    // The recording is as late as the longest chain can make it, on every channel, and the
    // low-delay listening is not delayed by it (F9).
    let rate = 48_000u32;
    let chain = nv_dsp::Chain::new(rate, &nv_dsp::ChainSettings::bypass_all());
    let late = chain.max_latency() as f32 * 1000.0 / rate as f32;
    assert!(
        shows(
            &h,
            &format!("{late:.1} ms later in the recording, not when you listen")
        ),
        "the recording's delay, not the stages that are on"
    );
    assert!(
        !shows(&h, "26.5 ms"),
        "the chain now is not what the recording is delayed by"
    );
    assert!(!shows(&h, "adds 11 ms"), "never the old fixed text");
    pick(&mut h, Role::RadioButton, "Headset (Bluetooth)");
    h.run_steps(2);
    assert!(shows(&h, "No channel strip for this source"));
}

#[test]
fn keyboard_alone_picks_a_source() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    let mut found = false;
    for _ in 0..60 {
        h.key_press(Key::Tab);
        h.run();
        if h.get_by_role_and_label(Role::RadioButton, "Wireless Micro")
            .is_focused()
        {
            found = true;
            break;
        }
    }
    assert!(found, "Tab reaches the sources");
    h.key_press(Key::Enter);
    h.run_steps(2);
    assert_eq!(h.state().studio.tester.selected.as_deref(), Some(WIRELESS));
    assert_eq!(h.state().studio.tester.stream.as_deref(), Some(WIRELESS));
    h.key_press(Key::Escape);
    assert_idle(&mut h, "Esc closes the test");
}

#[test]
fn a_stream_that_ends_says_why_and_waits_for_try_again() {
    let fake = FakeSystem::new();
    let mut h = tester(&fake);
    h.state_mut()
        .studio
        .meters_ended(PODMIC, "The microphone was unplugged.".into());
    h.run();
    h.step();
    assert!(shows(
        &h,
        "The meter stopped. The microphone was unplugged."
    ));
    assert_eq!(h.state().studio.tester.stream, None, "not opened again");
    assert_eq!(repaint_delay(&h), Duration::MAX, "and nothing draws");
    pick(&mut h, Role::Button, "Try again");
    h.run_steps(2);
    assert_eq!(h.state().studio.tester.stream.as_deref(), Some(PODMIC));
    assert!(!h.state().studio.tester.meters.is_empty());
}

#[test]
fn the_loop_measurement_waits_until_the_service_offers_it_and_displays_results() {
    let fake = FakeSystem::new();
    let mut h = tester_at(&fake, vec2(1280.0, 1200.0));
    // Offered when AudioStatus::loop_measure is true (demo default).
    h.get_by_role_and_label(Role::Button, "Measure delay");
    assert!(shows(&h, "Hold your headphones to the microphone"));

    // Hidden when AudioStatus::loop_measure is false.
    let mut no_loop = h.state().studio.tester.audio.clone().unwrap();
    no_loop.loop_measure = false;
    h.state_mut()
        .studio
        .on_event(nv_ipc::Event::AudioChanged { status: no_loop }, 0.0);
    h.run_steps(2);
    assert!(
        h.query_by_role_and_label(Role::Button, "Measure delay")
            .is_none(),
        "hidden while the service does not offer loop_measure"
    );

    // Re-enable and click Measure delay to trigger Request::LoopMeasure -> Response::LoopMeasured.
    let mut with_loop = h.state().studio.tester.audio.clone().unwrap();
    with_loop.loop_measure = true;
    h.state_mut()
        .studio
        .on_event(nv_ipc::Event::AudioChanged { status: with_loop }, 0.0);
    h.run_steps(2);
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::Button, "Measure delay")
        .click();
    h.run_steps(4);
    assert!(shows(&h, "Mouth to ear"));
    assert!(shows(&h, "19.5"));
    assert!(shows(&h, "at 256 samples \u{b7} 48 kHz"));
    assert!(shows(&h, "Confidence 82% \u{b7} Peak SNR 28.4 dB"));

    // Wireless Micro shows Bluetooth warning from LoopMeasured.
    pick(&mut h, Role::RadioButton, "Wireless Micro");
    h.run_steps(2);
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::Button, "Measure delay")
        .click();
    h.run_steps(4);
    assert!(shows(&h, "Bluetooth output adds delay."));
}

#[test]
fn the_test_fits_every_window_size() {
    let fake = FakeSystem::new();
    for (w, ht) in [(640.0, 440.0), (1280.0, 720.0), (1920.0, 1080.0)] {
        let h = tester_at(&fake, vec2(w, ht));
        let sheet = h
            .get_by_role_and_label(Role::Group, "Microphone test")
            .rect();
        // The level comes first, also in a small window (the rest scrolls).
        let meter = h.get_by_role_and_label(Role::Meter, "Input level").rect();
        assert!(
            sheet.contains_rect(meter),
            "{w}x{ht}: the meter is inside the sheet ({meter:?} in {sheet:?})"
        );
    }
}

#[test]
fn snapshots_of_the_microphone_test_when_asked() {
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
        pick(&mut h, Role::Tab, "Recording studio");
        pick(&mut h, Role::Button, "Test mic");
        let settle = |h: &mut Harness<'_, NorseVoiceApp>| {
            for _ in 0..24 {
                std::thread::sleep(Duration::from_millis(35));
                h.step();
            }
        };
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        settle(&mut h);
        save(&mut h, "tester-podmic");
        pick(&mut h, Role::RadioButton, "Wireless Micro");
        h.state_mut().studio.tester.timing.realtime = Some(true);
        h.state_mut().studio.tester.timing.quantum = Some(256);
        h.state_mut().studio.tester.can_measure = true;
        h.state_mut().studio.tester.loop_state = LoopState::Done(loop_answer());
        settle(&mut h);
        save(&mut h, "tester-wireless");
    }
}

#[test]
fn dual_monitoring_warning_shows_when_direct_monitor_and_listening_are_both_on_and_clears_when_off()
{
    let fake = FakeSystem::new();
    let mut h = tester_at(&fake, vec2(1280.0, 1200.0));

    // PodMic USB defaults to hardware direct monitoring = true in DemoBackend, while Listening
    // starts Off: only the static advice is shown, not the active dual-monitoring warning.
    assert_eq!(h.state().studio.tester.direct_monitor(PODMIC), Some(true));
    assert!(!shows(&h, "Direct monitoring is on in the microphone"));

    // Enabling software listening ("Direct" or "Processed, low delay") triggers the warning.
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::RadioButton, "Direct")
        .click();
    h.run_steps(2);
    assert!(
        shows(&h, "Direct monitoring is on in the microphone"),
        "expected dual-monitor warning when Direct listening and hardware direct monitor are both on"
    );

    // Turning software listening Off clears the warning.
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::RadioButton, "Off")
        .click();
    h.run_steps(2);
    assert!(!shows(&h, "Direct monitoring is on in the microphone"));

    // Enabling "Processed, low delay" shows the warning again.
    h.get_by_role_and_label(Role::Group, "Microphone test")
        .get_by_role_and_label(Role::RadioButton, "Processed, low delay")
        .click();
    h.run_steps(2);
    assert!(shows(&h, "Direct monitoring is on in the microphone"));

    // Turning Direct monitoring off on the Device tab clears the warning when returning.
    pick(&mut h, Role::Tab, "Device");
    pick(&mut h, Role::Switch, "Direct monitoring");
    pick(&mut h, Role::Tab, "Recording studio");
    h.run_steps(2);
    assert_eq!(h.state().studio.tester.direct_monitor(PODMIC), Some(false));
    assert!(
        !shows(&h, "Direct monitoring is on in the microphone"),
        "warning must clear after turning off hardware direct monitoring"
    );

    // Closing the tester restores zero idle repaints.
    h.key_press(Key::Escape);
    assert_idle(&mut h, "after closing tester");
}
