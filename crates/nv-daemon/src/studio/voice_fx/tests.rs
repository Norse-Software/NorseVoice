//! Voice effects in the service (VX3): PodMic accepted, off after a restart but remembered,
//! one undo step, the assistant's limits, faults (mute or plain voice, the fuse), saved
//! effects, `take.toml`, and the real engine (fake backend) reporting the latency. No real
//! audio or USB device; temp dirs only.

use super::super::{EngineRecordingState, StudioConfig};
use super::*;
use crate::audio::EngineConfig;
use crate::autopause::LogindTarget;
use nv_guard::Sentinel;
use nv_ipc::Request;
use nv_record::TransportState;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A service with voice effects switched on in `config` (D17.58).
fn service_with(engine: EngineConfig, config: &Path) -> Arc<Service> {
    crate::config::voice_fx_on(config);
    service_as_configured(engine, config)
}

fn service_as_configured(engine: EngineConfig, config: &Path) -> Arc<Service> {
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-voice-fx-test").start_detached();
    Service::with_studio(
        Sentinel::new(guard),
        None,
        Some(config.to_path_buf()),
        engine,
        StudioConfig {
            logind: LogindTarget::Disabled,
            ..StudioConfig::default()
        },
    )
}

/// A service whose engine cannot start (nothing here needs one).
fn service(dir: &Path) -> Arc<Service> {
    service_with(
        EngineConfig {
            program: Some(dir.join("no-such-engine")),
            fake: Some(String::new()),
        },
        &dir.join("norse-voice/config.toml"),
    )
}

fn status(svc: &Service) -> VoiceFxStatus {
    match svc.handle(Request::VoiceFxStatus { channel: None }) {
        Response::VoiceFx { status, .. } => status,
        other => panic!("{other:?}"),
    }
}

fn channel(svc: &Service, id: &str) -> VoiceFxChannel {
    status(svc)
        .channels
        .into_iter()
        .find(|c| c.channel == id)
        .unwrap_or_else(|| panic!("no channel {id}"))
}

fn set_req(ch: &str, effect: Option<&str>, amount: Option<f32>, on: Option<bool>) -> Request {
    Request::VoiceFxSet {
        channel: Some(ch.to_owned()),
        effect: effect.map(str::to_owned),
        amount,
        params: BTreeMap::new(),
        on,
        by: StudioCaller::User,
    }
}

fn set(
    svc: &Service,
    ch: &str,
    effect: Option<&str>,
    amount: Option<f32>,
    on: Option<bool>,
) -> Response {
    svc.handle(set_req(ch, effect, amount, on))
}

fn ok(r: Response) -> (VoiceFxStatus, Option<u64>) {
    match r {
        Response::VoiceFx { status, step_id } => (status, step_id),
        other => panic!("expected VoiceFx, got {other:?}"),
    }
}

