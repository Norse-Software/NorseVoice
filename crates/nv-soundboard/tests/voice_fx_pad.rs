//! "Voice effect" pads in `bank.toml` (VX8, D17.56): `schema = 3` only when a bank has one, old
//! files load unchanged, files round-trip byte for byte, older builds refuse a newer file, and
//! a pad without a sound passes the checks, the library and the export.

use nv_soundboard::{
    BANK_SCHEMA, Bank, ClipRef, Pad, PlayMode, SoundboardError, VoiceFxPad, build_library,
    credits_text, export_bank,
};

fn sound(id: &str) -> Pad {
    let mut clip = ClipRef::copied(format!("clips/{id}.flac"));
    clip.duration_ms = Some(2_000);
    Pad::new(id, id, clip)
}

fn fx(id: &str, effect: &str, mode: PlayMode) -> Pad {
    Pad::new_voice_fx(id, id, VoiceFxPad::new(effect), mode)
}

#[test]
fn a_bank_with_a_voice_effect_pad_is_schema_3_and_round_trips_byte_for_byte() {
    let mut bank = Bank::new("fx", "Fx", 0).unwrap();
    bank.pads.push(sound("clap"));
    let mut robot = fx("robot", "robot", PlayMode::Hold);
    robot.slot = Some(1);
    if let Some(f) = robot.voice_fx.as_mut() {
        f.amount = 70.0;
        f.channel = Some("pw:mic".to_owned());
    }
    bank.pads.push(robot);
    let text = bank.to_toml().unwrap();
    assert!(text.starts_with("schema = 3\n"), "{text}");
    assert!(text.contains("[pads.voice-fx]"), "{text}");
    // The voice effect pad has no clip on disk.
    let fx_section = text.split("[[pads]]").nth(2).expect("second pad");
    assert!(!fx_section.contains("clip"), "{fx_section}");
    let loaded = Bank::from_toml(&text).unwrap();
    assert_eq!(loaded, bank);
    assert_eq!(loaded.to_toml().unwrap(), text, "byte for byte");
    assert_eq!(loaded.schema, BANK_SCHEMA);
}

#[test]
fn a_bank_without_one_is_still_written_as_before_so_older_builds_read_it() {
    let mut bank = Bank::new("old", "Old", 0).unwrap();
    bank.pads.push(sound("clap"));
    assert!(bank.to_toml().unwrap().starts_with("schema = 1\n"));
    let mut info = sound("info");
    info.clip.license = Some("CC0".into());
    bank.pads.push(info);
    assert!(bank.to_toml().unwrap().starts_with("schema = 2\n"));
}

#[test]
fn old_files_load_unchanged() {
    let v1 = "schema = 1\nid = \"b\"\nname = \"B\"\nindex = 0\n\n[[pads]]\nid = \"one\"\n\
              label = \"One\"\n\n[pads.clip]\npath = \"clips/one.wav\"\n";
    let bank = Bank::from_toml(v1).unwrap();
    assert!(!bank.pads[0].is_voice_fx());
    assert_eq!(bank.pads[0].clip.path, "clips/one.wav");
    // And a v2 file with clip info.
    let v2 = v1.replace("schema = 1", "schema = 2").replace(
        "path = \"clips/one.wav\"\n",
        "path = \"clips/one.wav\"\nlicense = \"CC0\"\n",
    );
    assert_eq!(
        Bank::from_toml(&v2).unwrap().pads[0]
            .clip
            .license
            .as_deref(),
        Some("CC0")
    );
}

#[test]
fn an_older_schema_cannot_carry_a_voice_effect_pad_and_a_newer_one_is_refused() {
    let mut bank = Bank::new("fx", "Fx", 0).unwrap();
    bank.pads.push(fx("robot", "robot", PlayMode::Toggle));
    let text = bank.to_toml().unwrap();
    let as_v2 = text.replace("schema = 3", "schema = 2");
    assert!(matches!(
        Bank::from_toml(&as_v2),
        Err(SoundboardError::Parse(_))
    ));
    let newer = text.replace("schema = 3", "schema = 4");
    assert_eq!(
        Bank::from_toml(&newer),
        Err(SoundboardError::UnsupportedSchema {
            found: 4,
            expected: BANK_SCHEMA
        })
    );
}

#[test]
fn a_voice_effect_pad_must_be_toggle_or_hold_without_a_sound_or_a_bad_effect() {
    let mut p = fx("a", "robot", PlayMode::OneShot);
    assert!(matches!(
        p.validate(),
        Err(SoundboardError::InvalidVoiceFx { .. })
    ));
    p.mode = PlayMode::Loop;
    assert!(p.validate().is_err());
    p.mode = PlayMode::Hold;
    assert!(p.validate().is_ok());
    for bad in ["", "Custom", "custom", "off", "has space", "../x"] {
        p.voice_fx = Some(VoiceFxPad::new(bad));
        assert!(p.validate().is_err(), "{bad:?}");
    }
    p.voice_fx = Some(VoiceFxPad {
        amount: 101.0,
        ..VoiceFxPad::new("robot")
    });
    assert!(p.validate().is_err());
    p.voice_fx = Some(VoiceFxPad {
        amount: f32::NAN,
        ..VoiceFxPad::new("robot")
    });
    assert!(p.validate().is_err());
    p.voice_fx = Some(VoiceFxPad::new("robot"));
    p.clip = ClipRef::copied("clips/x.wav");
    assert!(p.validate().is_err(), "a voice effect pad has no sound");
    // Unknown keys in the table are refused, like everywhere else in the file.
    let mut bank = Bank::new("fx", "Fx", 0).unwrap();
    bank.pads.push(fx("robot", "robot", PlayMode::Toggle));
    let text = bank
        .to_toml()
        .unwrap()
        .replace("effect = \"robot\"", "effect = \"robot\"\nbogus = 1");
    assert!(Bank::from_toml(&text).is_err());
}

#[test]
fn the_library_credits_and_export_leave_a_pad_without_a_sound_alone() {
    let mut bank = Bank::new("fx", "Fx", 0).unwrap();
    bank.pads.push(fx("robot", "robot", PlayMode::Toggle));
    assert!(build_library(std::slice::from_ref(&bank), None).is_empty());
    let credits = credits_text(std::slice::from_ref(&bank));
    assert_eq!(credits.unknown_license + credits.credited, 0);
    let dir = std::env::temp_dir().join(format!("nv-fx-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = export_bank(&bank, None, &dir.join("out"), 1 << 20).unwrap();
    assert_eq!((report.pads, report.clips), (1, 0));
    assert!(report.skipped.is_empty());
    let back = Bank::load(&dir.join("out/bank.toml")).unwrap();
    assert!(back.pads[0].is_voice_fx());
    let _ = std::fs::remove_dir_all(&dir);
}
