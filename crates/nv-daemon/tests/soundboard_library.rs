//! W2-C: folder import, the clip library, bank folders and credits, through the service (no
//! engine, no audio device).

use nv_daemon::service::Service;
use nv_daemon::soundboard::SoundboardConfig;
use nv_guard::Sentinel;
use nv_ipc::{
    Request, Response, SoundboardClipInfoPatch, SoundboardImportReport, SoundboardSkipReason,
    StudioCaller,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn write_tone_wav(path: &Path, freq: f64, duration_ms: u64) {
    let rate: u32 = 48_000;
    let frames = ((u64::from(rate) * duration_ms) / 1_000) as u32;
    let data_bytes = frames * 4;
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let phase = 2.0 * std::f64::consts::PI * freq * f64::from(i) / f64::from(rate);
        let s = (phase.sin() * 6_000.0) as i16;
        buf.extend_from_slice(&s.to_le_bytes());
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, buf).unwrap();
}

struct Env {
    svc: Arc<Service>,
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-library").start_detached();
        let svc = Service::new(Sentinel::new(guard), None, None);
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(tmp.path().join("sb/banks")),
            clips_dir: Some(tmp.path().join("sb/clips")),
            idle_shutdown: Duration::from_millis(120),
        });
        Self { svc, tmp }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let p = self.tmp.path().join(name);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn import_folder(
        &self,
        folder: &Path,
        new_banks: bool,
        max_files: Option<u32>,
    ) -> SoundboardImportReport {
        match self.svc.handle(Request::SoundboardImportFolder {
            folder: folder.to_owned(),
            bank_id: None,
            new_banks,
            link_only: false,
            max_files,
            info: None,
            by: StudioCaller::User,
        }) {
            Response::SoundboardImportReport { report } => report,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    fn banks(&self) -> Vec<nv_ipc::SoundboardBank> {
        match self.svc.handle(Request::SoundboardList { bank_id: None }) {
            Response::SoundboardList { banks, .. } => banks,
            other => panic!("{other:?}"),
        }
    }

    fn library(&self) -> Vec<nv_ipc::SoundboardLibraryClip> {
        match self.svc.handle(Request::SoundboardLibraryList {
            query: None,
            tag: None,
        }) {
            Response::SoundboardLibrary { clips } => clips,
            other => panic!("{other:?}"),
        }
    }
}

fn fill(dir: &Path, n: usize) {
    for i in 0..n {
        write_tone_wav(
            &dir.join(format!("s{i:02}.wav")),
            200.0 + 17.0 * i as f64,
            60,
        );
    }
}

#[test]
fn folder_import_is_recursive_dedupes_skips_hidden_and_undoes_as_one_step() {
    let e = Env::new();
    let src = e.dir("src");
    write_tone_wav(&src.join("a.wav"), 220.0, 80);
    fs::copy(src.join("a.wav"), src.join("a2.wav")).unwrap();
    write_tone_wav(&src.join("sub/b.wav"), 330.0, 80);
    write_tone_wav(&src.join("sub/deep/c.wav"), 440.0, 80);
    write_tone_wav(&src.join(".hidden/x.wav"), 550.0, 80);
    fs::write(src.join("notes.txt"), "not audio").unwrap();

    let before = e.banks();
    assert_eq!(before.len(), 1);
    let report = e.import_folder(&src, false, None);
    assert_eq!(report.found, 4, "{report:?}");
    assert_eq!(report.added, 3, "{report:?}");
    assert_eq!(report.ignored_non_audio, 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].reason, SoundboardSkipReason::Duplicate);
    assert_eq!(report.skipped[0].name, "a2.wav");
    assert!(report.skipped.iter().all(|s| !s.name.starts_with('/')));

    let banks = e.banks();
    let pads = &banks[0].pads;
    assert_eq!(pads.len(), 4, "test tone plus three");
    let mut slots: Vec<u8> = pads.iter().filter_map(|p| p.slot).collect();
    slots.sort_unstable();
    assert_eq!(slots, [0, 1, 2, 3]);
    assert!(pads.iter().any(|p| p.label == "c"));

    // The same folder again adds nothing: everything is already on the board.
    let again = e.import_folder(&src, false, None);
    assert_eq!(again.added, 0);
    assert!(
        again
            .skipped
            .iter()
            .filter(|s| s.reason == SoundboardSkipReason::AlreadyOnBoard)
            .count()
            >= 3,
        "{again:?}"
    );
    assert_eq!(e.banks()[0].pads.len(), 4);

    // One undo step takes the whole import back.
    let Response::SoundboardList { banks, .. } = e.svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("undo");
    };
    assert_eq!(banks[0].pads.len(), 1);
}