fn refused(r: Response) -> String {
    match r {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn sent(svc: &Service, device: &str, ch: u16) -> Option<EngineCommand> {
    lock(&svc.studio().voice_fx)
        .sent
        .get(&(device.to_owned(), ch))
        .cloned()
}

fn sent_parts(svc: &Service, device: &str) -> (VoiceFxSettings, VoiceFxOnFault, bool) {
    match sent(svc, device, 0) {
        Some(EngineCommand::SetVoiceFx {
            settings,
            on_fault,
            mute,
            ..
        }) => (settings, on_fault, mute),
        other => panic!("the engine was not told: {other:?}"),
    }
}

#[test]
fn podmic_is_accepted_and_the_effect_starts_off_after_a_restart_but_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let c = channel(&svc, &mic);
    assert!(c.podmic, "the strip is a PodMic USB (D17.6)");
    assert!(
        !c.on && c.effect.is_none() && c.latency_ms == 0.0,
        "off at first: {c:?}"
    );

    let (st, step) = ok(set(&svc, &mic, Some("robot"), Some(70.0), Some(true)));
    assert!(step.is_some(), "one undo step");
    let c = st.channels.iter().find(|c| c.channel == mic).unwrap();
    assert!(c.on, "a PodMic USB takes a voice effect (D17.56): {c:?}");
    assert_eq!(c.effect.as_deref(), Some("robot"));
    assert_eq!(c.name.as_deref(), Some("Robot"));
    assert_eq!(c.amount, 70.0);
    assert_eq!(c.amount_label.as_deref(), Some("Tone"));
    assert_eq!(
        c.latency_ms, 25.0,
        "the processed tracks are 25 ms later than raw"
    );
    assert_eq!(c.monitor_latency_ms, 25.0);
    assert!(c.params.contains_key("voice-fx.ring-mix"));
    let (settings, _, mute) = sent_parts(&svc, &mic);
    assert_eq!(settings.effect, VoiceEffect::Robot);
    assert!(!mute);
    let saved = crate::config::load(&dir.path().join("norse-voice/config.toml")).unwrap();
    assert_eq!(saved.voice_fx[&mic].effect, "robot");
    assert_eq!(saved.voice_fx[&mic].amount, 70.0);

    // The service starts again: off, but the choice is there to switch on.
    drop(st);
    drop(svc);
    let svc = service(dir.path());
    let mic2 = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    assert_eq!(mic2, mic);
    let c = channel(&svc, &mic);
    assert!(!c.on, "off after a restart (D17.56): {c:?}");
    assert_eq!(c.effect.as_deref(), Some("robot"));
    assert_eq!(c.amount, 70.0);
    let (st, _) = ok(set(&svc, &mic, None, None, Some(true)));
    assert!(st.channels.iter().any(|c| c.channel == mic && c.on));
}

#[test]
fn every_change_is_one_mixer_undo_step_and_a_preset_never_switches_it_on() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    let (_, s1) = ok(set(&svc, &mic, Some("deeper"), None, Some(true)));
    let (_, s2) = ok(set(&svc, &mic, None, Some(20.0), None));
    assert!(s1.is_some() && s2.is_some() && s1 != s2);
    // The same again changes nothing: no step.
    let (_, s3) = ok(set(&svc, &mic, None, Some(20.0), None));
    assert_eq!(s3, None);
    let undo = |svc: &Service| {
        svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        })
    };
    assert!(matches!(undo(&svc), Response::StudioMixerState { .. }));
    let c = channel(&svc, &mic);
    assert!(c.on && c.amount == 50.0, "{c:?}");
    assert!(matches!(undo(&svc), Response::StudioMixerState { .. }));
    let c = channel(&svc, &mic);
    assert!(!c.on && c.effect.is_none(), "{c:?}");
    let (settings, _, _) = sent_parts(&svc, &mic);
    assert!(!settings.is_on(), "undo reaches the engine");
    assert!(matches!(
        svc.handle(Request::StudioMixerRedo),
        Response::StudioMixerState { .. }
    ));
    assert!(channel(&svc, &mic).on, "redo too");
    let (settings, _, _) = sent_parts(&svc, &mic);
    assert!(settings.is_on());
    // A voice preset never switches it on (or off).
    ok(set(&svc, &mic, None, None, Some(false)));
    let _ = svc.handle(Request::StudioApplyVoicePreset {
        channel: mic.clone(),
        preset: "podcast".into(),
        by: StudioCaller::User,
    });
    assert!(!channel(&svc, &mic).on);
}

#[test]
fn the_assistant_switches_off_always_but_on_only_when_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let mcp = |req| svc.handle_for_client(req, "mcp");
    // No "Norse Voice Mix" and no recording: allowed, and it is the assistant's step.
    ok(mcp(set_req(&mic, Some("giant"), None, Some(true))));
    // "Norse Voice Mix" on: only off, unless the person allows it live.
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: true }),
        Response::VoiceMix { .. }
    ));
    let why = refused(mcp(set_req(&mic, Some("tiny"), None, None)));
    assert!(why.contains("Norse Voice Mix"), "{why}");
    ok(mcp(set_req(&mic, None, None, Some(false))));
    ok(mcp(set_req(&mic, Some("off"), None, None)));
    // Undoing its own "off" would switch the effect on live: refused, and it stays off.
    let why = refused(mcp(Request::StudioMixerUndo { by: None }));
    assert!(why.contains("Norse Voice Mix"), "{why}");
    assert!(!channel(&svc, &mic).on);
    let why = refused(mcp(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(true),
    }));
    assert!(why.contains("Refused"), "{why}");
    let (st, _) = ok(svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(true),
    }));
    assert!(st.allow_assistant_live);
    ok(mcp(set_req(&mic, Some("tiny"), None, Some(true))));
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: false }),
        Response::VoiceMix { .. }
    ));
    // Deleting and the fuse belong to the person.
    assert!(refused(mcp(Request::VoiceFxDelete { id: "x".into() })).contains("Refused"));
    assert!(refused(mcp(Request::VoiceFxRetry)).contains("Refused"));
    // The assistant may undo its own step.
    assert!(matches!(
        mcp(Request::StudioMixerUndo {
            by: Some(StudioCaller::Agent)
        }),
        Response::StudioMixerState { .. }
    ));
    let saved = crate::config::load(&dir.path().join("norse-voice/config.toml")).unwrap();
    assert!(saved.voice_fx_assistant_live);
    svc.stop_audio();
}

