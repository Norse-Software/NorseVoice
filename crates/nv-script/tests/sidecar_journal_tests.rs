use nv_record::{
    Caller, CivilTime, EditList, Journal, JournalTrack, Marker, MarkerKind, PauseBy, SampleFormat,
    Take, TakeOptions, TrackSpec,
};
use nv_script::{
    LineId, LineMarker, LineMarkerKind, LineTakeStatus, ParseOptions, RETAKE_CUT_WHY,
    SCRIPT_MARKDOWN_FILE, SCRIPT_SIDECAR_FILE, SCRIPT_TEXT_FILE, ScriptFormat, ScriptSidecar,
    TakeStore, extract_line_markers, has_script_sidecar, parse_markdown, parse_text,
    push_line_marker, reconstruct_take_store, record_line_start, record_retake_marker,
    remove_script_sidecar,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const RATE: u32 = 48_000;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nv-script-sidecar-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixed_time() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 11,
        minute: 30,
        second: 0,
    }
}

fn take_opts(dir: PathBuf, name: &str) -> TakeOptions {
    TakeOptions::new(
        dir,
        name,
        RATE,
        fixed_time(),
        vec![TrackSpec {
            name: "Mic".into(),
            file_name: "01 Mic.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        }],
    )
}

#[test]
fn sidecar_import_markdown_and_txt_roundtrip_beside_take_toml() {
    let tmp = TempDir::new("roundtrip");
    let source_dir = tmp.0.join("sources");
    let md_take_dir = tmp.0.join("take_md");
    let txt_take_dir = tmp.0.join("take_txt");
    fs::create_dir_all(&source_dir).unwrap();

    // Create real take.toml beside the sidecar.
    let take = Take::create(take_opts(md_take_dir.clone(), "Episode 13")).unwrap();
    take.finish().unwrap();

    let md_source = source_dir.join("episode-13.md");
    let md_raw = "# Intro\nWelcome back. *Today* we test Norse Voice.\n[pause]\n\n# Setup\nPlug the mic in. // Let's record.\n";
    fs::write(&md_source, md_raw).unwrap();

    let mut sidecar = ScriptSidecar::import_file_into_take_dir(&md_source, &md_take_dir).unwrap();
    assert!(has_script_sidecar(&md_take_dir));
    assert!(md_take_dir.join("take.toml").is_file());
    assert!(md_take_dir.join(SCRIPT_MARKDOWN_FILE).is_file());
    assert!(md_take_dir.join(SCRIPT_SIDECAR_FILE).is_file());
    assert!(!md_take_dir.join(SCRIPT_TEXT_FILE).exists());
    assert_eq!(sidecar.options.format, ScriptFormat::Markdown);
    assert_eq!(sidecar.title.as_deref(), Some("Intro"));
    assert_eq!(sidecar.source_name.as_deref(), Some("episode-13.md"));
    assert_eq!(sidecar.script.lines.len(), 4);

    // Populate TakeStore with multiple takes, rejected/empty attempts, and custom metadata.
    let l0 = &sidecar.script.lines[0].clone();
    let l1 = &sidecar.script.lines[1].clone();
    sidecar
        .take_store
        .record_take_for_line(l0, 0, 48_000, Some("2026-12-13T11:30:05".into()));
    sidecar
        .take_store
        .record_take_for_line(l0, 48_000, 96_000, Some("2026-12-13T11:30:10".into()));
    sidecar.take_store.select_take(&l0.id, 1).unwrap();
    sidecar
        .take_store
        .set_take_status(&l0.id, 2, LineTakeStatus::Rejected)
        .unwrap();
    sidecar
        .take_store
        .record_take_for_line(l1, 96_000, 96_000, None);
    sidecar.save_takes_to_take_dir(&md_take_dir).unwrap();

    let loaded = ScriptSidecar::load_from_take_dir(&md_take_dir).unwrap();
    assert_eq!(loaded, sidecar);
    assert_eq!(loaded.raw_text, md_raw);
    assert_eq!(
        loaded
            .take_store
            .get(&l0.id)
            .unwrap()
            .selected_take()
            .unwrap()
            .take_number,
        1
    );
    assert_eq!(
        loaded
            .take_store
            .get(&l0.id)
            .unwrap()
            .take(2)
            .unwrap()
            .status,
        LineTakeStatus::Rejected
    );
    assert_eq!(
        loaded
            .take_store
            .get(&l1.id)
            .unwrap()
            .take(1)
            .unwrap()
            .status,
        LineTakeStatus::Empty
    );

    // Also test .txt import preserving one_line_per_row and max_row_words options.
    let txt_source = source_dir.join("notes.txt");
    let txt_raw = "First line. Still same row.\nSecond line.\n";
    fs::write(&txt_source, txt_raw).unwrap();
    let txt_opts = ParseOptions::plain_text()
        .with_one_line_per_row(true)
        .with_max_row_words(12);
    let txt_sidecar =
        ScriptSidecar::import_file_into_take_dir_with(&txt_source, &txt_take_dir, txt_opts)
            .unwrap();
    assert!(txt_take_dir.join(SCRIPT_TEXT_FILE).is_file());
    assert!(!txt_take_dir.join(SCRIPT_MARKDOWN_FILE).exists());
    assert_eq!(txt_sidecar.title.as_deref(), Some("notes"));
    assert_eq!(txt_sidecar.script.lines.len(), 2);

    let txt_loaded = ScriptSidecar::load_from_take_dir(&txt_take_dir).unwrap();
    assert_eq!(txt_loaded, txt_sidecar);
    assert_eq!(txt_loaded.options, txt_opts);
}

#[test]
fn sidecar_atomic_writes_switch_formats_and_resist_stale_tmp_files() {
    let tmp = TempDir::new("atomic");
    let take_dir = tmp.0.join("take");

    let txt = ScriptSidecar::import_text_into_take_dir(
        "Plain text line one.\n",
        ParseOptions::plain_text(),
        Some("Custom Title".into()),
        &take_dir,
    )
    .unwrap();
    assert!(take_dir.join(SCRIPT_TEXT_FILE).is_file());
    assert!(!take_dir.join("script.txt.tmp").exists());
    assert!(!take_dir.join("script-sidecar.toml.tmp").exists());

    // Simulate a crash leaving garbage .tmp files beside the committed sidecar.
    fs::write(take_dir.join("script.txt.tmp"), "CORRUPTED PARTIAL").unwrap();
    fs::write(
        take_dir.join("script-sidecar.toml.tmp"),
        "not = [valid toml",
    )
    .unwrap();
    let recovered = ScriptSidecar::load_from_take_dir(&take_dir).unwrap();
    assert_eq!(recovered, txt);

    // Switching format from PlainText -> Markdown cleans up script.txt and writes script.md.
    let md = ScriptSidecar::import_text_into_take_dir(
        "# Heading\nMarkdown line one.\n",
        ParseOptions::markdown(),
        None,
        &take_dir,
    )
    .unwrap();
    assert!(take_dir.join(SCRIPT_MARKDOWN_FILE).is_file());
    assert!(!take_dir.join(SCRIPT_TEXT_FILE).exists());
    assert!(!take_dir.join("script.md.tmp").exists());
    assert!(!take_dir.join("script-sidecar.toml.tmp").exists());
    assert_eq!(ScriptSidecar::load_from_take_dir(&take_dir).unwrap(), md);

    // Reject path traversal or unsupported schema version in script-sidecar.toml.
    fs::write(
        take_dir.join(SCRIPT_SIDECAR_FILE),
        "schema = 99\nscript_file = \"script.md\"\n",
    )
    .unwrap();
    assert!(ScriptSidecar::load_from_take_dir(&take_dir).is_err());

    fs::write(
        take_dir.join(SCRIPT_SIDECAR_FILE),
        "schema = 1\nscript_file = \"../escape.txt\"\n",
    )
    .unwrap();
    assert!(ScriptSidecar::load_from_take_dir(&take_dir).is_err());

    remove_script_sidecar(&take_dir).unwrap();
    assert!(!has_script_sidecar(&take_dir));
    assert!(!take_dir.join(SCRIPT_MARKDOWN_FILE).exists());
    assert!(!take_dir.join("script.txt.tmp").exists());
}

#[test]
fn journal_marker_conversion_roundtrip_and_non_script_filtering() {
    let start = LineMarker::line_start(48_000, LineId::new("L-001122334455"), 1, Some(12));
    let retake = LineMarker::retake_line(96_000, LineId::new("L-001122334455"), 2, None);
    let custom_id = LineMarker::line_start(120_000, LineId::new("custom line id"), 3, Some(4));

    assert_eq!(start.display_label(), "L12 1");
    assert_eq!(retake.display_label(), "Retake L-001122334455 2");

    let raw_start = start.to_record_marker();
    let raw_retake = retake.to_record_marker();
    let raw_custom = custom_id.to_record_marker();
    assert_eq!(raw_start.kind, MarkerKind::User);
    assert_eq!(raw_retake.kind, MarkerKind::User);

    assert_eq!(LineMarker::from_record_marker(&raw_start), Some(start));
    assert_eq!(LineMarker::from_record_marker(&raw_retake), Some(retake));
    assert_eq!(LineMarker::from_record_marker(&raw_custom), Some(custom_id));

    // Ordinary user markers, pause/dropout markers, and malformed prefixes must be ignored.
    let ignored = [
        Marker {
            frame: 100,
            kind: MarkerKind::User,
            label: "Intro".into(),
        },
        Marker {
            frame: 200,
            kind: MarkerKind::User,
            label: "Click (92%)".into(),
        },
        Marker {
            frame: 300,
            kind: MarkerKind::Pause,
            label: "script:line take=1 id=L-001122334455".into(),
        },
        Marker {
            frame: 400,
            kind: MarkerKind::TxDropped,
            label: "TX1 dropped".into(),
        },
        Marker {
            frame: 500,
            kind: MarkerKind::User,
            label: "script:line take=0 id=L-001122334455".into(),
        },
        Marker {
            frame: 600,
            kind: MarkerKind::User,
            label: "script:retake take=2 id=   ".into(),
        },
    ];
    for m in &ignored {
        assert_eq!(LineMarker::from_record_marker(m), None, "for {m:?}");
    }
}

#[test]
fn record_real_take_with_line_and_retake_markers_and_reconstruct_takestore() {
    let tmp = TempDir::new("real-take");
    let take_dir = tmp.0.join("take");
    let script = parse_markdown(
        "# Part One\nFirst sentence here.\nSecond sentence here.\nThird sentence here.\n",
    );
    assert_eq!(script.lines.len(), 3);
    let l0 = &script.lines[0];
    let l1 = &script.lines[1];
    let l2 = &script.lines[2];

    let mut sidecar = ScriptSidecar::import_text_into_take_dir(
        "# Part One\nFirst sentence here.\nSecond sentence here.\nThird sentence here.\n",
        ParseOptions::markdown(),
        None,
        &take_dir,
    )
    .unwrap();

    let mut take = Take::create(take_opts(take_dir.clone(), "Script Take")).unwrap();
    let sec = vec![0.0_f32; RATE as usize];
    let half_sec = vec![0.0_f32; (RATE / 2) as usize];

    // 0.5 s lead-in before line 1 starts.
    take.write(0, &half_sec).unwrap();

    // Line 1: take 1 (1.0 s), retake 2 (1.0 s), retake 3 (1.0 s).
    let m0 = record_line_start(&mut take, l0, 1).unwrap();
    assert_eq!(m0.frame, 24_000);
    take.write(0, &sec).unwrap();

    let r1 = record_retake_marker(&mut take, l0, 2).unwrap();
    assert_eq!(r1.kind, LineMarkerKind::RetakeLine);
    assert_eq!(r1.frame, 72_000);
    take.write(0, &sec).unwrap();

    let r2 = record_retake_marker(&mut take, l0, 3).unwrap();
    assert_eq!(r2.frame, 120_000);
    take.write(0, &sec).unwrap();

    // Line 2: take 1 with a pause mid-line ("Resume here" must NOT split the line take).
    record_line_start(&mut take, l1, 1).unwrap();
    take.write(0, &half_sec).unwrap();
    take.begin_pause("2026-12-13T11:30:04", PauseBy::You, "user")
        .unwrap();
    take.end_pause("2026-12-13T11:30:06", 2).unwrap();
    take.write(0, &half_sec).unwrap();

    // Line 3: take 1 (1.0 s), then jump back to Line 2 for retake 2 (0.5 s).
    record_line_start(&mut take, l2, 1).unwrap();
    take.write(0, &sec).unwrap();

    record_retake_marker(&mut take, l1, 2).unwrap();
    take.write(0, &half_sec).unwrap();

    take.finish().unwrap();

    let journal = Journal::read(&take_dir).unwrap();
    let markers = extract_line_markers(&journal);
    assert_eq!(markers.len(), 6);

    // Reconstruct via Journal + Script (auto-inferring total frames from journal tracks).
    let store = TakeStore::from_journal(&journal, Some(&script), None);

    let g0 = store.get(&l0.id).expect("line 0 takes");
    assert_eq!(g0.line_text.as_deref(), Some("First sentence here."));
    assert_eq!(g0.takes.len(), 3);
    assert_eq!((g0.takes[0].from, g0.takes[0].to), (24_000, 72_000));
    assert_eq!((g0.takes[1].from, g0.takes[1].to), (72_000, 120_000));
    assert_eq!((g0.takes[2].from, g0.takes[2].to), (120_000, 168_000));
    assert_eq!(g0.selected_take().unwrap().take_number, 3);

    let g1 = store.get(&l1.id).expect("line 1 takes");
    assert_eq!(g1.takes.len(), 2);
    // Pause seam at 192_000 stayed inside take 1 [168_000, 216_000).
    assert_eq!((g1.takes[0].from, g1.takes[0].to), (168_000, 216_000));
    assert_eq!((g1.takes[1].from, g1.takes[1].to), (264_000, 288_000));
    assert_eq!(g1.selected_take().unwrap().take_number, 2);

    let g2 = store.get(&l2.id).expect("line 2 takes");
    assert_eq!(g2.takes.len(), 1);
    assert_eq!((g2.takes[0].from, g2.takes[0].to), (216_000, 264_000));
    assert_eq!(g2.selected_take().unwrap().take_number, 1);

    // Verify selection ops produce valid retake cuts in EditList.
    let mut edits = EditList::new(&take_dir, RATE);
    let ops = store.selection_ops(&l0.id).unwrap();
    edits
        .apply(
            Caller::User,
            "Apply latest line 1 take",
            &ops,
            None,
            fixed_time(),
        )
        .unwrap();
    assert_eq!(edits.state().cuts.len(), 1);
    assert_eq!(
        (edits.state().cuts[0].from, edits.state().cuts[0].to),
        (24_000, 120_000)
    );
    assert_eq!(edits.state().cuts[0].why, RETAKE_CUT_WHY);

    // Load sidecar with journal fallback when script-sidecar.toml has an empty TakeStore.
    let loaded_with_recovery =
        ScriptSidecar::load_from_take_dir_with_journal(&take_dir, &journal, None).unwrap();
    assert_eq!(loaded_with_recovery.take_store, store);

    sidecar.rebuild_takes_from_journal(&journal, None);
    assert_eq!(sidecar.take_store, store);
}

#[test]
fn reconstruct_handles_unsorted_markers_coalesced_retake_skipped_lines_and_script_edits() {
    let script = parse_text("Line one.\nLine two.\nLine three.\n");
    let id0 = script.lines[0].id.clone();
    let id1 = script.lines[1].id.clone();
    let id2 = script.lines[2].id.clone();

    let mut journal = Journal {
        version: 1,
        name: "Synthetic".into(),
        state: nv_record::TakeState::Complete,
        rate: RATE,
        started: "2026-12-13T11:30:00".into(),
        time_reference: 0,
        recovery: None,
        stopped: Some("2026-12-13T11:30:10".into()),
        edits_version: None,
        tracks: vec![JournalTrack {
            name: "Mic".into(),
            file: "01 Mic.wav".into(),
            channels: 1,
            sample_format: SampleFormat::Float32,
            frames_written: 200_000,
            frames_flushed: 200_000,
            frames_synced: 200_000,
            final_frames: Some(200_000),
        }],
        markers: Vec::new(),
        pauses: Vec::new(),
    };

    // Push markers intentionally out of frame order, including:
    // - RetakeLine + LineStart at the exact same frame (must coalesce, not make an empty take)
    // - Line 2 skipped at frame 120_000 (Line 2 starts at 120_000, Line 3 starts at 120_000 -> Empty)
    // - An unknown LineId not in `script`
    let unknown_id = LineId::new("L-999999999999");
    push_line_marker(
        &mut journal,
        &LineMarker::line_start(120_000, id1.clone(), 1, Some(2)),
    );
    push_line_marker(
        &mut journal,
        &LineMarker::line_start(120_000, id2.clone(), 1, Some(3)),
    );
    push_line_marker(
        &mut journal,
        &LineMarker::line_start(0, id0.clone(), 1, Some(1)),
    );
    push_line_marker(
        &mut journal,
        &LineMarker::retake_line(50_000, id0.clone(), 2, Some(1)),
    );
    push_line_marker(
        &mut journal,
        &LineMarker::line_start(50_000, id0.clone(), 2, Some(1)),
    );
    push_line_marker(
        &mut journal,
        &LineMarker::line_start(160_000, unknown_id.clone(), 1, None),
    );

    let store = reconstruct_take_store(&journal, Some(&script), None);

    let g0 = store.get(&id0).unwrap();
    assert_eq!(g0.takes.len(), 2);
    assert_eq!((g0.takes[0].from, g0.takes[0].to), (0, 50_000));
    assert_eq!((g0.takes[1].from, g0.takes[1].to), (50_000, 120_000));
    assert_eq!(g0.selected_take().unwrap().take_number, 2);

    let g1 = store.get(&id1).unwrap();
    assert_eq!(g1.takes.len(), 1);
    assert_eq!(g1.takes[0].status, LineTakeStatus::Empty);
    assert!(!g1.takes[0].selected);

    let g2 = store.get(&id2).unwrap();
    assert_eq!((g2.takes[0].from, g2.takes[0].to), (120_000, 160_000));

    let g_unknown = store.get(&unknown_id).unwrap();
    assert_eq!(
        (g_unknown.takes[0].from, g_unknown.takes[0].to),
        (160_000, 200_000)
    );

    // Verify ScriptSidecar::update_script re-links takes across a minor edit.
    let mut sidecar = ScriptSidecar::from_text(
        "This is the original first line.\nSecond line stays.\n",
        ParseOptions::plain_text(),
    );
    let orig_l0 = sidecar.script.lines[0].clone();
    sidecar
        .take_store
        .record_take_for_line(&orig_l0, 0, 40_000, None);

    let report = sidecar.update_script(
        "This is the original first line!\nSecond line stays.\n",
        ParseOptions::plain_text(),
    );
    assert_eq!(report.matched.len(), 1);
    assert!(report.orphaned.is_empty());
    let new_l0_id = &sidecar.script.lines[0].id;
    assert_eq!(sidecar.take_store.get(new_l0_id).unwrap().takes.len(), 1);
}

#[test]
fn headings_start_where_they_were_first_read_and_a_passed_line_keeps_its_take() {
    let text = "# One\n\nFirst line here.\n\n# Two\n\nSecond line here.\n\nThird line here.\n\n\
                # Never read\n\nFourth line here.\n";
    let options = nv_script::ParseOptions::markdown();
    let mut s = nv_script::ScriptSidecar::from_text(text, options);
    assert!(s.section_starts().is_empty() && s.chosen_lines().is_empty());
    let lines = s.script.lines.clone();
    assert_eq!(lines.len(), 4);
    let mut take = |line: usize, from, to| {
        s.take_store
            .record_take_for_line(&lines[line], from, to, None);
    };
    take(0, 144_000, 300_000);
    take(1, 300_000, 500_000);
    take(2, 500_000, 700_000);
    // Back past line 3 to line 2, which is read again.
    take(2, 700_000, 705_000);
    take(1, 705_000, 900_000);
    let parts = s.section_starts();
    assert_eq!(parts, [(0, "One".to_owned()), (300_000, "Two".to_owned())]);
    let chosen: Vec<_> = s.chosen_lines();
    let spans: Vec<_> = chosen.iter().map(|l| (l.number, l.from, l.to)).collect();
    assert_eq!(
        spans,
        [
            (1, 144_000, 300_000),
            (2, 705_000, 900_000),
            (3, 500_000, 700_000)
        ]
    );
    assert_eq!(chosen[0].text, "First line here.");
}
