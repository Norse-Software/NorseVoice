//! Headless tests of the studio's mixer (egui_kittest, the demo backend): the eight built-in
//! voices show the values of research 05, 5.3 (checked against `nv-dsp`), PodMic USB has no
//! software stages (D17.6), a typed value out of range is refused with the reason, a fader drag
//! sends a few values a second and the last on release, Compare and Listen never change the
//! chain, A/B copy, Simple and Advanced, names and values for a screen reader, the assistant's
//! changes marked, keyboard-only use, no repaints in idle, and snapshots when asked.

use super::ui_tests::pick;
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use egui::accesskit::Toggled;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, Node};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{MixerSlot, MonitorMode, StudioCaller, StudioLoudnessTarget};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TX1: &str = "sim-wireless-micro/tx1";
const PODMIC: &str = "sim-podmic-usb";
/// The mix strip (`studio::mixer::MIX`).
const MIX: &str = "mix";
/// A drag sends at most one value per this long (`studio::mixer::DRAG_INTERVAL`).
const DRAG_INTERVAL: f64 = 0.2;
/// A deleted preset can be brought back this long (`studio::mixer::UNDO_DELETE_SECS`).
const UNDO_DELETE_SECS: f64 = 10.0;

/// The demo backend, writing down every request the window sends.
struct Counting {
    inner: DemoBackend,
    log: Arc<Mutex<Vec<Request>>>,
}

impl Backend for Counting {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }

    fn meter_tick(&self) -> Option<Duration> {
        self.inner.meter_tick()
    }
}

type Log = Arc<Mutex<Vec<Request>>>;