#[test]
fn a_fault_mutes_with_a_message_until_the_person_chooses_and_trips_the_fuse() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    ok(set(&svc, &mic, Some("giant"), None, Some(true)));
    let generation = svc.test_install_stand_in_engine();
    let fault = |svc: &Service, muted: bool| {
        // Through the wire format, as the engine sends it.
        let wire = serde_json::to_string(&nv_audio::proto::Report::VoiceFxFault {
            device: mic.clone(),
            channel: 0,
            reason: "its output was not a number (NaN or infinity)".into(),
            muted,
        })
        .unwrap();
        svc.test_engine_report(generation, serde_json::from_str(&wire).unwrap());
    };
    fault(&svc, true);
    let c = channel(&svc, &mic);
    assert!(!c.on, "shown as off: {c:?}");
    let f = c.fault.clone().expect("the fault is shown");
    assert!(f.muted);
    assert!(f.message.contains("muted"), "{}", f.message);
    let (settings, _, mute) = sent_parts(&svc, &mic);
    assert!(
        mute && !settings.is_on(),
        "the engine keeps the channel muted"
    );

    // The assistant cannot lift the mute; the person can, by switching off.
    ok(svc.handle_for_client(set_req(&mic, None, None, Some(false)), "mcp"));
    assert!(channel(&svc, &mic).fault.is_some() && sent_parts(&svc, &mic).2);
    // A new amount alone does not bring the voice back.
    ok(set(&svc, &mic, None, Some(30.0), None));
    assert!(channel(&svc, &mic).fault.is_some() && sent_parts(&svc, &mic).2);
    ok(set(&svc, &mic, None, None, Some(false)));
    assert!(channel(&svc, &mic).fault.is_none());
    assert!(!sent_parts(&svc, &mic).2);

    // "Play my normal voice": the engine is told, and a fault does not mute.
    let (st, _) = ok(svc.handle(Request::VoiceFxSettings {
        on_fault: Some(VoiceFxOnFault::PlainVoice),
        allow_assistant_live: None,
    }));
    assert_eq!(st.on_fault, VoiceFxOnFault::PlainVoice);
    let saved = crate::config::load(&dir.path().join("norse-voice/config.toml")).unwrap();
    assert_eq!(saved.voice_fx_on_fault, VoiceFxOnFault::PlainVoice);
    ok(set(&svc, &mic, None, None, Some(true)));
    assert_eq!(sent_parts(&svc, &mic).1, VoiceFxOnFault::PlainVoice);
    fault(&svc, false);
    let c = channel(&svc, &mic);
    let f = c.fault.clone().unwrap();
    assert!(!f.muted && !c.on);
    assert!(f.message.contains("normal voice"), "{}", f.message);
    assert!(!sent_parts(&svc, &mic).2);

    // The third fault in ten minutes switches voice effects off until "Try again".
    ok(set(&svc, &mic, None, None, Some(true)));
    fault(&svc, true);
    let st = status(&svc);
    assert!(!st.available && st.reason.is_some(), "{st:?}");
    let why = refused(set(&svc, &mic, None, None, Some(true)));
    assert!(why.contains("Try again"), "{why}");
    // Undo cannot switch it on past the fuse either.
    assert!(matches!(
        svc.handle(Request::StudioMixerUndo { by: None }),
        Response::StudioMixerState { .. }
    ));
    assert!(!channel(&svc, &mic).on && !sent_parts(&svc, &mic).0.is_on());
    ok(set(&svc, &mic, None, None, Some(false)));
    ok(svc.handle(Request::VoiceFxRetry));
    assert!(status(&svc).available);
    ok(set(&svc, &mic, None, None, Some(true)));
    svc.test_remove_stand_in_engine();
}

