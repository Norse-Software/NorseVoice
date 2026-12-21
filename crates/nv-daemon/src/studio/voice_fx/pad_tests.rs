//! "Voice effect" soundboard pads (VX8): toggle, hold (put back what was there, leave alone what
//! the person changed), the state shown for an effect switched on elsewhere, "Stop all", and
//! the assistant's limits: a pad pressed through the soundboard tools goes through
//! `voice-fx-set` with the caller's identity, so it cannot get around them. No real audio or
//! USB device; temp dirs and a simulated microphone only.

use super::super::{EngineRecordingState, StudioConfig};
use super::*;
use crate::audio::EngineConfig;
use crate::autopause::LogindTarget;
use nv_guard::Sentinel;
use nv_ipc::{Request, SoundboardPlayMode, SoundboardStatus, SoundboardVoiceFx};
use nv_record::TransportState;
use std::sync::Arc;

/// A service with voice effects switched on (D17.58).
fn service(dir: &Path) -> Arc<Service> {
    crate::config::voice_fx_on(&dir.join("norse-voice/config.toml"));
    service_as_configured(dir)
}

fn service_as_configured(dir: &Path) -> Arc<Service> {
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-fx-pad-test").start_detached();
    Service::with_studio(
        Sentinel::new(guard),
        None,
        Some(dir.join("norse-voice/config.toml")),
        EngineConfig {
            program: Some(dir.join("no-such-engine")),
            fake: Some(String::new()),
        },
        StudioConfig {
            logind: LogindTarget::Disabled,
            ..StudioConfig::default()
        },
    )
}

fn channel(svc: &Service, id: &str) -> VoiceFxChannel {
    match svc.handle(Request::VoiceFxStatus { channel: None }) {
        Response::VoiceFx { status, .. } => status
            .channels
            .into_iter()
            .find(|c| c.channel == id)
            .expect("the channel"),
        other => panic!("{other:?}"),
    }
}

fn fx_set(svc: &Service, ch: &str, effect: Option<&str>, amount: Option<f32>, on: Option<bool>) {
    let r = svc.handle(Request::VoiceFxSet {
        channel: Some(ch.to_owned()),
        effect: effect.map(str::to_owned),
        amount,
        params: BTreeMap::new(),
        on,
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::VoiceFx { .. }), "{r:?}");
}

fn make_pad(
    svc: &Service,
    id: &str,
    effect: &str,
    mode: SoundboardPlayMode,
    channel: Option<&str>,
) {
    let r = svc.handle(Request::SoundboardConfigureVoiceFx {
        bank_id: "default".into(),
        pad_id: id.into(),
        slot: None,
        label: None,
        tint: None,
        mode: Some(mode),
        voice_fx: SoundboardVoiceFx {
            effect: effect.into(),
            amount: 50.0,
            channel: channel.map(str::to_owned),
        },
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::SoundboardPad { .. }), "{r:?}");
}

fn press(svc: &Service, id: &str, by: StudioCaller) -> Response {
    svc.handle(Request::SoundboardPlay {
        bank_id: Some("default".into()),
        pad_id: id.into(),
        cue_only: false,
        by,
    })
}

fn release(svc: &Service, id: &str) -> Response {
    svc.handle(Request::SoundboardStop {
        pad_id: id.into(),
        fade_ms: None,
        by: StudioCaller::User,
    })
}

fn sb_status(svc: &Service) -> SoundboardStatus {
    match svc.handle(Request::SoundboardStatus) {
        Response::SoundboardStatus { status } => status,
        other => panic!("{other:?}"),
    }
}

fn is_on(svc: &Service, id: &str) -> bool {
    sb_status(svc).active_pads.iter().any(|p| p.pad_id == id)
}

fn pad_playing(svc: &Service, id: &str) -> bool {
    match svc.handle(Request::SoundboardList { bank_id: None }) {
        Response::SoundboardList { banks, .. } => {
            banks
                .iter()
                .flat_map(|b| b.pads.iter())
                .find(|p| p.id == id)
                .expect("the pad")
                .playing
        }
        other => panic!("{other:?}"),
    }
}