/// The window on the studio tab at `size`, drawing `dt` seconds a frame, and its request log.
fn studio_at(
    fake: &FakeSystem,
    size: egui::Vec2,
    dt: f32,
) -> (Harness<'static, NorseVoiceApp>, Log) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    let mut h = Harness::builder()
        .with_size(size)
        .with_step_dt(dt)
        .build_eframe(move |cc| {
            let backend = Counting {
                inner: DemoBackend::with_guard(guard, DemoSetup::default()),
                log: l,
            };
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    // Compare and Listen are heard only in "Processed, low delay" (F4): the strips start with
    // the wireless mic heard that way, unless a test says otherwise.
    set_listening(
        &mut h,
        "sim-wireless-micro",
        Some(MonitorMode::ProcessedLowLatency),
    );
    log.lock().unwrap().clear();
    (h, log)
}

/// What the microphone test says about listening to `device`: `None` is off.
fn set_listening(h: &mut Harness<'_, NorseVoiceApp>, device: &str, mode: Option<MonitorMode>) {
    let status = nv_ipc::MonitorStatus {
        device: device.into(),
        enabled: mode.is_some(),
        mode: mode.unwrap_or(MonitorMode::Direct),
        level_db: -12.0,
        headphones_confirmed: true,
        feedback_tripped: false,
        latency_ms: None,
        output: None,
        warnings: Vec::new(),
        blocked_reason: None,
        requested_quantum: None,
        actual_quantum: None,
        realtime_priority: None,
        lower_delay_available: None,
    };
    h.state_mut().studio.on_event(
        nv_ipc::Event::MonitorStatus {
            status: Box::new(status),
        },
        0.0,
    );
    h.run();
}

/// How late the recording is, as the strips say it (the longest the chain can take).
fn recording_delay_text() -> String {
    let rate = 48_000u32; // the audio engine's rate (`nv_audio::SAMPLE_RATE`)
    let chain = nv_dsp::Chain::new(rate, &nv_dsp::ChainSettings::bypass_all());
    format!(
        "{:.1} ms",
        chain.max_latency() as f32 * 1000.0 / rate as f32
    )
}

fn studio(fake: &FakeSystem, size: egui::Vec2) -> (Harness<'static, NorseVoiceApp>, Log) {
    studio_at(fake, size, 0.25)
}

fn advanced(h: &mut Harness<'_, NorseVoiceApp>) {
    pick(h, Role::RadioButton, "Advanced");
    assert!(h.state().studio.advanced);
}

/// Scrolls a control into view (the stage cards scroll sideways), then clicks it.
fn press(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    pick(h, role, label);
}

fn mixer_region<'a>(h: &'a Harness<'_, NorseVoiceApp>) -> Node<'a> {
    h.get_by_role_and_label(Role::Group, "Mixer")
}

fn has(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> bool {
    h.query_all_by_role_and_label(role, label).next().is_some()
}

fn shows(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn number(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> f64 {
    h.get_by_role_and_label(role, label)
        .accesskit_node()
        .numeric_value()
        .unwrap_or_else(|| panic!("{label} has a value"))
}

fn text_value(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> String {
    h.get_by_role_and_label(role, label)
        .accesskit_node()
        .value()
        .unwrap_or_else(|| panic!("{label} has a text value"))
        .to_string()
}

fn toggled(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> Option<Toggled> {
    h.get_by_role_and_label(role, label)
        .accesskit_node()
        .toggled()
}

fn param(h: &Harness<'_, NorseVoiceApp>, channel: &str, id: &str) -> f32 {
    h.state()
        .studio
        .mixer
        .channels
        .iter()
        .find(|c| c.channel == channel)
        .and_then(|c| c.params.iter().find(|p| p.id == id))
        .unwrap_or_else(|| panic!("{channel} has {id}"))
        .value
}

fn channel<'a>(h: &'a Harness<'_, NorseVoiceApp>, id: &str) -> &'a nv_ipc::MixerChannelState {
    h.state()
        .studio
        .mixer
        .channels
        .iter()
        .find(|c| c.channel == id)
        .unwrap()
}

/// Requests that change what is recorded (the chain, the faders, the voice, A/B).
fn changes_chain(r: &Request) -> bool {
    matches!(
        r,
        Request::StudioMixerSet { .. }
            | Request::StudioMixerSetStage { .. }
            | Request::StudioMixerSetControl { .. }
            | Request::StudioMixerSelectAb { .. }
            | Request::StudioApplyVoicePreset { .. }
            | Request::StudioMixerUndo { .. }
            | Request::StudioMixerRedo
    )
}

fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// Asks the demo service directly, as the assistant (MCP) would.
fn as_assistant(h: &mut Harness<'_, NorseVoiceApp>, req: Request) {
    h.state_mut().backend.call(req).expect("the demo answers");
    h.run();
}

// ---------------------------------------------------------------------------------------------
// The built-in voices (research 05, 5.3)
// ---------------------------------------------------------------------------------------------

/// Research 05, 5.3, written out by hand: per preset, the values of its stages. A stage that is
/// off has `<stage>.enabled` 0; the values of a stage that is off are not listed.
fn table() -> Vec<(&'static str, Vec<(&'static str, f32)>)> {
    let on = |s: &'static str| (s, 1.0);
    let off = |s: &'static str| (s, 0.0);
    vec![
        (
            "natural",
            vec![
                on("high-pass.enabled"),
                ("high-pass.freq", 70.0),
                ("high-pass.slope", 12.0),
                off("pop-guard.enabled"),
                off("noise-reduction.enabled"),
                off("gate.enabled"),
                on("compressor.enabled"),
                ("compressor.ratio", 1.5),
                ("compressor.threshold", -24.0),
                ("compressor.attack", 20.0),
                ("compressor.release", 200.0),
                off("de-esser.enabled"),
                off("voice-eq.enabled"),
                off("body.enabled"),
                off("shine.enabled"),
            ],
        ),
        (
            "radio",
            vec![
                ("high-pass.freq", 100.0),
                ("high-pass.slope", 24.0),
                on("pop-guard.enabled"),
                on("noise-reduction.enabled"),
                ("noise-reduction.amount", 20.0),
                on("gate.enabled"),
                ("gate.threshold", -50.0),
                ("gate.range", 12.0),
                ("compressor.ratio", 4.0),
                ("compressor.threshold", -24.0),
                ("compressor.attack", 5.0),
                ("compressor.release", 80.0),
                on("de-esser.enabled"),
                ("de-esser.freq", 7000.0),
                ("de-esser.max-reduction", 8.0),
                on("voice-eq.enabled"),
                ("voice-eq.warmth", 2.0),
                ("voice-eq.warmth-freq", 150.0),
                ("voice-eq.mud-cut", -3.0),
                ("voice-eq.mud-cut-freq", 300.0),
                ("voice-eq.mud-cut-q", 1.4),
                ("voice-eq.presence", 3.0),
                ("voice-eq.presence-freq", 4000.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 2.0),
                ("voice-eq.air-freq", 12_000.0),
                on("body.enabled"),
                ("body.amount", 25.0),
                on("shine.enabled"),
                ("shine.amount", 20.0),
            ],
        ),
        (
            "podcast-host",
            vec![
                ("high-pass.freq", 80.0),
                ("high-pass.slope", 12.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 20.0),
                ("gate.threshold", -50.0),
                ("gate.range", 10.0),
                ("compressor.ratio", 3.0),
                ("compressor.threshold", -20.0),
                ("compressor.attack", 10.0),
                ("compressor.release", 120.0),
                ("de-esser.freq", 6500.0),
                ("de-esser.max-reduction", 5.0),
                ("voice-eq.warmth", 1.0),
                ("voice-eq.warmth-freq", 180.0),
                ("voice-eq.mud-cut", -2.0),
                ("voice-eq.mud-cut-freq", 350.0),
                ("voice-eq.mud-cut-q", 1.2),
                ("voice-eq.presence", 2.0),
                ("voice-eq.presence-freq", 3500.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 1.0),
                ("voice-eq.air-freq", 11_000.0),
                on("body.enabled"),
                ("body.amount", 10.0),
                off("shine.enabled"),
            ],
        ),
        (
            "podcast-guest",
            vec![
                ("high-pass.freq", 100.0),
                ("high-pass.slope", 12.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 40.0),
                ("gate.threshold", -45.0),
                ("gate.range", 15.0),
                ("compressor.ratio", 3.5),
                ("compressor.threshold", -22.0),
                ("compressor.attack", 8.0),
                ("compressor.release", 100.0),
                ("de-esser.freq", 6000.0),
                ("de-esser.max-reduction", 6.0),
                ("voice-eq.warmth", 1.5),
                ("voice-eq.warmth-freq", 180.0),
                ("voice-eq.mud-cut", -3.0),
                ("voice-eq.mud-cut-freq", 400.0),
                ("voice-eq.mud-cut-q", 1.2),
                ("voice-eq.presence", 2.5),
                ("voice-eq.presence-freq", 3000.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 0.0),
                off("body.enabled"),
                off("shine.enabled"),
            ],
        ),
        (
            "audiobook",
            vec![
                ("high-pass.freq", 80.0),
                ("high-pass.slope", 12.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 15.0),
                ("gate.threshold", -60.0),
                ("gate.range", 6.0),
                ("compressor.ratio", 2.0),
                ("compressor.threshold", -24.0),
                ("compressor.attack", 15.0),
                ("compressor.release", 200.0),
                ("de-esser.freq", 6500.0),
                ("de-esser.max-reduction", 4.0),
                ("voice-eq.warmth", 0.0),
                ("voice-eq.mud-cut", -1.5),
                ("voice-eq.mud-cut-freq", 350.0),
                ("voice-eq.mud-cut-q", 1.2),
                ("voice-eq.presence", 1.0),
                ("voice-eq.presence-freq", 3500.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 0.0),
                off("body.enabled"),
                off("shine.enabled"),
            ],
        ),
        (
            "youtube-narration",
            vec![
                ("high-pass.freq", 90.0),
                ("high-pass.slope", 12.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 30.0),
                ("gate.threshold", -55.0),
                ("gate.range", 8.0),
                ("compressor.ratio", 3.0),
                ("compressor.threshold", -22.0),
                ("compressor.attack", 10.0),
                ("compressor.release", 120.0),
                ("de-esser.freq", 6500.0),
                ("de-esser.max-reduction", 6.0),
                ("voice-eq.warmth", 1.5),
                ("voice-eq.warmth-freq", 180.0),
                ("voice-eq.mud-cut", -2.0),
                ("voice-eq.mud-cut-freq", 350.0),
                ("voice-eq.mud-cut-q", 1.2),
                ("voice-eq.presence", 2.0),
                ("voice-eq.presence-freq", 3500.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 1.5),
                ("voice-eq.air-freq", 11_000.0),
                on("body.enabled"),
                ("body.amount", 15.0),
                on("shine.enabled"),
                ("shine.amount", 10.0),
            ],
        ),
        (
            "voice-over",
            vec![
                ("high-pass.freq", 90.0),
                ("high-pass.slope", 24.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 20.0),
                ("gate.threshold", -50.0),
                ("gate.range", 12.0),
                ("compressor.ratio", 4.0),
                ("compressor.threshold", -22.0),
                ("compressor.attack", 3.0),
                ("compressor.release", 60.0),
                ("de-esser.freq", 7000.0),
                ("de-esser.max-reduction", 8.0),
                ("voice-eq.warmth", 2.0),
                ("voice-eq.warmth-freq", 160.0),
                ("voice-eq.mud-cut", -3.0),
                ("voice-eq.mud-cut-freq", 300.0),
                ("voice-eq.mud-cut-q", 1.4),
                ("voice-eq.presence", 3.0),
                ("voice-eq.presence-freq", 5000.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", 2.5),
                ("voice-eq.air-freq", 12_000.0),
                on("body.enabled"),
                ("body.amount", 20.0),
                on("shine.enabled"),
                ("shine.amount", 20.0),
            ],
        ),
        (
            "noisy-room",
            vec![
                ("high-pass.freq", 120.0),
                ("high-pass.slope", 24.0),
                on("pop-guard.enabled"),
                ("noise-reduction.amount", 60.0),
                ("gate.threshold", -45.0),
                ("gate.range", 15.0),
                ("gate.hold", 150.0),
                ("compressor.ratio", 3.0),
                ("compressor.threshold", -20.0),
                ("compressor.attack", 10.0),
                ("compressor.release", 120.0),
                ("de-esser.freq", 6000.0),
                ("de-esser.max-reduction", 4.0),
                ("voice-eq.warmth", 0.0),
                ("voice-eq.mud-cut", -3.0),
                ("voice-eq.mud-cut-freq", 350.0),
                ("voice-eq.mud-cut-q", 1.2),
                ("voice-eq.presence", 2.0),
                ("voice-eq.presence-freq", 3500.0),
                ("voice-eq.presence-q", 1.0),
                ("voice-eq.air", -1.0),
                ("voice-eq.air-freq", 11_000.0),
                off("body.enabled"),
                off("shine.enabled"),
            ],
        ),
    ]
}

/// The loudness targets of 5.3: integrated (or RMS) level, and mono for the podcast voices.
fn targets() -> Vec<(&'static str, StudioLoudnessTarget)> {
    let lufs = |i: f32, mono: Option<f32>, tol: f32| StudioLoudnessTarget::Lufs {
        integrated_lufs: i,
        mono_lufs: mono,
        tolerance_lu: tol,
        true_peak_max_db: -1.0,
    };
    vec![
        ("natural", StudioLoudnessTarget::FollowExport),
        ("radio", lufs(-23.0, None, 0.5)),
        ("podcast-host", lufs(-16.0, Some(-19.0), 1.0)),
        ("podcast-guest", lufs(-16.0, Some(-19.0), f32::NAN)),
        (
            "audiobook",
            StudioLoudnessTarget::Rms {
                rms_db: -20.0,
                rms_min_db: -23.0,
                rms_max_db: -18.0,
                peak_max_db: -3.5,
                noise_floor_max_db: -60.0,
            },
        ),
        ("youtube-narration", lufs(-16.0, None, f32::NAN)),
        ("voice-over", lufs(-23.0, None, f32::NAN)),
        ("noisy-room", lufs(-16.0, None, f32::NAN)),
    ]
}

/// The name a screen reader hears for a parameter's control in Advanced.
fn ui_name(id: &str) -> String {
    let stage = |s: &str| match s {
        "high-pass" => "High-pass",
        "pop-guard" => "Pop guard",
        "noise-reduction" => "Noise reduction",
        "gate" => "Gate",
        "compressor" => "Compressor",
        "de-esser" => "De-esser",
        "voice-eq" => "Voice EQ",
        "body" => "Body",
        "shine" => "Shine",
        other => panic!("no stage {other}"),
    };
    let (s, key) = id.split_once('.').unwrap();
    if key == "enabled" {
        return format!("{} on", stage(s));
    }
    let info = nv_dsp::param_info(id).unwrap();
    if s == "voice-eq" || info.label.starts_with(stage(s)) {
        info.label.to_owned()
    } else {
        format!("{} {}", stage(s), info.label.to_lowercase())
    }
}

#[test]
fn the_table_matches_nv_dsp() {
    let all = table();
    assert_eq!(all.len(), 8, "the eight voices");
    for (id, values) in &all {
        let p = nv_dsp::Preset::from_id(id).unwrap_or_else(|| panic!("nv-dsp has {id}"));
        let s = p.settings();
        for (param, want) in values {
            let got = s.get(param).unwrap_or_else(|| panic!("{param}"));
            assert!(
                (got - want).abs() < 1e-4,
                "{id}: {param} is {got}, 5.3 says {want}"
            );
        }
    }
    for (id, want) in targets() {
        let got = nv_dsp::Preset::from_id(id).unwrap().target();
        match (got, want) {
            (nv_dsp::LoudnessTarget::FollowExport, StudioLoudnessTarget::FollowExport) => {}
            (
                nv_dsp::LoudnessTarget::Lufs {
                    integrated_lufs,
                    mono_lufs,
                    tolerance_lu,
                    ..
                },
                StudioLoudnessTarget::Lufs {
                    integrated_lufs: i,
                    mono_lufs: m,
                    tolerance_lu: t,
                    ..
                },
            ) => {
                assert_eq!(integrated_lufs, i, "{id}");
                assert!(m.is_none() || mono_lufs == m, "{id}: mono {mono_lufs:?}");
                assert!(
                    t.is_nan() || tolerance_lu == t,
                    "{id}: tolerance {tolerance_lu}"
                );
            }
            (
                nv_dsp::LoudnessTarget::Rms {
                    rms_db,
                    rms_min_db,
                    rms_max_db,
                    peak_max_db,
                    noise_floor_max_db,
                },
                StudioLoudnessTarget::Rms {
                    rms_db: a,
                    rms_min_db: b,
                    rms_max_db: c,
                    peak_max_db: d,
                    noise_floor_max_db: e,
                },
            ) => assert_eq!(
                (
                    rms_db,
                    rms_min_db,
                    rms_max_db,
                    peak_max_db,
                    noise_floor_max_db
                ),
                (a, b, c, d, e),
                "{id}"
            ),
            (got, want) => panic!("{id}: {got:?}, 5.3 says {want:?}"),
        }
    }
}

#[test]
fn each_builtin_voice_shows_its_values_in_advanced() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    for (id, values) in table() {
        h.state_mut().studio_act(StudioAction::ApplyVoicePreset {
            channel: TX1.into(),
            preset: id.into(),
        });
        h.run();
        let name = nv_dsp::Preset::from_id(id).unwrap().name();
        assert_eq!(
            text_value(&h, Role::ComboBox, "TX1 voice"),
            name,
            "the strip shows the voice"
        );
        for (param, want) in values {
            let label = ui_name(param);
            if param.ends_with(".enabled") {
                let on = toggled(&h, Role::Switch, &label);
                assert_eq!(on, Some(Toggled::from(want >= 0.5)), "{id}: {label}");
            } else if param == "high-pass.slope" {
                let pick = format!("{want}");
                assert_eq!(
                    toggled(&h, Role::RadioButton, &pick),
                    Some(Toggled::True),
                    "{id}: slope {pick}"
                );
            } else {
                let got = number(&h, Role::Slider, &label);
                assert!(
                    (got - f64::from(want)).abs() < 1e-3,
                    "{id}: {label} shows {got}, 5.3 says {want}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The strips
// ---------------------------------------------------------------------------------------------

/// A merged receiver: the pane says that its one strip shapes both transmitters.
#[test]
fn a_merged_receiver_says_it_is_one_voice() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    pick(&mut h, Role::Button, "TX1");
    assert!(!shows(&h, "as one voice"));
    let mixer = &mut h.state_mut().studio.mixer;
    let strip = mixer.channels.iter_mut().find(|c| c.channel == TX1);
    strip.unwrap().one_voice = true;
    h.run_steps(3);
    assert!(shows(&h, "Merged: TX1 and TX2 as one voice"));
}

#[test]
fn the_podmic_strip_has_no_software_stages() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    assert!(!channel(&h, PODMIC).software_processing_allowed);
    // The strip: level, meter and Mute, but no voice, no Compare, no gain reduction.
    assert!(has(&h, Role::Slider, "PodMic USB level"));
    assert!(has(&h, Role::Meter, "PodMic USB meter"));
    assert!(has(&h, Role::Button, "Mute PodMic USB"));
    assert!(!has(&h, Role::ComboBox, "PodMic USB voice"));
    assert!(!has(&h, Role::Button, "Compare PodMic USB"));
    assert!(!has(&h, Role::Meter, "PodMic USB gain reduction"));
    pick(&mut h, Role::Button, "PodMic USB");
    assert_eq!(h.state().studio.mixer_ui.selected.as_deref(), Some(PODMIC));
    assert!(shows(&h, "does its processing in the microphone"));
    for stage in ["Compressor on", "Gate on", "Voice EQ on", "High-pass on"] {
        assert!(!has(&h, Role::Switch, stage), "no {stage} for a PodMic");
    }
    for value in ["Compressor ratio", "Warmth", "Noise reduction", "Trim"] {
        assert!(!has(&h, Role::Slider, value), "no {value} for a PodMic");
    }
    assert!(!has(&h, Role::Button, "Copy A to B"));
    pick(&mut h, Role::RadioButton, "Simple");
    assert!(!has(&h, Role::Slider, "Warmth"));
    assert!(!has(&h, Role::Button, "Save as preset"));
}

#[test]
fn a_mic_without_a_driver_gets_the_full_strip() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    // A USB mic Norse Voice has no driver for (D17.30): software processing is allowed.
    let mut unknown = channel(&h, TX1).clone();
    unknown.channel = "pw:usb-desk-mic".into();
    unknown.label = "Desk mic".into();
    h.state_mut().studio.mixer.channels.push(unknown);
    h.run();
    assert!(has(&h, Role::ComboBox, "Desk mic voice"));
    assert!(has(&h, Role::Button, "Compare Desk mic"));
    assert!(has(&h, Role::Meter, "Desk mic gain reduction"));
    pick(&mut h, Role::Button, "Desk mic");
    advanced(&mut h);
    assert!(has(&h, Role::Switch, "Compressor on"));
    assert!(has(&h, Role::Slider, "Compressor ratio"));
}

#[test]
fn simple_and_advanced_show_their_own_controls() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let (mut h, _) = studio(&fake, size);
        assert!(!h.state().studio.advanced, "Simple first");
        assert_eq!(h.state().studio.mixer_ui.selected.as_deref(), Some(TX1));
        for s in ["Warmth", "Mud cut", "Presence", "Air", "Body", "Shine"] {
            assert!(has(&h, Role::Slider, s), "{size:?}: Simple has {s}");
        }
        assert!(has(&h, Role::Button, "Save as preset"));
        assert!(has(&h, Role::Button, "Compare TX1"));
        assert!(!has(&h, Role::Slider, "Compressor ratio"));
        assert!(!has(&h, Role::Button, "Copy A to B"));
        advanced(&mut h);
        for s in [
            "Trim on",
            "High-pass on",
            "Pop guard on",
            "Gate on",
            "Compressor on",
            "De-esser on",
            "Voice EQ on",
            "Body on",
            "Shine on",
        ] {
            assert_eq!(
                s == "Trim on",
                !has(&h, Role::Switch, s),
                "{size:?}: every stage but Trim can be switched off ({s})"
            );
        }
        for s in [
            "Trim",
            "High-pass frequency",
            "Compressor ratio",
            "De-esser frequency",
        ] {
            assert!(has(&h, Role::Slider, s), "{size:?}: Advanced has {s}");
        }
        // The Voice EQ table needs 152 px of chain: in a low mixer the card keeps its curve and
        // says what it needs instead of showing half of the table.
        for s in ["Mud cut Q", "Presence frequency"] {
            assert_eq!(
                has(&h, Role::Slider, s),
                size.y > 1000.0,
                "{size:?}: Advanced Voice EQ table ({s})"
            );
        }
        assert_eq!(
            shows(&h, "Make the mixer taller to edit"),
            size.y <= 1000.0,
            "{size:?}: the low mixer says so"
        );
        assert!(has(&h, Role::Button, "Copy A to B"));
        assert!(has(&h, Role::RadioButton, "A"));
        assert!(has(&h, Role::Image, "Voice EQ curve"));
        for l in [
            "Listen to what the de-esser removes",
            "Listen to what the pop guard removes",
        ] {
            assert!(has(&h, Role::Button, l), "{size:?}: {l}");
        }
        assert!(
            !has(
                &h,
                Role::Button,
                "Listen to what the noise reduction removes"
            ),
            "{size:?}: the low-delay branch has no noise reduction to listen to (F4)"
        );
        assert!(shows(&h, " late, on every channel"), "the delay line");
        assert!(!has(&h, Role::Button, "Save as preset"));
    }
}

#[test]
fn the_delay_line_says_how_late_the_recording_is_not_the_listening() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    let want = format!(
        "Recorded {} late, on every channel; low-delay listening skips it",
        recording_delay_text()
    );
    assert!(shows(&h, &want), "{want}");
    assert!(
        !shows(&h, "when you listen to the mix"),
        "listening does not add the chain's delay (F9)"
    );
    // The same for every strip, whatever its chain has switched on now.
    for c in &mut h.state_mut().studio.mixer.channels {
        c.latency_ms = 0.0;
    }
    h.run();
    assert!(shows(&h, &want), "{want}");
}

#[test]
fn faders_meters_and_sliders_have_names_and_values() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    let fader = h.get_by_role_and_label(Role::Slider, "TX1 level");
    let n = fader.accesskit_node();
    assert_eq!(n.numeric_value(), Some(0.0));
    assert_eq!(n.min_numeric_value(), Some(-60.0));
    assert_eq!(n.max_numeric_value(), Some(12.0));
    assert!(has(&h, Role::Slider, "Mix level"));
    for m in ["TX1 meter", "TX2 meter", "PodMic USB meter", "Mix meter"] {
        assert!(
            text_value(&h, Role::Meter, m).starts_with("Not measuring"),
            "{m} in idle"
        );
    }
    assert!(has(&h, Role::Meter, "TX1 gain reduction"));
    assert_eq!(text_value(&h, Role::ComboBox, "TX1 voice"), "Podcast host");
    assert_eq!(
        number(&h, Role::Slider, "Presence"),
        2.0,
        "the tone slider reads its value"
    );
    // While a take is open the meters read.
    h.state_mut().studio_act(StudioAction::Record {
        name: None,
        count_in_secs: None,
    });
    h.run();
    for _ in 0..3 {
        h.step();
    }
    let tx1 = text_value(&h, Role::Meter, "TX1 meter");
    assert!(tx1.contains("dBFS peak") && tx1.contains("RMS"), "{tx1}");
    assert!(
        tx1.contains("target \u{2212}16.0 LUFS"),
        "the preset's target: {tx1}"
    );
    let m = h.get_by_role_and_label(Role::Meter, "TX1 meter");
    let peak = m.accesskit_node().numeric_value().expect("a level");
    assert!((-60.0..=0.0).contains(&peak), "{peak}");
    assert!(text_value(&h, Role::Meter, "Mix meter").contains("LUFS short-term"));
    assert!(text_value(&h, Role::Meter, "TX1 gain reduction").contains("dB gain reduction"));
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

// ---------------------------------------------------------------------------------------------
// Sending
// ---------------------------------------------------------------------------------------------

#[test]
fn a_fader_drag_sends_a_few_values_a_second_and_the_last_on_release() {
    let fake = FakeSystem::new();
    let fps = 60.0;
    let (mut h, log) = studio_at(&fake, vec2(1920.0, 1080.0), 1.0 / fps);
    let r = h.get_by_role_and_label(Role::Slider, "TX1 level").rect();
    let start = r.center();
    h.hover_at(start);
    h.step();
    h.drag_at(start);
    h.step();
    let sets = |log: &Log| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|q| {
                matches!(
                    q,
                    Request::StudioMixerSetControl {
                        fader_db: Some(_),
                        ..
                    }
                )
            })
            .count()
    };
    // One second of dragging down, half a pixel a frame.
    let frames = fps as usize;
    for i in 1..=frames {
        h.hover_at(start + vec2(0.0, i as f32 * 0.5));
        h.step();
    }
    let during = sets(&log);
    assert!(during >= 2, "the level follows the drag ({during})");
    assert!(
        during as f64 <= 1.0 / DRAG_INTERVAL + 1.0,
        "{during} sets in one second of dragging"
    );
    let shown = number(&h, Role::Slider, "TX1 level");
    h.drop_at(start + vec2(0.0, frames as f32 * 0.5));
    h.step();
    h.run();
    let after = sets(&log);
    assert!(
        after <= during + 1,
        "one more on release at most ({during} then {after})"
    );
    let level = f64::from(channel(&h, TX1).fader_db);
    assert!(level < 0.0, "the fader went down");
    assert_eq!(level, shown, "the service has the last value");
    h.run();
    assert_eq!(sets(&log), after, "nothing after the release");
}

#[test]
fn compare_is_held_and_never_changes_the_chain() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    let before = channel(&h, TX1).clone();
    let c = h
        .get_by_role_and_label(Role::Button, "Compare TX1")
        .rect()
        .center();
    h.hover_at(c);
    h.run();
    h.drag_at(c);
    h.step();
    h.step();
    assert_eq!(h.state().studio.mixer_ui.compare.as_deref(), Some(TX1));
    assert!(channel(&h, TX1).compare);
    assert_eq!(
        toggled(&h, Role::Button, "Compare TX1"),
        Some(Toggled::True)
    );
    h.drop_at(c);
    h.step();
    h.run();
    assert_eq!(h.state().studio.mixer_ui.compare, None, "let go");
    assert!(!channel(&h, TX1).compare);
    assert_eq!(
        toggled(&h, Role::Button, "Compare TX1"),
        Some(Toggled::False)
    );
    let sent = log.lock().unwrap().clone();
    assert!(
        !sent.iter().any(changes_chain),
        "Compare sent a change: {sent:?}"
    );
    assert!(sent.contains(&Request::StudioMixerCompare {
        channel: TX1.into(),
        on: true,
    }));
    assert!(sent.contains(&Request::StudioMixerCompare {
        channel: TX1.into(),
        on: false,
    }));
    assert_eq!(channel(&h, TX1), &before, "the strip is as it was");
}

#[test]
fn mixer_toggle_compare_key_toggles_software_strip_and_respects_podmic_lockout() {
    assert_eq!(
        crate::studio::keymap::note(nv_keys::Action::MixerToggleCompare),
        None
    );
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));
    h.state_mut()
        .studio
        .keys
        .map
        .add_key(
            nv_keys::Action::MixerToggleCompare,
            nv_keys::KeyCombo::plain(nv_keys::Key::F25),
        )
        .unwrap();
    log.lock().unwrap().clear();

    // Toggle on TX1 with key.
    h.key_press(Key::F25);
    h.run();
    assert!(channel(&h, TX1).compare);
    assert_eq!(
        mixer_region(&h)
            .get_by_role_and_label(Role::Button, "Compare TX1")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );
    // Stays on across another frame without holding the button.
    h.step();
    assert!(channel(&h, TX1).compare);
    // Toggle off with key.
    h.key_press(Key::F25);
    h.run();
    assert!(!channel(&h, TX1).compare);
    assert_eq!(
        mixer_region(&h)
            .get_by_role_and_label(Role::Button, "Compare TX1")
            .accesskit_node()
            .toggled(),
        Some(Toggled::False)
    );

    // Selecting PodMic USB respects D17.6 lockout: key sends no Compare request.
    pick(&mut h, Role::Button, "PodMic USB");
    log.lock().unwrap().clear();
    h.key_press(Key::F25);
    h.run();
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioMixerCompare { .. }))
    );
    assert!(!channel(&h, PODMIC).compare);
}