#[test]
fn saved_effects_are_listed_chosen_kept_from_overwrites_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    let list = |svc: &Service| match svc.handle(Request::VoiceFxList) {
        Response::VoiceFxEffects { effects, params } => (effects, params),
        other => panic!("{other:?}"),
    };
    let (effects, params) = list(&svc);
    assert_eq!(effects.iter().filter(|e| e.builtin).count(), 11);
    assert!(effects.iter().any(|e| e.id == "disguise"));
    assert!(!effects.iter().any(|e| e.id == "off" || e.id == "custom"));
    assert_eq!(params.len(), nv_dsp::FX_PARAMS.len());
    assert!(
        params
            .iter()
            .any(|p| p.id == "voice-fx.pitch" && p.unit == "st")
    );

    ok(set(&svc, &mic, Some("deeper"), Some(80.0), None));
    let save = |id: &str, overwrite: bool, by: StudioCaller| {
        svc.handle(Request::VoiceFxSave {
            id: id.into(),
            name: "My deep voice".into(),
            channel: Some(mic.clone()),
            params: BTreeMap::from([("formant".to_owned(), -2.0)]),
            overwrite,
            by,
        })
    };
    assert!(matches!(
        save("my-deep", false, StudioCaller::User),
        Response::VoiceFxEffects { .. }
    ));
    let file = dir.path().join("norse-voice/voice-effects/my-deep.toml");
    let loaded = VoiceEffectPreset::from_toml(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(loaded.effect.params.formant_st, -2.0);
    assert_eq!(
        loaded.effect.params.pitch_st,
        VoiceEffect::Deeper.params_at(80.0).pitch_st,
        "taken from the channel"
    );
    assert!(refused(save("my-deep", false, StudioCaller::User)).contains("overwrite"));
    assert!(refused(save("my-deep", true, StudioCaller::Agent)).contains("Refused"));
    assert!(matches!(
        save("my-deep", true, StudioCaller::User),
        Response::VoiceFxEffects { .. }
    ));
    assert!(refused(save("robot", false, StudioCaller::User)).contains("ready-made"));
    assert!(refused(save("Bad Id", false, StudioCaller::User)).contains("lower-case"));

    let (effects, _) = list(&svc);
    let mine = effects.iter().find(|e| e.id == "my-deep").unwrap();
    assert!(!mine.builtin && mine.name == "My deep voice");

    let (st, _) = ok(set(&svc, &mic, Some("my-deep"), None, Some(true)));
    let c = st.channels.iter().find(|c| c.channel == mic).unwrap();
    assert_eq!(c.effect.as_deref(), Some("custom"));
    assert_eq!(c.custom.as_deref(), Some("my-deep"));
    assert_eq!(c.name.as_deref(), Some("My deep voice"));
    assert_eq!(c.params["voice-fx.formant"], -2.0);
    let (settings, _, _) = sent_parts(&svc, &mic);
    assert_eq!(settings.effect, VoiceEffect::Custom);
    assert_eq!(settings.params.formant_st, -2.0);
    // Changing a value: clamped, and it stays the person's own.
    let (st, _) = ok(svc.handle(Request::VoiceFxSet {
        channel: Some(mic.clone()),
        effect: None,
        amount: None,
        params: BTreeMap::from([("voice-fx.pitch".to_owned(), 99.0)]),
        on: None,
        by: StudioCaller::User,
    }));
    let c = st.channels.iter().find(|c| c.channel == mic).unwrap();
    assert_eq!(c.params["voice-fx.pitch"], 12.0, "clamped");
    assert!(refused(set(&svc, &mic, Some("warp-drive"), None, None)).contains("No voice effect"));
    assert!(refused(set(&svc, &mic, Some("off"), None, Some(true))).contains("Choose"));

    assert!(matches!(
        svc.handle(Request::VoiceFxDelete {
            id: "my-deep".into()
        }),
        Response::VoiceFxEffects { .. }
    ));
    assert!(!file.exists());
    let why = refused(svc.handle(Request::VoiceFxDelete {
        id: "my-deep".into(),
    }));
    assert!(why.contains("No saved"), "{why}");
    let why = refused(svc.handle(Request::VoiceFxDelete { id: "echo".into() }));
    assert!(why.contains("ready-made"), "{why}");
}