fn refusal(r: Response) -> String {
    match r {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_toggle_pad_switches_its_effect_on_and_the_next_press_off() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "robot", "robot", SoundboardPlayMode::Toggle, None);
    assert!(!channel(&svc, &mic).on);
    assert!(matches!(
        press(&svc, "robot", StudioCaller::User),
        Response::SoundboardStatus { .. }
    ));
    let c = channel(&svc, &mic);
    assert!(c.on && c.effect.as_deref() == Some("robot"), "{c:?}");
    assert!(is_on(&svc, "robot") && pad_playing(&svc, "robot"));
    press(&svc, "robot", StudioCaller::User);
    let c = channel(&svc, &mic);
    assert!(!c.on, "the second press switches it off: {c:?}");
    assert_eq!(c.effect.as_deref(), Some("robot"), "the choice is kept");
    assert!(!is_on(&svc, "robot") && !pad_playing(&svc, "robot"));
    // "Stop" on a toggle that is on switches it off too (the app sends it for a second tap).
    press(&svc, "robot", StudioCaller::User);
    release(&svc, "robot");
    assert!(!channel(&svc, &mic).on);
    svc.stop_audio();
}

#[test]
fn a_pad_shows_an_effect_that_was_switched_on_somewhere_else() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "giant", "giant", SoundboardPlayMode::Toggle, None);
    make_pad(&svc, "tiny", "tiny", SoundboardPlayMode::Toggle, None);
    assert!(!is_on(&svc, "giant"));
    // The Live tab, the tray or the command line switch it on: the pad follows.
    fx_set(&svc, &mic, Some("giant"), None, Some(true));
    assert!(is_on(&svc, "giant") && pad_playing(&svc, "giant"));
    assert!(!is_on(&svc, "tiny") && !pad_playing(&svc, "tiny"));
    // A press while it is on switches it off.
    press(&svc, "giant", StudioCaller::User);
    assert!(!channel(&svc, &mic).on && !is_on(&svc, "giant"));
    // Another effect on the channel: the other pad is on, not this one.
    fx_set(&svc, &mic, Some("tiny"), None, Some(true));
    assert!(is_on(&svc, "tiny") && !is_on(&svc, "giant"));
    svc.stop_audio();
}

#[test]
fn a_hold_pad_puts_back_exactly_what_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "robot", "robot", SoundboardPlayMode::Hold, None);

    // 1. Nothing on: off again after the release (the service cannot un-choose an effect, so
    // "robot" stays the chosen one, as with `voice-fx hold-stop`).
    press(&svc, "robot", StudioCaller::User);
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("robot"));
    assert!(channel(&svc, &mic).on && is_on(&svc, "robot"));
    release(&svc, "robot");
    let c = channel(&svc, &mic);
    assert!(!c.on, "off again: {c:?}");
    assert!(!is_on(&svc, "robot"));

    // 2. Another effect was on at 70: it is on again at 70.
    fx_set(&svc, &mic, Some("deeper"), Some(70.0), Some(true));
    press(&svc, "robot", StudioCaller::User);
    // A key repeat does not turn "robot" into the old state.
    press(&svc, "robot", StudioCaller::User);
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("robot"));
    release(&svc, "robot");
    let c = channel(&svc, &mic);
    assert!(
        c.on && c.effect.as_deref() == Some("deeper") && c.amount == 70.0,
        "{c:?}"
    );

    // 3. Chosen but off: off again, same choice and amount.
    fx_set(&svc, &mic, None, None, Some(false));
    press(&svc, "robot", StudioCaller::User);
    assert!(channel(&svc, &mic).on);
    release(&svc, "robot");
    let c = channel(&svc, &mic);
    assert!(
        !c.on && c.effect.as_deref() == Some("deeper") && c.amount == 70.0,
        "{c:?}"
    );
    svc.stop_audio();
}

