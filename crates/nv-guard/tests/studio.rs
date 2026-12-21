use norse_rustguard::testkit::FakeSystem;
use norse_rustguard::{Failed, GuardBuilder, Source, State};
use nv_core::{
    Capability, DeviceModel, Memory, ParamKind, ParamSpec, Unit, UsbMatch, Value, Verification,
};
use nv_guard::{
    STUDIO_CLEAN_FAILURES, STUDIO_EXPORT_FAILURES, STUDIO_RECORD_FAILURES, STUDIO_SCRIPT_FAILURES,
    Sentinel, StudioCapability, StudioDenied, facts,
};
use std::sync::atomic::{AtomicUsize, Ordering};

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
        GuardBuilder::new("nv-guard-studio-test")
            .testkit(fake)
            .start_detached(),
    )
}

fn enable_all_studio(s: &Sentinel) {
    s.set_record_facts(true, true, true, Source::App);
    s.set_export_facts(true, true, true, Source::Probe);
    s.set_clean_facts(true, true, Source::App);
    s.set_script_facts(true, true, Source::App);
}

#[test]
fn studio_capabilities_start_disabled_and_gate_on_all_facts() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    for cap in StudioCapability::ALL {
        assert_eq!(s.studio_state(cap), State::Off, "{cap:?} should start Off");
        assert!(!s.studio().is_enabled(cap));
        let err = s.check_studio(cap).unwrap_err();
        assert!(matches!(
            err,
            StudioDenied::SwitchedOff {
                capability,
                reason: Some(_)
            } if capability == cap
        ));
        assert!(!err.to_string().is_empty());
    }
    assert!(s.studio_allowed().is_empty());

    enable_all_studio(&s);
    assert_eq!(s.studio_allowed(), StudioCapability::ALL.to_vec());
    for cap in StudioCapability::ALL {
        assert_eq!(s.studio_state(cap), State::On, "{cap:?} should be On");
        assert!(s.check_studio(cap).is_ok());
        assert_eq!(s.studio().reason(cap), None);
    }
}

#[test]
fn record_denies_when_any_required_fact_is_missing_or_false() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    // Only disk + stream without confirmation gate must deny.
    s.record_disk(true, Source::Probe);
    s.record_stream(true, Source::App);
    let err = s.check_studio(StudioCapability::Record).unwrap_err();
    assert!(err.to_string().contains("confirmation"));

    // Confirming enables recording.
    s.record_confirmed(true, Source::App);
    assert!(s.check_studio(StudioCapability::Record).is_ok());

    // Dropping disk space disables recording.
    s.record_disk(false, Source::Probe);
    let err = s.check_studio(StudioCapability::Record).unwrap_err();
    assert!(err.to_string().contains("disk space"));

    // Restoring disk space, dropping active stream disables recording.
    s.record_disk(true, Source::Probe);
    s.record_stream(false, Source::App);
    let err = s.check_studio(StudioCapability::Record).unwrap_err();
    assert!(err.to_string().contains("audio stream"));

    // Restoring stream, clearing confirmation disables recording again.
    s.record_stream(true, Source::App);
    s.record_confirmed(false, Source::App);
    assert!(s.check_studio(StudioCapability::Record).is_err());
}

#[test]
fn untrusted_env_facts_cannot_enable_studio_capabilities() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    s.guard().fact(facts::RECORD_DISK, "yes", Source::Env);
    s.guard().fact(facts::RECORD_STREAM, "yes", Source::Env);
    s.guard().fact(facts::RECORD_CONFIRMED, "yes", Source::Env);
    assert!(s.check_studio(StudioCapability::Record).is_err());

    s.guard().fact(facts::EXPORT_FORMAT, "yes", Source::Env);
    s.guard()
        .fact(facts::EXPORT_WRITABLE_DIR, "yes", Source::Env);
    s.guard().fact(facts::EXPORT_FFMPEG, "yes", Source::Env);
    s.studio().sync(s.guard());
    assert!(s.check_studio(StudioCapability::Export).is_err());
    assert!(s.check_studio(StudioCapability::ExportAac).is_err());
}