#[test]
fn compare_says_it_changes_only_what_you_hear() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    let c = h
        .get_by_role_and_label(Role::Button, "Compare TX1")
        .rect()
        .center();
    h.hover_at(c);
    for _ in 0..8 {
        h.step();
    }
    assert!(
        shows(&h, "the recorded file never does"),
        "the tooltip says the recording is left alone"
    );
}

#[test]
fn listen_toggles_and_one_stage_at_a_time() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    let de = "Listen to what the de-esser removes";
    let pop = "Listen to what the pop guard removes";
    assert_eq!(toggled(&h, Role::Button, de), Some(Toggled::False));
    press(&mut h, Role::Button, de);
    assert_eq!(toggled(&h, Role::Button, de), Some(Toggled::True));
    assert_eq!(
        h.state().studio.mixer_ui.listen.as_ref().map(|l| l.stage),
        Some(nv_ipc::MixerStage::DeEsser)
    );
    assert!(shows(&h, "you hear only what the de-esser removes"));
    assert!(!shows(&h, "The service can't play it yet"));
    assert_eq!(
        channel(&h, TX1).listen_stage,
        Some(nv_ipc::MixerStage::DeEsser)
    );
    press(&mut h, Role::Button, pop);
    assert_eq!(toggled(&h, Role::Button, pop), Some(Toggled::True));
    assert_eq!(
        toggled(&h, Role::Button, de),
        Some(Toggled::False),
        "one at a time"
    );
    assert_eq!(
        channel(&h, TX1).listen_stage,
        Some(nv_ipc::MixerStage::PopGuard)
    );
    press(&mut h, Role::Button, pop);
    assert_eq!(toggled(&h, Role::Button, pop), Some(Toggled::False));
    assert!(h.state().studio.mixer_ui.listen.is_none());
    assert_eq!(channel(&h, TX1).listen_stage, None);
    // Simple hides the cards: Listen stops.
    press(&mut h, Role::Button, de);
    pick(&mut h, Role::RadioButton, "Simple");
    assert!(
        h.state().studio.mixer_ui.listen.is_none(),
        "stops when hidden"
    );
    assert_eq!(channel(&h, TX1).listen_stage, None);
    let sent = log.lock().unwrap().clone();
    assert!(!sent.iter().any(changes_chain));
    assert!(sent.contains(&Request::StudioMixerListen {
        channel: TX1.into(),
        stage: Some(nv_ipc::MixerStage::DeEsser),
    }));
    assert!(sent.contains(&Request::StudioMixerListen {
        channel: TX1.into(),
        stage: Some(nv_ipc::MixerStage::PopGuard),
    }));
    assert!(sent.contains(&Request::StudioMixerListen {
        channel: TX1.into(),
        stage: None,
    }));
}

