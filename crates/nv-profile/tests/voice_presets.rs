//! Integration tests for versioned voice DSP preset storage in `nv-profile`.

use nv_dsp::{ChainSettings, LoudnessTarget, PRESET_SCHEMA, Preset, PresetError, VoicePreset};
use nv_profile::{
    MAX_PRESET_ID_LEN, MAX_PRESET_NAME_LEN, PresetOrigin, VOICE_PRESET_SCHEMA, VoicePresetError,
    VoicePresetStore, is_built_in_id, is_built_in_name, sanitize_voice_preset_id,
    validate_user_voice_preset, validate_voice_preset_name, voice_presets_dir_from_env,
};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static DIR_SEQ: AtomicU32 = AtomicU32::new(1);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("nv-profile-vp-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    TempDir(path)
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[test]
fn xdg_dir_resolution_prefers_xdg_then_home() {
    let xdg = OsStr::new("/tmp/custom-xdg");
    let home = OsStr::new("/tmp/fake-home");

    assert_eq!(
        voice_presets_dir_from_env(Some(xdg), Some(home)),
        Some(PathBuf::from("/tmp/custom-xdg/norse-voice/voice-presets"))
    );
    assert_eq!(
        voice_presets_dir_from_env(Some(OsStr::new("")), Some(home)),
        Some(PathBuf::from(
            "/tmp/fake-home/.config/norse-voice/voice-presets"
        ))
    );
    assert_eq!(
        voice_presets_dir_from_env(None, Some(home)),
        Some(PathBuf::from(
            "/tmp/fake-home/.config/norse-voice/voice-presets"
        ))
    );
    assert_eq!(voice_presets_dir_from_env(None, None), None);
}

#[test]
fn lists_eight_builtin_voices_and_sorted_user_presets() {
    let d = temp_dir("list");
    let store = VoicePresetStore::new(&d.0);

    let initial = store.list();
    assert_eq!(initial.len(), 8);
    for (entry, expected) in initial.iter().zip(Preset::VOICES) {
        assert_eq!(entry.origin, PresetOrigin::BuiltIn(expected));
        assert!(entry.is_built_in());
        assert!(!entry.is_user());
        assert_eq!(entry.built_in(), Some(expected));
        assert_eq!(entry.id(), expected.id());
        assert_eq!(entry.name(), expected.name());
        assert_eq!(entry.path, None);
    }

    let all = store.list_all();
    assert_eq!(all.len(), 9);
    assert_eq!(all[0].built_in(), Some(Preset::Off));
    assert!(store.list_user().is_empty());

    store
        .create(
            "zeta mic",
            "Warm late-night voice",
            LoudnessTarget::FollowExport,
            Preset::Natural.settings(),
        )
        .unwrap();
    store
        .create(
            "Alpha Pod",
            "Crisp narration",
            Preset::PodcastHost.target(),
            Preset::PodcastHost.settings(),
        )
        .unwrap();

    let user = store.list_user();
    let user_names: Vec<&str> = user.iter().map(|e| e.name()).collect();
    assert_eq!(user_names, ["Alpha Pod", "zeta mic"]);

    let combined = store.list();
    assert_eq!(combined.len(), 10);
    assert_eq!(combined[8].name(), "Alpha Pod");
    assert_eq!(combined[9].name(), "zeta mic");
}

#[test]
fn id_sanitization_and_name_validation_are_safe() {
    for raw in [
        "../../etc/passwd",
        "   ",
        "---",
        "...",
        "My Late-Night Voice!",
        "Østland & Åse (studio_1)",
        "a/b\\c\0d",
        &"x".repeat(200),
        &"ø".repeat(100),
        "🎙️ Studio Mic",
    ] {
        let id = sanitize_voice_preset_id(raw);
        assert!(
            VoicePreset::valid_id(&id),
            "sanitized {raw:?} -> {id:?} failed valid_id"
        );
        assert!(id.len() <= MAX_PRESET_ID_LEN);
        assert!(!id.starts_with('-'));
        assert!(!id.ends_with('-'));
        assert!(!id.contains("--"));
    }

    assert_eq!(sanitize_voice_preset_id("Østland & Åse"), "ostland-ase");
    assert_eq!(sanitize_voice_preset_id("   "), "preset");

    assert!(validate_voice_preset_name("  ").is_err());
    assert!(validate_voice_preset_name("a\nb").is_err());
    assert!(validate_voice_preset_name(&"a".repeat(MAX_PRESET_NAME_LEN + 1)).is_err());
    assert_eq!(
        validate_voice_preset_name("  Studio Warm  ").unwrap(),
        "Studio Warm"
    );
}

#[test]
fn create_save_new_and_save_enforce_uniqueness_and_builtins() {
    let d = temp_dir("create");
    let store = VoicePresetStore::new(&d.0);

    // Built-in names and ids are reserved.
    assert!(is_built_in_id("radio"));
    assert!(is_built_in_id("off"));
    assert!(is_built_in_name("  PODCAST HOST  "));
    assert!(matches!(
        store.create(
            "  Radio ",
            "",
            LoudnessTarget::FollowExport,
            ChainSettings::default()
        ),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));
    assert!(matches!(
        store.create(
            "off",
            "",
            LoudnessTarget::FollowExport,
            ChainSettings::default()
        ),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));

    // Create clamps out-of-range DSP values and persists schema = 1 TOML.
    let mut chain = Preset::YoutubeNarration.settings();
    chain.trim_db = 99.0;
    let created = store
        .create(
            "  Night Narration ",
            "Warm midnight voice",
            Preset::YoutubeNarration.target(),
            chain,
        )
        .unwrap();
    assert_eq!(created.id(), "night-narration");
    assert_eq!(created.name(), "Night Narration");
    assert_eq!(created.preset.schema, VOICE_PRESET_SCHEMA);
    assert_eq!(created.chain().trim_db, 24.0);
    assert_eq!(file_names(&d.0), ["night-narration.toml"]);

    // Creating or save_new with same name (case/space insensitive) refuses to overwrite.
    assert!(matches!(
        store.create(
            "night narration",
            "",
            LoudnessTarget::FollowExport,
            ChainSettings::default()
        ),
        Err(VoicePresetError::AlreadyExists(_))
    ));
    let mut dup_vp = Preset::Natural.to_voice_preset();
    dup_vp.id = String::new();
    dup_vp.name = "NIGHT NARRATION".into();
    assert!(matches!(
        store.save_new(dup_vp),
        Err(VoicePresetError::AlreadyExists(_))
    ));

    // Unique id skips built-in ids and existing user ids, even near the 64-byte limit.
    assert_eq!(store.unique_id("Radio"), "radio-2");
    assert_eq!(store.unique_id("Night Narration"), "night-narration-2");
    let long_name = "a".repeat(MAX_PRESET_ID_LEN);
    let long_created = store
        .create(
            &long_name,
            "",
            LoudnessTarget::FollowExport,
            ChainSettings::default(),
        )
        .unwrap();
    assert_eq!(long_created.id().len(), MAX_PRESET_ID_LEN);
    let next_long_id = store.unique_id(&long_name);
    assert!(VoicePreset::valid_id(&next_long_id));
    assert_ne!(next_long_id, long_created.id());

    // `save` overwrites an existing user preset by id, but forbids colliding with another's name.
    let mut updated = created.preset.clone();
    updated.chain.trim_db = -3.0;
    let saved = store.save(updated).unwrap();
    assert_eq!(saved.chain().trim_db, -3.0);
    assert_eq!(store.get("night-narration").unwrap().chain().trim_db, -3.0);

    let mut stealing_name = long_created.preset.clone();
    stealing_name.name = "Night Narration".into();
    assert!(matches!(
        store.save(stealing_name),
        Err(VoicePresetError::AlreadyExists(_))
    ));
}

#[test]
fn duplicate_works_for_builtin_and_user_presets() {
    let d = temp_dir("duplicate");
    let store = VoicePresetStore::new(&d.0);

    let copy1 = store.duplicate("radio", None).unwrap();
    assert_eq!(copy1.name(), "Radio copy");
    assert_eq!(copy1.id(), "radio-copy");
    assert_eq!(copy1.chain(), &Preset::Radio.settings());
    assert_eq!(copy1.target(), Preset::Radio.target());
    assert_eq!(copy1.style(), Preset::Radio.style());

    let copy2 = store.duplicate("Radio", None).unwrap();
    assert_eq!(copy2.name(), "Radio copy 2");
    assert_eq!(copy2.id(), "radio-copy-2");

    let custom_copy = store
        .duplicate("Podcast host", Some("My Host Setup"))
        .unwrap();
    assert_eq!(custom_copy.name(), "My Host Setup");
    assert_eq!(custom_copy.id(), "my-host-setup");
    assert_eq!(custom_copy.chain(), &Preset::PodcastHost.settings());

    // Duplicating a user preset with a max-length name stays within MAX_PRESET_NAME_LEN.
    let max_name = "B".repeat(MAX_PRESET_NAME_LEN);
    store
        .create(
            &max_name,
            "",
            LoudnessTarget::FollowExport,
            ChainSettings::default(),
        )
        .unwrap();
    let max_copy = store.duplicate(&max_name, None).unwrap();
    assert!(max_copy.name().chars().count() <= MAX_PRESET_NAME_LEN);
    assert!(max_copy.name().ends_with(" copy"));
}

#[test]
fn rename_and_update_modify_user_presets_and_refuse_builtins() {
    let d = temp_dir("rename-update");
    let store = VoicePresetStore::new(&d.0);

    // Built-ins cannot be renamed or updated.
    assert!(matches!(
        store.rename("Radio", "My Radio"),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));
    assert!(matches!(
        store.update(Preset::Radio.to_voice_preset()),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));
    assert!(matches!(
        store.update_settings("natural", None, ChainSettings::default()),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));

    let entry = store
        .create(
            "Draft One",
            "Rough draft",
            LoudnessTarget::FollowExport,
            Preset::Natural.settings(),
        )
        .unwrap();
    assert_eq!(file_names(&d.0), ["draft-one.toml"]);

    // Update settings in place.
    let mut new_chain = *entry.chain();
    new_chain.trim_db = 4.5;
    let updated = store
        .update_settings("draft-one", Some(Preset::VoiceOver.target()), new_chain)
        .unwrap();
    assert_eq!(updated.chain().trim_db, 4.5);
    assert_eq!(updated.target(), Preset::VoiceOver.target());
    assert_eq!(updated.style(), "Rough draft");

    // Case-only rename keeps the same id and file.
    let case_renamed = store.rename("Draft One", "draft one").unwrap();
    assert_eq!(case_renamed.id(), "draft-one");
    assert_eq!(case_renamed.name(), "draft one");
    assert_eq!(file_names(&d.0), ["draft-one.toml"]);

    // Full rename moves to new id/file and removes the old file.
    let renamed = store.rename("draft-one", "Final Studio").unwrap();
    assert_eq!(renamed.id(), "final-studio");
    assert_eq!(renamed.name(), "Final Studio");
    assert!(store.get("draft-one").is_none());
    assert_eq!(file_names(&d.0), ["final-studio.toml"]);
    assert_eq!(store.get("final-studio").unwrap().chain().trim_db, 4.5);

    // Update missing preset returns NotFound.
    let mut ghost = renamed.preset;
    ghost.id = "non-existent".into();
    assert!(matches!(
        store.update(ghost),
        Err(VoicePresetError::NotFound(_))
    ));
}

#[test]
fn delete_moves_to_trash_and_supports_restore_and_purge() {
    let d = temp_dir("trash");
    let store = VoicePresetStore::new(&d.0);

    // Built-in cannot be deleted.
    assert!(matches!(
        store.delete("Podcast host"),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));
    assert!(matches!(
        store.restore_latest(),
        Err(VoicePresetError::TrashEmpty)
    ));

    let p1 = store
        .create(
            "Desk Warm",
            "Desk mic",
            Preset::PodcastHost.target(),
            Preset::PodcastHost.settings(),
        )
        .unwrap();
    let p2 = store
        .create(
            "Travel Mic",
            "Headset",
            Preset::NoisyRoom.target(),
            Preset::NoisyRoom.settings(),
        )
        .unwrap();

    let t1 = store.delete(p1.id()).unwrap();
    let t2 = store.delete(p2.name()).unwrap();
    assert!(store.list_user().is_empty());
    assert!(file_names(&d.0).is_empty());

    // Trash list is ordered newest-deleted first.
    let trash = store.list_trash();
    assert_eq!(trash.len(), 2);
    assert_eq!(trash[0].trash_id, t2.trash_id);
    assert_eq!(trash[0].preset.name, "Travel Mic");
    assert_eq!(trash[1].trash_id, t1.trash_id);
    assert_eq!(trash[1].preset.name, "Desk Warm");

    // Path traversal trash_id is safely rejected.
    assert!(matches!(
        store.restore("../desk-warm"),
        Err(VoicePresetError::TrashNotFound(_))
    ));
    assert!(!store.purge_trashed("../desk-warm").unwrap());

    // Restore latest brings back "Travel Mic".
    let restored2 = store.restore_latest().unwrap();
    assert_eq!(restored2.id(), "travel-mic");
    assert_eq!(restored2.chain(), &Preset::NoisyRoom.settings());
    assert_eq!(store.list_trash().len(), 1);

    // Create a new "Desk Warm" while the old one is still in trash -> conflict on exact restore.
    let mut new_chain = Preset::Natural.settings();
    new_chain.trim_db = -6.0;
    store
        .create(
            "Desk Warm",
            "Replacement",
            LoudnessTarget::FollowExport,
            new_chain,
        )
        .unwrap();
    assert!(matches!(
        store.restore(&t1.trash_id),
        Err(VoicePresetError::AlreadyExists(_))
    ));
    // Trash entry was preserved after conflict.
    assert_eq!(store.list_trash().len(), 1);

    // `restore_as(..., None)` disambiguates cleanly and removes from trash.
    let restored1 = store.restore_as(&t1.trash_id, None).unwrap();
    assert_eq!(restored1.name(), "Desk Warm restored");
    assert_eq!(restored1.id(), "desk-warm-restored");
    assert_eq!(restored1.chain(), &Preset::PodcastHost.settings());
    assert!(store.list_trash().is_empty());

    // Delete again and test `purge_trashed` and `empty_trash`.
    let t3 = store.delete("travel-mic").unwrap();
    let t4 = store.delete("desk-warm-restored").unwrap();
    assert_eq!(store.list_trash().len(), 2);
    assert!(store.purge_trashed(&t3.trash_id).unwrap());
    assert!(!store.purge_trashed(&t3.trash_id).unwrap());
    assert_eq!(store.list_trash().len(), 1);
    assert_eq!(store.list_trash()[0].trash_id, t4.trash_id);
    assert_eq!(store.empty_trash().unwrap(), 1);
    assert!(store.list_trash().is_empty());
}

#[test]
fn import_export_validates_schema_clamps_and_protects_symlinks() {
    let d = temp_dir("import-export");
    let store_dir = d.0.join("voice-presets");
    let store = VoicePresetStore::new(&store_dir);

    // Export built-in to TOML and to file.
    let radio_toml = store.export_toml("Radio").unwrap();
    assert!(radio_toml.contains(&format!("schema = {PRESET_SCHEMA}")));

    let export_path = d.0.join("exported").join("my-radio.toml");
    store.export_to_file("radio", &export_path).unwrap();
    assert!(export_path.is_file());

    // Strict import refuses built-in collision; `import_toml_as` disambiguates.
    assert!(matches!(
        store.import_toml(&radio_toml),
        Err(VoicePresetError::BuiltInImmutable(_))
    ));
    let imported_auto = store.import_toml_as(&radio_toml, None).unwrap();
    assert_eq!(imported_auto.entry.name(), "Radio imported");
    assert_eq!(imported_auto.entry.id(), "radio-imported");
    assert!(imported_auto.clamped.is_empty());

    // Import TOML with out-of-range float clamps and reports clamped parameter.
    let mut custom = Preset::PodcastHost.to_voice_preset();
    custom.id = "custom-clamped".into();
    custom.name = "Custom Clamped".into();
    let mut custom_toml = custom.to_toml();
    custom_toml = custom_toml.replace("trim_db = 0.0", "trim_db = 50.0");
    let custom_file = d.0.join("incoming.toml");
    std::fs::write(&custom_file, &custom_toml).unwrap();

    let imported = store.import_from_file(&custom_file).unwrap();
    assert_eq!(imported.entry.chain().trim_db, 24.0);
    assert!(imported.clamped.contains(&"trim.gain"));

    // Invalid schema and unknown keys are rejected.
    let newer_schema = custom_toml.replace("schema = 1", "schema = 99");
    assert_eq!(
        store.import_toml(&newer_schema),
        Err(VoicePresetError::Preset(PresetError::Schema(99)))
    );
    let unknown_key = format!("{custom_toml}\n[chain.mystery]\nenabled = true\n");
    assert!(matches!(
        store.import_toml(&unknown_key),
        Err(VoicePresetError::Preset(PresetError::UnknownKeys(_)))
    ));

    // Symlink in the store folder is ignored on scan and never written through.
    let outside = d.0.join("outside.txt");
    std::fs::write(&outside, "keep-untouched").unwrap();
    let link_path = store_dir.join("sneaky.toml");
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();

    // Also drop a corrupt file and a file attempting to hijack built-in id "radio".
    std::fs::write(store_dir.join("broken.toml"), "not valid toml [[[").unwrap();
    std::fs::write(store_dir.join("hijack.toml"), &radio_toml).unwrap();

    let report = store.scan_user();
    assert_eq!(report.user_presets.len(), 2);
    // broken.toml and hijack.toml are reported in `skipped`; symlink is ignored by is_file().
    assert_eq!(report.skipped.len(), 2);
    // Built-in "Radio" was never shadowed.
    assert!(store.find("Radio").unwrap().is_built_in());

    // Saving a preset targeting the symlink id "sneaky" refuses to overwrite `outside`.
    let mut sneaky = Preset::Natural.to_voice_preset();
    sneaky.id = "sneaky".into();
    sneaky.name = "Sneaky".into();
    assert!(matches!(
        store.save(sneaky),
        Err(VoicePresetError::Io { .. })
    ));
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-untouched");

    // Export refuses writing through a symlink too.
    assert!(matches!(
        store.export_to_file("Radio", &link_path),
        Err(VoicePresetError::Io { .. })
    ));
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-untouched");

    // Explicit validation helper catches bad schema / built-in id.
    let mut bad_vp = Preset::Natural.to_voice_preset();
    bad_vp.schema = 2;
    assert!(validate_user_voice_preset(&bad_vp).is_err());
}
