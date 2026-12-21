//! Validation rules: unique names, no loops, correct mix-minus, effects only where they belong.

use nv_studio::*;

fn errors(s: &StudioConfig) -> Vec<StudioError> {
    validate(s).err().unwrap_or_default()
}

fn send(from: &str) -> Send {
    Send {
        from: from.into(),
        gain_db: 0.0,
    }
}

#[test]
fn default_studios_are_valid() {
    assert_eq!(validate(&StudioConfig::default_studio()), Ok(()));
    assert_eq!(
        validate(&StudioConfig::default_studio_software_mic()),
        Ok(())
    );
}

#[test]
fn ids_must_be_unique_across_channels_and_buses() {
    let mut s = StudioConfig::default_studio();
    s.buses[1].id = "music".into();
    assert!(errors(&s).contains(&StudioError::DuplicateId("music".into())));
}

#[test]
fn names_must_be_unique_ignoring_case() {
    let mut s = StudioConfig::default_studio();
    s.channels[2].name = "SYSTEM".into();
    assert!(errors(&s).contains(&StudioError::DuplicateName("SYSTEM".into())));
}

#[test]
fn bad_ids_names_and_targets_are_refused() {
    let mut s = StudioConfig::default_studio();
    s.channels[1].id = "Sys tem".into();
    s.channels[2].name = " Music".into();
    s.buses[1].output = BusOutput::Device {
        target: Some("norse_voice.ch.music".into()),
    };
    s.channels[0].source = ChannelSource::Device {
        target: Some("alsa\"; rm".into()),
        layout: Layout::Mono,
        has_dsp: true,
    };
    let e = errors(&s);
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::BadId { id, .. } if id == "Sys tem"))
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::BadName { id, .. } if id == "music"))
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::BadTarget { id, .. } if id == "monitor"))
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::BadTarget { id, .. } if id == "mic"))
    );
}

#[test]
fn unknown_and_duplicate_sends_are_refused() {
    let mut s = StudioConfig::default_studio();
    s.buses[0].inputs.push(send("kazoo"));
    s.buses[0].inputs.push(send("mic"));
    let e = errors(&s);
    assert!(e.contains(&StudioError::UnknownSource {
        bus: "stream".into(),
        from: "kazoo".into()
    }));
    assert!(e.contains(&StudioError::DuplicateSend {
        bus: "stream".into(),
        from: "mic".into()
    }));
}

#[test]
fn a_bus_feeding_itself_is_a_loop() {
    let mut s = StudioConfig::default_studio();
    s.buses[1].inputs.push(send("monitor"));
    assert_eq!(
        errors(&s),
        vec![StudioError::Loop(vec!["monitor".into(), "monitor".into()])]
    );
}

#[test]
fn loops_through_buses_and_channels_are_refused() {
    // monitor -> (sends from) return channel -> fed by monitor: a loop.
    let mut s = StudioConfig::default_studio();
    s.channels.push(Channel {
        id: "ret".into(),
        name: "Return".into(),
        kind: ChannelKind::Other,
        source: ChannelSource::Bus {
            bus: "monitor".into(),
        },
        gain_db: 0.0,
        mute: false,
        solo: false,
        effects: vec![],
    });
    s.buses[1].inputs.push(send("ret"));
    let e = errors(&s);
    assert_eq!(e.len(), 1, "{e:?}");
    let StudioError::Loop(path) = &e[0] else {
        panic!("{e:?}")
    };
    assert_eq!(path.first(), path.last());
    assert!(path.contains(&"ret".to_string()) && path.contains(&"monitor".to_string()));

    // Bus to bus, two steps.
    let mut s = StudioConfig::default_studio();
    s.buses[0].inputs.push(send("monitor"));
    s.buses[1].inputs.push(send("stream"));
    assert!(matches!(errors(&s).as_slice(), [StudioError::Loop(_)]));
}

#[test]
fn a_submix_without_a_loop_is_fine() {
    let mut s = StudioConfig::default_studio();
    s.buses.push(Bus {
        id: "beds".into(),
        name: "Beds".into(),
        role: BusRole::Mix,
        output: BusOutput::Internal,
        inputs: vec![send("music"), send("system")],
    });
    // The stream takes the submix instead of music and system directly.
    s.buses[0]
        .inputs
        .retain(|i| i.from == "mic" || i.from == "chat");
    s.buses[0].inputs.push(send("beds"));
    s.buses[2].inputs = vec![send("mic"), send("beds")];
    assert_eq!(validate(&s), Ok(()));
}

#[test]
fn mix_minus_must_not_carry_the_caller() {
    let mut s = StudioConfig::default_studio();
    s.buses[2].inputs.push(send("chat"));
    assert!(errors(&s).contains(&StudioError::MixMinusHearsExcluded {
        bus: "chat_mix".into(),
        channel: "chat".into()
    }));
}

#[test]
fn mix_minus_must_not_carry_the_caller_through_a_submix() {
    let mut s = StudioConfig::default_studio();
    s.buses.push(Bus {
        id: "sub".into(),
        name: "Sub".into(),
        role: BusRole::Mix,
        output: BusOutput::Internal,
        inputs: vec![send("music"), send("chat")],
    });
    s.buses[2].inputs = vec![send("mic"), send("system"), send("sub")];
    assert!(errors(&s).contains(&StudioError::MixMinusHearsExcluded {
        bus: "chat_mix".into(),
        channel: "chat".into()
    }));
}