#[test]
fn compare_and_listen_wait_for_processed_low_delay_listening_and_say_why() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    let de = "Listen to what the de-esser removes";
    let disabled = |h: &Harness<'_, NorseVoiceApp>, l: &str| {
        h.get_by_role_and_label(Role::Button, l)
            .accesskit_node()
            .is_disabled()
    };
    assert!(
        !disabled(&h, "Compare TX1") && !disabled(&h, de),
        "low delay: both work"
    );
    for mode in [Some(MonitorMode::Direct), None] {
        set_listening(&mut h, "sim-wireless-micro", mode);
        assert!(disabled(&h, "Compare TX1"), "{mode:?}");
        assert!(disabled(&h, de), "{mode:?}");
        assert!(
            disabled(&h, "Listen to what the pop guard removes"),
            "{mode:?}"
        );
        log.lock().unwrap().clear();
        h.get_by_role_and_label(Role::Button, de).click();
        h.run();
        let c = h
            .get_by_role_and_label(Role::Button, "Compare TX1")
            .rect()
            .center();
        h.hover_at(c);
        h.run();
        h.drag_at(c);
        h.step();
        h.step();
        h.drop_at(c);
        h.run();
        let sent = log.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|r| matches!(
                r,
                Request::StudioMixerListen { .. } | Request::StudioMixerCompare { .. }
            )),
            "{mode:?}: a disabled control sent {sent:?}"
        );
        assert!(h.state().studio.mixer_ui.listen.is_none());
        assert!(h.state().studio.mixer_ui.compare.is_none());
    }
    // The reason is in the tip.
    set_listening(&mut h, "sim-wireless-micro", Some(MonitorMode::Direct));
    h.get_by_role_and_label(Role::Button, "Compare TX1").hover();
    h.run();
    h.run();
    assert!(
        shows(&h, "you are listening Direct"),
        "the tip says why Compare waits"
    );
    // And it works again once the person listens "Processed, low delay".
    set_listening(
        &mut h,
        "sim-wireless-micro",
        Some(MonitorMode::ProcessedLowLatency),
    );
    assert!(!disabled(&h, "Compare TX1") && !disabled(&h, de));
}

#[test]
fn a_listen_that_is_on_can_still_be_switched_off_when_the_listening_changes() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    let de = "Listen to what the de-esser removes";
    press(&mut h, Role::Button, de);
    assert!(h.state().studio.mixer_ui.listen.is_some());
    set_listening(&mut h, "sim-wireless-micro", None);
    assert!(
        !h.get_by_role_and_label(Role::Button, de)
            .accesskit_node()
            .is_disabled(),
        "a lit Listen can be turned off"
    );
    press(&mut h, Role::Button, de);
    assert!(h.state().studio.mixer_ui.listen.is_none());
}

#[test]
fn copy_a_to_b_makes_b_the_same() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    h.state_mut().studio_act(StudioAction::MixerSet {
        channel: TX1.into(),
        param: "compressor.ratio".into(),
        value: 5.0,
    });
    h.state_mut().studio_act(StudioAction::MixerStage {
        channel: TX1.into(),
        stage: nv_ipc::MixerStage::Shine,
        enabled: true,
    });
    h.run();
    let a = channel(&h, TX1).params.clone();
    assert_eq!(param(&h, TX1, "compressor.ratio"), 5.0);
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Copy A to B");
    let sent = log.lock().unwrap().clone();
    assert_eq!(
        sent,
        vec![Request::StudioMixerCopyAb {
            channel: TX1.into(),
            from: MixerSlot::A,
            by: StudioCaller::User,
        }],
        "Copy A to B sends a single StudioMixerCopyAb request"
    );
    assert_eq!(channel(&h, TX1).slot, MixerSlot::A, "you stay on A");
    assert_eq!(channel(&h, TX1).params, a, "A is untouched");
    pick(&mut h, Role::RadioButton, "B");
    assert_eq!(channel(&h, TX1).slot, MixerSlot::B);
    assert_eq!(channel(&h, TX1).params, a, "B is the same as A");
    assert!(has(&h, Role::Button, "Copy B to A"));

    // One undo reverts SelectAb (B -> A); a second undo reverts the whole CopyAb in one step.
    h.state_mut().studio_act(StudioAction::MixerUndo);
    h.state_mut().studio_act(StudioAction::MixerUndo);
    h.run();
    pick(&mut h, Role::RadioButton, "B");
    assert_ne!(
        param(&h, TX1, "compressor.ratio"),
        5.0,
        "one undo reverted the entire copy"
    );
}

#[test]
fn a_value_out_of_range_is_refused_with_the_reason() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1920.0, 1080.0));
    advanced(&mut h);
    let ratio = param(&h, TX1, "compressor.ratio");
    h.get_by_role_and_label(Role::Slider, "Compressor ratio")
        .focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    h.event(egui::Event::Text("12".into()));
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(
        shows(&h, "Compressor ratio takes") && shows(&h, "Nothing was changed."),
        "the reason is shown"
    );
    assert_eq!(param(&h, TX1, "compressor.ratio"), ratio, "not changed");
    let sent = |log: &Log, id: &str| {
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioMixerSet { param, .. } if param == id))
    };
    assert!(!sent(&log, "compressor.ratio"), "nothing was sent");
    // The same for a width (Q), which has a field of its own.
    let q = param(&h, TX1, "voice-eq.mud-cut-q");
    h.get_by_role_and_label(Role::Slider, "Mud cut Q").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    h.event(egui::Event::Text("9".into()));
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(shows(
        &h,
        "Mud cut Q takes 0.50 to 3.00. Nothing was changed."
    ));
    assert_eq!(param(&h, TX1, "voice-eq.mud-cut-q"), q);
    assert!(!sent(&log, "voice-eq.mud-cut-q"));
    // A value in range is used, and the reason goes away.
    h.get_by_role_and_label(Role::Slider, "Compressor ratio")
        .focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    h.event(egui::Event::Text("6".into()));
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(param(&h, TX1, "compressor.ratio"), 6.0);
    assert!(!shows(&h, "Nothing was changed."));
}

#[test]
fn the_mixer_works_from_the_keyboard() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::Slider, "TX1 level").focus();
    h.run();
    h.key_press(Key::ArrowUp);
    h.run();
    assert_eq!(channel(&h, TX1).fader_db, 0.5, "half a dB up");
    h.key_press(Key::ArrowDown);
    h.key_press(Key::ArrowDown);
    h.run();
    assert_eq!(channel(&h, TX1).fader_db, -0.5);
    h.get_by_role_and_label(Role::Button, "Mute TX1").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(channel(&h, TX1).mute);
    h.get_by_role_and_label(Role::Slider, "Presence").focus();
    h.run();
    let before = param(&h, TX1, "voice-eq.presence");
    h.key_press(Key::ArrowRight);
    h.run();
    assert!(
        param(&h, TX1, "voice-eq.presence") > before,
        "the tone slider moves"
    );
    assert!(
        h.state().studio.mixer_ui.marks.is_empty(),
        "what you change is never marked as the assistant's"
    );
}

#[test]
fn the_person_can_change_the_mixer_while_recording() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    h.state_mut()
        .studio_act(StudioAction::AllowAgentMixer(false));
    h.state_mut().studio_act(StudioAction::Record {
        name: None,
        count_in_secs: None,
    });
    h.run();
    assert!(h.state().studio.is_live());
    pick(&mut h, Role::Button, "Mute TX1");
    assert!(channel(&h, TX1).mute, "the lock is for the assistant only");
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn a_change_by_the_assistant_is_marked_on_its_strip() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    assert!(!has(&h, Role::Button, "Changed by the assistant"));
    as_assistant(
        &mut h,
        Request::StudioMixerSet {
            channel: TX1.into(),
            param: "voice-eq.presence".into(),
            value: 4.0,
            by: StudioCaller::Agent,
        },
    );
    assert_eq!(param(&h, TX1, "voice-eq.presence"), 4.0);
    let marks = &h.state().studio.mixer_ui.marks;
    assert_eq!(marks.len(), 1, "{marks:?}");
    assert_eq!(marks[0].channel, TX1);
    assert!(marks[0].what.contains("Presence"), "{}", marks[0].what);
    assert!(has(&h, Role::Button, "Changed by the assistant"));
    // Clicking the mark takes it back.
    pick(&mut h, Role::Button, "Changed by the assistant");
    assert_eq!(param(&h, TX1, "voice-eq.presence"), 2.0, "undone");
    assert!(!has(&h, Role::Button, "Changed by the assistant"));
}

#[test]
fn what_the_window_asks_for_is_its_own() {
    let mut v = crate::studio::StudioView::default();
    let _ = v.requests_for(StudioAction::MixerSet {
        channel: TX1.into(),
        param: "voice-eq.air".into(),
        value: 1.0,
    });
    let state = nv_ipc::MixerState::default();
    v.mixer = state.clone();
    v.on_event(
        Event::StudioMixerParamChanged {
            channel: TX1.into(),
            param: "voice-eq.air".into(),
            value: 1.0,
            by: None,
            step_id: None,
        },
        100.0,
    );
    assert!(v.mixer_ui.marks.is_empty());
}

#[test]
fn assistant_badge_uses_real_by_and_step_id_and_ignores_user_events() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    // Even if this window never asked, an external User event (e.g. CLI) must NOT get an
    // Assistant badge.
    as_assistant(
        &mut h,
        Request::StudioMixerSet {
            channel: TX1.into(),
            param: "voice-eq.presence".into(),
            value: 3.0,
            by: StudioCaller::User,
        },
    );
    assert_eq!(param(&h, TX1, "voice-eq.presence"), 3.0);
    assert!(h.state().studio.mixer_ui.marks.is_empty());
    assert!(
        mixer_region(&h)
            .query_all_by_role_and_label(Role::Button, "Changed by the assistant")
            .next()
            .is_none()
    );

    // Conversely, even right after the user touched TX1, an Agent event DOES get marked.
    h.state_mut().studio_act(StudioAction::MixerSet {
        channel: TX1.into(),
        param: "voice-eq.warmth".into(),
        value: 2.5,
    });
    h.run();
    as_assistant(
        &mut h,
        Request::StudioMixerSet {
            channel: TX1.into(),
            param: "voice-eq.presence".into(),
            value: 4.0,
            by: StudioCaller::Agent,
        },
    );
    assert_eq!(h.state().studio.mixer_ui.marks.len(), 1);
    assert!(h.state().studio.mixer_ui.marks[0].step_id.is_some());
    assert!(
        mixer_region(&h)
            .query_all_by_role_and_label(Role::Button, "Changed by the assistant")
            .next()
            .is_some()
    );

    // An Agent StudioMixerChanged (e.g. fader change) also attributes cleanly.
    as_assistant(
        &mut h,
        Request::StudioMixerSetControl {
            channel: MIX.into(),
            fader_db: Some(-2.0),
            pan: None,
            mute: None,
            solo: None,
            by: StudioCaller::Agent,
        },
    );
    assert!(
        h.state()
            .studio
            .mixer_ui
            .marks
            .iter()
            .any(|m| m.channel == MIX && m.what.contains("Level"))
    );
}

