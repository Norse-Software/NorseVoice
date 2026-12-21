//! Phase S10 data: presets as TOML, and the parameter metadata for the UI and MCP.

use nv_dsp::{
    ChainSettings, LoudnessTarget, MixSettings, PRESET_SCHEMA, ParamError, Preset, PresetError,
    StageId, Unit, VoicePreset, all_params, find_param, param_info, params,
};
use std::collections::HashSet;

// TOML.

#[test]
fn every_built_in_preset_round_trips_through_toml() {
    for p in Preset::ALL {
        let vp = p.to_voice_preset();
        let text = vp.to_toml();
        let loaded = VoicePreset::from_toml(&text).unwrap_or_else(|e| panic!("{}: {e}", p.id()));
        assert_eq!(loaded.preset, vp, "{}", p.id());
        assert!(
            loaded.clamped.is_empty(),
            "{}: {:?}",
            p.id(),
            loaded.clamped
        );
        // Written again, byte for byte the same.
        assert_eq!(loaded.preset.to_toml(), text);
    }
}

#[test]
fn the_toml_has_stable_readable_field_names() {
    let text = Preset::PodcastHost.to_voice_preset().to_toml();
    for line in [
        "schema = 1",
        "id = \"podcast-host\"",
        "name = \"Podcast host\"",
        "[target]",
        "kind = \"lufs\"",
        "integrated_lufs = -16.0",
        "mono_lufs = -19.0",
        "[chain]",
        "trim_db = 0.0",
        "[chain.high_pass]",
        "slope_db_per_oct = 12",
        "[chain.pop_guard]",
        "[chain.noise_reduction]",
        "amount_pct = 20.0",
        "[chain.gate]",
        "[chain.compressor]",
        "[chain.de_esser]",
        "max_reduction_db = 5.0",
        "[chain.voice_eq]",
        "mud_cut_q = 1.2",
        "presence_hz = 3500.0",
        "[chain.body]",
        "[chain.shine]",
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in:\n{text}"
        );
    }
    let acx = Preset::Audiobook.to_voice_preset().to_toml();
    assert!(acx.contains("kind = \"rms\""));
    assert!(acx.contains("noise_floor_max_db = -60.0"));
}

#[test]
fn a_user_preset_round_trips() {
    let mut vp = Preset::Radio.to_voice_preset();
    vp.id = "my-late-night-voice".into();
    vp.name = "My late-night voice".into();
    vp.chain.set("voice-eq.presence", 1.5).unwrap();
    vp.chain.set("high-pass.slope", 12.0).unwrap();
    vp.chain.trim_db = -2.5;
    let loaded = VoicePreset::from_toml(&vp.to_toml()).unwrap();
    assert_eq!(loaded.preset, vp);
}

#[test]
fn out_of_range_values_are_clamped_and_listed() {
    let mut text = Preset::PodcastHost.to_voice_preset().to_toml();
    text = text.replace("trim_db = 0.0", "trim_db = 99.0");
    text = text.replace("mud_cut_db = -2.0", "mud_cut_db = 4.0");
    text = text.replace("slope_db_per_oct = 12", "slope_db_per_oct = 20");
    text = text.replace("ratio = 3.0", "ratio = nan");
    text = text.replace("true_peak_max_db = -1.0", "true_peak_max_db = 3.0");
    let loaded = VoicePreset::from_toml(&text).unwrap();
    let c = loaded.preset.chain;
    assert_eq!(c.trim_db, 24.0);
    assert_eq!(c.voice_eq.params.mud_cut_db, 0.0);
    assert_eq!(c.high_pass.params.slope, nv_dsp::HighPassSlope::Db24);
    assert_eq!(c.compressor.params.ratio, 3.0, "NaN gives the default");
    assert_eq!(loaded.preset.target.peak_ceiling_db(), -0.5);
    for id in [
        "trim.gain",
        "voice-eq.mud-cut",
        "compressor.ratio",
        "target",
    ] {
        assert!(loaded.clamped.contains(&id), "{id} in {:?}", loaded.clamped);
    }
}

