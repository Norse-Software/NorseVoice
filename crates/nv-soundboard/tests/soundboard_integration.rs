use nv_look::Pack;
use nv_soundboard::{
    BANK_SCHEMA, Bank, BankStore, ClipRef, ClipStorage, DEFAULT_CEILING_DBTP, DEFAULT_TARGET_LUFS,
    LoudnessBasis, MAX_AUTO_GAIN_DB, MAX_BANKS, MAX_FADE_MS, MAX_MANUAL_GAIN_DB, MAX_PADS_PER_BANK,
    MIN_MANUAL_GAIN_DB, NormalizationConfig, Pad, PadTint, PlayMode, SoundboardError,
    analyze_and_plan, banks_dir_from_env, cache_dir_from_env, clips_dir_from_env,
    measure_clip_loudness, sanitize_id, validate_bank_set,
};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static TEST_DIR_SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nv-soundboard-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synth_sine_stereo(sample_rate: u32, duration_ms: u64, freq_hz: f32, amp: f32) -> Vec<f32> {
    let frames = ((u128::from(sample_rate) * u128::from(duration_ms)) / 1_000) as usize;
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
        out.push(s);
        out.push(s);
    }
    out
}

/// Deterministic pseudo-random pink-ish noise (filtered white noise via 3-pole Paul Kellet approximation)
/// scaled to a target RMS amplitude.
fn synth_pink_noise_stereo(sample_rate: u32, duration_ms: u64, amp: f32) -> Vec<f32> {
    let frames = ((u128::from(sample_rate) * u128::from(duration_ms)) / 1_000) as usize;
    let mut out = Vec::with_capacity(frames * 2);
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let (mut b0, mut b1, mut b2) = (0.0f64, 0.0f64, 0.0f64);
    for _ in 0..frames {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let u = ((state >> 32) as f64 / f64::from(u32::MAX)) * 2.0 - 1.0;
        b0 = 0.99765 * b0 + u * 0.0990460;
        b1 = 0.96300 * b1 + u * 0.2965164;
        b2 = 0.57000 * b2 + u * 1.0526913;
        let pink = ((b0 + b1 + b2 + u * 0.1848) * 0.18) as f32 * amp;
        let s = pink.clamp(-1.0, 1.0);
        out.push(s);
        out.push(s);
    }
    out
}

fn sample_pad(id: &str) -> Pad {
    let mut clip = ClipRef::copied(format!("clips/{id}.flac"));
    clip.original_name = Some(format!("{id}.flac"));
    clip.duration_ms = Some(5_000);
    let mut pad = Pad::new(id, format!("Pad {id}"), clip);
    pad.slot = Some(0);
    pad.tint = Some(PadTint::Accent);
    pad.mode = PlayMode::Toggle;
    pad.trim_start_ms = 50;
    pad.trim_end_ms = Some(4_500);
    pad.fade_in_ms = 20;
    pad.fade_out_ms = 200;
    pad.gain_db = -1.5;
    pad.send_to_virtual_source = true;
    pad.cue_only = false;
    pad
}

#[test]
fn bank_toml_round_trip_is_byte_identical() {
    let mut bank = Bank::new("podcast", "Podcast", 0).unwrap();
    let mut pad1 = sample_pad("intro-theme");
    pad1.slot = Some(0);
    pad1.loudness = Some(
        analyze_and_plan(
            &synth_pink_noise_stereo(48_000, 1_500, 0.25),
            2,
            48_000,
            0,
            None,
            &NormalizationConfig::default(),
        )
        .unwrap(),
    );

    let mut pad2 = sample_pad("censor-beep");
    pad2.slot = Some(1);
    pad2.mode = PlayMode::Hold;
    pad2.tint = Some(PadTint::Danger);
    pad2.send_to_virtual_source = true;
    pad2.cue_only = false;

    let mut pad3 = sample_pad("cue-click");
    pad3.slot = Some(2);
    pad3.tint = Some(PadTint::Muted);
    pad3.send_to_virtual_source = false;
    pad3.cue_only = true;
    pad3.normalize = false;

    bank.pads.push(pad1);
    bank.pads.push(pad2);
    bank.pads.push(pad3);

    let toml_first = bank.to_toml().unwrap();
    let parsed = Bank::from_toml(&toml_first).unwrap();
    assert_eq!(parsed, bank);
    let toml_second = parsed.to_toml().unwrap();
    assert_eq!(
        toml_first, toml_second,
        "TOML round-trip must be byte-identical"
    );
}

