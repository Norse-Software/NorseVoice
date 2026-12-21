//! Library index, clip info (schema 2), folder scan, bank export/import and credits.

use nv_soundboard::{
    BANK_SCHEMA, Bank, BankStore, ClipImportOptions, ClipInfoPatch, ClipRef, ClipStorage,
    EXPORT_CLIPS_DIR, Pad, SoundboardError, bank_folder_clip_path, build_library, credits_text,
    export_bank, import_clip, license_requires_credit, read_bank_folder, scan_audio_folder,
    scan_audio_folder_with_entry_limit, set_clip_info,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nv-sb-lt-{tag}-{}-{n}", std::process::id()));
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

fn write_wav(path: &Path, freq: f32) {
    let frames = 4_800;
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let s = (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin() * 0.3;
        samples.push(s);
        samples.push(s);
    }
    let data: Vec<u8> = samples
        .iter()
        .flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes())
        .collect();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&48_000u32.to_le_bytes());
    bytes.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&data);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn pad_from(src: &Path, clips: &Path, id: &str, slot: u8) -> Pad {
    let imported = import_clip(src, clips, &ClipImportOptions::default()).unwrap();
    let mut pad = imported.to_pad(id, id).unwrap();
    pad.slot = Some(slot);
    pad
}

#[test]
fn scan_is_recursive_sorted_capped_and_skips_hidden_and_links() {
    let t = TempDir::new("scan");
    let root = &t.0;
    write_wav(&root.join("b.wav"), 300.0);
    write_wav(&root.join("a.wav"), 200.0);
    write_wav(&root.join("sub/deep/c.wav"), 400.0);
    write_wav(&root.join(".hidden/d.wav"), 500.0);
    write_wav(&root.join(".dot.wav"), 600.0);
    std::fs::write(root.join("notes.txt"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("a.wav"), root.join("link.wav")).unwrap();

    let scan = scan_audio_folder(root, 256).unwrap();
    let names: Vec<_> = scan
        .files
        .iter()
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["a.wav", "b.wav", "sub/deep/c.wav"]);
    assert_eq!(scan.ignored_non_audio, 1);
    assert_eq!(scan.over_limit, 0);

    let capped = scan_audio_folder(root, 2).unwrap();
    assert_eq!(capped.files.len(), 2);
    assert_eq!(capped.over_limit, 1);

    assert!(scan_audio_folder(&root.join("a.wav"), 10).is_err());
}

#[test]
fn scan_stops_at_the_entry_limit_and_says_so() {
    let t = TempDir::new("scan-limit");
    let root = &t.0;
    for i in 0..6 {
        write_wav(&root.join(format!("f{i}.wav")), 200.0 + i as f32);
        write_wav(&root.join(format!("d{i}/x.wav")), 300.0 + i as f32);
    }
    let all = scan_audio_folder_with_entry_limit(root, 256, 1_000).unwrap();
    assert!(!all.entry_limit_reached);
    assert_eq!(all.files.len(), 12);

    let cut = scan_audio_folder_with_entry_limit(root, 256, 5).unwrap();
    assert!(cut.entry_limit_reached);
    assert!(cut.files.len() + cut.ignored_non_audio + cut.over_limit < 12);
}

#[test]
fn schema_1_files_read_unchanged_and_migrate_in_memory() {
    let t = TempDir::new("migrate");
    let src = t.0.join("s.wav");
    write_wav(&src, 220.0);
    let clips = t.0.join("clips");
    let mut bank = Bank::new("old", "Old", 0).unwrap();
    bank.pads.push(pad_from(&src, &clips, "one", 0));

    // No info: written as schema 1 exactly as before.
    let text = bank.to_toml().unwrap();
    assert!(text.starts_with("schema = 1\n"), "{text}");
    assert!(!text.contains("license") && !text.contains("tags"));

    // An old file is read, with empty info, and comes out as schema 2 in memory.
    let loaded = Bank::from_toml(&text).unwrap();
    assert_eq!(loaded.schema, BANK_SCHEMA);
    assert!(!loaded.pads[0].clip.has_info());
    assert_eq!(loaded, bank);
}

#[test]
fn clip_info_makes_schema_2_and_round_trips() {
    let t = TempDir::new("info");
    let src = t.0.join("s.wav");
    write_wav(&src, 220.0);
    let clips = t.0.join("clips");
    let mut bank = Bank::new("b", "B", 0).unwrap();
    bank.pads.push(pad_from(&src, &clips, "one", 0));
    bank.pads[0].clip.license = Some("CC BY 4.0".into());
    bank.pads[0].clip.author = Some("Jane Doe".into());
    bank.pads[0].clip.source_url = Some("https://example.org/s".into());
    bank.pads[0].clip.tags = vec!["applause".into(), "crowd".into()];

    let text = bank.to_toml().unwrap();
    assert!(text.starts_with("schema = 2\n"), "{text}");
    assert_eq!(Bank::from_toml(&text).unwrap(), bank);

    let mut bad = bank.clone();
    bad.pads[0].clip.source_url = Some("javascript:alert(1)".into());
    assert!(bad.validate().is_err());
    bad.pads[0].clip.source_url = None;
    bad.pads[0].clip.tags = (0..17).map(|n| format!("t{n}")).collect();
    assert!(bad.validate().is_err());
}