#[test]
fn mix_limiter_gain_reduction_and_cpu_pct_surface_in_ui() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    h.state_mut().studio_act(StudioAction::Record {
        name: None,
        count_in_secs: None,
    });
    h.run();
    for _ in 0..3 {
        h.step();
    }
    let mix_gr = mixer_region(&h)
        .get_by_role_and_label(Role::Meter, "Mix gain reduction")
        .accesskit_node()
        .value()
        .unwrap()
        .to_string();
    assert!(
        mix_gr.contains("1.8 dB gain reduction"),
        "mix limiter gain reduction on Mix strip: {mix_gr}"
    );

    advanced(&mut h);
    // Any live mixer update from the demo populates cpu_pct.
    h.state_mut().studio_act(StudioAction::MixerSet {
        channel: TX1.into(),
        param: "voice-eq.presence".into(),
        value: 2.5,
    });
    h.run();
    assert!(
        shows(
            &h,
            &format!(
                "Recorded {} late, on every channel; low-delay listening skips it \u{b7} CPU 2.4%",
                recording_delay_text()
            )
        ),
        "CPU% alongside latency readout"
    );

    pick(&mut h, Role::Button, "Mix");
    let card_gr = mixer_region(&h)
        .get_by_role_and_label(Role::Meter, "Mix limiter gain reduction")
        .accesskit_node()
        .value()
        .unwrap()
        .to_string();
    assert!(
        card_gr.contains("1.8"),
        "mix limiter card gain reduction: {card_gr}"
    );
    assert!(shows(&h, "The mix limiter adds 1.5 ms \u{b7} CPU 2.4%"));
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn presets_are_saved_renamed_and_deleted_with_undo() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1920.0, 1080.0));
    let builtin = h.state().studio.presets.len();
    pick(&mut h, Role::Button, "Save as preset");
    h.get_by_label("Preset name").focus();
    h.run();
    h.get_by_label("Preset name").type_text("Radio");
    h.run();
    pick(&mut h, Role::Button, "Save");
    assert!(
        shows(&h, "is a built-in preset"),
        "a built-in name is refused"
    );
    h.get_by_label("Preset name").focus();
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_label("Preset name").type_text("My booth");
    h.run();
    pick(&mut h, Role::Button, "Save");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioSaveVoicePreset {
                name,
                values: Some(vals),
                ..
            } if name == "My booth" && !vals.is_empty()
        )),
        "Save sends explicit values"
    );
    assert_eq!(text_value(&h, Role::ComboBox, "TX1 voice"), "My booth");
    assert_eq!(h.state().studio.presets.len(), builtin + 1);
    // Rename.
    pick(&mut h, Role::Button, "Rename preset");
    h.get_by_label("Preset name").focus();
    h.run();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_label("Preset name").type_text("Booth");
    h.run();
    pick(&mut h, Role::Button, "Rename");
    assert!(h.state().studio.presets.iter().any(|p| p.name == "Booth"));
    // Delete sends StudioDeleteVoicePreset at once; Undo sends StudioRestoreVoicePreset.
    pick(&mut h, Role::Button, "Delete preset");
    assert!(shows(&h, "Deleted \"Booth\""));
    let deleted_count = |log: &Log| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|r| matches!(r, Request::StudioDeleteVoicePreset { .. }))
            .count()
    };
    assert_eq!(deleted_count(&log), 1, "deleted immediately in service");
    assert_eq!(h.state().studio.presets.len(), builtin);
    pick(&mut h, Role::Button, "Undo delete");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioRestoreVoicePreset { id } if id == "my-booth"
        )),
        "Undo delete restores through the service"
    );
    assert_eq!(h.state().studio.presets.len(), builtin + 1);
    assert!(!shows(&h, "Deleted \"Booth\""));
    // Re-apply the restored preset, delete it again, and let the undo notice time out without
    // sending a second delete.
    h.state_mut().studio_act(StudioAction::ApplyVoicePreset {
        channel: TX1.into(),
        preset: "my-booth".into(),
    });
    h.run();
    pick(&mut h, Role::Button, "Delete preset");
    assert_eq!(deleted_count(&log), 2);
    for _ in 0..((UNDO_DELETE_SECS / 0.25) as usize + 2) {
        h.step();
    }
    h.run();
    assert_eq!(deleted_count(&log), 2);
    assert!(!shows(&h, "Deleted \"Booth\""));
    assert_eq!(h.state().studio.presets.len(), builtin);
}

// ---------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------

#[test]
fn loudness_target_moves_to_meter_tooltip_and_assistant_badge_shows_when_applicable() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio(&fake, vec2(1280.0, 720.0));

    // Point 4: no loudness target text in the mixer footer; no assistant badge while idle & off.
    assert!(!shows(&h, "Target \u{2212}16 LUFS"));
    assert!(!shows(&h, "Target follows the export preset"));
    assert!(!has(&h, Role::Button, "Assistant while recording"));
    assert!(!shows(&h, "Assistant while recording"));

    // Hovering over TX1 meter in idle shows the preset's loudness target in the tooltip.
    let tx1_meter = h
        .get_by_role_and_label(Role::Meter, "TX1 meter")
        .rect()
        .center();
    h.hover_at(tx1_meter);
    for _ in 0..8 {
        h.step();
    }
    assert!(
        shows(
            &h,
            "Target \u{2212}16 LUFS (\u{2212}19 mono), \u{2264} \u{2212}1 dBTP"
        ),
        "TX1 meter tooltip should contain full loudness target"
    );

    // Hovering over PodMic USB meter shows it follows the export preset.
    let pod_meter = h
        .get_by_role_and_label(Role::Meter, "PodMic USB meter")
        .rect()
        .center();
    h.hover_at(pod_meter);
    for _ in 0..8 {
        h.step();
    }
    assert!(
        shows(&h, "Target follows the export preset"),
        "PodMic meter tooltip should say target follows export preset"
    );

    // Also works on the folded horizontal meter in Compact mode.
    h.set_size(vec2(640.0, 440.0));
    h.run();
    let tx1_hmeter = h
        .get_by_role_and_label(Role::Meter, "TX1 meter")
        .rect()
        .center();
    h.hover_at(tx1_hmeter);
    for _ in 0..8 {
        h.step();
    }
    assert!(
        shows(
            &h,
            "Target \u{2212}16 LUFS (\u{2212}19 mono), \u{2264} \u{2212}1 dBTP"
        ),
        "Folded TX1 meter tooltip should contain loudness target"
    );
    h.set_size(vec2(1280.0, 720.0));
    h.run();

    // While recording, "Assistant while recording" appears as a compact toggleable badge and the
    // live meter tooltip keeps the loudness target.
    h.state_mut().studio_act(StudioAction::Record {
        name: None,
        count_in_secs: None,
    });
    h.run();
    for _ in 0..4 {
        h.step();
    }
    assert_eq!(
        toggled(&h, Role::Button, "Assistant while recording"),
        Some(Toggled::False)
    );
    let tx1_meter = h
        .get_by_role_and_label(Role::Meter, "TX1 meter")
        .rect()
        .center();
    h.hover_at(tx1_meter);
    for _ in 0..8 {
        h.step();
    }
    assert!(shows(&h, "dBFS peak") && shows(&h, "Target \u{2212}16 LUFS"));

    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Assistant while recording");
    assert_eq!(
        toggled(&h, Role::Button, "Assistant while recording"),
        Some(Toggled::True)
    );
    assert!(h.state().studio.mixer.allow_agent_during_recording);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioSetAgentMixerInRecording { allow: true }))
    );

    // Stopping keeps the badge visible while assistant permission remains enabled; turning it
    // off hides the badge again in idle.
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
    assert_eq!(
        toggled(&h, Role::Button, "Assistant while recording"),
        Some(Toggled::True)
    );
    pick(&mut h, Role::Button, "Assistant while recording");
    assert!(!h.state().studio.mixer.allow_agent_during_recording);
    assert!(!has(&h, Role::Button, "Assistant while recording"));
    assert!(!shows(&h, "Assistant while recording"));
}

#[test]
fn mixer_accesskit_names_are_globally_unique() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    for live in [false, true] {
        if live {
            h.state_mut().studio_act(StudioAction::Record {
                name: None,
                count_in_secs: None,
            });
            h.run();
            for _ in 0..3 {
                h.step();
            }
        }
        for (adv, sel) in [(false, TX1), (true, TX1), (true, MIX), (false, PODMIC)] {
            h.state_mut().studio.advanced = adv;
            h.state_mut().studio.mixer_ui.selected = Some(sel.into());
            h.run();
            let mut seen = std::collections::HashSet::new();
            for role in [
                Role::Button,
                Role::Slider,
                Role::Switch,
                Role::ComboBox,
                Role::Meter,
                Role::TextInput,
                Role::RadioButton,
            ] {
                for node in h.query_all_by_role(role) {
                    let label = super::ui_tests::label_of(&node);
                    if label.is_empty() {
                        continue;
                    }
                    assert!(
                        seen.insert((role, label.clone())),
                        "duplicate AccessKit ({role:?}, {label:?}) at live={live}, adv={adv}, sel={sel}"
                    );
                }
            }
        }
        if live {
            h.state_mut().studio_act(StudioAction::Stop);
            h.run();
        }
    }
}

#[test]
fn the_idle_mixer_asks_for_no_repaints() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        for adv in [false, true] {
            let (mut h, _) = studio(&fake, size);
            h.state_mut().studio.advanced = adv;
            h.state_mut().studio.mixer_ui.selected = Some(if adv { TX1 } else { PODMIC }.into());
            if let Err(e) = h.try_run() {
                panic!("{size:?} advanced {adv}: the idle mixer keeps asking for repaints: {e}");
            }
            h.step();
            assert_eq!(repaint_delay(&h), Duration::MAX, "{size:?} advanced {adv}");
            assert!(!h.ctx.has_requested_repaint());
        }
    }
}

#[test]
fn the_folded_mixer_shows_real_meters() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Fold");
    assert!(has(&h, Role::Meter, "TX1 meter"));
    assert!(has(&h, Role::Meter, "Mix meter"));
    assert!(has(&h, Role::Button, "Mute TX1"));
    h.state_mut().studio_act(StudioAction::Record {
        name: None,
        count_in_secs: None,
    });
    h.run();
    for _ in 0..3 {
        h.step();
    }
    assert!(text_value(&h, Role::Meter, "TX1 meter").contains("dBFS peak"));
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
}

#[test]
fn snapshots_of_the_mixer_when_asked() {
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
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        if size.x < 900.0 {
            // Compact: the meter line, then the strips over the tracks.
            save(&mut h, "mixer-line");
            pick(&mut h, Role::Button, "Open mixer");
        }
        // Recording, so the meters read.
        h.state_mut().studio_act(StudioAction::Record {
            name: None,
            count_in_secs: None,
        });
        h.run();
        for _ in 0..4 {
            h.step();
        }
        save(&mut h, "mixer-simple");
        h.state_mut().studio.advanced = true;
        h.run();
        save(&mut h, "mixer-advanced");
        h.state_mut().studio.layout.transcript = true;
        h.run();
        save(&mut h, "mixer-advanced-transcript");
        h.state_mut().studio.layout.transcript = false;
        h.run();
        h.state_mut().studio.mixer_ui.selected = Some(PODMIC.into());
        h.run();
        save(&mut h, "mixer-podmic");
        h.state_mut().studio.mixer_ui.selected = Some(MIX.into());
        h.run();
        save(&mut h, "mixer-mix");
        // Paused: the mix meter is an estimate (no lufs_i), in Simple and Advanced.
        h.state_mut().studio_act(StudioAction::Pause);
        h.run();
        for _ in 0..3 {
            h.step();
        }
        save(&mut h, "mixer-mix-estimated-advanced");
        h.state_mut().studio.advanced = false;
        h.run();
        save(&mut h, "mixer-mix-estimated-simple");
        h.state_mut().studio_act(StudioAction::Stop);
        h.run();
    }
}