#[test]
fn bank_store_atomic_save_load_delete_and_limits() {
    let tmp = TempDir::new("store");
    let store = BankStore::new(&tmp.0);
    assert!(store.list().unwrap().is_empty());

    // Save up to MAX_BANKS (8).
    for idx in 0..MAX_BANKS as u8 {
        let mut bank = Bank::new(format!("bank-{idx}"), format!("Bank {idx}"), idx).unwrap();
        let mut pad = sample_pad("sting");
        pad.slot = Some(0);
        bank.pads.push(pad);
        let path = store.save(&bank).unwrap();
        assert!(path.ends_with("bank.toml"));
        // Verify no leftover temp files exist next to bank.toml.
        let parent_entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(parent_entries, vec![OsStr::new("bank.toml")]);
    }

    let listed = store.list().unwrap();
    assert_eq!(listed.len(), MAX_BANKS);
    assert_eq!(listed[0].index, 0);
    assert_eq!(listed[7].index, 7);

    // 9th bank fails with TooManyBanks.
    let extra = Bank::new("bank-8", "Bank 8", 0).unwrap();
    assert!(matches!(
        store.save(&extra),
        Err(SoundboardError::TooManyBanks { max: 8, .. })
    ));

    // Deleting a bank frees room; conflicting index with different ID fails.
    assert!(store.delete("bank-7").unwrap());
    assert!(!store.delete("bank-7").unwrap());
    let conflict = Bank::new("bank-new", "Conflict", 0).unwrap();
    assert!(matches!(
        store.save(&conflict),
        Err(SoundboardError::BankConflict(_))
    ));

    // Updating existing bank with same ID succeeds.
    let mut updated = store.load("bank-0").unwrap();
    updated.name = "Podcast Main".to_owned();
    store.save(&updated).unwrap();
    assert_eq!(store.load("bank-0").unwrap().name, "Podcast Main");
}