#[test]
fn a_hold_leaves_alone_what_the_person_changed_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "robot", "robot", SoundboardPlayMode::Hold, None);
    fx_set(&svc, &mic, Some("deeper"), None, Some(true));
    press(&svc, "robot", StudioCaller::User);
    // The person picks another effect while the pad is held.
    fx_set(&svc, &mic, Some("tiny"), None, Some(true));
    release(&svc, "robot");
    let c = channel(&svc, &mic);
    assert!(
        c.on && c.effect.as_deref() == Some("tiny"),
        "left alone: {c:?}"
    );
    // And one the person switched off meanwhile stays off.
    fx_set(&svc, &mic, Some("deeper"), None, Some(true));
    press(&svc, "robot", StudioCaller::User);
    fx_set(&svc, &mic, None, None, Some(false));
    release(&svc, "robot");
    assert!(!channel(&svc, &mic).on);
    // A release with no hold in progress changes nothing.
    fx_set(&svc, &mic, Some("giant"), None, Some(true));
    release(&svc, "robot");
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("giant"));
    svc.stop_audio();
}

#[test]
fn stop_all_puts_a_held_pad_back_and_leaves_a_toggled_effect() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "hold", "robot", SoundboardPlayMode::Hold, None);
    make_pad(&svc, "tog", "giant", SoundboardPlayMode::Toggle, None);
    press(&svc, "hold", StudioCaller::User);
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("robot"));
    svc.handle(Request::SoundboardStopAll {
        fade_ms: None,
        by: StudioCaller::User,
    });
    assert!(!channel(&svc, &mic).on, "a lost release is put right");
    press(&svc, "tog", StudioCaller::User);
    svc.handle(Request::SoundboardStopAll {
        fade_ms: None,
        by: StudioCaller::User,
    });
    assert!(
        channel(&svc, &mic).on,
        "Stop all stops sound, not a toggled effect"
    );
    svc.stop_audio();
}

#[test]
fn a_pad_works_on_its_own_channel_and_says_so_when_it_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let a = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let b = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    make_pad(
        &svc,
        "only-b",
        "robot",
        SoundboardPlayMode::Toggle,
        Some(&b),
    );
    press(&svc, "only-b", StudioCaller::User);
    assert!(channel(&svc, &b).on && !channel(&svc, &a).on);
    make_pad(
        &svc,
        "gone",
        "robot",
        SoundboardPlayMode::Toggle,
        Some("pw:nothing"),
    );
    let why = refusal(press(&svc, "gone", StudioCaller::User));
    assert!(why.contains("not connected"), "{why}");
    // Every channel when none is named.
    make_pad(&svc, "all", "tiny", SoundboardPlayMode::Toggle, None);
    press(&svc, "all", StudioCaller::User);
    assert!(channel(&svc, &a).on && channel(&svc, &b).on);
    svc.stop_audio();
}