#[test]
fn advanced_chain_cards_titles_eq_and_scrollbars_at_all_sizes() {
    let fake = FakeSystem::new();
    let stages = [
        "Trim",
        "High-pass",
        "Pop guard",
        "Noise reduction",
        "Gate",
        "Compressor",
        "De-esser",
        "Voice EQ",
        "Body",
        "Shine",
    ];
    // Test both: (a) default studio window sizes (1280x720, 1920x1080, 2000x1020, 2560x1440),
    // and (b) tall mixer_height (384 / 588 px) where layout::arrange grants full chain height
    // (as after merging a13-height), exercising 1-row horizontal scroll+fade vs 2-row wrapped.
    let tall_cases = [
        (vec2(1280.0, 1240.0), 388.0, true),
        (vec2(1920.0, 1240.0), 388.0, true),
        (vec2(2000.0, 1800.0), 588.0, false),
        (vec2(2560.0, 1800.0), 588.0, false),
    ];

    for (size, target_h, expect_h_scroll) in tall_cases {
        let (mut h, _) = studio(&fake, size);
        advanced(&mut h);
        // Verify default content-measured height (no manual divider drag) first when wrapping.
        if !expect_h_scroll {
            let auto_scrollbars: Vec<Rect> = mixer_region(&h)
                .query_all_by_role(Role::ScrollBar)
                .map(|n| n.rect())
                .collect();
            assert_eq!(
                auto_scrollbars.len(),
                0,
                "{size:?}: auto-measured Advanced height needs zero scrollbars, got {auto_scrollbars:?}"
            );
        }
        h.state_mut().studio.layout.mixer_height = target_h;
        h.state_mut().studio.layout.mixer_advanced_h = Some(target_h);
        h.run();
        h.step();

        let mixer_node = mixer_region(&h);
        let mixer_r = mixer_node.rect();
        assert!(
            (mixer_r.height() - target_h).abs() <= 4.0,
            "{size:?}: expected mixer_h ~{target_h}, got {}",
            mixer_r.height()
        );
        let pane_node = mixer_node.get_by_role_and_label(Role::Group, "TX1 settings");
        let pane_r = pane_node.rect();
        let pane_body = Rect::from_min_max(
            pos2(pane_r.left(), pane_r.top() + 36.0),
            pos2(pane_r.right(), pane_r.bottom() - 28.0),
        );

        let scrollbars: Vec<Rect> = mixer_node
            .query_all_by_role(Role::ScrollBar)
            .map(|n| n.rect())
            .collect();
        assert_eq!(
            scrollbars.len(),
            0,
            "{size:?}: the chain pages in whole cards and has no scrollbar, got {scrollbars:?}"
        );
        // A chain that pages ends in a `+N ›` chip; a wrapped one has none.
        assert_eq!(
            h.query_all_by_role(Role::Button).any(|n| n
                .accesskit_node()
                .label()
                .is_some_and(|l| l == "More stages")),
            expect_h_scroll,
            "{size:?}: the +N chip"
        );

        let mut by_top: Vec<(i32, Vec<Rect>)> = Vec::new();
        // Trim is a row of the High-pass card, not a card.
        let hp = pane_node
            .get_by_role_and_label(Role::Group, "High-pass")
            .rect();
        let trim = pane_node.get_by_role_and_label(Role::Group, "Trim").rect();
        assert!(
            hp.expand(0.5).contains_rect(trim),
            "{size:?}: Trim sits in High-pass"
        );
        for title in stages.iter().filter(|t| **t != "Trim") {
            let card_r = pane_node.get_by_role_and_label(Role::Group, title).rect();
            let top_key = card_r.top().round() as i32;
            if let Some((_, list)) = by_top.iter_mut().find(|(t, _)| (*t - top_key).abs() <= 1) {
                list.push(card_r);
            } else {
                by_top.push((top_key, vec![card_r]));
            }
            let title_font = crate::look_pro::font(&h.ctx, crate::look_pro::Weight::SemiBold, 13.0);
            let title_need = h.ctx.fonts_mut(|f| {
                f.layout_no_wrap((*title).to_owned(), title_font, egui::Color32::WHITE)
                    .size()
                    .x
            });
            let title_avail = (card_r.width() - 12.0 - 22.0 - 40.0).max(0.0);
            assert!(
                title_need <= title_avail + 0.5,
                "{size:?}: title {title:?} truncated (need {title_need:.1} > avail {title_avail:.1})"
            );
        }
        for (row_top, rects) in &by_top {
            let h0 = rects[0].height();
            for r in rects {
                assert!(
                    (r.height() - h0).abs() <= 1.0,
                    "{size:?} row@{row_top}: unequal card heights ({} vs {h0})",
                    r.height()
                );
            }
        }
        if expect_h_scroll {
            assert_eq!(by_top.len(), 1, "{size:?}: expected 1 horizontal row");
        } else {
            assert_eq!(by_top.len(), 2, "{size:?}: expected 2 wrapped rows");
        }

        for role in [
            Role::Button,
            Role::Slider,
            Role::Switch,
            Role::ComboBox,
            Role::RadioButton,
            Role::TextInput,
        ] {
            for n in pane_node.query_all_by_role(role) {
                let r = n.rect();
                let label = super::ui_tests::label_of(&n);
                if matches!(
                    label.as_str(),
                    "A" | "B"
                        | "Copy A to B"
                        | "Undo mixer change"
                        | "Redo mixer change"
                        | "Assistant while recording"
                ) {
                    continue;
                }
                for sb in &scrollbars {
                    assert!(
                        !sb.intersects(r),
                        "{size:?}: {role:?} {label:?} ({r:?}) overlaps scrollbar {sb:?}"
                    );
                }
                assert!(
                    r.top() >= pane_body.top() - 0.5 && r.bottom() <= pane_body.bottom() + 0.5,
                    "{size:?}: {role:?} {label:?} ({r:?}) clipped vertically outside {pane_body:?}"
                );
                if !expect_h_scroll {
                    assert!(
                        r.left() >= pane_body.left() - 0.5 && r.right() <= pane_body.right() + 0.5,
                        "{size:?}: {role:?} {label:?} ({r:?}) clipped horizontally outside {pane_body:?}"
                    );
                }
            }
        }

        let eq_r = pane_node
            .get_by_role_and_label(Role::Image, "Voice EQ curve")
            .rect();
        assert!(
            eq_r.height() >= 76.0 && eq_r.width() >= 140.0,
            "{size:?}: Voice EQ curve too small: {eq_r:?}"
        );
        assert_eq!(repaint_delay(&h), Duration::MAX, "{size:?}: idle repaint");
    }

    // Default window sizes (1280x720, 1920x1080, 2000x1020, 2560x1440): no visible control
    // overlaps any Norse scrollbar, titles stay untruncated, Voice EQ curve >= 76 px, Listen
    // causes zero vertical card jump, and idle repaints remain Duration::MAX.
    for size in [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
        vec2(2560.0, 1440.0),
    ] {
        let (mut app_h, _) = studio(&fake, size);
        advanced(&mut app_h);
        app_h.step();
        let trim_top_before = app_h
            .get_by_role_and_label(Role::Group, "Trim")
            .rect()
            .top();
        press(
            &mut app_h,
            Role::Button,
            "Listen to what the pop guard removes",
        );
        let trim_top_after = app_h
            .get_by_role_and_label(Role::Group, "Trim")
            .rect()
            .top();
        assert!(
            (trim_top_before - trim_top_after).abs() < 0.5,
            "{size:?}: toggling Listen must not shift cards vertically ({trim_top_before} -> {trim_top_after})"
        );
        press(
            &mut app_h,
            Role::Button,
            "Listen to what the pop guard removes",
        );

        let app_pane = mixer_region(&app_h).get_by_role_and_label(Role::Group, "TX1 settings");
        let app_sbs: Vec<Rect> = mixer_region(&app_h)
            .query_all_by_role(Role::ScrollBar)
            .map(|n| n.rect())
            .collect();
        for sb in &app_sbs {
            assert!(
                (sb.width() - nv_look::SCROLLBAR_THICKNESS).abs() < 0.5
                    || (sb.height() - nv_look::SCROLLBAR_THICKNESS).abs() < 0.5,
                "{size:?}: app scrollbar thickness should match nv_look: {sb:?}"
            );
        }
        for title in stages {
            let card_node = app_pane.get_by_role_and_label(Role::Group, title);
            let card_r = card_node.rect();
            let title_font =
                crate::look_pro::font(&app_h.ctx, crate::look_pro::Weight::SemiBold, 13.0);
            let title_need = app_h.ctx.fonts_mut(|f| {
                f.layout_no_wrap((*title).to_owned(), title_font, egui::Color32::WHITE)
                    .size()
                    .x
            });
            let title_avail = (card_r.width() - 12.0 - 22.0 - 40.0).max(0.0);
            assert!(
                title_need <= title_avail + 0.5,
                "{size:?}: title {title:?} truncated (need {title_need:.1} > avail {title_avail:.1})"
            );
            let rows_clip = Rect::from_min_max(
                pos2(card_r.left() + 6.0, card_r.top() + 34.0),
                pos2(card_r.right() - 6.0, card_r.bottom() - 6.0),
            );
            for role in [Role::Button, Role::Slider, Role::Switch, Role::RadioButton] {
                for n in card_node.query_all_by_role(role) {
                    let r = n.rect();
                    let clipped = r.intersect(rows_clip);
                    if clipped.width() <= 0.0 || clipped.height() <= 0.0 {
                        continue;
                    }
                    for sb in &app_sbs {
                        assert!(
                            !sb.intersects(clipped),
                            "{size:?}: visible part of {:?} ({clipped:?}) overlaps scrollbar {sb:?}",
                            super::ui_tests::label_of(&n)
                        );
                    }
                }
            }
        }
        let eq_r = app_pane
            .get_by_role_and_label(Role::Image, "Voice EQ curve")
            .rect();
        assert!(
            eq_r.height() >= 76.0 && eq_r.width() >= 140.0,
            "{size:?}: Voice EQ curve too small: {eq_r:?}"
        );
        assert_eq!(
            repaint_delay(&app_h),
            Duration::MAX,
            "{size:?}: idle repaint"
        );
    }
}

#[test]
fn snapshots_a13_chain_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for scale in [1.0_f32, 1.25, 2.0] {
        for size in [
            vec2(1280.0, 720.0),
            vec2(1920.0, 1080.0),
            vec2(2000.0, 1020.0),
            vec2(2560.0, 1440.0),
        ] {
            let guard = GuardBuilder::new("nv-app-a13-snap")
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
            pick(&mut h, Role::Tab, "Recording studio");
            h.state_mut().studio.advanced = true;
            h.run();
            let tag = format!("{}x{}-s{scale}", size.x, size.y);
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("a13-adv-{tag}.png")))
                .unwrap();
        }
        // Also render full 1-row (1280-wide) and 2-row wrapped (2000-wide) Advanced studio views.
        for (size, target_h, label) in [
            (vec2(1280.0, 1240.0), 388.0, "full-1row-1280"),
            (vec2(2000.0, 1800.0), 588.0, "full-2row-2000"),
        ] {
            let guard = GuardBuilder::new("nv-app-a13-full")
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
            pick(&mut h, Role::Tab, "Recording studio");
            h.state_mut().studio.advanced = true;
            h.state_mut().studio.layout.mixer_height = target_h;
            h.run();
            let img = h.render().expect("render full Advanced mixer with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("a13-adv-{label}-s{scale}.png")))
                .unwrap();
        }
    }
}