#[test]
fn save_atomic_refuses_symlinks() {
    let tmp = TempDir::new("symlink");
    let target = tmp.0.join("secret.txt");
    std::fs::write(&target, "untouched").unwrap();
    let link = tmp.0.join("bank.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let bank = Bank::empty_default();
    let err = bank.save_atomic(&link).unwrap_err();
    assert!(matches!(err, SoundboardError::Io { .. }));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
}

#[test]
fn schema_version_and_unknown_fields_are_checked() {
    let mut bank = Bank::empty_default();
    bank.pads.push(sample_pad("one"));
    let toml_ok = bank.to_toml().unwrap();

    let toml_v2 = toml_ok.replace("schema = 1", "schema = 4");
    assert_eq!(
        Bank::from_toml(&toml_v2),
        Err(SoundboardError::UnsupportedSchema {
            found: 4,
            expected: BANK_SCHEMA,
        })
    );

    let toml_no_schema = toml_ok.replace("schema = 1\n", "");
    assert!(matches!(
        Bank::from_toml(&toml_no_schema),
        Err(SoundboardError::Parse(_))
    ));

    let toml_unknown = format!("{toml_ok}\nextra_field = true\n");
    assert!(matches!(
        Bank::from_toml(&toml_unknown),
        Err(SoundboardError::Parse(_))
    ));
}

#[test]
fn validation_rejects_invalid_banks_pads_trims_fades_gains_and_paths() {
    // Bank index >= MAX_BANKS
    assert!(matches!(
        Bank::new("ok", "Ok", MAX_BANKS as u8),
        Err(SoundboardError::InvalidIndex { .. })
    ));

    // Too many pads (> MAX_PADS_PER_BANK)
    let mut bank = Bank::empty_default();
    for i in 0..=MAX_PADS_PER_BANK {
        let mut p = sample_pad(&format!("pad-{i}"));
        p.slot = None;
        bank.pads.push(p);
    }
    assert!(matches!(
        bank.validate(),
        Err(SoundboardError::TooManyPads { .. })
    ));

    // Duplicate pad ID & duplicate pad slot
    let mut dup_id_bank = Bank::empty_default();
    dup_id_bank.pads.push(sample_pad("same"));
    let mut p2 = sample_pad("same");
    p2.slot = Some(1);
    dup_id_bank.pads.push(p2);
    assert!(matches!(
        dup_id_bank.validate(),
        Err(SoundboardError::DuplicatePadId { .. })
    ));

    let mut dup_slot_bank = Bank::empty_default();
    dup_slot_bank.pads.push(sample_pad("a"));
    dup_slot_bank.pads.push(sample_pad("b")); // both slot = Some(0)
    assert!(matches!(
        dup_slot_bank.validate(),
        Err(SoundboardError::DuplicatePadSlot { slot: 0, .. })
    ));

    // Trim start >= end, trim end > duration
    let mut bad_trim = sample_pad("trim");
    bad_trim.trim_start_ms = 500;
    bad_trim.trim_end_ms = Some(500);
    assert!(matches!(
        bad_trim.validate(),
        Err(SoundboardError::InvalidTrim { .. })
    ));

    bad_trim.trim_start_ms = 100;
    bad_trim.trim_end_ms = Some(6_000); // duration is 5_000
    assert!(matches!(
        bad_trim.validate(),
        Err(SoundboardError::InvalidTrim { .. })
    ));

    // Fade bounds
    let mut bad_fade = sample_pad("fade");
    bad_fade.fade_in_ms = MAX_FADE_MS + 1;
    assert!(matches!(
        bad_fade.validate(),
        Err(SoundboardError::InvalidFade {
            field: "fade_in_ms",
            ..
        })
    ));

    bad_fade.fade_in_ms = 10;
    bad_fade.fade_out_ms = MAX_FADE_MS + 1;
    assert!(matches!(
        bad_fade.validate(),
        Err(SoundboardError::InvalidFade {
            field: "fade_out_ms",
            ..
        })
    ));

    // Gain bounds
    for bad_gain in [
        MIN_MANUAL_GAIN_DB - 0.1,
        MAX_MANUAL_GAIN_DB + 0.1,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ] {
        let mut p = sample_pad("gain");
        p.gain_db = bad_gain;
        assert!(matches!(
            p.validate(),
            Err(SoundboardError::InvalidGain {
                field: "gain_db",
                ..
            })
        ));
    }

    // Unsafe IDs & clip paths
    assert!(matches!(
        Bank::new("../escape", "Escape", 0),
        Err(SoundboardError::InvalidId { .. })
    ));
    assert!(matches!(
        Bank::new("Upper", "Upper", 0),
        Err(SoundboardError::InvalidId { .. })
    ));
    assert!(matches!(
        Bank::new("ok", "   ", 0),
        Err(SoundboardError::InvalidName { .. })
    ));

    for unsafe_path in [
        "",
        "../../etc/passwd",
        "/etc/passwd",
        "clips\\evil.wav",
        "./rel.wav",
        "clips/\0bad.wav",
    ] {
        let mut p = Pad::new("safe", "Safe", ClipRef::copied(unsafe_path));
        p.clip.storage = ClipStorage::Copied;
        assert!(
            matches!(p.validate(), Err(SoundboardError::InvalidClipRef { .. })),
            "expected rejection for path {unsafe_path:?}"
        );
    }

    // Linked clip still rejects traversal and NULs, while allowing absolute paths
    let linked_abs = Pad::new("linked", "Linked", ClipRef::linked("/media/sfx/intro.wav"));
    assert!(linked_abs.validate().is_ok());
    let linked_trav = Pad::new("linked", "Linked", ClipRef::linked("/media/../etc/passwd"));
    assert!(matches!(
        linked_trav.validate(),
        Err(SoundboardError::InvalidClipRef { .. })
    ));

    // Bank set duplicate index / too many
    let b0 = Bank::new("b0", "B0", 0).unwrap();
    let b1 = Bank::new("b1", "B1", 0).unwrap();
    assert!(matches!(
        validate_bank_set(&[b0, b1]),
        Err(SoundboardError::DuplicateBankIndex(0))
    ));
}

#[test]
fn lufs_normalization_long_pink_noise_hits_minus_18_lufs() {
    // Synthesize ~2.5 s pink noise and scale it to around -28 LUFS.
    let raw = synth_pink_noise_stereo(48_000, 2_500, 0.3);
    let m0 = measure_clip_loudness(&raw, 2, 48_000, 0, None).unwrap();
    let lufs0 = m0.integrated_lufs.expect("2.5 s pink noise has finite I");
    let scale_to_minus_28 = 10f32.powf((-28.0 - lufs0) as f32 / 20.0);
    let quiet: Vec<f32> = raw.iter().map(|s| s * scale_to_minus_28).collect();

    let plan =
        analyze_and_plan(&quiet, 2, 48_000, 0, None, &NormalizationConfig::default()).unwrap();
    assert_eq!(plan.basis, LoudnessBasis::Integrated);
    assert_eq!(plan.target_lufs, DEFAULT_TARGET_LUFS);
    assert!(!plan.ceiling_limited);
    assert!(!plan.gain_capped);
    assert!(
        (plan.computed_gain_db - 10.0).abs() < 0.2,
        "expected ~+10 dB gain from -28 to -18 LUFS, got {}",
        plan.computed_gain_db
    );

    // Apply computed gain and re-measure: must land within +/- 0.5 LU of -18 LUFS
    // and never exceed -1.0 dBTP.
    let lin = 10f32.powf(plan.computed_gain_db as f32 / 20.0);
    let normalized: Vec<f32> = quiet.iter().map(|s| s * lin).collect();
    let after = measure_clip_loudness(&normalized, 2, 48_000, 0, None).unwrap();
    let after_lufs = after.integrated_lufs.unwrap();
    assert!(
        (after_lufs - (-18.0)).abs() <= 0.5,
        "expected -18.0 +/- 0.5 LUFS, got {after_lufs}"
    );
    assert!(
        after.true_peak_dbtp.unwrap() <= DEFAULT_CEILING_DBTP + 1e-4,
        "true peak exceeded -1.0 dBTP: {:?}",
        after.true_peak_dbtp
    );
}

#[test]
fn lufs_normalization_short_stinger_uses_momentary_and_respects_caps() {
    // 1) Short 250 ms click/stinger with a 2 ms transient peaking at ~ -0.45 dBFS:
    //    momentary loudness is well below -18 LUFS (so raw_gain_db > 0),
    //    yet ceiling -1.0 dBTP MUST limit gain below 0 dB so true peak stays <= -1.0 dBTP!
    let mut click = vec![0.0f32; 48_000 / 4 * 2]; // 250 ms stereo
    for (i, frame) in click.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        if i < 96 {
            // 2 ms burst at ~ -0.45 dBFS
            let s = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin() * 0.95;
            frame[0] = s;
            frame[1] = s;
        }
    }
    let click_plan =
        analyze_and_plan(&click, 2, 48_000, 0, None, &NormalizationConfig::default()).unwrap();
    assert_eq!(click_plan.basis, LoudnessBasis::Momentary);
    assert!(click_plan.computed_gain_db <= MAX_AUTO_GAIN_DB);
    assert!(click_plan.computed_gain_db < 0.0);
    assert!(click_plan.ceiling_limited);
    let projected_tp = click_plan.true_peak_dbtp.unwrap() + click_plan.computed_gain_db;
    assert!(
        projected_tp <= DEFAULT_CEILING_DBTP + 1e-6,
        "short stinger projected true peak {projected_tp} exceeds -1.0 dBTP"
    );

    // 2) Very quiet 500 ms stinger (-50 dBFS): must cap positive gain at +12.0 dB.
    let quiet_stinger = synth_sine_stereo(48_000, 500, 440.0, 0.003);
    let quiet_plan = analyze_and_plan(
        &quiet_stinger,
        2,
        48_000,
        0,
        None,
        &NormalizationConfig::default(),
    )
    .unwrap();
    assert_eq!(quiet_plan.basis, LoudnessBasis::Momentary);
    assert!(quiet_plan.gain_capped);
    assert!((quiet_plan.computed_gain_db - MAX_AUTO_GAIN_DB).abs() < 1e-6);

    // 3) Pure silence: zero gain, Silence basis.
    let silence = vec![0.0f32; 48_000 * 2];
    let silence_plan = analyze_and_plan(
        &silence,
        2,
        48_000,
        0,
        None,
        &NormalizationConfig::default(),
    )
    .unwrap();
    assert_eq!(silence_plan.basis, LoudnessBasis::Silence);
    assert_eq!(silence_plan.computed_gain_db, 0.0);
}