#[test]
fn the_assistant_cannot_get_around_the_voice_effect_limits_through_a_pad() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "robot", "robot", SoundboardPlayMode::Toggle, None);
    make_pad(&svc, "hold", "tiny", SoundboardPlayMode::Hold, None);
    // The assistant's socket, as the service marks it: whatever `by` says, it is the assistant.
    let mcp = |by| {
        svc.handle_for_client(
            Request::SoundboardPlay {
                bank_id: Some("default".into()),
                pad_id: "robot".into(),
                cue_only: false,
                by,
            },
            "mcp",
        )
    };
    // The assistant may not create or change a voice effect pad.
    let why = refusal(svc.handle_for_client(
        Request::SoundboardConfigureVoiceFx {
            bank_id: "default".into(),
            pad_id: "robot".into(),
            slot: None,
            label: None,
            tint: None,
            mode: None,
            voice_fx: SoundboardVoiceFx {
                effect: "giant".into(),
                amount: 50.0,
                channel: None,
            },
            by: StudioCaller::User,
        },
        "mcp",
    ));
    assert!(why.contains("Refused"), "{why}");

    // "Norse Voice Mix" on and the assistant not allowed live: refused, nothing changes, even
    // though the request says it comes from the person.
    svc.handle(Request::VoiceMixSet { on: true });
    let why = refusal(mcp(StudioCaller::User));
    assert!(why.contains("Norse Voice Mix"), "{why}");
    assert!(!channel(&svc, &mic).on && !is_on(&svc, "robot"));
    let why = refusal(svc.handle_for_client(
        Request::SoundboardPlay {
            bank_id: Some("default".into()),
            pad_id: "hold".into(),
            cue_only: false,
            by: StudioCaller::Agent,
        },
        "mcp",
    ));
    assert!(why.contains("Norse Voice Mix"), "{why}");
    assert!(!channel(&svc, &mic).on);

    // The person allows it: the same press works, and it is the assistant's step.
    svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(true),
    });
    mcp(StudioCaller::Agent);
    assert!(channel(&svc, &mic).on && is_on(&svc, "robot"));
    // Switching off through the pad is always allowed, and so is "stop".
    svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(false),
    });
    let r = mcp(StudioCaller::Agent);
    assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");
    assert!(!channel(&svc, &mic).on);
    svc.handle(Request::VoiceMixSet { on: false });
    svc.stop_audio();
}

#[test]
fn a_recording_blocks_the_assistants_pad_but_never_its_release() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "robot", "robot", SoundboardPlayMode::Toggle, None);
    make_pad(&svc, "hold", "tiny", SoundboardPlayMode::Hold, None);
    // The assistant holds a pad, then a recording starts, then it lets go.
    let mcp = |req| svc.handle_for_client(req, "mcp");
    mcp(Request::SoundboardPlay {
        bank_id: Some("default".into()),
        pad_id: "hold".into(),
        cue_only: false,
        by: StudioCaller::Agent,
    });
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("tiny"));
    fx_set(&svc, &mic, None, None, Some(false));
    fx_set(&svc, &mic, Some("giant"), None, Some(true));
    // (the hold above found nothing on; the person then chose giant)
    let take = dir.path().join("take");
    nv_record::Take::create(nv_record::TakeOptions::new(
        take.clone(),
        "Fx",
        48_000,
        nv_record::CivilTime::from_unix_utc(1_800_000_000),
        vec![nv_record::TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: nv_record::SampleFormat::Float32,
            channels: 2,
        }],
    ))
    .unwrap()
    .finish()
    .unwrap();
    {
        let mut st = lock(&svc.studio().state);
        st.engine_rec = Some(EngineRecordingState {
            state: TransportState::Recording,
            dir: take,
            take_id: "take".into(),
            take_name: "Fx".into(),
            rate: 48_000,
            frames: 0,
            sources: vec![mic.clone()],
            paused_by: None,
            pause_started: None,
            pause_count: 0,
            auto_pause: None,
            disk_free_bytes: None,
            disk_left_secs: None,
            pending_pause_by: None,
            pending_auto_pause: None,
            pending_marker_by: None,
            pending_marker_kind: None,
            marker_seq: 0,
            has_soundboard: false,
            engine_generation: None,
        });
    }
    // Switching an effect on through a pad: refused while recording.
    fx_set(&svc, &mic, None, None, Some(false));
    let why = refusal(mcp(Request::SoundboardPlay {
        bank_id: Some("default".into()),
        pad_id: "robot".into(),
        cue_only: false,
        by: StudioCaller::User,
    }));
    assert!(why.contains("recording"), "{why}");
    assert!(!channel(&svc, &mic).on);
    // The person's own press works while recording (it is theirs to decide).
    press(&svc, "robot", StudioCaller::User);
    assert!(channel(&svc, &mic).on);
    // The assistant may switch it off through the pad (always allowed).
    let r = mcp(Request::SoundboardPlay {
        bank_id: Some("default".into()),
        pad_id: "robot".into(),
        cue_only: false,
        by: StudioCaller::Agent,
    });
    assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");
    assert!(!channel(&svc, &mic).on);
    lock(&svc.studio().state).engine_rec = None;
    svc.stop_audio();
}