#[test]
fn snapshots_a13_polish_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    let sizes = [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
        vec2(2560.0, 1440.0),
    ];
    let build_wgpu = |size: egui::Vec2, scale: f32, tracks: usize| {
        let guard = GuardBuilder::new("nv-app-a13-polish-snap")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .with_pixels_per_point(scale)
            .wgpu()
            .build_eframe(move |cc| {
                let backend =
                    DemoBackend::with_guard(guard, DemoSetup::default()).with_tracks(tracks);
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h
    };
    let save = |h: &mut Harness<'_, NorseVoiceApp>, file: String| {
        let img = h.render().expect("render with wgpu");
        super::design_review_tests::on_canvas(&img)
            .save(dir.join(file))
            .unwrap();
    };

    // 1. Default divider across all 4 sizes, 3 scales, Simple & Advanced.
    for scale in [1.0_f32, 1.25, 2.0] {
        for size in sizes {
            let mut h = build_wgpu(size, scale, 3);
            let tag = format!("{}x{}-s{scale}", size.x, size.y);
            save(&mut h, format!("polish-simple-def-{tag}.png"));
            advanced(&mut h);
            save(&mut h, format!("polish-adv-def-{tag}.png"));
        }
    }

    // 2. Divider min (fully up) and max (fully down) across all 4 sizes, Simple & Advanced.
    for size in sizes {
        let mut h = build_wgpu(size, 1.0, 3);
        let sp = h
            .get_by_role_and_label(Role::Splitter, "Mixer height")
            .accesskit_node();
        let min_h = sp.min_numeric_value().unwrap() as f32;
        let max_h = sp.max_numeric_value().unwrap() as f32;
        let _ = sp;
        let tag = format!("{}x{}", size.x, size.y);

        h.state_mut().studio.layout.mixer_simple_h = Some(min_h);
        h.run();
        save(&mut h, format!("polish-simple-min-{tag}.png"));
        h.state_mut().studio.layout.mixer_simple_h = Some(max_h);
        h.run();
        save(&mut h, format!("polish-simple-max-{tag}.png"));

        advanced(&mut h);
        let sp = h
            .get_by_role_and_label(Role::Splitter, "Mixer height")
            .accesskit_node();
        let adv_min = sp.min_numeric_value().unwrap() as f32;
        let adv_max = sp.max_numeric_value().unwrap() as f32;
        h.state_mut().studio.layout.mixer_advanced_h = Some(adv_min);
        h.run();
        save(&mut h, format!("polish-adv-min-{tag}.png"));
        h.state_mut().studio.layout.mixer_advanced_h = Some(adv_max);
        h.run();
        save(&mut h, format!("polish-adv-max-{tag}.png"));
    }

    // 3. 1 to 6 tracks in Simple & Advanced at 1280x720 and 2000x1020.
    for tracks in 1..=6 {
        for size in [vec2(1280.0, 720.0), vec2(2000.0, 1020.0)] {
            let mut h = build_wgpu(size, 1.0, tracks);
            let tag = format!("{tracks}tr-{}x{}", size.x, size.y);
            save(&mut h, format!("polish-simple-{tag}.png"));
            advanced(&mut h);
            save(&mut h, format!("polish-adv-{tag}.png"));
        }
    }
}

#[test]
fn dual_monitoring_warning_shows_in_strip_pane_and_clears_when_either_side_turns_off() {
    let fake = FakeSystem::new();
    let (mut h, _) = studio(&fake, vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "PodMic USB");
    assert_eq!(h.state().studio.tester.direct_monitor(PODMIC), Some(true));
    assert!(!shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));

    // Enable software monitoring for PodMic USB while hardware monitor.direct is on.
    h.state_mut().studio.on_event(
        nv_ipc::Event::MonitorStatus {
            status: Box::new(nv_ipc::MonitorStatus {
                device: PODMIC.into(),
                enabled: true,
                mode: nv_ipc::MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                feedback_tripped: false,
                latency_ms: Some(5.3),
                output: None,
                warnings: Vec::new(),
                blocked_reason: None,
                requested_quantum: Some(256),
                actual_quantum: Some(256),
                realtime_priority: Some(true),
                lower_delay_available: Some(true),
            }),
        },
        0.0,
    );
    h.run();
    assert!(
        shows(&h, "Direct monitoring is on in the mic while listening"),
        "PodMic strip pane should warn about active dual monitoring"
    );

    // Mix strip also warns, while Wireless Micro TX1 (no direct monitoring) does not.
    pick(&mut h, Role::Button, "Mix");
    assert!(shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));
    pick(&mut h, Role::Button, "TX1");
    assert!(!shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));

    // Back on PodMic USB: turning hardware monitor.direct off clears the warning.
    pick(&mut h, Role::Button, "PodMic USB");
    assert!(shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));
    h.state_mut().studio.on_device_param_changed(
        PODMIC,
        "monitor.direct",
        nv_core::Value::Bool(false),
    );
    h.run();
    assert!(!shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));

    // Turning hardware monitor.direct back on restores the warning; turning software monitoring off clears it.
    h.state_mut().studio.on_device_param_changed(
        PODMIC,
        "monitor.direct",
        nv_core::Value::Bool(true),
    );
    h.run();
    assert!(shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));

    h.state_mut().studio.on_event(
        nv_ipc::Event::MonitorStatus {
            status: Box::new(nv_ipc::MonitorStatus {
                device: PODMIC.into(),
                enabled: false,
                mode: nv_ipc::MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                feedback_tripped: false,
                latency_ms: None,
                output: None,
                warnings: Vec::new(),
                blocked_reason: None,
                requested_quantum: Some(256),
                actual_quantum: Some(256),
                realtime_priority: Some(true),
                lower_delay_available: Some(true),
            }),
        },
        0.0,
    );
    h.run();
    assert!(!shows(
        &h,
        "Direct monitoring is on in the mic while listening"
    ));

    h.step();
    assert_eq!(
        h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::MAX,
        "idle mixer must not request repaints"
    );
}