#[test]
fn take_toml_records_which_effect_was_on_when_and_the_latency() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let other = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    ok(set(&svc, &mic, Some("echo"), Some(30.0), Some(true)));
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
            dir: take.clone(),
            take_id: "take".into(),
            take_name: "Fx".into(),
            rate: 48_000,
            frames: 0,
            sources: vec![mic.clone(), other.clone()],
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
        st.open_voice_fx_spans(0);
    }
    // Changes before the first frame (in the count-in) were never on in the recording.
    ok(set(&svc, &mic, None, Some(40.0), None));
    ok(set(&svc, &mic, None, Some(30.0), None));
    lock(&svc.studio().state)
        .engine_rec
        .as_mut()
        .unwrap()
        .frames = 48_000;
    // The assistant may not switch one on while recording; it may switch one off.
    let why =
        refused(svc.handle_for_client(set_req(&other, Some("robot"), None, Some(true)), "mcp"));
    assert!(why.contains("recording"), "{why}");
    ok(set(&svc, &mic, None, Some(60.0), None)); // a change: a new stretch
    lock(&svc.studio().state)
        .engine_rec
        .as_mut()
        .unwrap()
        .frames = 72_000;
    ok(svc.handle_for_client(set_req(&mic, None, None, Some(false)), "mcp"));
    {
        let mut st = lock(&svc.studio().state);
        st.write_voice_fx_uses(&take, 96_000);
        st.engine_rec = None;
    }
    let uses = nv_record::read_voice_fx_uses(&take);
    assert_eq!(uses.len(), 2, "{uses:?}");
    assert_eq!(uses[0].channel, mic);
    assert_eq!(uses[0].effect, "echo");
    assert_eq!(uses[0].name, "Echo");
    assert_eq!((uses[0].frame, uses[0].end_frame), (0, Some(48_000)));
    assert_eq!(uses[0].amount, 30);
    assert_eq!(uses[0].latency_frames, 1200);
    assert_eq!(uses[1].amount, 60);
    assert_eq!((uses[1].frame, uses[1].end_frame), (48_000, Some(72_000)));
}

fn engine_bin() -> Option<PathBuf> {
    let found = std::env::current_exe().ok().and_then(|exe| {
        exe.ancestors().skip(1).find_map(|dir| {
            [
                dir.join(nv_audio::ENGINE_BINARY),
                dir.join("debug").join(nv_audio::ENGINE_BINARY),
            ]
            .into_iter()
            .find(|p| p.is_file())
        })
    });
    if found.is_none() {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
    }
    found
}

/// End to end with the real engine on its fake backend: a microphone the engine opens later
/// gets the effect at once, and the engine's own word on the latency reaches the status.
#[test]
fn the_engine_runs_the_effect_and_reports_its_latency() {
    let Some(bin) = engine_bin() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let svc = service_with(
        EngineConfig {
            program: Some(bin),
            fake: Some(String::new()),
        },
        &dir.path().join("norse-voice/config.toml"),
    );
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    ok(set(&svc, &mic, Some("phone-call"), None, Some(true)));
    // "Norse Voice Mix" holds the engine and opens the microphone.
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: true }),
        Response::VoiceMix { .. }
    ));
    let wait = |what: &str, done: &dyn Fn(&VoiceFxChannel) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let c = channel(&svc, &mic);
            if done(&c) {
                return c;
            }
            assert!(Instant::now() < deadline, "{what}: {c:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let c = wait("the engine runs it", &|c| c.running);
    assert_eq!(c.latency_ms, 25.0);
    assert_eq!(c.monitor_latency_ms, 25.0);
    ok(set(&svc, &mic, None, None, Some(false)));
    let c = wait("the engine faded it out", &|c| !c.running);
    assert_eq!(c.latency_ms, 0.0);
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: false }),
        Response::VoiceMix { .. }
    ));
    svc.stop_audio();
}

fn fault_report(svc: &Service, generation: u64, device: &str, channel: u16) {
    svc.test_engine_report(
        generation,
        nv_audio::proto::Report::VoiceFxFault {
            device: device.to_owned(),
            channel,
            reason: "its output was not a number (NaN or infinity)".into(),
            muted: true,
        },
    );
}

