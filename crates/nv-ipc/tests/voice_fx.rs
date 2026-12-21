//! Voice effects on the wire (D17.56, VX3): exact names and shapes, defaults for fields left
//! out, and every request, answer and event surviving a round trip. The CLI (VX5) and the MCP
//! tools (VX6) build on these.

use nv_ipc::{
    Event, Experimental, ProcessingJobSpec, ProcessingStartRequest, Request, Response,
    StudioCaller, VoiceFxApply, VoiceFxChannel, VoiceFxEffectInfo, VoiceFxFault, VoiceFxOnFault,
    VoiceFxParamInfo, VoiceFxStatus,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn round_trip_request(r: &Request) -> Value {
    let text = serde_json::to_string(r).unwrap();
    let back: Request = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, r, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn round_trip_response(r: &Response) -> Value {
    let text = serde_json::to_string(r).unwrap();
    let back: Response = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, r, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn round_trip_event(e: &Event) -> Value {
    let text = serde_json::to_string(e).unwrap();
    let back: Event = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, e, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn channel() -> VoiceFxChannel {
    VoiceFxChannel {
        channel: "podmic-usb-1".into(),
        label: "PodMic USB".into(),
        on: true,
        effect: Some("robot".into()),
        custom: None,
        name: Some("Robot".into()),
        amount: 70.0,
        amount_label: Some("Tone".into()),
        params: BTreeMap::from([("voice-fx.ring-mix".into(), 80.0)]),
        running: true,
        latency_ms: 25.0,
        monitor_latency_ms: 25.0,
        fault: None,
        podmic: true,
    }
}

fn status() -> VoiceFxStatus {
    VoiceFxStatus {
        channels: vec![channel()],
        on_fault: VoiceFxOnFault::Mute,
        allow_assistant_live: false,
        available: true,
        reason: None,
    }
}

#[test]
fn requests_have_stable_names_and_leave_out_what_is_not_given() {
    assert_eq!(
        round_trip_request(&Request::VoiceFxStatus { channel: None }),
        json!({"op": "voice-fx-status"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxStatus {
            channel: Some("mic".into())
        }),
        json!({"op": "voice-fx-status", "channel": "mic"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxList),
        json!({"op": "voice-fx-list"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxSet {
            channel: Some("mic".into()),
            effect: Some("giant".into()),
            amount: Some(80.0),
            params: BTreeMap::from([("voice-fx.pitch".into(), -7.0)]),
            on: Some(true),
            by: StudioCaller::Agent,
        }),
        json!({"op": "voice-fx-set", "channel": "mic", "effect": "giant", "amount": 80.0,
               "params": {"voice-fx.pitch": -7.0}, "on": true, "by": "assistant"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxSave {
            id: "my-robot".into(),
            name: "My robot".into(),
            channel: Some("mic".into()),
            params: BTreeMap::new(),
            overwrite: false,
            by: StudioCaller::User,
        }),
        json!({"op": "voice-fx-save", "id": "my-robot", "name": "My robot", "channel": "mic",
               "overwrite": false, "by": "you"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxDelete {
            id: "my-robot".into()
        }),
        json!({"op": "voice-fx-delete", "id": "my-robot"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxSettings {
            on_fault: Some(VoiceFxOnFault::PlainVoice),
            allow_assistant_live: None,
        }),
        json!({"op": "voice-fx-settings", "on_fault": "plain-voice"})
    );
    assert_eq!(
        round_trip_request(&Request::VoiceFxRetry),
        json!({"op": "voice-fx-retry"})
    );
}

#[test]
fn short_requests_take_their_defaults() {
    let r: Request = serde_json::from_value(json!({"op": "voice-fx-set", "on": false})).unwrap();
    assert_eq!(
        r,
        Request::VoiceFxSet {
            channel: None,
            effect: None,
            amount: None,
            params: BTreeMap::new(),
            on: Some(false),
            by: StudioCaller::User,
        }
    );
    let r: Request =
        serde_json::from_value(json!({"op": "voice-fx-save", "id": "a", "name": "A"})).unwrap();
    assert!(matches!(
        r,
        Request::VoiceFxSave {
            overwrite: false,
            by: StudioCaller::User,
            channel: None,
            ..
        }
    ));
    let r: Request = serde_json::from_value(json!({"op": "voice-fx-settings"})).unwrap();
    assert_eq!(
        r,
        Request::VoiceFxSettings {
            on_fault: None,
            allow_assistant_live: None
        }
    );
}

#[test]
fn answers_and_events_have_stable_shapes() {
    let v = round_trip_response(&Response::VoiceFx {
        status: status(),
        step_id: Some(4),
    });
    assert_eq!(v["ok"], "voice-fx");
    assert_eq!(v["step_id"], 4);
    assert_eq!(v["status"]["on_fault"], "mute");
    assert_eq!(v["status"]["allow_assistant_live"], false);
    assert_eq!(v["status"]["available"], true);
    let c = &v["status"]["channels"][0];
    assert_eq!(c["channel"], "podmic-usb-1");
    assert_eq!(c["effect"], "robot");
    assert_eq!(c["amount"], 70.0);
    assert_eq!(c["latency_ms"], 25.0);
    assert_eq!(c["monitor_latency_ms"], 25.0);
    assert_eq!(c["podmic"], true);
    assert_eq!(c["params"]["voice-fx.ring-mix"], 80.0);
    assert!(c.get("fault").is_none() && c.get("custom").is_none());

    let v = round_trip_response(&Response::VoiceFx {
        status: VoiceFxStatus::default(),
        step_id: None,
    });
    assert!(v.get("step_id").is_none());

    let v = round_trip_response(&Response::VoiceFxEffects {
        effects: vec![VoiceFxEffectInfo {
            id: "my-robot".into(),
            name: "My robot".into(),
            description: "Your own voice effect.".into(),
            builtin: false,
            amount_label: None,
            uses_pitch: false,
            params: BTreeMap::from([("voice-fx.mix".into(), 100.0)]),
        }],
        params: vec![VoiceFxParamInfo {
            id: "voice-fx.pitch".into(),
            key: "pitch".into(),
            label: "Pitch".into(),
            group: "Pitch".into(),
            unit: "st".into(),
            min: -12.0,
            max: 12.0,
            step: 0.1,
            default: 0.0,
        }],
    });
    assert_eq!(v["ok"], "voice-fx-effects");
    assert_eq!(v["effects"][0]["builtin"], false);
    assert_eq!(v["params"][0]["unit"], "st");

    let mut faulty = status();
    faulty.channels[0].on = false;
    faulty.channels[0].fault = Some(VoiceFxFault {
        reason: "NaN".into(),
        muted: true,
        message: "Voice effect stopped. Your channel is muted.".into(),
    });
    let v = round_trip_event(&Event::VoiceFxChanged {
        status: faulty.clone(),
        by: Some(StudioCaller::Agent),
        step_id: Some(9),
    });
    assert_eq!(v["event"], "voice-fx-changed");
    assert_eq!(v["by"], "assistant");
    assert_eq!(v["status"]["channels"][0]["fault"]["muted"], true);
    let v = round_trip_event(&Event::VoiceFxFault {
        channel: "podmic-usb-1".into(),
        fault: faulty.channels[0].fault.clone().unwrap(),
    });
    assert_eq!(v["event"], "voice-fx-fault");
    assert_eq!(v["fault"]["reason"], "NaN");
    let v = round_trip_event(&Event::VoiceFxEffectsChanged { effects: vec![] });
    assert_eq!(
        v,
        json!({"event": "voice-fx-effects-changed", "effects": []})
    );
}

#[test]
fn an_older_status_without_the_newer_fields_still_reads() {
    let s: VoiceFxStatus = serde_json::from_value(
        json!({"channels": [{"channel": "mic", "on": false, "amount": 50.0}]}),
    )
    .unwrap();
    assert!(s.available, "available defaults to true");
    assert_eq!(s.on_fault, VoiceFxOnFault::Mute);
    assert_eq!(s.channels[0].latency_ms, 0.0);
    assert!(s.channels[0].effect.is_none());
}

// --- voice effect pads (VX8) ---

#[test]
fn a_voice_effect_pad_request_has_a_stable_shape_and_round_trips() {
    use nv_ipc::{SoundboardPlayMode, SoundboardVoiceFx};
    let req = Request::SoundboardConfigureVoiceFx {
        bank_id: "default".into(),
        pad_id: "fx-1".into(),
        slot: Some(3),
        label: Some("Robot".into()),
        tint: None,
        mode: Some(SoundboardPlayMode::Hold),
        voice_fx: SoundboardVoiceFx {
            effect: "robot".into(),
            amount: 70.0,
            channel: None,
        },
        by: StudioCaller::User,
    };
    let v = round_trip_request(&req);
    assert_eq!(v["op"], "soundboard-configure-voice-fx");
    assert_eq!(v["mode"], "hold");
    assert_eq!(v["voice_fx"], json!({"effect": "robot", "amount": 70.0}));
    assert!(v.get("tint").is_none());
    // The amount defaults to the effect's own setting.
    let short: Request = serde_json::from_value(json!({
        "op": "soundboard-configure-voice-fx",
        "bank_id": "b", "pad_id": "p",
        "voice_fx": {"effect": "cave"}
    }))
    .unwrap();
    match short {
        Request::SoundboardConfigureVoiceFx { voice_fx, by, .. } => {
            assert_eq!(voice_fx.amount, 50.0);
            assert_eq!(by, StudioCaller::User);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_pad_without_a_voice_effect_looks_as_before_on_the_wire() {
    use nv_ipc::SoundboardPad;
    // An answer from an older service has no `voice_fx`: it still reads.
    let text = serde_json::to_string(&SoundboardPad {
        id: "a".into(),
        label: "A".into(),
        slot: Some(0),
        tint: None,
        mode: Default::default(),
        trim_start_ms: 0,
        trim_end_ms: None,
        fade_in_ms: 0,
        fade_out_ms: 0,
        normalize: false,
        gain_db: 0.0,
        send_to_virtual_source: false,
        cue_only: false,
        clip: serde_json::from_value(json!({"path": "clips/a.wav", "storage": "copied"})).unwrap(),
        loudness: None,
        voice_fx: None,
        waveform: Vec::new(),
        playing: false,
        unavailable_reason: None,
    })
    .unwrap();
    assert!(!text.contains("voice_fx"), "{text}");
    let back: SoundboardPad = serde_json::from_str(&text).unwrap();
    assert!(back.voice_fx.is_none());
}

/// The switch is told in the handshake (D17.58). An older service says nothing: off.
#[test]
fn the_handshake_says_what_is_switched_on_and_an_older_service_counts_as_off() {
    let old: Response = serde_json::from_str(r#"{"ok":"hello","version":4}"#).unwrap();
    let Response::Hello { experimental, .. } = old else {
        panic!("{old:?}");
    };
    assert!(experimental.is_none() && !experimental.voice_fx);
    let hello = |voice_fx| Response::Hello {
        version: 4,
        experimental: Experimental { voice_fx },
    };
    // Off looks as it always did, so an older client reads it too.
    assert_eq!(
        round_trip_response(&hello(false)),
        json!({"ok": "hello", "version": 4})
    );
    assert_eq!(
        round_trip_response(&hello(true)),
        json!({"ok": "hello", "version": 4, "experimental": {"voice_fx": true}})
    );
    // Something newer that this client does not know is ignored.
    let newer = r#"{"ok":"hello","version":4,"experimental":{"other":true}}"#;
    assert_eq!(
        serde_json::from_str::<Response>(newer).unwrap(),
        hello(false)
    );
}

#[test]
fn the_requests_about_voice_effects_are_told_from_the_rest() {
    let mine = [
        r#"{"op":"voice-fx-status"}"#,
        r#"{"op":"voice-fx-list"}"#,
        r#"{"op":"voice-fx-set","on":false}"#,
        r#"{"op":"voice-fx-save","id":"a","name":"A"}"#,
        r#"{"op":"voice-fx-delete","id":"a"}"#,
        r#"{"op":"voice-fx-settings"}"#,
        r#"{"op":"voice-fx-retry"}"#,
        r#"{"op":"soundboard-configure-voice-fx","bank_id":"b","pad_id":"p","voice_fx":{"effect":"robot"}}"#,
    ];
    for text in mine {
        let r: Request = serde_json::from_str(text).unwrap();
        assert!(r.is_voice_fx(), "{text}");
    }
    let job = |job| {
        Request::ProcessingStart(ProcessingStartRequest {
            job,
            by: StudioCaller::User,
        })
    };
    assert!(job(ProcessingJobSpec::VoiceFx(VoiceFxApply::default())).is_voice_fx());
    for r in [
        job(ProcessingJobSpec::ChooseVersion {
            take: "t".into(),
            track: None,
            version: Some("voice-fx".into()),
            strength: None,
        }),
        Request::VoiceMixStatus,
        Request::VoiceMixSet { on: true },
        Request::StudioMixerGet,
        Request::SoundboardStatus,
    ] {
        assert!(!r.is_voice_fx(), "{r:?}");
    }
}