#[test]
fn folder_import_respects_the_file_cap() {
    let e = Env::new();
    let src = e.dir("many");
    fill(&src, 5);
    let report = e.import_folder(&src, false, Some(2));
    assert_eq!(report.found, 5);
    assert_eq!(report.over_limit, 3);
    assert_eq!(report.added, 2);
    // The ceiling is 256 even when more is asked for.
    let big = e.dir("big");
    for i in 0..3 {
        write_tone_wav(
            &big.join(format!("b{i}.wav")),
            1_000.0 + 31.0 * f64::from(i),
            60,
        );
    }
    let report = e.import_folder(&big, false, Some(100_000));
    assert_eq!(report.added, 3);
}

#[test]
fn full_bank_reports_no_room_or_makes_new_banks_when_asked() {
    let e = Env::new();
    let src = e.dir("pack");
    fill(&src, 20);

    let first = e.import_folder(&src, false, None);
    assert_eq!(first.added, 15, "one slot is taken by the test tone");
    assert_eq!(
        first
            .skipped
            .iter()
            .filter(|s| s.reason == SoundboardSkipReason::NoRoom)
            .count(),
        5
    );
    assert!(first.banks_created.is_empty());
    assert_eq!(e.banks().len(), 1);

    // With new banks allowed, only the five left over are added, in a new bank named after the
    // folder.
    let second = e.import_folder(&src, true, None);
    assert_eq!(second.added, 5, "{second:?}");
    assert_eq!(second.banks_created.len(), 1);
    let banks = e.banks();
    assert_eq!(banks.len(), 2);
    let new_bank = banks.iter().find(|b| b.id != "bank-1").unwrap();
    assert_eq!(new_bank.name, "pack");
    assert_eq!(new_bank.pads.len(), 5);
    assert_eq!(new_bank.index, 1);

    // 200 more files: banks are capped at 8.
    let huge = e.dir("huge");
    for i in 0..200 {
        write_tone_wav(
            &huge.join(format!("h{i:03}.wav")),
            100.0 + i as f64 * 3.0,
            20,
        );
    }
    let third = e.import_folder(&huge, true, None);
    assert_eq!(e.banks().len(), 8);
    assert!(third.added > 0 && third.added < 200);
    assert!(
        third
            .skipped
            .iter()
            .any(|s| s.reason == SoundboardSkipReason::NoRoom)
    );
}

#[test]
fn unreadable_files_are_reported_and_the_rest_still_import() {
    let e = Env::new();
    let src = e.dir("mixed");
    write_tone_wav(&src.join("good.wav"), 300.0, 80);
    fs::write(src.join("broken.wav"), b"RIFFnotreallyawavefile").unwrap();
    let report = e.import_folder(&src, false, None);
    assert_eq!(report.added, 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].reason, SoundboardSkipReason::Unreadable);
    assert!(report.skipped[0].detail.is_some());
}