/// The assistant may switch "Norse Voice Mix" on, and a voice effect while the mix is off. The
/// two together must not get around "Allow the assistant to change voice effects live": off,
/// change the effect, on again.
#[test]
fn the_assistant_cannot_bring_its_effect_live_by_switching_the_mix_off_and_on() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let mcp = |req| svc.handle_for_client(req, "mcp");
    let mix = |on| Request::VoiceMixSet { on };
    assert!(matches!(svc.handle(mix(true)), Response::VoiceMix { .. }));
    refused(mcp(set_req(&mic, Some("giant"), None, Some(true))));
    assert!(matches!(mcp(mix(false)), Response::VoiceMix { .. }));
    ok(mcp(set_req(&mic, Some("giant"), None, Some(true))));
    let why = refused(mcp(mix(true)));
    assert!(why.contains("voice effect"), "{why}");
    assert!(!svc.voice_mix_on());
    // With its effect off, or with the person's leave, it may.
    ok(mcp(set_req(&mic, None, None, Some(false))));
    assert!(matches!(mcp(mix(true)), Response::VoiceMix { .. }));
    assert!(matches!(mcp(mix(false)), Response::VoiceMix { .. }));
    // An effect the person switched on themselves does not stand in the way.
    ok(set(&svc, &mic, Some("robot"), None, Some(true)));
    assert!(matches!(mcp(mix(true)), Response::VoiceMix { .. }));
    assert!(matches!(mcp(mix(false)), Response::VoiceMix { .. }));
    ok(svc.handle(Request::VoiceFxSettings {
        on_fault: None,
        allow_assistant_live: Some(true),
    }));
    ok(mcp(set_req(&mic, Some("giant"), None, Some(true))));
    assert!(matches!(mcp(mix(true)), Response::VoiceMix { .. }));
    svc.stop_audio();
}

/// A channel silenced by a fault stays silent when the receiver goes between Merged and Split
/// (other strips shape the same engine channel then), also when the assistant switches it.
#[test]
fn a_fault_mute_survives_a_switch_between_merged_and_split() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let rx = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
    let routing = |n| {
        let r = svc.handle_for_client(
            Request::Set {
                device: rx.clone(),
                param: "routing".into(),
                value: nv_core::Value::Choice(n),
            },
            "mcp",
        );
        assert!(matches!(r, Response::Set { .. }), "{r:?}");
    };
    let mute = |ch: u16| match sent(&svc, &rx, ch) {
        Some(EngineCommand::SetVoiceFx { mute, .. }) => mute,
        other => panic!("{other:?}"),
    };
    ok(set(&svc, &rx, Some("disguise"), None, Some(true)));
    let generation = svc.test_install_stand_in_engine();
    fault_report(&svc, generation, &rx, 0);
    assert!(mute(0));
    routing(1);
    let (tx1, tx2) = (format!("{rx}/tx1"), format!("{rx}/tx2"));
    assert!(mute(0) && mute(1), "both voices stay silent in Split");
    assert!(channel(&svc, &tx1).fault.is_some_and(|f| f.muted));
    // The person brings one transmitter back; the other stays silent, also in Merged.
    ok(set(&svc, &tx1, None, None, Some(false)));
    assert!(!mute(0) && mute(1));
    routing(0);
    assert!(mute(0), "Merged has the silenced voice in it");
    assert!(channel(&svc, &rx).fault.is_some());
    ok(set(&svc, &rx, None, None, Some(false)));
    assert!(!mute(0));
    routing(1);
    assert!(!mute(0) && !mute(1));
    assert!(channel(&svc, &tx2).fault.is_none());
    svc.test_remove_stand_in_engine();
}

/// One strip shapes both channels of a stereo microphone. A fault on the second one is that
/// strip's fault, and both channels failing at once count once.
#[test]
fn a_fault_on_the_second_channel_of_a_strip_is_shown_and_counted_once() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    let generation = svc.test_install_stand_in_engine();
    for _ in 0..2 {
        ok(set(&svc, &mic, Some("robot"), None, Some(true)));
        fault_report(&svc, generation, &mic, 1);
        let c = channel(&svc, &mic);
        assert!(!c.on && c.fault.is_some_and(|f| f.muted));
        assert!(sent_parts(&svc, &mic).2);
        fault_report(&svc, generation, &mic, 0);
        assert!(status(&svc).available, "two faults, not four");
    }
    svc.test_remove_stand_in_engine();
}