#[test]
fn lufs_analysis_only_measures_trimmed_region() {
    // First 1 s is loud (0.8 amp), next 1.5 s is quiet (0.05 amp).
    // Trimming [1000, 2500] should see only the quiet part and boost it, not attenuate it.
    let mut audio = synth_sine_stereo(48_000, 1_000, 1000.0, 0.8);
    audio.extend(synth_sine_stereo(48_000, 1_500, 440.0, 0.05));

    let full =
        analyze_and_plan(&audio, 2, 48_000, 0, None, &NormalizationConfig::default()).unwrap();
    let trimmed = analyze_and_plan(
        &audio,
        2,
        48_000,
        1_000,
        Some(2_500),
        &NormalizationConfig::default(),
    )
    .unwrap();

    assert!(full.computed_gain_db < 0.0);
    assert!(trimmed.computed_gain_db > 5.0);
    assert_eq!(trimmed.duration_ms, 1_500);
}

#[test]
fn palette_tokens_and_xdg_paths_work() {
    for pack in Pack::ALL {
        let tokens = pack.tokens();
        for tint in PadTint::ALL {
            let _rgb = tint.resolve_rgb(&tokens);
        }
    }

    assert_eq!(
        banks_dir_from_env(Some(OsStr::new("/tmp/xdg-cfg")), None),
        Some(PathBuf::from("/tmp/xdg-cfg/norse-voice/soundboard/banks"))
    );
    assert_eq!(
        clips_dir_from_env(None, Some(OsStr::new("/tmp/fakehome"))),
        Some(PathBuf::from(
            "/tmp/fakehome/.local/share/norse-voice/soundboard/clips"
        ))
    );
    assert_eq!(
        cache_dir_from_env(None, Some(OsStr::new("/tmp/fakehome"))),
        Some(PathBuf::from("/tmp/fakehome/.cache/norse-voice/soundboard"))
    );
    assert_eq!(sanitize_id("  Intro Theme!! ", "pad"), "intro-theme");
}