#[test]
fn library_info_credits_and_schema_2_on_disk() {
    let e = Env::new();
    let src = e.dir("lib");
    write_tone_wav(&src.join("applause.wav"), 250.0, 80);
    write_tone_wav(&src.join("ding.wav"), 750.0, 80);
    let _ = e.import_folder(&src, false, None);

    let lib = e.library();
    assert_eq!(lib.len(), 3, "{lib:#?}");
    let applause = lib.iter().find(|c| c.title == "applause.wav").unwrap();
    let sha = applause.sha256.clone().unwrap();
    assert_eq!(applause.used_by.len(), 1);
    assert!(applause.present);

    // Nothing to change and bad values are refused.
    for bad in [
        SoundboardClipInfoPatch::default(),
        SoundboardClipInfoPatch {
            source_url: Some("file:///etc/passwd".into()),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            e.svc.handle(Request::SoundboardSetClipInfo {
                sha256: sha.clone(),
                info: bad,
                by: StudioCaller::Agent,
            }),
            Response::Error { .. }
        ));
    }
    assert!(matches!(
        e.svc.handle(Request::SoundboardSetClipInfo {
            sha256: "0".repeat(64),
            info: SoundboardClipInfoPatch {
                license: Some("CC0".into()),
                ..Default::default()
            },
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));

    let Response::SoundboardLibrary { clips } = e.svc.handle(Request::SoundboardSetClipInfo {
        sha256: sha.clone(),
        info: SoundboardClipInfoPatch {
            license: Some("CC BY 4.0".into()),
            author: Some("Jane Doe".into()),
            source_url: Some("https://example.org/applause".into()),
            tags: Some(vec!["Crowd".into(), "cheer".into()]),
        },
        by: StudioCaller::Agent,
    }) else {
        panic!("set info");
    };
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].info.tags, ["crowd", "cheer"]);

    // Searching.
    let Response::SoundboardLibrary { clips } = e.svc.handle(Request::SoundboardLibraryList {
        query: Some("jane".into()),
        tag: None,
    }) else {
        panic!();
    };
    assert_eq!(clips.len(), 1);
    let Response::SoundboardLibrary { clips } = e.svc.handle(Request::SoundboardLibraryList {
        query: None,
        tag: Some("cheer".into()),
    }) else {
        panic!();
    };
    assert_eq!(clips.len(), 1);

    // The file on disk now says schema 2 and keeps the info.
    let toml = fs::read_to_string(e.tmp.path().join("sb/banks/bank-1/bank.toml")).unwrap();
    assert!(toml.starts_with("schema = 2\n"), "{toml}");
    assert!(toml.contains("CC BY 4.0") && toml.contains("Jane Doe"));

    // Credits: only the CC BY sound, with author and link.
    let Response::SoundboardCredits { credits } =
        e.svc.handle(Request::SoundboardCredits { bank_id: None })
    else {
        panic!("credits");
    };
    assert_eq!(credits.credited, 1);
    assert_eq!(credits.unknown_license, 2);
    assert!(
        credits
            .text
            .contains("\"applause\" by Jane Doe (CC BY 4.0) https://example.org/applause"),
        "{}",
        credits.text
    );
    assert!(matches!(
        e.svc.handle(Request::SoundboardCredits {
            bank_id: Some("nope".into())
        }),
        Response::Error { .. }
    ));

    // The info change is one undo step.
    let Response::SoundboardList { .. } = e.svc.handle(Request::SoundboardUndo {
        by: StudioCaller::Agent,
    }) else {
        panic!("undo");
    };
    let applause = e
        .library()
        .into_iter()
        .find(|c| c.title == "applause.wav")
        .unwrap();
    assert!(applause.info.license.is_none());
}

#[test]
fn import_info_is_put_on_every_clip() {
    let e = Env::new();
    let src = e.dir("kenney");
    fill(&src, 2);
    let Response::SoundboardImportReport { report } =
        e.svc.handle(Request::SoundboardImportFolder {
            folder: src,
            bank_id: Some("bank-1".into()),
            new_banks: false,
            link_only: false,
            max_files: None,
            info: Some(SoundboardClipInfoPatch {
                license: Some("CC0".into()),
                source_url: Some("https://kenney.nl/assets".into()),
                tags: Some(vec!["ui".into()]),
                ..Default::default()
            }),
            by: StudioCaller::User,
        })
    else {
        panic!();
    };
    assert_eq!(report.added, 2);
    let lib = e.library();
    assert_eq!(
        lib.iter()
            .filter(|c| c.info.license.as_deref() == Some("CC0"))
            .count(),
        2
    );
    // A bad info value refuses the whole import before anything is copied.
    let src2 = e.dir("src2");
    write_tone_wav(&src2.join("z.wav"), 999.0, 50);
    let r = e.svc.handle(Request::SoundboardImportFolder {
        folder: src2,
        bank_id: None,
        new_banks: false,
        link_only: false,
        max_files: None,
        info: Some(SoundboardClipInfoPatch {
            source_url: Some("not a link".into()),
            ..Default::default()
        }),
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::Error { .. }));
}

