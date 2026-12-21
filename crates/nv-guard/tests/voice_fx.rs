//! `audio.voice-fx` (D17.56): voice effects may be switched on from the start (no device or
//! engine needed to choose one), three faults in ten minutes switch them off until the person
//! asks to try again, and that never touches the engine, the meters or the soundboard.

use norse_rustguard::testkit::FakeSystem;
use norse_rustguard::{GuardBuilder, Source, State};
use nv_guard::{Sentinel, VOICE_FX_FAILURES};

#[test]
fn voice_fx_trips_after_three_faults_and_only_itself() {
    let fake = FakeSystem::new();
    let s = Sentinel::new(
        GuardBuilder::new("nv-guard-voice-fx-test")
            .testkit(&fake)
            .start_detached(),
    );
    assert_eq!(s.voice_fx_state(), State::On);
    assert!(s.check_voice_fx().is_ok());
    s.pipewire(true, Source::Probe);
    for i in 1..VOICE_FX_FAILURES {
        assert!(s.voice_fx_failed(&format!("NaN {i}")), "fault {i}");
    }
    assert!(!s.voice_fx_failed("NaN 3"));
    assert_eq!(s.voice_fx_state(), State::Off);
    let why = s.check_voice_fx().unwrap_err();
    assert!(!why.is_empty());
    assert!(s.audio().engine.is_enabled());
    assert!(s.audio().meter.is_enabled());
    assert!(s.check_soundboard().is_ok());
    s.voice_fx_retry();
    assert!(s.check_voice_fx().is_ok());
}