#[test]
fn a_refused_release_switches_the_effect_off_instead_of_leaving_it_on() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "hold", "tiny", SoundboardPlayMode::Hold, None);
    // The person had "giant" on; the assistant (allowed live) holds the pad; then the mix goes
    // on and the allowance is taken away; the assistant lets go. Putting "giant" back would be
    // switching an effect on live, which is refused, so it ends off, never stuck on "tiny".
    fx_set(&svc, &mic, Some("giant"), None, Some(true));
    svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(true),
    });
    svc.handle_for_client(
        Request::SoundboardPlay {
            bank_id: Some("default".into()),
            pad_id: "hold".into(),
            cue_only: false,
            by: StudioCaller::Agent,
        },
        "mcp",
    );
    assert_eq!(channel(&svc, &mic).effect.as_deref(), Some("tiny"));
    svc.handle(Request::VoiceMixSet { on: true });
    svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(false),
    });
    svc.handle_for_client(
        Request::SoundboardStop {
            pad_id: "hold".into(),
            fade_ms: None,
            by: StudioCaller::Agent,
        },
        "mcp",
    );
    assert!(!channel(&svc, &mic).on, "off, not stuck on the held effect");
    svc.handle(Request::VoiceMixSet { on: false });
    svc.stop_audio();
}

/// Hidden (D17.58): a bank that already has a voice effect pad keeps it. The pad is shown as
/// unavailable and does nothing, and no new one can be made. The other pads are untouched.
#[test]
fn switched_off_a_pad_from_before_is_kept_unavailable_and_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let boards = || crate::soundboard::SoundboardConfig {
        banks_dir: Some(dir.path().join("banks")),
        ..Default::default()
    };
    let svc = service(dir.path());
    svc.configure_soundboard(boards());
    svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    make_pad(&svc, "toggle", "robot", SoundboardPlayMode::Toggle, None);
    make_pad(&svc, "hold", "tiny", SoundboardPlayMode::Hold, None);
    drop(svc);

    let config = dir.path().join("norse-voice/config.toml");
    std::fs::remove_file(&config).unwrap();
    let svc = service_as_configured(dir.path());
    svc.configure_soundboard(boards());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let pads = |svc: &Service| match svc.handle(Request::SoundboardList { bank_id: None }) {
        Response::SoundboardList { banks, .. } => banks
            .into_iter()
            .flat_map(|b| b.pads)
            .filter(|p| p.voice_fx.is_some())
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let before = pads(&svc);
    assert_eq!(before.len(), 2, "both are still in the bank");
    for p in &before {
        assert_eq!(
            p.unavailable_reason.as_deref(),
            Some(nv_ipc::VOICE_FX_PAD_OFF)
        );
        assert!(!p.playing);
    }
    for id in ["toggle", "hold"] {
        for by in [StudioCaller::User, StudioCaller::Agent] {
            match press(&svc, id, by) {
                Response::Error { message } => assert_eq!(message, nv_ipc::VOICE_FX_PAD_OFF),
                other => panic!("{other:?}"),
            }
        }
        let r = release(&svc, id);
        assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");
        assert!(!is_on(&svc, id));
    }
    let r = svc.handle(Request::SoundboardConfigureVoiceFx {
        bank_id: "default".into(),
        pad_id: "new".into(),
        slot: None,
        label: None,
        tint: None,
        mode: None,
        voice_fx: SoundboardVoiceFx {
            effect: "robot".into(),
            amount: 50.0,
            channel: None,
        },
        by: StudioCaller::User,
    });
    assert!(
        matches!(&r, Response::Error { message } if message == nv_ipc::VOICE_FX_OFF),
        "{r:?}"
    );
    assert_eq!(pads(&svc), before);
    assert!(svc.voice_fx_engine_commands(&mic, false).is_empty());
    svc.stop_audio();
}