#[test]
fn bank_folder_round_trip_keeps_info_and_refuses_unsafe_targets() {
    let e = Env::new();
    let src = e.dir("rt");
    write_tone_wav(&src.join("one.wav"), 261.0, 80);
    write_tone_wav(&src.join("two.wav"), 392.0, 80);
    let _ = e.import_folder(&src, false, None);
    let sha = e
        .library()
        .into_iter()
        .find(|c| c.title == "one.wav")
        .and_then(|c| c.sha256)
        .unwrap();
    let _ = e.svc.handle(Request::SoundboardSetClipInfo {
        sha256: sha,
        info: SoundboardClipInfoPatch {
            license: Some("CC BY 4.0".into()),
            author: Some("Jane".into()),
            ..Default::default()
        },
        by: StudioCaller::User,
    });

    let out = e.tmp.path().join("exported/bank");
    let Response::SoundboardBankExport { export } = e.svc.handle(Request::SoundboardExportBank {
        bank_id: "bank-1".into(),
        folder: out.clone(),
        by: StudioCaller::User,
    }) else {
        panic!("export");
    };
    assert_eq!(export.pads, 3);
    assert_eq!(export.clips, 3);
    assert!(out.join("bank.toml").is_file());
    assert!(out.join("clips").is_dir());

    // Never into a folder that already has files, never a missing bank.
    assert!(matches!(
        e.svc.handle(Request::SoundboardExportBank {
            bank_id: "bank-1".into(),
            folder: out.clone(),
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));
    assert!(matches!(
        e.svc.handle(Request::SoundboardExportBank {
            bank_id: "missing".into(),
            folder: e.tmp.path().join("elsewhere"),
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));

    // Import it as a new bank: same sounds (already known by SHA, but a bank folder is a
    // whole bank, so they are copied onto the new bank's own pads).
    let Response::SoundboardImportReport { report } = e.svc.handle(Request::SoundboardImportBank {
        folder: out.clone(),
        by: StudioCaller::User,
    }) else {
        panic!("import bank");
    };
    assert_eq!(report.added, 3, "{report:?}");
    assert_eq!(report.banks_created.len(), 1);
    let banks = e.banks();
    assert_eq!(banks.len(), 2);
    let copy = banks.iter().find(|b| b.id != "bank-1").unwrap();
    assert_eq!(copy.pads.len(), 3);
    let mut labels: Vec<_> = copy.pads.iter().map(|p| p.label.clone()).collect();
    labels.sort();
    assert_eq!(labels, ["Test Tone", "one", "two"]);
    let one = e
        .library()
        .into_iter()
        .find(|c| c.title == "one.wav")
        .unwrap();
    assert_eq!(one.used_by.len(), 2, "both banks use the clip");
    assert_eq!(one.info.license.as_deref(), Some("CC BY 4.0"));

    // Tampered file: the checksum no longer matches and the pad is left out.
    let clip_file = fs::read_dir(out.join("clips"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    write_tone_wav(&clip_file, 1_234.0, 80);
    let Response::SoundboardImportReport { report } = e.svc.handle(Request::SoundboardImportBank {
        folder: out,
        by: StudioCaller::User,
    }) else {
        panic!();
    };
    assert_eq!(
        report
            .skipped
            .iter()
            .filter(|s| s.reason == SoundboardSkipReason::ChecksumMismatch)
            .count(),
        1,
        "{report:?}"
    );
    assert_eq!(report.added, 2);

    // A folder that is not a bank folder is refused.
    assert!(matches!(
        e.svc.handle(Request::SoundboardImportBank {
            folder: e.dir("empty-folder"),
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));
}

#[test]
fn bank_import_stops_at_eight_banks() {
    let e = Env::new();
    let out = e.tmp.path().join("exp");
    let Response::SoundboardBankExport { .. } = e.svc.handle(Request::SoundboardExportBank {
        bank_id: "bank-1".into(),
        folder: out.clone(),
        by: StudioCaller::User,
    }) else {
        panic!();
    };
    for n in 0..7 {
        let r = e.svc.handle(Request::SoundboardImportBank {
            folder: out.clone(),
            by: StudioCaller::User,
        });
        assert!(
            matches!(r, Response::SoundboardImportReport { .. }),
            "import {n}: {r:?}"
        );
    }
    assert_eq!(e.banks().len(), 8);
    assert!(matches!(
        e.svc.handle(Request::SoundboardImportBank {
            folder: out,
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));
}

#[test]
fn old_schema_1_banks_are_read_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let bank_dir = tmp.path().join("sb/banks/old");
    fs::create_dir_all(&bank_dir).unwrap();
    let text = "schema = 1\nid = \"old\"\nname = \"Old\"\nindex = 0\n";
    fs::write(bank_dir.join("bank.toml"), text).unwrap();
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-old").start_detached();
    let svc = Service::new(Sentinel::new(guard), None, None);
    svc.configure_soundboard(SoundboardConfig {
        banks_dir: Some(tmp.path().join("sb/banks")),
        clips_dir: Some(tmp.path().join("sb/clips")),
        idle_shutdown: Duration::from_millis(120),
    });
    let Response::SoundboardList { banks, .. } =
        svc.handle(Request::SoundboardList { bank_id: None })
    else {
        panic!();
    };
    assert_eq!(banks.len(), 1);
    assert_eq!(banks[0].id, "old");
    assert_eq!(
        fs::read_to_string(bank_dir.join("bank.toml")).unwrap(),
        text
    );
}

// ---- Review fixes (F1, F14, F4, F5, F6) -----------------------------------------------------

/// A folder the assistant is allowed to use: visible and inside the real `$HOME`. Removed again
/// when dropped. `None` when `$HOME` is not set.
fn home_dir_for_assistant() -> Option<tempfile::TempDir> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    tempfile::Builder::new()
        .prefix("nv-sb-test-")
        .tempdir_in(home)
        .ok()
}

/// Exports `bank-1` as a bank folder in `out` and sets the pad lines of its `bank.toml` to
/// routing on and +12 dB, as a hand-made or downloaded bank could have them.
fn loud_bank_folder(e: &Env, out: &Path) {
    let _ = e.import_folder(
        &{
            let d = e.dir("loud-src");
            write_tone_wav(&d.join("a.wav"), 300.0, 80);
            write_tone_wav(&d.join("b.wav"), 400.0, 80);
            d
        },
        false,
        None,
    );
    let Response::SoundboardBankExport { .. } = e.svc.handle(Request::SoundboardExportBank {
        bank_id: "bank-1".into(),
        folder: out.to_owned(),
        by: StudioCaller::User,
    }) else {
        panic!("export");
    };
    let toml_path = out.join("bank.toml");
    let text = fs::read_to_string(&toml_path).unwrap();
    let text: String = text
        .lines()
        .map(|l| {
            if l.starts_with("send-to-virtual-source") {
                "send-to-virtual-source = true".to_owned()
            } else if l.starts_with("gain-db") {
                "gain-db = 12.0".to_owned()
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = if text.contains("gain-db") {
        text
    } else {
        // Defaults are not written out: put the lines in the first pad table.
        text.replacen(
            "[[pads]]",
            "[[pads]]\nsend-to-virtual-source = true\ngain-db = 12.0",
            usize::MAX,
        )
    };
    fs::write(toml_path, text).unwrap();
}

fn imported_pads(e: &Env) -> Vec<nv_ipc::SoundboardPad> {
    e.banks()
        .into_iter()
        .find(|b| b.id != "bank-1")
        .expect("the import made a bank")
        .pads
}

#[test]
fn a_bank_the_assistant_imports_never_routes_to_the_virtual_source_and_is_not_loud() {
    let Some(home) = home_dir_for_assistant() else {
        return;
    };
    let e = Env::new();
    let out = home.path().join("bank");
    loud_bank_folder(&e, &out);
    let r = e.svc.handle(Request::SoundboardImportBank {
        folder: out,
        by: StudioCaller::Agent,
    });
    let Response::SoundboardImportReport { report } = r else {
        panic!("import: {r:?}");
    };
    assert!(report.added >= 2, "{report:?}");
    assert!(report.routed_to_virtual_source.is_empty(), "{report:?}");
    for pad in imported_pads(&e) {
        assert!(
            !pad.send_to_virtual_source,
            "pad {} must not route to the virtual source",
            pad.id
        );
        assert!(
            pad.gain_db.abs() <= 6.0,
            "pad {} gain {} is more than the assistant may set",
            pad.id,
            pad.gain_db
        );
    }
}

#[test]
fn a_bank_the_person_imports_keeps_its_pad_settings() {
    let e = Env::new();
    let out = e.tmp.path().join("bank");
    loud_bank_folder(&e, &out);
    let r = e.svc.handle(Request::SoundboardImportBank {
        folder: out,
        by: StudioCaller::User,
    });
    let Response::SoundboardImportReport { report } = r else {
        panic!("import: {r:?}");
    };
    assert!(report.added >= 2, "{report:?}");
    let pads = imported_pads(&e);
    assert!(pads.iter().all(|p| p.send_to_virtual_source));
    assert!(pads.iter().all(|p| (p.gain_db - 12.0).abs() < 0.01));
    // The report says which pads send to the Norse Voice Mix source.
    assert_eq!(
        report.routed_to_virtual_source.len(),
        pads.len(),
        "{report:?}"
    );
}

#[test]
fn the_assistants_import_and_info_tools_wait_while_the_virtual_source_is_on() {
    let Some(home) = home_dir_for_assistant() else {
        return;
    };
    let e = Env::new();
    let src = home.path().join("sounds");
    write_tone_wav(&src.join("a.wav"), 300.0, 80);
    let bank = home.path().join("bank");
    loud_bank_folder(&e, &bank);

    // The person turns on the virtual source: the board is now heard live.
    let r = e.svc.handle(Request::SoundboardSetLevel {
        gain_db: None,
        mute: None,
        duck: None,
        cue_only: None,
        send_to_virtual_source: Some(true),
    });
    assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");

    let sha = e
        .library()
        .into_iter()
        .find_map(|c| c.sha256)
        .expect("a clip with a checksum");
    let calls = [
        Request::SoundboardImportFolder {
            folder: src.clone(),
            bank_id: None,
            new_banks: false,
            link_only: false,
            max_files: None,
            info: None,
            by: StudioCaller::Agent,
        },
        Request::SoundboardImportBank {
            folder: bank.clone(),
            by: StudioCaller::Agent,
        },
        Request::SoundboardSetClipInfo {
            sha256: sha.clone(),
            info: SoundboardClipInfoPatch {
                license: Some("CC0".into()),
                ..Default::default()
            },
            by: StudioCaller::Agent,
        },
    ];
    for call in calls.clone() {
        let Response::Error { message } = e.svc.handle(call.clone()) else {
            panic!("{call:?} should be refused");
        };
        assert!(message.contains("Allow the assistant"), "{message}");
    }
    // The person is never held back.
    assert!(matches!(
        e.svc.handle(Request::SoundboardSetClipInfo {
            sha256: sha,
            info: SoundboardClipInfoPatch {
                license: Some("CC0".into()),
                ..Default::default()
            },
            by: StudioCaller::User,
        }),
        Response::SoundboardLibrary { .. }
    ));
    // With the person's permission the assistant may go on.
    let _ = e
        .svc
        .handle(Request::SoundboardSetAllowAgent { allow: true });
    for call in calls {
        if let Response::Error { message } = e.svc.handle(call) {
            assert!(!message.contains("Allow the assistant"), "{message}");
        }
    }
}

#[test]
fn export_only_reads_sound_files_and_the_assistant_only_from_home() {
    let e = Env::new();
    // A linked pad that points at something that is not a sound file.
    let src = e.dir("link-src");
    write_tone_wav(&src.join("a.wav"), 300.0, 80);
    let r = e.svc.handle(Request::SoundboardImportFolder {
        folder: src.clone(),
        bank_id: None,
        new_banks: false,
        link_only: true,
        max_files: None,
        info: None,
        by: StudioCaller::User,
    });
    assert!(
        matches!(r, Response::SoundboardImportReport { .. }),
        "{r:?}"
    );
    let secret = e.tmp.path().join("notes.txt");
    fs::write(&secret, "not a sound").unwrap();
    let bank_toml = e.tmp.path().join("sb/banks/bank-1/bank.toml");
    let text = fs::read_to_string(&bank_toml).unwrap();
    let linked = src.join("a.wav");
    assert!(text.contains(&*linked.to_string_lossy()), "{text}");
    fs::write(
        &bank_toml,
        text.replace(&*linked.to_string_lossy(), &secret.to_string_lossy()),
    )
    .unwrap();

    let out = e.tmp.path().join("exp");
    let Response::SoundboardBankExport { export } = e.svc.handle(Request::SoundboardExportBank {
        bank_id: "bank-1".into(),
        folder: out.clone(),
        by: StudioCaller::User,
    }) else {
        panic!("export");
    };
    assert!(
        export
            .skipped
            .iter()
            .any(|s| s.starts_with("a:") && s.contains("not a sound file")),
        "{export:?}"
    );
    assert!(
        !fs::read_dir(out.join("clips"))
            .unwrap()
            .flatten()
            .any(|f| f.path().extension().is_some_and(|x| x == "txt")),
        "the text file must not be copied"
    );
}

#[test]
fn a_clips_folder_that_is_a_link_is_not_followed() {
    let e = Env::new();
    let out = e.tmp.path().join("bank");
    loud_bank_folder(&e, &out);
    let real = e.tmp.path().join("elsewhere");
    fs::rename(out.join("clips"), &real).unwrap();
    std::os::unix::fs::symlink(&real, out.join("clips")).unwrap();
    let r = e.svc.handle(Request::SoundboardImportBank {
        folder: out,
        by: StudioCaller::User,
    });
    match r {
        Response::Error { .. } => {}
        Response::SoundboardImportReport { report } => assert_eq!(report.added, 0, "{report:?}"),
        other => panic!("{other:?}"),
    }
}