#[test]
fn export_gates_builtin_formats_separately_from_ffmpeg_aac() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    // Format + writable dir, but no ffmpeg: built-in export works, AAC does not.
    s.set_export_facts(true, true, false, Source::Probe);
    assert!(s.check_studio(StudioCapability::Export).is_ok());
    assert!(s.check_studio_export(false).is_ok());
    assert!(s.check_studio(StudioCapability::ExportAac).is_err());
    let aac_err = s.check_studio_export(true).unwrap_err();
    assert!(aac_err.to_string().contains("ffmpeg"));

    // Enabling ffmpeg enables AAC export too.
    s.export_ffmpeg(true, Source::Probe);
    assert!(s.check_studio_export(true).is_ok());

    // Unwritable dir blocks both built-in export and AAC export.
    s.export_writable_dir(false, Source::Probe);
    assert!(s.check_studio_export(false).is_err());
    assert!(s.check_studio_export(true).is_err());

    // Restoring writable dir, clearing format blocks both.
    s.export_writable_dir(true, Source::Probe);
    s.export_format(false, Source::App);
    assert!(s.check_studio_export(false).is_err());
    assert!(s.check_studio_export(true).is_err());
}

#[test]
fn clean_and_script_deny_on_missing_facts() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);

    // Clean up needs both analysis and edit list.
    s.clean_analysis(true, Source::App);
    assert!(s.check_studio(StudioCapability::Clean).is_err());
    s.clean_edit_list(true, Source::App);
    assert!(s.check_studio(StudioCapability::Clean).is_ok());
    s.clean_analysis(false, Source::App);
    assert!(s.check_studio(StudioCapability::Clean).is_err());

    // Script needs both loaded script and active prompter.
    s.script_loaded(true, Source::App);
    assert!(s.check_studio(StudioCapability::Script).is_err());
    s.script_prompter(true, Source::App);
    assert!(s.check_studio(StudioCapability::Script).is_ok());
    s.script_prompter(false, Source::App);
    assert!(s.check_studio(StudioCapability::Script).is_err());
}

#[test]
fn circuit_breakers_trip_after_repeated_failures_and_recover_on_reset() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);
    enable_all_studio(&s);

    let cases = [
        (StudioCapability::Record, STUDIO_RECORD_FAILURES),
        (StudioCapability::Export, STUDIO_EXPORT_FAILURES),
        (StudioCapability::ExportAac, STUDIO_EXPORT_FAILURES),
        (StudioCapability::Clean, STUDIO_CLEAN_FAILURES),
        (StudioCapability::Script, STUDIO_SCRIPT_FAILURES),
    ];

    for (cap, threshold) in cases {
        let ran = AtomicUsize::new(0);
        for attempt in 1..threshold {
            let res: Result<(), Failed<&str>> = s.try_run_studio(cap, || {
                ran.fetch_add(1, Ordering::SeqCst);
                Err("simulated i/o error")
            });
            assert!(
                matches!(res, Err(Failed::Error("simulated i/o error"))),
                "{cap:?} attempt {attempt} should report error without tripping yet"
            );
            assert!(
                s.check_studio(cap).is_ok(),
                "{cap:?} must remain enabled before reaching {threshold} failures"
            );
        }

        // The threshold-th failure opens the breaker.
        let trip_res: Result<(), Failed<&str>> = s.try_run_studio(cap, || {
            ran.fetch_add(1, Ordering::SeqCst);
            Err("final failure")
        });
        assert!(matches!(trip_res, Err(Failed::Error("final failure"))));
        assert_eq!(s.studio_state(cap), State::Off);
        assert!(s.check_studio(cap).is_err());

        // Subsequent invocations are refused without running the closure.
        let refused: Result<(), Failed<&str>> = s.try_run_studio(cap, || {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(matches!(refused, Err(Failed::Refused(_))));
        assert_eq!(ran.load(Ordering::SeqCst), threshold as usize);

        // Reset restores the capability when facts remain satisfied.
        s.studio_retry(cap);
        assert_eq!(s.studio_state(cap), State::On);
        let ok = s.try_run_studio(cap, || Ok::<_, &str>(42));
        assert_eq!(ok.unwrap(), 42);
    }
}

#[test]
fn failure_isolation_between_studio_audio_and_hardware_capabilities() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);
    enable_all_studio(&s);
    s.pipewire(true, Source::Probe);
    s.connected(&TEST_MIC);

    // Trip studio.record via studio_failed.
    for i in 1..STUDIO_RECORD_FAILURES {
        assert!(
            s.studio_failed(StudioCapability::Record, &format!("disk error {i}")),
            "should still be enabled before threshold"
        );
    }
    assert!(!s.studio_failed(StudioCapability::Record, "disk error final"));
    assert_eq!(s.studio_state(StudioCapability::Record), State::Off);

    // Every other studio domain, audio engine, and hardware capability must stay On.
    assert!(s.check_studio(StudioCapability::Export).is_ok());
    assert!(s.check_studio(StudioCapability::ExportAac).is_ok());
    assert!(s.check_studio(StudioCapability::Clean).is_ok());
    assert!(s.check_studio(StudioCapability::Script).is_ok());
    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.check(&TEST_MIC, Capability::InputGain).is_ok());

    // Tripping studio.export.aac does NOT disable studio.export (built-in formats still work).
    for _ in 0..STUDIO_EXPORT_FAILURES {
        let _ = s.studio_failed(StudioCapability::ExportAac, "ffmpeg failed");
    }
    assert_eq!(s.studio_state(StudioCapability::ExportAac), State::Off);
    assert_eq!(s.studio_state(StudioCapability::Export), State::On);
    assert!(s.check_studio_export(false).is_ok());
    assert!(s.check_studio_export(true).is_err());

    // Resetting ExportAac restores it, while tripping studio.export disables both Export and ExportAac.
    s.studio_retry(StudioCapability::ExportAac);
    assert!(s.check_studio_export(true).is_ok());

    for _ in 0..STUDIO_EXPORT_FAILURES {
        let _ = s.studio_failed(StudioCapability::Export, "output disk full");
    }
    assert_eq!(s.studio_state(StudioCapability::Export), State::Off);
    assert_eq!(s.studio_state(StudioCapability::ExportAac), State::Off);
    assert!(s.check_studio(StudioCapability::Clean).is_ok());
    assert!(s.check_studio(StudioCapability::Script).is_ok());

    // Recovering studio.export restores ExportAac too.
    s.studio_retry(StudioCapability::Export);
    assert_eq!(s.studio_state(StudioCapability::Export), State::On);
    assert_eq!(s.studio_state(StudioCapability::ExportAac), State::On);
}