/// The engine applies a voice effect to every channel of a stereo microphone only once it knows
/// that they belong together, so it is told that first when it opens the microphone.
#[test]
fn a_stereo_microphone_opens_with_the_effect_on_both_channels() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    ok(set(&svc, &mic, Some("disguise"), None, Some(true)));
    let told = dir.path().join("told");
    svc.test_install_engine_script("exec cat > \"$0\"", &told);
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: true }),
        Response::VoiceMix { .. }
    ));
    let first = |what: &str| {
        let text = std::fs::read_to_string(&told).unwrap_or_default();
        text.lines().position(|l| l.contains(what))
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while first("set-voice-fx").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(first("\"open\"") < first("set-channel-use"));
    assert!(first("set-channel-use") < first("set-voice-fx"));
    svc.test_remove_stand_in_engine();
}

/// Two requests at once (a quick hold: start and stop from two programs): what the engine is
/// told last is what the service shows.
#[test]
fn the_engine_ends_up_with_the_last_choice_when_two_come_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let told = dir.path().join("told");
    svc.test_install_engine_script("exec cat > \"$0\"", &told);
    assert!(matches!(
        svc.handle(Request::VoiceMixSet { on: true }),
        Response::VoiceMix { .. }
    ));
    let last = || -> Option<EngineCommand> {
        std::fs::read_to_string(&told)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<EngineCommand>(l).ok())
            .rfind(|c| matches!(c, EngineCommand::SetVoiceFx { .. }))
    };
    for round in 0..60 {
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                gate.wait();
                ok(set(&svc, &mic, Some("robot"), None, Some(true)));
            });
            s.spawn(|| {
                gate.wait();
                ok(set(&svc, &mic, Some("giant"), None, Some(false)));
            });
        });
        let want = sent(&svc, &mic, 0);
        let c = channel(&svc, &mic);
        let Some(EngineCommand::SetVoiceFx { settings, .. }) = &want else {
            panic!("nothing sent")
        };
        assert_eq!(settings.is_on(), c.on, "round {round}");
        let deadline = Instant::now() + Duration::from_secs(1);
        while last() != want && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            last(),
            want,
            "round {round}: the engine heard them out of order"
        );
        let saved = crate::config::load(&dir.path().join("norse-voice/config.toml")).unwrap();
        assert_eq!(Some(&saved.voice_fx[&mic].effect), c.effect.as_ref());
        ok(set(&svc, &mic, Some("echo"), None, Some(false)));
    }
    svc.test_remove_stand_in_engine();
}

/// `config.toml` is read, changed and written by several requests at once: no key is lost.
#[test]
fn settings_saved_at_the_same_time_all_stay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "# mine\n").unwrap();
    std::thread::scope(|s| {
        for n in 0..4 {
            let path = &path;
            s.spawn(move || {
                for k in 0..15 {
                    let choice = crate::config::VoiceFxChoice {
                        effect: "robot".into(),
                        amount: 50.0,
                        ..Default::default()
                    };
                    crate::config::update(path, |t| {
                        crate::config::edit_voice_fx_choices(
                            t,
                            &[(format!("mic-{n}-{k}"), Some(choice))],
                        )
                    })
                    .unwrap();
                    if n == 0 {
                        crate::config::set_default_profile(path, &format!("m{k}"), Some("A"))
                            .unwrap();
                    }
                }
                crate::config::set_voice_mix(path, true).unwrap();
            });
        }
    });
    let c = crate::config::load(&path).unwrap();
    assert_eq!(c.voice_fx.len(), 60);
    assert_eq!(c.default_profile.len(), 15);
    assert!(c.voice_mix);
}

/// Your own effect is remembered with its name, not its id.
#[test]
fn a_saved_effect_keeps_its_name_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(dir.path());
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    assert!(matches!(
        svc.handle(Request::VoiceFxSave {
            id: "my-bot".into(),
            name: "My bot".into(),
            channel: None,
            params: BTreeMap::from([("ring-mix".to_owned(), 60.0)]),
            overwrite: false,
            by: StudioCaller::User,
        }),
        Response::VoiceFxEffects { .. }
    ));
    ok(set(&svc, &mic, Some("my-bot"), None, Some(true)));
    drop(svc);
    let svc = service(dir.path());
    svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    let c = channel(&svc, &mic);
    assert_eq!(c.custom.as_deref(), Some("my-bot"));
    assert_eq!(c.name.as_deref(), Some("My bot"));
    assert_eq!(c.params["voice-fx.ring-mix"], 60.0);
}