#[test]
fn unknown_keys_and_bad_files_are_refused() {
    let good = Preset::Radio.to_voice_preset().to_toml();
    let bad = good.replace("[chain.gate]\n", "[chain.gate]\ncolour = \"red\"\n");
    assert_eq!(
        VoicePreset::from_toml(&bad),
        Err(PresetError::UnknownKeys(vec!["chain.gate.colour".into()]))
    );
    let bad = format!("{good}\n[chain.reverb]\nenabled = true\n");
    assert_eq!(
        VoicePreset::from_toml(&bad),
        Err(PresetError::UnknownKeys(vec!["chain.reverb".into()]))
    );
    let newer = good.replace("schema = 1", "schema = 2");
    assert_eq!(VoicePreset::from_toml(&newer), Err(PresetError::Schema(2)));
    let no_schema = good.replace("schema = 1\n", "");
    assert!(matches!(
        VoicePreset::from_toml(&no_schema),
        Err(PresetError::Parse(_))
    ));
    let bad_id = good.replace("id = \"radio\"", "id = \"../etc\"");
    assert!(matches!(
        VoicePreset::from_toml(&bad_id),
        Err(PresetError::BadId(_))
    ));
    let bad_name = good.replace("name = \"Radio\"", "name = \"  \"");
    assert_eq!(VoicePreset::from_toml(&bad_name), Err(PresetError::BadName));
    let wrong_type = good.replace("trim_db = 0.0", "trim_db = \"loud\"");
    assert!(matches!(
        VoicePreset::from_toml(&wrong_type),
        Err(PresetError::Parse(_))
    ));
    let bad_kind = good.replace("kind = \"lufs\"", "kind = \"sones\"");
    assert!(VoicePreset::from_toml(&bad_kind).is_err());
    assert!(VoicePreset::from_toml("not toml [").is_err());
    assert_eq!(PRESET_SCHEMA, 1);
}

#[test]
fn missing_fields_get_their_defaults() {
    let text = "schema = 1\nid = \"tiny\"\nname = \"Tiny\"\n[target]\nkind = \"follow-export\"\n\
                [chain.voice_eq]\nenabled = true\npresence_db = 2.0\n";
    let loaded = VoicePreset::from_toml(text).unwrap();
    let c = loaded.preset.chain;
    assert!(c.voice_eq.enabled);
    assert_eq!(c.voice_eq.params.presence_db, 2.0);
    assert_eq!(c.voice_eq.params.presence_hz, 3500.0);
    assert!(!c.gate.enabled);
    assert_eq!(loaded.preset.target, LoudnessTarget::FollowExport);
}

// Parameter metadata.

/// Number of leaf values in a TOML table.
fn leaves(t: &toml::Table) -> usize {
    t.values()
        .map(|v| match v {
            toml::Value::Table(t) => leaves(t),
            _ => 1,
        })
        .sum()
}

#[test]
fn every_stored_value_has_metadata() {
    // Completeness: the strip has exactly one parameter per value in its TOML form.
    let strip: Vec<_> = StageId::CHAIN
        .iter()
        .flat_map(|&s| params(s).iter())
        .collect();
    let table = toml::Table::try_from(ChainSettings::default()).unwrap();
    assert_eq!(strip.len(), leaves(&table));
    let mix = toml::Table::try_from(MixSettings::default()).unwrap();
    assert_eq!(params(StageId::MixLimiter).len(), leaves(&mix));
    assert_eq!(
        all_params().count(),
        strip.len() + params(StageId::MixLimiter).len()
    );

    let mut ids = HashSet::new();
    for p in all_params() {
        assert!(ids.insert(p.id), "{} twice", p.id);
        assert_eq!(p.id, format!("{}.{}", p.stage.name(), p.key));
        assert!(p.min < p.max && p.step > 0.0, "{}", p.id);
        assert!((p.min..=p.max).contains(&p.default), "{}", p.id);
        assert!(!p.label.is_empty());
        assert_eq!(param_info(p.id), Some(p));
        assert_eq!(find_param(p.stage, p.key), Some(p));
        // The default is what the default settings hold.
        let got = if p.stage == StageId::MixLimiter {
            MixSettings::default().get(p.id)
        } else {
            ChainSettings::default().get(p.id)
        };
        assert_eq!(got, Some(p.default), "{}", p.id);
        if p.stage.can_disable() {
            assert!(
                params(p.stage).iter().any(|q| q.key == "enabled"),
                "{} has an on/off switch",
                p.stage.name()
            );
        }
    }
    assert!(param_info("voice-eq.presence").unwrap().simple);
    assert_eq!(param_info("compressor.ratio").unwrap().unit.symbol(), ":1");
    assert_eq!(param_info("voice-eq.mud-cut").unwrap().max, 0.0);
}