#[test]
fn panic_in_one_studio_capability_is_caught_and_isolated() {
    let fake = FakeSystem::new();
    let s = sentinel(&fake);
    enable_all_studio(&s);

    let err = s
        .run_studio(StudioCapability::Clean, || panic!("corrupt buffer"))
        .unwrap_err();
    assert!(matches!(
        err,
        StudioDenied::SwitchedOff {
            capability: StudioCapability::Clean,
            ..
        }
    ));
    assert_eq!(s.studio_state(StudioCapability::Clean), State::Off);

    // Other capabilities remain unaffected.
    assert!(s.check_studio(StudioCapability::Record).is_ok());
    assert!(s.check_studio(StudioCapability::Export).is_ok());
    assert!(s.check_studio(StudioCapability::ExportAac).is_ok());
    assert!(s.check_studio(StudioCapability::Script).is_ok());

    // Reset cannot bring back a feature whose facts are missing, and CAN bring it back when
    // facts are valid.
    s.clean_analysis(false, Source::App);
    s.studio_retry(StudioCapability::Clean);
    assert_eq!(s.studio_state(StudioCapability::Clean), State::Off);

    s.clean_analysis(true, Source::App);
    assert_eq!(s.studio_state(StudioCapability::Clean), State::On);
}

#[test]
fn rustguard_env_override_disables_only_targeted_studio_feature() {
    let fake = FakeSystem::new();
    fake.set_env("RUSTGUARD", "studio.script=off");
    let s = sentinel(&fake);
    enable_all_studio(&s);

    assert_eq!(s.studio_state(StudioCapability::Script), State::Off);
    s.studio_retry(StudioCapability::Script);
    // Env override stays strict even after reset.
    assert_eq!(s.studio_state(StudioCapability::Script), State::Off);

    // All other studio domains remain enabled.
    assert_eq!(s.studio_state(StudioCapability::Record), State::On);
    assert_eq!(s.studio_state(StudioCapability::Export), State::On);
    assert_eq!(s.studio_state(StudioCapability::ExportAac), State::On);
    assert_eq!(s.studio_state(StudioCapability::Clean), State::On);
}