/// Hidden (D17.58): every request about voice effects is refused in plain words, whoever asks,
/// and the engine is never told about an effect, not even the one `config.toml` remembers. The
/// choice stays in the file, for when they are switched on.
#[test]
fn switched_off_nothing_is_answered_and_the_engine_never_gets_an_effect() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("norse-voice/config.toml");
    let no_engine = || EngineConfig {
        program: Some(dir.path().join("no-such-engine")),
        fake: Some(String::new()),
    };
    // An effect was chosen and was on, in a version that had them.
    let svc = service_with(no_engine(), &path);
    let mic = svc.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    ok(set(&svc, &mic, Some("robot"), Some(70.0), Some(true)));
    assert!(svc.experimental().voice_fx);
    drop(svc);
    let on = std::fs::read_to_string(&path).unwrap();
    let off = on.replace("voice_fx = true", "voice_fx = false");
    assert_ne!(on, off);
    std::fs::write(&path, &off).unwrap();

    let svc = service_as_configured(no_engine(), &path);
    assert_eq!(svc.add_simulated(&nv_drivers::models::NT_USB_PLUS), mic);
    assert!(svc.experimental().is_none());
    let requests = [
        Request::VoiceFxStatus { channel: None },
        Request::VoiceFxList,
        set_req(&mic, Some("robot"), None, Some(true)),
        set_req(&mic, None, None, Some(true)),
        set_req(&mic, None, None, Some(false)),
        Request::VoiceFxSave {
            id: "mine".into(),
            name: "Mine".into(),
            channel: Some(mic.clone()),
            params: BTreeMap::new(),
            overwrite: false,
            by: StudioCaller::User,
        },
        Request::VoiceFxDelete { id: "mine".into() },
        Request::VoiceFxSettings {
            on_fault: Some(VoiceFxOnFault::PlainVoice),
            allow_assistant_live: Some(true),
        },
        Request::VoiceFxRetry,
    ];
    for req in requests {
        for client in ["gui", "tray", "cli", "mcp"] {
            assert_eq!(
                refused(svc.handle_for_client(req.clone(), client)),
                nv_ipc::VOICE_FX_OFF,
                "{client}: {req:?}"
            );
        }
    }
    // What tells the engine otherwise: Norse Voice Mix opening the microphone, a mixer change,
    // an undo, and the microphone coming back.
    let mix = |on| svc.handle(Request::VoiceMixSet { on });
    assert!(matches!(mix(true), Response::VoiceMix { .. }));
    let _ = svc.handle(Request::StudioApplyVoicePreset {
        channel: mic.clone(),
        preset: "podcast".into(),
        by: StudioCaller::User,
    });
    let _ = svc.handle(Request::StudioMixerUndo {
        by: Some(StudioCaller::User),
    });
    svc.voice_fx_publish(None, None, true);
    svc.voice_fx_resend(&mic);
    assert!(svc.voice_fx_engine_commands(&mic, true).is_empty());
    assert!(lock(&svc.studio().voice_fx).sent.is_empty());
    mix(false);
    svc.stop_audio();
    let c = crate::config::load(&path).unwrap();
    assert_eq!(c.voice_fx[&mic].effect, "robot", "the choice is kept");
    assert!(!c.voice_fx_assistant_live);
}

/// The same with the real engine on its fake backend: it opens the microphone for "Norse Voice
/// Mix" and never says that an effect runs.
#[test]
fn switched_off_the_real_engine_runs_the_mix_without_an_effect() {
    let Some(bin) = engine_bin() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("norse-voice/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "[voice-fx.sim-podmic-usb]\neffect = \"robot\"\namount = 70.0\n",
    )
    .unwrap();
    let svc = service_as_configured(
        EngineConfig {
            program: Some(bin),
            fake: Some(String::new()),
        },
        &path,
    );
    let mic = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    svc.handle(Request::VoiceMixSet { on: true });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match svc.handle(Request::VoiceMixStatus) {
            Response::VoiceMix { status } if status.active && status.devices == [mic.clone()] => {
                break;
            }
            other => assert!(Instant::now() < deadline, "{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let rt = lock(&svc.studio().voice_fx);
    assert!(rt.sent.is_empty(), "{:?}", rt.sent);
    assert!(
        rt.engine.values().all(|e| e.latency_frames == 0),
        "{:?}",
        rt.engine
    );
    drop(rt);
    svc.handle(Request::VoiceMixSet { on: false });
    svc.stop_audio();
}