#[test]
fn set_clamps_and_get_reads_back() {
    let mut s = ChainSettings::default();
    for p in all_params().filter(|p| p.stage != StageId::MixLimiter) {
        assert_eq!(s.set(p.id, p.max + 1000.0), Ok(p.max), "{}", p.id);
        assert_eq!(s.get(p.id), Some(p.max));
        assert_eq!(s.set(p.id, p.min - 1000.0), Ok(p.min), "{}", p.id);
        assert_eq!(s.set(p.id, f32::NAN), Err(ParamError::NotFinite));
        assert_eq!(s.get(p.id), Some(p.min), "NaN changes nothing");
        let mid = p.clamp((p.min + p.max) / 2.0);
        assert_eq!(s.set(p.id, mid), Ok(mid), "{}", p.id);
    }
    assert_eq!(s.set("voice-eq.colour", 1.0), Err(ParamError::UnknownParam));
    assert_eq!(
        s.set("mix-limiter.ceiling", -1.0),
        Err(ParamError::UnknownParam)
    );
    // Switches and the slope snap.
    assert_eq!(s.set("gate.enabled", 0.7), Ok(1.0));
    assert!(s.gate.enabled);
    assert_eq!(s.set("high-pass.slope", 19.0), Ok(24.0));
    assert_eq!(
        s.set_stage_param(StageId::VoiceEq, "presence", 1.5),
        Ok(1.5)
    );
    assert_eq!(s.voice_eq.params.presence_db, 1.5);
    // The mix limiter.
    let mut m = MixSettings::default();
    assert_eq!(m.set("mix-limiter.ceiling", -12.0), Ok(-6.0));
    assert_eq!(m.limiter.params.ceiling_db, -6.0);
    assert_eq!(m.set("gate.range", 1.0), Err(ParamError::UnknownParam));
    // Every preset is inside the ranges.
    for p in Preset::ALL {
        let mut c = p.settings();
        assert_eq!(c.clamp_all(), 0, "{} is out of range", p.id());
        let mut t = MixSettings::for_target(&p.target());
        assert_eq!(t.clamp_all(), 0, "{} mix limiter", p.id());
    }
}

#[test]
fn units_and_steps_are_what_the_ui_needs() {
    let p = param_info("high-pass.freq").unwrap();
    assert_eq!((p.min, p.max, p.step, p.unit), (40.0, 200.0, 1.0, Unit::Hz));
    assert_eq!(p.scale, nv_dsp::Scale::Log);
    let p = param_info("noise-reduction.amount").unwrap();
    assert_eq!((p.min, p.max, p.step), (0.0, 100.0, 5.0));
    let p = param_info("mix-limiter.ceiling").unwrap();
    assert_eq!((p.min, p.max), (-6.0, -0.5));
    let p = param_info("trim.gain").unwrap();
    assert_eq!((p.min, p.max, p.step), (-24.0, 24.0, 0.5));
    assert!(param_info("compressor.auto-makeup").unwrap().is_switch());
}