#[test]
fn library_groups_by_sha_lists_orphans_searches_and_edits_info() {
    let t = TempDir::new("lib");
    let (a, b) = (t.0.join("a.wav"), t.0.join("b.wav"));
    write_wav(&a, 220.0);
    write_wav(&b, 330.0);
    let clips = t.0.join("clips");
    let mut b1 = Bank::new("one", "One", 0).unwrap();
    b1.pads.push(pad_from(&a, &clips, "alpha", 0));
    let mut b2 = Bank::new("two", "Two", 1).unwrap();
    b2.pads.push(pad_from(&a, &clips, "alpha-again", 0));
    b2.pads.push(pad_from(&b, &clips, "beta", 1));
    // A file in the clips folder no pad uses.
    let orphan = t.0.join("o.wav");
    write_wav(&orphan, 440.0);
    import_clip(&orphan, &clips, &ClipImportOptions::default()).unwrap();

    let mut banks = vec![b1, b2];
    let lib = build_library(&banks, Some(&clips));
    assert_eq!(lib.len(), 3, "{lib:#?}");
    let shared = lib.iter().find(|c| c.used_by.len() == 2).unwrap();
    assert!(shared.present);
    assert_eq!(lib.iter().filter(|c| c.used_by.is_empty()).count(), 1);

    let sha = shared.sha256.clone().unwrap();
    let changed = set_clip_info(
        &mut banks,
        &sha,
        &ClipInfoPatch {
            license: Some("CC0".into()),
            tags: Some(vec![" Crowd ".into(), "crowd".into(), "Cheer".into()]),
            ..ClipInfoPatch::default()
        },
    )
    .unwrap();
    assert_eq!(changed, 2);
    let lib = build_library(&banks, Some(&clips));
    let shared = lib.iter().find(|c| c.used_by.len() == 2).unwrap();
    assert_eq!(shared.tags, ["crowd", "cheer"]);
    assert!(shared.matches(Some("CHEER"), None));
    assert!(shared.matches(None, Some("crowd")));
    assert!(!shared.matches(None, Some("rain")));
    assert!(!shared.matches(Some("zzz"), None));

    // Clearing and refusing.
    set_clip_info(
        &mut banks,
        &sha,
        &ClipInfoPatch {
            license: Some(String::new()),
            ..ClipInfoPatch::default()
        },
    )
    .unwrap();
    assert!(banks[0].pads[0].clip.license.is_none());
    assert!(
        set_clip_info(
            &mut banks,
            &sha,
            &ClipInfoPatch {
                source_url: Some("ftp://x".into()),
                ..ClipInfoPatch::default()
            }
        )
        .is_err()
    );
}

#[test]
fn credits_list_only_cc_by_with_author_and_link() {
    let t = TempDir::new("credits");
    let (a, b, c) = (t.0.join("a.wav"), t.0.join("b.wav"), t.0.join("c.wav"));
    write_wav(&a, 220.0);
    write_wav(&b, 330.0);
    write_wav(&c, 440.0);
    let clips = t.0.join("clips");
    let mut bank = Bank::new("b", "B", 0).unwrap();
    bank.pads.push(pad_from(&a, &clips, "applause", 0));
    bank.pads.push(pad_from(&b, &clips, "ding", 1));
    bank.pads.push(pad_from(&c, &clips, "mystery", 2));
    bank.pads[0].clip.license = Some("CC BY 4.0".into());
    bank.pads[0].clip.author = Some("Jane Doe".into());
    bank.pads[0].clip.source_url = Some("https://example.org/applause".into());
    bank.pads[1].clip.license = Some("CC0".into());

    let credits = credits_text(&[bank]);
    assert_eq!(credits.credited, 1);
    assert_eq!(credits.no_credit_needed, 1);
    assert_eq!(credits.unknown_license, 1);
    assert!(credits.text.starts_with("Sound credits\n"));
    assert!(
        credits
            .text
            .contains("by Jane Doe (CC BY 4.0) https://example.org/applause")
    );
    assert!(!credits.text.contains("ding"));

    assert!(license_requires_credit("CC-BY-SA-4.0"));
    assert!(license_requires_credit("cc by-nc 4.0"));
    assert!(!license_requires_credit("CC0"));
    assert!(!license_requires_credit("Public domain"));
    assert!(credits_text(&[]).text.is_empty());
}