#[test]
fn mix_minus_must_match_the_bus_it_follows() {
    let mut s = StudioConfig::default_studio();
    s.buses[2].inputs.retain(|i| i.from != "music");
    assert_eq!(
        errors(&s),
        vec![StudioError::MixMinusMismatch {
            bus: "chat_mix".into(),
            follows: "stream".into(),
            missing: vec!["music".into()],
            extra: vec![],
        }]
    );

    let mut s = StudioConfig::default_studio();
    s.buses[0].inputs.retain(|i| i.from != "system");
    let e = errors(&s);
    assert!(
        matches!(&e[..], [StudioError::MixMinusMismatch { extra, .. }] if extra == &vec!["system".to_string()])
    );
}

#[test]
fn mix_minus_targets_must_exist() {
    let mut s = StudioConfig::default_studio();
    s.buses[2].role = BusRole::MixMinus {
        excludes: "stream".into(),
        follows: "chat_mix".into(),
    };
    assert!(matches!(
        errors(&s).as_slice(),
        [StudioError::MixMinusTarget { .. }]
    ));
}

#[test]
fn effects_only_on_a_mic_without_dsp() {
    // The default mic has DSP of its own.
    let mut s = StudioConfig::default_studio();
    s.channels[0].effects = vec![Effect::HighPass { freq: 80.0 }];
    assert!(matches!(
        errors(&s).as_slice(),
        [StudioError::EffectsNotAllowed { channel, .. }] if channel == "mic"
    ));

    // Not on music.
    let mut s = StudioConfig::default_studio_software_mic();
    s.channels[2].effects = vec![Effect::HighPass { freq: 80.0 }];
    assert!(matches!(
        errors(&s).as_slice(),
        [StudioError::EffectsNotAllowed { channel, .. }] if channel == "music"
    ));

    // Out of range.
    let mut s = StudioConfig::default_studio_software_mic();
    s.channels[0].effects.push(Effect::Peaking {
        freq: 30_000.0,
        q: 1.0,
        gain_db: 0.0,
    });
    s.channels[0].effects.push(Effect::LowShelf {
        freq: 100.0,
        gain_db: f32::NAN,
    });
    let e = errors(&s);
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::EffectRange { effect: 3, .. }))
    );
    assert!(
        e.iter()
            .any(|e| matches!(e, StudioError::EffectRange { effect: 4, .. }))
    );
}

#[test]
fn gains_rate_and_quantum_are_checked() {
    let mut s = StudioConfig::default_studio();
    s.channels[0].gain_db = 20.0;
    s.buses[0].inputs[0].gain_db = f32::INFINITY;
    s.rate = 22_050;
    s.quantum = 300;
    let e = errors(&s);
    assert!(e.contains(&StudioError::Rate(22_050)));
    assert!(e.contains(&StudioError::Quantum(300)));
    assert_eq!(
        e.iter()
            .filter(|e| matches!(e, StudioError::GainRange { .. }))
            .count(),
        2
    );
    // Every message is plain text without debug noise.
    for e in &e {
        let m = e.to_string();
        assert!(!m.is_empty() && !m.contains("Some("), "{m}");
    }
}

#[test]
fn solo_mutes_other_channels_only_on_listen_buses() {
    let mut s = StudioConfig::default_studio_software_mic();
    s.channels[2].solo = true; // music
    let lv = levels(&s);
    let muted: Vec<_> = lv
        .iter()
        .filter(|l| l.mute)
        .map(|l| l.node.as_str())
        .collect();
    assert_eq!(
        muted,
        vec![
            "norse_voice.send.mic.monitor.out",
            "norse_voice.send.system.monitor.out",
            "norse_voice.send.chat.monitor.out",
        ]
    );
    s.channels[1].gain_db = -6.0;
    let sys = levels(&s)
        .into_iter()
        .find(|l| l.node == "norse_voice.ch.system")
        .unwrap();
    assert!((sys.volume - 0.501).abs() < 0.001);
}

#[test]
fn studio_config_reads_from_toml() {
    let text = r#"
schema = 1
rate = 48000
quantum = 128

[[channels]]
id = "mic"
name = "Mic"
kind = "mic"
source = { type = "device", target = "alsa_input.usb-example-00.mono-fallback", layout = "mono", has-dsp = false }
effects = [ { type = "high-pass", freq = 90.0 } ]

[[channels]]
id = "chat"
name = "Chat"
kind = "chat"
source = { type = "app-sink" }

[[buses]]
id = "stream"
name = "Stream"
role = { type = "mix" }
output = { type = "virtual-source" }
inputs = [ { from = "mic" }, { from = "chat", gain-db = -3.0 } ]

[[buses]]
id = "back"
name = "Back"
role = { type = "mix-minus", excludes = "chat", follows = "stream" }
output = { type = "virtual-source" }
inputs = [ { from = "mic" } ]
"#;
    let s: StudioConfig = toml::from_str(text).unwrap();
    assert_eq!(validate(&s), Ok(()));
    assert_eq!(s.buses[0].inputs[1].gain_db, -3.0);
    let back: StudioConfig = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
    assert_eq!(back, s);
}

#[test]
fn hazards_name_the_default_followers() {
    let w = default_hazards(&StudioConfig::default_studio());
    assert_eq!(w.len(), 2);
    assert!(w[0].contains("channel mic") && w[1].contains("bus monitor"));
}

#[test]
fn write_dropin_writes_atomically_and_respects_foreign_files() {
    let dir = std::env::temp_dir().join(format!("nv-studio-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dropin_path(&dir);
    let text = render_dropin(&StudioConfig::default_studio()).unwrap();
    write_dropin(&path, &text).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    // Overwriting our own file is fine.
    write_dropin(&path, &text).unwrap();
    assert!(!path.with_extension("conf.tmp").exists());
    // Text that is not ours is refused, and so is replacing a file that is not ours.
    assert!(write_dropin(&path, "context.modules = []\n").is_err());
    std::fs::write(&path, "# someone else's\n").unwrap();
    assert!(write_dropin(&path, &text).is_err());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# someone else's\n"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