#[test]
fn mixer_controls_titles_and_scrollbars_across_sizes_scales_divider_and_tracks() {
    let fake = FakeSystem::new();
    let sizes = [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
        vec2(2560.0, 1440.0),
    ];
    let scales = [1.0_f32, 1.25, 2.0];
    let stages = [
        "Trim",
        "High-pass",
        "Pop guard",
        "Noise reduction",
        "Gate",
        "Compressor",
        "De-esser",
        "Voice EQ",
        "Body",
        "Shine",
    ];
    let interactive_roles = [
        Role::Button,
        Role::Slider,
        Role::Switch,
        Role::ComboBox,
        Role::RadioButton,
        Role::TextInput,
    ];

    let build_scaled = |size: egui::Vec2, scale: f32, tracks: usize| {
        let guard = GuardBuilder::new("nv-app-a13-lock")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .with_pixels_per_point(scale)
            .build_eframe(move |cc| {
                let backend =
                    DemoBackend::with_guard(guard, DemoSetup::default()).with_tracks(tracks);
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h
    };

    for size in sizes {
        for scale in scales {
            for adv in [false, true] {
                for div_mode in ["default", "min", "max"] {
                    let tracks = match div_mode {
                        "min" => 1,
                        "max" => 6,
                        _ => 3,
                    };
                    let mut h = build_scaled(size, scale, tracks);
                    if adv {
                        advanced(&mut h);
                    }
                    let sp = h
                        .get_by_role_and_label(Role::Splitter, "Mixer height")
                        .accesskit_node();
                    let min_h = sp.min_numeric_value().unwrap() as f32;
                    let max_h = sp.max_numeric_value().unwrap() as f32;
                    let _ = sp;
                    if div_mode == "min" {
                        if adv {
                            h.state_mut().studio.layout.mixer_advanced_h = Some(min_h);
                        } else {
                            h.state_mut().studio.layout.mixer_simple_h = Some(min_h);
                        }
                        h.run();
                    } else if div_mode == "max" {
                        if adv {
                            h.state_mut().studio.layout.mixer_advanced_h = Some(max_h);
                        } else {
                            h.state_mut().studio.layout.mixer_simple_h = Some(max_h);
                        }
                        h.run();
                    }
                    h.step();

                    let ctx_tag = format!(
                        "{}x{}@{scale} adv={adv} div={div_mode} tr={tracks}",
                        size.x, size.y
                    );
                    let mixer_node = mixer_region(&h);
                    let mixer_r = mixer_node.rect();
                    let pane_node = mixer_node.get_by_role_and_label(Role::Group, "TX1 settings");
                    let pane_r = pane_node.rect();
                    let pane_body = Rect::from_min_max(
                        pos2(pane_r.left(), pane_r.top() + 36.0),
                        pos2(pane_r.right(), pane_r.bottom() - 28.0),
                    );
                    let sbs: Vec<Rect> = mixer_node
                        .query_all_by_role(Role::ScrollBar)
                        .map(|n| n.rect())
                        .collect();
                    for sb in &sbs {
                        assert!(
                            (sb.width() - nv_look::SCROLLBAR_THICKNESS).abs() < 0.5
                                || (sb.height() - nv_look::SCROLLBAR_THICKNESS).abs() < 0.5,
                            "{ctx_tag}: non-Norse scrollbar thickness {sb:?}"
                        );
                    }

                    // Title truncation checks (>= 1280 px): all 10 Advanced stage titles + Simple Noise reduction.
                    // In a mixer too low for a chain it says so, and there are no cards.
                    let chain = adv && pane_body.height() >= 64.0;
                    if adv && !chain {
                        assert!(
                            shows(&h, "Make the mixer taller to edit"),
                            "{ctx_tag}: the low chain says so"
                        );
                    }
                    if chain {
                        let title_font =
                            crate::look_pro::font(&h.ctx, crate::look_pro::Weight::SemiBold, 13.0);
                        for title in stages {
                            let card_r = pane_node.get_by_role_and_label(Role::Group, title).rect();
                            let need = h.ctx.fonts_mut(|f| {
                                f.layout_no_wrap(
                                    title.to_owned(),
                                    title_font.clone(),
                                    egui::Color32::WHITE,
                                )
                                .size()
                                .x
                            });
                            let avail = (card_r.width() - 12.0 - 22.0 - 40.0).max(0.0);
                            assert!(
                                need <= avail + 0.5,
                                "{ctx_tag}: stage title {title:?} truncated (need {need:.1} > avail {avail:.1})"
                            );
                        }
                        if div_mode != "min" {
                            let eq_r = pane_node
                                .get_by_role_and_label(Role::Image, "Voice EQ curve")
                                .rect();
                            assert!(
                                eq_r.height() >= 76.0 && eq_r.width() >= 140.0,
                                "{ctx_tag}: Voice EQ curve too small: {eq_r:?}"
                            );
                        }
                    } else {
                        let tone_font =
                            crate::look_pro::font(&h.ctx, crate::look_pro::Weight::Regular, 12.0);
                        let need = h.ctx.fonts_mut(|f| {
                            f.layout_no_wrap(
                                "Noise reduction".to_owned(),
                                tone_font,
                                egui::Color32::WHITE,
                            )
                            .size()
                            .x
                        });
                        assert!(
                            need <= 92.0 + 0.5,
                            "{ctx_tag}: Simple 'Noise reduction' label truncated (need {need:.1} > 92.0)"
                        );
                    }

                    // Resting checks: zero scrollbar overlaps, zero vertical clipping, zero clipping outside card/region for non-scrolled controls.
                    let mut controls_to_scroll: Vec<(Role, String, bool)> = Vec::new();
                    for role in interactive_roles {
                        for n in mixer_node.query_all_by_role(role) {
                            let r = n.rect();
                            let label = super::ui_tests::label_of(&n);
                            for sb in &sbs {
                                assert!(
                                    !sb.intersects(r),
                                    "{ctx_tag}: resting {role:?} {label:?} ({r:?}) overlaps scrollbar {sb:?}"
                                );
                            }
                            assert!(
                                r.top() >= mixer_r.top() - 0.5
                                    && r.bottom() <= mixer_r.bottom() + 0.5,
                                "{ctx_tag}: {role:?} {label:?} ({r:?}) clipped vertically outside mixer {mixer_r:?}"
                            );
                            if !mixer_r.expand(0.5).contains_rect(r) {
                                // Only pane_body controls inside a horizontal ScrollArea may extend past the right edge at rest.
                                let in_pane_y = r.top() >= pane_body.top() - 0.5
                                    && r.bottom() <= pane_body.bottom() + 0.5;
                                assert!(
                                    adv && in_pane_y && r.left() >= pane_body.left() - 0.5,
                                    "{ctx_tag}: non-scrollable {role:?} {label:?} ({r:?}) clipped outside {mixer_r:?} / {pane_body:?}"
                                );
                            }
                            // The page chips come and go as the chain pages; they are not walked.
                            if !label.is_empty() && label != "More stages" {
                                let in_cards = adv
                                    && r.top() >= pane_body.top() - 0.5
                                    && r.bottom() <= pane_body.bottom() + 0.5
                                    && r.left() >= pane_body.left() - 0.5;
                                controls_to_scroll.push((role, label, in_cards));
                            }
                        }
                    }

                    // Verify every stage card's controls fit strictly within their own card bounds,
                    // and every strip's controls fit strictly within their strip bounds.
                    for ch_strip in ["PodMic USB strip", "TX1 strip", "TX2 strip", "Mix strip"] {
                        let strip_node = mixer_node.get_by_role_and_label(Role::Group, ch_strip);
                        let strip_r = strip_node.rect();
                        for role in interactive_roles {
                            for n in strip_node.query_all_by_role(role) {
                                let r = n.rect();
                                let label = super::ui_tests::label_of(&n);
                                assert!(
                                    strip_r.expand(0.5).contains_rect(r),
                                    "{ctx_tag}: {role:?} {label:?} ({r:?}) clipped outside {ch_strip} ({strip_r:?})"
                                );
                            }
                        }
                    }
                    if chain {
                        for title in stages {
                            let card_node = pane_node.get_by_role_and_label(Role::Group, title);
                            let card_r = card_node.rect();
                            assert!(
                                card_r.top() >= pane_body.top() - 0.5
                                    && card_r.bottom() <= pane_body.bottom() + 0.5,
                                "{ctx_tag}: card {title:?} ({card_r:?}) clipped vertically outside {pane_body:?}"
                            );
                            for role in interactive_roles {
                                for n in card_node.query_all_by_role(role) {
                                    let r = n.rect();
                                    let label = super::ui_tests::label_of(&n);
                                    assert!(
                                        card_r.expand(0.5).contains_rect(r),
                                        "{ctx_tag}: {role:?} {label:?} ({r:?}) clipped outside card {title:?} ({card_r:?})"
                                    );
                                }
                            }
                        }
                    }

                    // Walk through every interactive control in the mixer, scrolling into view if needed,
                    // and assert it is completely visible with zero clipping and zero scrollbar overlap.
                    for (role, label, in_cards) in controls_to_scroll {
                        let current_r = mixer_region(&h).get_by_role_and_label(role, &label).rect();
                        let need_scroll = if in_cards {
                            !pane_body.expand(0.5).contains_rect(current_r)
                        } else {
                            !mixer_r.expand(0.5).contains_rect(current_r)
                        };
                        if need_scroll {
                            mixer_region(&h)
                                .get_by_role_and_label(role, &label)
                                .scroll_to_me();
                            h.run();
                        }
                        let m_node = mixer_region(&h);
                        let m_r = m_node.rect();
                        let scrolled_r = m_node.get_by_role_and_label(role, &label).rect();
                        let sbs_now: Vec<Rect> = m_node
                            .query_all_by_role(Role::ScrollBar)
                            .map(|n| n.rect())
                            .collect();
                        assert!(
                            m_r.expand(0.5).contains_rect(scrolled_r),
                            "{ctx_tag}: after scroll, {role:?} {label:?} ({scrolled_r:?}) still clipped outside mixer {m_r:?}"
                        );
                        if in_cards {
                            let p_r = m_node
                                .get_by_role_and_label(Role::Group, "TX1 settings")
                                .rect();
                            let p_body = Rect::from_min_max(
                                pos2(p_r.left(), p_r.top() + 36.0),
                                pos2(p_r.right(), p_r.bottom() - 28.0),
                            );
                            assert!(
                                p_body.expand(0.5).contains_rect(scrolled_r),
                                "{ctx_tag}: after scroll, {role:?} {label:?} ({scrolled_r:?}) still clipped outside pane_body {p_body:?}"
                            );
                        }
                        for sb in &sbs_now {
                            assert!(
                                !sb.intersects(scrolled_r),
                                "{ctx_tag}: after scroll, {role:?} {label:?} ({scrolled_r:?}) overlaps scrollbar {sb:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn idle_studio_asks_for_no_repaints_and_tracks_keep_order_for_one_to_six_tracks() {
    let fake = FakeSystem::new();
    let sizes = [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
        vec2(2560.0, 1440.0),
    ];
    for size in sizes {
        for tracks in 1..=6 {
            for adv in [false, true] {
                let guard = GuardBuilder::new("nv-app-a13-idle")
                    .testkit(&fake)
                    .start_detached();
                let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
                    let backend =
                        DemoBackend::with_guard(guard, DemoSetup::default()).with_tracks(tracks);
                    NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
                });
                h.run();
                pick(&mut h, Role::Tab, "Recording studio");
                if adv {
                    advanced(&mut h);
                }
                if let Err(e) = h.try_run() {
                    panic!("{size:?} tracks={tracks} adv={adv}: keeps repainting while idle: {e}");
                }
                h.step();
                assert_eq!(
                    repaint_delay(&h),
                    Duration::MAX,
                    "{size:?} tracks={tracks} adv={adv}: expected Duration::MAX"
                );
                assert!(
                    !h.ctx.has_requested_repaint(),
                    "{size:?} tracks={tracks} adv={adv}: requested repaint in idle"
                );

                let m = h.get_by_role_and_label(Role::Group, "Mixer").rect();
                let t = h.get_by_role_and_label(Role::Group, "Tracks").rect();
                let tr = h.get_by_role_and_label(Role::Group, "Transport").rect();
                assert!(m.bottom() <= t.top() + 0.5 && t.bottom() <= tr.top() + 0.5);
                assert!(
                    t.height() >= studio::layout::TRACKS_MIN - 0.5,
                    "{size:?} tracks={tracks} adv={adv}: tracks height {}",
                    t.height()
                );
            }
        }
    }
}

#[test]
fn after_metrics_a13_advanced_default_all_four_sizes() {
    let fake = FakeSystem::new();
    let stages = [
        "Trim",
        "High-pass",
        "Pop guard",
        "Noise reduction",
        "Gate",
        "Compressor",
        "De-esser",
        "Voice EQ",
        "Body",
        "Shine",
    ];
    let interactive_roles = [
        Role::Button,
        Role::Slider,
        Role::Switch,
        Role::ComboBox,
        Role::RadioButton,
        Role::TextInput,
    ];
    for size in [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
        vec2(2560.0, 1440.0),
    ] {
        let (mut h, _) = studio(&fake, size);
        advanced(&mut h);
        h.step();
        let mixer_node = mixer_region(&h);
        let mixer_r = mixer_node.rect();
        let pane_node = mixer_node.get_by_role_and_label(Role::Group, "TX1 settings");
        let pane_r = pane_node.rect();
        let pane_body = Rect::from_min_max(
            pos2(pane_r.left(), pane_r.top() + 36.0),
            pos2(pane_r.right(), pane_r.bottom() - 28.0),
        );
        let sbs: Vec<Rect> = mixer_node
            .query_all_by_role(Role::ScrollBar)
            .map(|n| n.rect())
            .collect();
        let sb_thickness = sbs.first().map_or(0.0, |r| r.height().min(r.width()));
        let mut total_controls = 0usize;
        let mut clipped_or_covered = 0usize;
        for role in interactive_roles {
            for n in mixer_node.query_all_by_role(role) {
                total_controls += 1;
                let r = n.rect();
                let sb_hit = sbs.iter().any(|sb| sb.intersects(r));
                let v_clip = r.top() < mixer_r.top() - 0.5 || r.bottom() > mixer_r.bottom() + 0.5;
                if sb_hit || v_clip {
                    clipped_or_covered += 1;
                }
            }
        }
        let mut rows_y: Vec<i32> = Vec::new();
        let mut truncated_titles = 0usize;
        let title_font = crate::look_pro::font(&h.ctx, crate::look_pro::Weight::SemiBold, 13.0);
        for title in stages {
            let card_r = pane_node.get_by_role_and_label(Role::Group, title).rect();
            let ky = card_r.top().round() as i32;
            if !rows_y.iter().any(|y| (*y - ky).abs() <= 1) {
                rows_y.push(ky);
            }
            let need = h.ctx.fonts_mut(|f| {
                f.layout_no_wrap(title.to_owned(), title_font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            });
            let avail = (card_r.width() - 12.0 - 22.0 - 40.0).max(0.0);
            if need > avail + 0.5 {
                truncated_titles += 1;
            }
        }
        eprintln!(
            "AFTER_METRIC size={}x{} mixer_h={:.1} pane_body_h={:.1} sb_count={} sb_thickness={:.1} total_controls={} clipped_or_sb_covered={} truncated_titles={} chain_rows={}",
            size.x,
            size.y,
            mixer_r.height(),
            pane_body.height(),
            sbs.len(),
            sb_thickness,
            total_controls,
            clipped_or_covered,
            truncated_titles,
            rows_y.len(),
        );
        assert_eq!(clipped_or_covered, 0);
        assert_eq!(truncated_titles, 0);
    }
}

#[test]
fn the_mix_strip_shows_the_takes_loudness_while_mix_wav_records_and_says_estimated_otherwise() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let (mut h, _) = studio(&fake, size);
        h.state_mut().studio_act(StudioAction::Record {
            name: None,
            count_in_secs: None,
        });
        h.run();
        for _ in 0..3 {
            h.step();
        }
        // Recording a take with a Mix track: the engine measures Mix.wav and sends lufs_i.
        assert!(
            has(&h, Role::Label, "Mix take \u{2212}16.7 LUFS"),
            "{size:?}: the take's integrated loudness"
        );
        let gr = text_value(&h, Role::Meter, "Mix gain reduction");
        assert!(gr.contains("Limiter on Mix.wav"), "{gr}");
        assert!(!shows(&h, "estimated"));

        // Paused: the mix meter is an estimate again, without lufs_i.
        h.state_mut().studio_act(StudioAction::Pause);
        h.run();
        for _ in 0..3 {
            h.step();
        }
        assert!(
            shows(&h, "Mix short-term \u{2212}16.5 LUFS, estimated"),
            "{size:?}: estimated while not recording"
        );
        let gr = text_value(&h, Role::Meter, "Mix gain reduction");
        assert!(gr.contains("Limiter on what you hear"), "{gr}");
        h.state_mut().studio_act(StudioAction::Stop);
        h.run();
    }
}