#[test]
fn export_and_import_round_trip_with_info_and_linked_clips() {
    let t = TempDir::new("roundtrip");
    let (a, b) = (t.0.join("a.wav"), t.0.join("b.wav"));
    write_wav(&a, 220.0);
    write_wav(&b, 330.0);
    let clips = t.0.join("clips");
    let mut bank = Bank::new("show", "Show", 2).unwrap();
    bank.pads.push(pad_from(&a, &clips, "one", 0));
    // A linked clip is copied into the export.
    let linked = import_clip(
        &b,
        &clips,
        &ClipImportOptions {
            storage: ClipStorage::Linked,
            ..ClipImportOptions::default()
        },
    )
    .unwrap();
    let mut lp = linked.to_pad("two", "Two").unwrap();
    lp.slot = Some(5);
    lp.gain_db = -3.0;
    bank.pads.push(lp);
    // A pad whose file is gone is left out and reported.
    bank.pads
        .push(Pad::new("gone", "Gone", ClipRef::copied("nope.wav")));
    bank.pads[0].clip.license = Some("CC BY 4.0".into());
    bank.pads[0].clip.author = Some("Jane".into());

    let dest = t.0.join("export");
    let report = export_bank(&bank, Some(&clips), &dest, 64 * 1024 * 1024).unwrap();
    assert_eq!(report.pads, 2);
    assert_eq!(report.clips, 2);
    assert_eq!(report.skipped.len(), 1);
    assert!(dest.join("bank.toml").is_file());
    assert_eq!(
        std::fs::read_dir(dest.join(EXPORT_CLIPS_DIR))
            .unwrap()
            .count(),
        2
    );

    // Never into a folder that has files.
    assert!(matches!(
        export_bank(&bank, Some(&clips), &dest, 64 * 1024 * 1024),
        Err(SoundboardError::Transfer(_))
    ));
    // An empty existing folder is fine.
    let empty = t.0.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    export_bank(&bank, Some(&clips), &empty, 64 * 1024 * 1024).unwrap();

    let read = read_bank_folder(&dest).unwrap();
    assert_eq!(read.pads.len(), 2);
    assert_eq!(read.pads[0].clip.license.as_deref(), Some("CC BY 4.0"));
    assert_eq!(read.pads[1].slot, Some(5));
    assert!((read.pads[1].gain_db + 3.0).abs() < f32::EPSILON);
    for pad in &read.pads {
        assert_eq!(pad.clip.storage, ClipStorage::Copied);
        let path = bank_folder_clip_path(&dest, &pad.clip).unwrap();
        let again = import_clip(&path, &t.0.join("clips2"), &ClipImportOptions::default()).unwrap();
        assert_eq!(again.clip.sha256, pad.clip.sha256);
    }
    // The re-imported bank can be stored.
    let store = BankStore::new(t.0.join("banks"));
    store.save(&read).unwrap();
    assert_eq!(store.load("show").unwrap(), read);
}

#[test]
fn bank_folder_import_refuses_unsafe_names_links_and_missing_files() {
    let t = TempDir::new("unsafe");
    let dir = &t.0;
    assert!(read_bank_folder(dir).is_err());
    std::fs::create_dir_all(dir.join(EXPORT_CLIPS_DIR)).unwrap();
    write_wav(&dir.join(EXPORT_CLIPS_DIR).join("ok.wav"), 220.0);
    let mut clip = ClipRef::copied("../escape.wav");
    assert!(bank_folder_clip_path(dir, &clip).is_err());
    clip.path = "missing.wav".into();
    assert!(bank_folder_clip_path(dir, &clip).is_err());
    clip.path = "ok.txt".into();
    assert!(bank_folder_clip_path(dir, &clip).is_err());
    clip.path = "ok.wav".into();
    assert!(bank_folder_clip_path(dir, &clip).is_ok());
    assert!(bank_folder_clip_path(dir, &ClipRef::linked("/etc/x.wav")).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            dir.join(EXPORT_CLIPS_DIR).join("ok.wav"),
            dir.join(EXPORT_CLIPS_DIR).join("link.wav"),
        )
        .unwrap();
        clip.path = "link.wav".into();
        assert!(bank_folder_clip_path(dir, &clip).is_err());
    }
}

#[test]
fn free_slots_follow_pads_and_the_sixteen_pad_limit() {
    let mut bank = Bank::new("b", "B", 0).unwrap();
    assert_eq!(bank.free_slots().len(), 16);
    for slot in [0u8, 3] {
        let mut p = Pad::new(format!("p{slot}"), "P", ClipRef::copied("x.wav"));
        p.slot = Some(slot);
        bank.pads.push(p);
    }
    assert_eq!(bank.free_slots()[..3], [1, 2, 4]);
    assert_eq!(bank.free_pad_room(), 14);
    for n in 0..14 {
        bank.pads
            .push(Pad::new(format!("q{n}"), "Q", ClipRef::copied("x.wav")));
    }
    assert_eq!(bank.pads.len(), 16);
    assert!(bank.free_slots().is_empty());
    assert_eq!(bank.free_pad_room(), 0);
}
