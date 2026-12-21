use norse_rustguard::testkit::FakeSystem;
use norse_rustguard::{GuardBuilder, Source, State};
use nv_core::{
    Capability, DeviceModel, Memory, ParamKind, ParamSpec, Unit, UsbMatch, Value, Verification,
};
use nv_guard::{SOUNDBOARD_FAILURES, Sentinel, StudioCapability};

const fn param(id: &'static str, capability: Capability) -> ParamSpec {
    ParamSpec {
        id,
        capability,
        label: id,
        kind: ParamKind::Range {
            min: 0.0,
            max: 1.0,
            step: 0.1,
            unit: Unit::None,
        },
        default: Value::Number(0.0),
        choices: &[],
        verification: Verification::Unverified,
    }
}

static TEST_MIC: DeviceModel = DeviceModel {
    key: "test-mic",
    name: "Test mic",
    usb: UsbMatch {
        vendor: 1,
        product: Some(1),
    },
    verified_firmware: &[],
    memory: Memory::Unknown,
    params: &[param("gain", Capability::InputGain)],
};

fn sentinel(fake: &FakeSystem) -> Sentinel {
    Sentinel::new(
        GuardBuilder::new("nv-guard-soundboard-test")
            .testkit(fake)
            .start_detached(),
    )
}

#[test]
fn soundboard_requires_audio_engine_and_trips_after_three_failures() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    // Starts disabled until pipewire/engine is active.
    assert_eq!(s.soundboard_state(), State::Off);
    assert!(!s.audio().soundboard.is_enabled());
    assert!(s.check_soundboard().is_err());

    s.pipewire(true, Source::Probe);
    assert_eq!(s.soundboard_state(), State::On);
    assert!(s.audio().soundboard.is_enabled());
    assert!(s.check_soundboard().is_ok());

    // 1 and 2 failures leave audio.soundboard enabled.
    for i in 1..SOUNDBOARD_FAILURES {
        assert!(
            s.soundboard_failed(&format!("corrupt clip {i}")),
            "failure {i} should not trip breaker yet"
        );
        assert_eq!(s.soundboard_state(), State::On);
    }

    // 3rd failure trips audio.soundboard to Off until manual re-enable.
    assert!(!s.soundboard_failed("corrupt clip 3"));
    assert_eq!(s.soundboard_state(), State::Off);
    assert!(s.check_soundboard().is_err());

    // Manual retry brings it back when audio.engine is still enabled.
    s.soundboard_retry();
    assert_eq!(s.soundboard_state(), State::On);
    assert!(s.check_soundboard().is_ok());
}

#[test]
fn soundboard_fault_and_panic_never_trip_recording_monitoring_or_engine() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);
    s.pipewire(true, Source::Probe);
    s.connected(&TEST_MIC);
    s.set_record_facts(true, true, true, Source::App);

    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.check_studio(StudioCapability::Record).is_ok());
    assert!(s.check(&TEST_MIC, Capability::InputGain).is_ok());

    // Panic inside audio.soundboard switches only audio.soundboard off.
    let err = s
        .run_soundboard(|| panic!("corrupt soundboard decoder buffer"))
        .unwrap_err();
    assert!(!err.is_empty());
    assert_eq!(s.soundboard_state(), State::Off);

    // Engine, meter, recording, and hardware remain untouched.
    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.check_studio(StudioCapability::Record).is_ok());
    assert!(s.check(&TEST_MIC, Capability::InputGain).is_ok());

    // Manual retry restores soundboard; engine crash disables soundboard via audio.engine fact.
    s.soundboard_retry();
    assert_eq!(s.soundboard_state(), State::On);

    for i in 1..=3 {
        s.engine_failed(&format!("engine crash {i}"));
    }
    assert!(!s.audio().engine.is_enabled());
    assert!(!s.audio().meter.is_enabled());
    assert!(!s.audio().soundboard.is_enabled());

    // Engine retry restores engine, meters, and soundboard.
    s.engine_retry();
    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.audio().soundboard.is_enabled());
}

#[test]
fn rustguard_env_override_disables_only_soundboard() {
    let fake = FakeSystem::new();
    fake.set_env("RUSTGUARD", "audio.soundboard=off");
    let s = sentinel(&fake);
    s.pipewire(true, Source::Probe);
    s.set_record_facts(true, true, true, Source::App);

    assert_eq!(s.soundboard_state(), State::Off);
    s.soundboard_retry();
    assert_eq!(s.soundboard_state(), State::Off);

    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.check_studio(StudioCapability::Record).is_ok());
}
