//! The export dialog on its own: names, parts, selection, pause splitting, collisions,
//! `StudioExportStart` wiring, `files_planned` progress, and the panel in a headless harness.
//! Every test that touches files works in its own temp dir and deletes it.

use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use nv_ipc::{
    ExportLoudnessReport, StudioCaller, StudioCut, StudioPart, StudioTakeState, StudioTakeSummary,
    StudioTrackInfo,
};
use nv_look::Pack;

const RATE: u32 = 48_000;

fn pal() -> Palette {
    Palette::of(&Pack::Seidr.tokens())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nv-export-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create");
    dir.canonicalize().expect("canonical")
}

fn track(name: &str) -> StudioTrackInfo {
    StudioTrackInfo {
        name: name.into(),
        file: format!("{name}.wav"),
        channels: 1,
        sample_format: "i24".into(),
        frames: 0,
        size_bytes: 0,
        exists: true,
    }
}

fn secs(s: f64) -> u64 {
    (s * f64::from(RATE)) as u64
}

/// "Episode 13": 30 minutes, three parts, one cut in the second, three tracks.
fn take(path: PathBuf) -> StudioTakeDetail {
    let frames = secs(1800.0);
    let mut edits = StudioEditState {
        version: 2,
        edited_frames: frames - secs(10.0),
        ..StudioEditState::default()
    };
    edits.parts = vec![
        StudioPart {
            at: 0,
            name: "Intro".into(),
            plays_at: None,
        },
        StudioPart {
            at: secs(300.0),
            name: "Setup".into(),
            plays_at: None,
        },
        StudioPart {
            at: secs(1110.0),
            name: "First test".into(),
            plays_at: None,
        },
    ];
    edits.cuts = vec![StudioCut {
        id: "c1".into(),
        from: secs(740.0),
        to: secs(750.0),
        why: "you".into(),
        by: StudioCaller::User,
        step: 1,
    }];
    StudioTakeDetail {
        summary: StudioTakeSummary {
            id: "t13".into(),
            name: "Episode 13".into(),
            path,
            started_iso: "2026-12-13T10:00:00".into(),
            stopped_iso: None,
            rate: RATE,
            frames,
            duration_secs: 1800.0,
            edited_frames: frames - secs(10.0),
            edited_duration_secs: 1790.0,
            channels: 3,
            tracks: vec![track("PodMic USB"), track("TX1"), track("Mix")],
            state: StudioTakeState::Complete,
            size_bytes: 1,
            marker_count: 0,
            pause_count: 0,
            has_edits: true,
            edits_version: Some(2),
        },
        markers: Vec::new(),
        pauses: Vec::new(),
        edits,
        script_parts: Vec::new(),
        line_takes: Vec::new(),
        room_tone: None,
        early_speech: None,
    }
}

fn preset(id: &str, name: &str, ext: &str, lufs: Option<f64>, aac: bool) -> ExportPresetSummary {
    ExportPresetSummary {
        id: id.into(),
        name: name.into(),
        format: ext.to_uppercase(),
        extension: ext.into(),
        lossy: aac,
        needs_ffmpeg: aac,
        available: !aac,
        per_track: false,
        target_lufs_stereo: lufs,
        target_lufs_mono: lufs,
        ceiling_dbtp: lufs.map(|_| -1.0),
        settings_summary: Vec::new(),
    }
}

fn view(path: PathBuf) -> StudioView {
    StudioView {
        take: Some(take(path)),
        export_presets: vec![
            preset(
                "youtube-voice-wav",
                "YouTube voice: WAV 24-bit mono (-16 LUFS)",
                "wav",
                Some(-16.0),
                false,
            ),
            preset(
                "youtube-finished-wav",
                "YouTube voice: finished audio (-14 LUFS)",
                "wav",
                Some(-14.0),
                false,
            ),
            preset(
                "apple-aac-128",
                "Apple: AAC 128 kbps",
                "m4a",
                Some(-16.0),
                true,
            ),
        ],
        ..StudioView::default()
    }
}

fn names(p: &[Planned]) -> Vec<&str> {
    p.iter().map(|f| f.name.as_str()).collect()
}

/// A wanted name and metadata, for `resolve`.
fn w(wanted: &str) -> (String, String, f64) {
    (wanted.to_owned(), String::new(), 1.0)
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

#[test]
fn names_are_made_safe_like_the_service_makes_them() {
    assert_eq!(sanitize("Episode 13"), "Episode 13");
    assert_eq!(sanitize("A/B: what?"), "A-B- what");
    assert_eq!(sanitize("  ..hidden  name.  "), "hidden name");
    assert_eq!(sanitize("tab\there"), "tab here");
    assert_eq!(sanitize("CON"), "_CON");
    assert_eq!(sanitize("com1.txt"), "_com1.txt");
    assert_eq!(sanitize("---"), "Untitled");
    assert_eq!(sanitize(&"x".repeat(200)).len(), 120);
}

#[test]
fn base_name_selection_and_pause_splitting_are_planned_and_sent() {
    let mut v = view(PathBuf::from("rel"));
    // Whole take with custom base_name and Each track.
    v.export_ui.base_name = Some("Final mix".into());
    v.export_ui.tracks = Tracks::Each;
    assert_eq!(
        names(&plan(&v).unwrap()),
        [
            "Final mix - PodMic USB.wav",
            "Final mix - TX1.wav",
            "Final mix - Mix.wav"
        ]
    );
    // Selection in raw frames maps to edited coordinates across cuts.
    // Cut in take() is [740s..750s). Selection [700s..800s) has 90s edited audio starting at 700s.
    v.selection = Some(Selection::span(secs(700.0), secs(800.0), None).unwrap());
    v.export_ui.scope = Scope::Selection;
    v.export_ui.tracks = Tracks::Mix;
    let range = selection_range(&v).unwrap();
    assert_eq!(range.from_frame, secs(700.0));
    assert_eq!(range.to_frame, secs(790.0));
    let p = plan(&v).unwrap();
    assert_eq!(names(&p), ["Final mix.wav"]);
    assert_eq!(p[0].secs.round(), 90.0);

    // Original version uses raw frame coordinates.
    v.export_ui.version = Version::Original;
    let raw_range = selection_range(&v).unwrap();
    assert_eq!(raw_range.from_frame, secs(700.0));
    assert_eq!(raw_range.to_frame, secs(800.0));

    // Selection wholly inside a cut is rejected in Edited mode.
    v.export_ui.version = Version::Edited;
    v.selection = Some(Selection::span(secs(742.0), secs(748.0), None).unwrap());
    assert!(selection_range(&v).is_err());

    // Split at pauses splits Whole take into numbered segments.
    v.selection = None;
    v.export_ui.scope = Scope::Whole;
    v.export_ui.split_at_pauses = true;
    v.take.as_mut().unwrap().pauses.push(nv_ipc::StudioPause {
        at_frame: secs(900.0),
        wall_start: "2026-12-13T10:15:00".into(),
        wall_end: None,
        seconds: Some(3),
        by: nv_ipc::PauseOrigin::You,
        reason: "user".into(),
    });
    let p = plan(&v).unwrap();
    assert_eq!(
        names(&p),
        ["Final mix - 01 Part 1.wav", "Final mix - 02 Part 2.wav"]
    );
    assert_eq!(p[0].secs.round(), 890.0);
    assert_eq!(p[1].secs.round(), 900.0);
}

#[test]
fn parts_follow_the_edit_list_like_the_export_does() {
    let t = take(PathBuf::from("rel"));
    let parts = part_windows(&t.edits, t.summary.frames);
    let got: Vec<(&str, u64)> = parts.iter().map(|(n, f)| (n.as_str(), *f)).collect();
    assert_eq!(
        got,
        [
            ("Intro", secs(300.0)),
            ("Setup", secs(810.0) - secs(10.0)),
            ("First test", secs(690.0))
        ],
        "the cut is taken out of the part it is in"
    );
    // A boundary inside a cut moves to its end; a part that is all cut away is left out; without
    // a boundary at 0 the first part has no name.
    let mut e = t.edits.clone();
    e.parts.remove(0);
    e.cuts[0].from = secs(290.0);
    e.cuts[0].to = secs(1110.0);
    let got: Vec<String> = part_windows(&e, t.summary.frames)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(
        got,
        ["", "Setup"],
        "Setup moves to the end of the cut, where First test starts, and keeps its name"
    );
}

#[test]
fn each_part_lists_one_file_per_part_with_the_right_names_and_lengths() {
    let mut v = view(PathBuf::from("rel"));
    v.export_ui.scope = Scope::Parts;
    let p = plan(&v).expect("a plan");
    assert_eq!(
        names(&p),
        [
            "Episode 13 - 01 Intro.wav",
            "Episode 13 - 02 Setup.wav",
            "Episode 13 - 03 First test.wav"
        ]
    );
    let lengths: Vec<f64> = p.iter().map(|f| f.secs.round()).collect();
    assert_eq!(lengths, [300.0, 800.0, 690.0]);
    // Another format keeps the part names.
    v.export_ui.format = Some(ExportFormatSpec::Flac { bits: 24 });
    let p = plan(&v).expect("a plan");
    assert_eq!(p[2].name, "Episode 13 - 03 First test.flac");
    // Each track, and the mix.
    let mut v = view(PathBuf::from("rel"));
    v.export_ui.tracks = Tracks::Each;
    assert_eq!(
        names(&plan(&v).unwrap()),
        [
            "Episode 13 - PodMic USB.wav",
            "Episode 13 - TX1.wav",
            "Episode 13 - Mix.wav"
        ]
    );
    v.export_ui.tracks = Tracks::Mix;
    assert_eq!(names(&plan(&v).unwrap()), ["Episode 13.wav"]);
    // Without parts there is nothing to list.
    v.take.as_mut().unwrap().edits.parts.clear();
    v.export_ui.scope = Scope::Parts;
    assert!(plan(&v).unwrap_err().contains("no parts"));
}

#[test]
fn a_name_that_exists_gets_2_and_replace_keeps_it() {
    let dir = scratch("taken");
    std::fs::write(dir.join("Episode 13 - 01 Intro.wav"), b"old").unwrap();
    std::fs::write(dir.join("Episode 13 - 01 Intro (2).wav"), b"older").unwrap();
    std::fs::write(dir.join("Episode 13 - 02 Setup.wav"), b"old").unwrap();
    let mut v = view(PathBuf::from("rel"));
    v.export_ui.scope = Scope::Parts;
    v.export_ui.dir = Some(dir.clone());
    let p = plan(&v).unwrap();
    assert_eq!(
        names(&p),
        [
            "Episode 13 - 01 Intro (3).wav",
            "Episode 13 - 02 Setup (2).wav",
            "Episode 13 - 03 First test.wav"
        ]
    );
    assert_eq!(p.iter().filter(|f| f.taken).count(), 2);
    assert!(!p.iter().any(|f| f.replaces));
    v.export_ui.conflict = Conflict::Replace(vec![
        "Episode 13 - 01 Intro.wav".into(),
        "Episode 13 - 02 Setup.wav".into(),
    ]);
    let p = plan(&v).unwrap();
    assert_eq!(
        names(&p),
        [
            "Episode 13 - 01 Intro.wav",
            "Episode 13 - 02 Setup.wav",
            "Episode 13 - 03 First test.wav"
        ]
    );
    assert_eq!(p.iter().filter(|f| f.replaces).count(), 2);
    // Two files with one name: the second gets (2) even when replacing.
    let r = resolve(&[w("a.wav"), w("a.wav")], |_| false, true);
    assert_eq!(names(&r), ["a.wav", "a (2).wav"]);
    std::fs::remove_dir_all(&dir).ok();
}

fn outcome(path: PathBuf) -> ExportFileOutcome {
    ExportFileOutcome {
        path,
        part_name: None,
        bytes: 3,
        sample_rate: RATE,
        channels: 1,
        frames: u64::from(RATE) * 61,
        loudness: Some(ExportLoudnessReport {
            measured_lufs: -19.4,
            measured_true_peak_dbtp: -3.1,
            target_lufs: -16.0,
            ceiling_dbtp: -1.0,
            change_db: 3.4,
            limited: false,
            result_lufs: -16.0,
            result_true_peak_dbtp: -1.2,
            meets_target: true,
        }),
    }
}

fn job(id: &str, what: ExportWhat, dir: &Path, planned: &[&str]) -> ExportJobStatus {
    ExportJobStatus {
        job_id: id.into(),
        take: "t13".into(),
        preset: Some("youtube-voice-wav".into()),
        format: None,
        what,
        target_dir: dir.to_path_buf(),
        edited: true,
        state: ExportJobState::Running,
        stage: Some(ExportStage::Encoding),
        fraction: 0.5,
        files_planned: planned.iter().map(|n| dir.join(n)).collect(),
        files: Vec::new(),
        chapter_timestamps_file: None,
        error: None,
    }
}

/// Presses Export in the model (as the button does).
fn press_export(v: &mut StudioView) -> Vec<StudioAction> {
    let planned = plan(v).unwrap();
    let preset = v.export_presets.first().cloned();
    let mut actions = Vec::new();
    start(v, planned, preset.as_ref(), &mut actions);
    actions
}

#[test]
fn the_job_of_an_export_is_ours_and_passes_all_options_to_ipc() {
    let dir = scratch("job");
    std::fs::write(dir.join("Final Episode 13.flac"), b"old").unwrap();
    let mut v = view(PathBuf::from("rel"));
    v.selection = Some(Selection::span(secs(10.0), secs(40.0), None).unwrap());
    v.export_ui.scope = Scope::Selection;
    v.export_ui.dir = Some(dir.clone());
    v.export_ui.base_name = Some("Final Episode 13".into());
    v.export_ui.format = Some(ExportFormatSpec::Flac { bits: 24 });
    v.export_ui.conflict = Conflict::Replace(vec!["Final Episode 13.flac".into()]);
    let loudness = StudioLoudnessTarget::Lufs {
        integrated_lufs: -14.0,
        mono_lufs: None,
        tolerance_lu: 1.0,
        true_peak_max_db: -1.0,
    };
    v.export_ui.loudness = Some(loudness);
    let actions = press_export(&mut v);
    assert_eq!(
        actions,
        [StudioAction::Export {
            preset: Some("youtube-voice-wav".into()),
            format: Some(ExportFormatSpec::Flac { bits: 24 }),
            what: ExportWhat::Mix,
            target_dir: Some(dir.clone()),
            edited: true,
            enhanced: false,
            base_name: Some("Final Episode 13".into()),
            conflict: ExportConflictPolicy::Replace,
            tracks: ExportTrackSelection::Mix,
            range: Some(ExportFrameRange {
                from_frame: secs(10.0),
                to_frame: secs(40.0),
            }),
            split_at_pauses: false,
            chapter_timestamps: false,
            loudness_override: Some(loudness),
        }]
    );
    let reqs = v.requests_for(actions[0].clone());
    assert_eq!(
        reqs,
        [nv_ipc::Request::StudioExportStart {
            take: "t13".into(),
            preset: Some("youtube-voice-wav".into()),
            format: Some(ExportFormatSpec::Flac { bits: 24 }),
            what: ExportWhat::Mix,
            target_dir: Some(dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("Final Episode 13".into()),
            conflict: Some(ExportConflictPolicy::Replace),
            tracks: Some(ExportTrackSelection::Mix),
            range: Some(ExportFrameRange {
                from_frame: secs(10.0),
                to_frame: secs(40.0),
            }),
            split_at_pauses: false,
            loudness_override: Some(loudness),
            chapter_timestamps: false,
            enhanced: false,
        }]
    );
    let mut j = job("exp-1", ExportWhat::Mix, &dir, &["Final Episode 13.flac"]);
    v.apply(nv_ipc::Response::StudioExportJob { job: j.clone() }, 0.0);
    assert_eq!(v.export_ui.watching.as_deref(), Some("exp-1"));
    j.state = ExportJobState::Done;
    j.files = vec![outcome(dir.join("Final Episode 13.flac"))];
    v.on_event(
        nv_ipc::Event::StudioExportDone {
            job: Box::new(j.clone()),
        },
        0.0,
    );
    assert_eq!(
        v.exports[0].files[0].path,
        dir.join("Final Episode 13.flac")
    );
    // Another job (the assistant's) is not the dialog's.
    let other = ExportJobStatus {
        job_id: "exp-2".into(),
        ..v.exports[0].clone()
    };
    v.apply(nv_ipc::Response::StudioExportJob { job: other }, 0.0);
    assert_eq!(v.export_ui.watching.as_deref(), Some("exp-1"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn aac_says_why_it_cannot_be_used() {
    let v = view(PathBuf::from("rel"));
    let aac = &v.export_presets[2];
    assert_eq!(
        preset_blocked(aac).as_deref(),
        Some("M4A needs ffmpeg, which is not installed.")
    );
    assert!(format_blocked(ExportFormatSpec::Aac { kbps: 128 }, &v.export_presets).is_some());
    assert!(format_blocked(ExportFormatSpec::Opus { kbps: 64 }, &v.export_presets).is_none());
    let mut with = v.export_presets.clone();
    with[2].available = true;
    assert!(format_blocked(ExportFormatSpec::Aac { kbps: 128 }, &with).is_none());
    // Every format nv-export writes is offered, with its extension.
    for (label, spec) in FORMATS {
        assert!(!spec_extension(*spec).is_empty(), "{label}");
    }
    assert_eq!(FORMATS.len(), 18);
}

// ---------------------------------------------------------------------------------------------
// The panel
// ---------------------------------------------------------------------------------------------

struct Panel {
    view: StudioView,
    actions: Vec<StudioAction>,
}

fn panel(view: StudioView) -> Harness<'static, Panel> {
    Harness::builder()
        .with_size(vec2(640.0, 900.0))
        .build_ui_state(
            |ui, p: &mut Panel| {
                crate::icons::install(ui.ctx());
                let pal = pal();
                show(ui, &mut p.view, &pal, &mut p.actions);
            },
            Panel {
                view,
                actions: Vec::new(),
            },
        )
}

#[test]
fn the_form_has_names_and_roles() {
    let mut h = panel(view(PathBuf::from("rel")));
    h.run();
    for name in [
        "Whole take",
        "One file per chapter",
        "Selection",
        "Edited",
        "Original",
        "Mix",
        "Each track",
    ] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    assert!(
        h.query_by_role_and_label(Role::RadioButton, "Enhanced")
            .is_none(),
        "Enhanced is only offered when the take has an Enhance version (D35)"
    );
    h.get_by_label("Preset");
    h.get_by_label("Format");
    h.get_by_label("Loudness");
    h.get_by_label("File name");
    h.get_by_label("Choose folder\u{2026}");
    h.get_by_label("Save as\u{2026}");
    h.get_by_role_and_label(Role::Button, "Export 1 file");
    assert!(
        h.query_by_label_contains("Episode 13.wav").is_some(),
        "the preview"
    );
    assert!(
        h.query_by_label_contains("\u{2212}16.0 LUFS, peaks under \u{2212}1.0 dBTP")
            .is_some()
    );
    assert!(
        h.query_by_label_contains("Export/ and to folders you pick")
            .is_some()
    );
    // Selection is disabled only when there is no selection on the timeline.
    assert!(
        h.get_by_role_and_label(Role::RadioButton, "Selection")
            .accesskit_node()
            .is_disabled()
    );
    // An idle dialog asks for nothing.
    assert!(h.try_run().is_ok());
}

#[test]
fn selection_and_split_at_pauses_are_enabled_and_export_with_range() {
    let mut v = view(PathBuf::from("rel"));
    v.selection = Some(Selection::span(secs(10.0), secs(70.0), None).unwrap());
    v.take.as_mut().unwrap().pauses.push(nv_ipc::StudioPause {
        at_frame: secs(40.0),
        wall_start: "2026-12-13T10:00:40".into(),
        wall_end: None,
        seconds: Some(2),
        by: nv_ipc::PauseOrigin::You,
        reason: "user".into(),
    });
    let mut h = panel(v);
    h.run();
    let sel_btn = h.get_by_role_and_label(Role::RadioButton, "Selection");
    assert!(!sel_btn.accesskit_node().is_disabled());
    sel_btn.click();
    h.run();
    assert_eq!(h.state().view.export_ui.scope, Scope::Selection);

    let split_sw = h.get_by_role_and_label(Role::Switch, "Split at pauses");
    assert!(!split_sw.accesskit_node().is_disabled());
    split_sw.click();
    h.run();
    assert!(h.state().view.export_ui.split_at_pauses);

    h.get_by_role_and_label(Role::Button, "Export 2 files")
        .click();
    h.run();
    assert!(matches!(
        h.state().actions.as_slice(),
        [StudioAction::Export {
            range: Some(ExportFrameRange { .. }),
            split_at_pauses: true,
            ..
        }]
    ));
}

#[test]
fn replace_needs_two_presses() {
    let dir = scratch("replace");
    std::fs::write(dir.join("Episode 13 - 01 Intro.wav"), b"old").unwrap();
    std::fs::write(dir.join("Episode 13 - 02 Setup.wav"), b"old").unwrap();
    let mut v = view(PathBuf::from("rel"));
    v.export_ui.scope = Scope::Parts;
    v.export_ui.dir = Some(dir.clone());
    let mut h = panel(v);
    h.run();
    assert!(
        h.query_by_label_contains("Episode 13 - 01 Intro (2).wav")
            .is_some()
    );
    assert_eq!(
        h.query_all_by_label_contains("name taken, gets (2)")
            .count(),
        2
    );
    h.get_by_label("Replace 2 files").click();
    h.run();
    assert!(matches!(
        h.state().view.export_ui.conflict,
        Conflict::Armed(_)
    ));
    assert!(
        h.query_by_label_contains("Episode 13 - 01 Intro (2).wav")
            .is_some(),
        "one press changes nothing"
    );
    assert!(h.query_by_label_contains("again to replace them").is_some());
    h.get_by_label("Replace 2 files").click();
    h.run();
    assert!(matches!(
        h.state().view.export_ui.conflict,
        Conflict::Replace(_)
    ));
    assert!(
        h.query_by_label_contains("Episode 13 - 01 Intro (2).wav")
            .is_none()
    );
    assert_eq!(
        h.query_all_by_label_contains("replaces the old file")
            .count(),
        2
    );
    // Back to keeping both.
    h.get_by_label("Keep both").click();
    h.run();
    assert_eq!(h.state().view.export_ui.conflict, Conflict::KeepBoth);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_folder_that_cannot_be_written_says_so_and_nothing_is_asked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("readonly");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    if filebrowser::check_writable(&dir).is_ok() {
        // Running as root: every folder can be written.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    let mut v = view(PathBuf::from("rel"));
    v.export_ui.dir = Some(dir.clone());
    let mut h = panel(v);
    h.run();
    h.get_by_label("Export 1 file").click();
    h.run();
    assert!(h.state().actions.is_empty(), "no export is asked for");
    assert!(h.query_by_label(filebrowser::NOT_WRITABLE).is_some());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn picking_a_folder_tells_the_service_the_assistant_may_use_it() {
    let dir = scratch("pick");
    std::fs::create_dir(dir.join("Episodes")).unwrap();
    let mut h = panel(view(dir.clone()));
    h.run();
    h.get_by_label("Choose folder\u{2026}").click();
    h.run();
    assert!(h.state().view.export_ui.browsing());
    h.get_by_label("Folder Episodes").click();
    h.run();
    h.get_by_label("Choose").click();
    h.run();
    let picked = dir.join("Episodes");
    assert!(!h.state().view.export_ui.browsing());
    assert_eq!(
        h.state().actions,
        [StudioAction::AllowExportDir(picked.clone())]
    );
    assert_eq!(h.state().view.export_ui.dir.as_ref(), Some(&picked));
    assert!(
        h.query_by_label_contains("may export to this folder too")
            .is_some()
    );
    // Esc in the browser closes only the browser.
    h.get_by_label("Choose folder\u{2026}").click();
    h.run();
    assert!(h.state().view.export_ui.browsing());
    h.key_press(egui::Key::Escape);
    h.run();
    assert!(!h.state().view.export_ui.browsing());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn new_folder_in_the_browser_makes_it_and_save_as_names_the_file() {
    let dir = scratch("newfolder");
    let mut h = panel(view(dir.clone()));
    h.run();
    h.get_by_label("Choose folder\u{2026}").click();
    h.run();
    h.get_by_label("New folder").click();
    h.run();
    h.get_by_label("New folder name").focus();
    h.run();
    h.get_by_label("New folder name")
        .type_text("Episode 13 export");
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert!(dir.join("Episode 13 export").is_dir(), "made on disk");
    h.get_by_label("Choose").click();
    h.run();
    let made = dir.join("Episode 13 export");
    assert_eq!(
        h.state().view.export_ui.dir.as_deref(),
        Some(made.as_path())
    );
    // Save as: the name typed becomes the file's name.
    h.get_by_label("Save as\u{2026}").click();
    h.run();
    h.get_by_role_and_label(Role::TextInput, "Name").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_role_and_label(Role::TextInput, "Name")
        .type_text("Final cut");
    h.run();
    h.get_by_label("Save").click();
    h.run();
    assert_eq!(names(&plan(&h.state().view).unwrap()), ["Final cut.wav"]);
    std::fs::remove_dir_all(&dir).ok();
}

/// An export of each part that is half done.
fn running(v: &mut StudioView) {
    v.export_ui.scope = Scope::Parts;
    press_export(v);
    let j = job(
        "exp-7",
        ExportWhat::Parts,
        Path::new("/srv/none"),
        &[
            "Episode 13 - 01 Intro.wav",
            "Episode 13 - 02 Setup.wav",
            "Episode 13 - 03 First test.wav",
        ],
    );
    v.apply(nv_ipc::Response::StudioExportJob { job: j }, 0.0);
}

#[test]
fn cancel_sends_the_cancel_request_and_progress_is_per_file() {
    let mut v = view(PathBuf::from("rel"));
    running(&mut v);
    let mut h = panel(v);
    h.run();
    assert!(h.query_by_label_contains("File 2 of 3: Encoding").is_some());
    for n in [
        "Episode 13 - 01 Intro.wav progress",
        "Episode 13 - 02 Setup.wav progress",
        "Episode 13 - 03 First test.wav progress",
    ] {
        h.get_by_role_and_label(Role::ProgressIndicator, n);
    }
    assert!(
        h.get_by_label("Export 3 files")
            .accesskit_node()
            .is_disabled(),
        "no second export while one runs"
    );
    h.get_by_label("Cancel export").click();
    h.run();
    assert_eq!(
        h.state().actions,
        [StudioAction::CancelExport("exp-7".into())]
    );
    let mut v = h.state().view.clone();
    assert_eq!(
        v.requests_for(StudioAction::CancelExport("exp-7".into())),
        [nv_ipc::Request::StudioExportCancel {
            job_id: "exp-7".into()
        }]
    );
}

#[test]
fn the_result_lists_the_files_with_their_loudness_and_shows_the_folder() {
    let dir = scratch("done");
    let mut v = view(PathBuf::from("rel"));
    running(&mut v);
    let mut j = v.exports[0].clone();
    j.target_dir = dir.clone();
    j.state = ExportJobState::Done;
    j.files = [
        "Episode 13 - 01 Intro.wav",
        "Episode 13 - 02 Setup.wav",
        "Episode 13 - 03 First test.wav",
    ]
    .iter()
    .map(|n| outcome(dir.join(n)))
    .collect();
    if let Some(l) = j.files[2].loudness.as_mut() {
        l.meets_target = false;
    }
    v.on_event(nv_ipc::Event::StudioExportDone { job: Box::new(j) }, 0.0);
    let mut h = panel(v);
    h.run();
    assert!(
        h.query_by_label_contains("Export finished: 3 files saved")
            .is_some()
    );
    assert!(
        h.query_by_label_contains("You can close this window now.")
            .is_some()
    );
    // Nothing is left to cancel: the main button is Close, and exporting again is the quiet one.
    assert!(h.query_by_label("Cancel").is_none());
    assert!(h.query_by_label("Close").is_some());
    assert!(h.query_by_label("Export 3 files again").is_some());
    assert!(h.query_by_label("Episode 13 - 03 First test.wav").is_some());
    assert!(
        h.query_all_by_label_contains("Was \u{2212}19.4 LUFS, now \u{2212}16.0 LUFS")
            .count()
            == 3
    );
    assert_eq!(h.query_all_by_label("Meets target").count(), 2);
    assert_eq!(h.query_all_by_label("Misses target").count(), 1);
    h.get_by_label("Show in folder").click();
    h.run();
    assert_eq!(h.state().actions, [StudioAction::ShowInFolder(dir.clone())]);
    // The action opens the folder (only written down in tests) and sends nothing.
    REVEALED.with(|r| r.borrow_mut().clear());
    let mut v = h.state().view.clone();
    assert!(
        v.requests_for(StudioAction::ShowInFolder(dir.clone()))
            .is_empty()
    );
    REVEALED.with(|r| assert_eq!(*r.borrow(), std::slice::from_ref(&dir)));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_keyboard_alone_picks_each_part_and_exports() {
    let mut h = panel(view(PathBuf::from("rel")));
    h.run();
    let mut found = false;
    for _ in 0..60 {
        h.key_press(egui::Key::Tab);
        h.run();
        if h.get_by_role_and_label(Role::RadioButton, "One file per chapter")
            .is_focused()
        {
            found = true;
            break;
        }
    }
    assert!(found, "Tab reaches One file per chapter");
    h.key_press(egui::Key::Space);
    h.run();
    assert_eq!(h.state().view.export_ui.scope, Scope::Parts);
    let mut found = false;
    for _ in 0..80 {
        h.key_press(egui::Key::Tab);
        h.run();
        if h.get_by_label("Export 3 files").is_focused() {
            found = true;
            break;
        }
    }
    assert!(found, "Tab reaches Export");
    h.key_press(egui::Key::Enter);
    h.run();
    assert!(matches!(
        h.state().actions.as_slice(),
        [StudioAction::Export {
            what: ExportWhat::Parts,
            ..
        }]
    ));
}

/// The view with an Enhance version of the Mix track for its take.
fn with_enhanced(mut v: StudioView) -> StudioView {
    let id = v.take.as_ref().unwrap().summary.id.clone();
    v.enhance.versions.insert(
        id.clone(),
        nv_ipc::TakeVersions {
            take: id,
            tracks: vec![nv_ipc::TrackVersionInfo {
                file: "Mix.wav".into(),
                selected: "original".into(),
                versions: vec![nv_ipc::VersionInfo {
                    id: "enhanced".into(),
                    file: "enhanced/Mix.enhanced.wav".into(),
                    model: "m".into(),
                    strength: 1.0,
                    by: "you".into(),
                    created_unix: 0,
                    voice_fx: None,
                }],
            }],
        },
    );
    v
}

#[test]
fn original_edited_and_enhanced_are_three_real_choices() {
    // Decision 7: Original is raw, Edited has the edits without Enhance, Enhanced has both.
    let mut h = panel(with_enhanced(view(PathBuf::from("rel"))));
    h.run();
    for name in ["Original", "Edited", "Enhanced"] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    h.get_by_role_and_label(Role::RadioButton, "Enhanced")
        .click();
    h.run();
    assert_eq!(h.state().view.export_ui.version, Version::Enhanced);
    assert!(
        h.query_by_label_contains("With your edits and the Enhance version")
            .is_some()
    );

    let mut v = with_enhanced(view(PathBuf::from("rel")));
    let send = |v: &mut StudioView, version: Version| {
        v.export_ui.version = version;
        match press_export(v).as_slice() {
            [
                StudioAction::Export {
                    edited, enhanced, ..
                },
            ] => (*edited, *enhanced),
            other => panic!("expected one export, got {other:?}"),
        }
    };
    assert_eq!(send(&mut v, Version::Original), (false, false));
    assert_eq!(send(&mut v, Version::Edited), (true, false));
    assert_eq!(send(&mut v, Version::Enhanced), (true, true));

    // Without an Enhance version an old Enhanced choice falls back to Edited.
    let mut plain = view(PathBuf::from("rel"));
    plain.export_ui.version = Version::Enhanced;
    let mut h = panel(plain);
    h.run();
    assert_eq!(h.state().view.export_ui.version, Version::Edited);
}

// ---------------------------------------------------------------------------------------------
// "Small file": the one-click choice and its size
// ---------------------------------------------------------------------------------------------

/// The view with the "Small file" preset listed as the service lists it.
fn view_with_small(path: PathBuf) -> StudioView {
    let mut v = view(path);
    let mut p = preset(
        SMALL_PRESET,
        "Small file: Opus for speech",
        "opus",
        Some(-16.0),
        false,
    );
    p.format = "Opus in Ogg".into();
    p.lossy = true;
    p.settings_summary = vec![("Bitrate".into(), "32 kbps".into())];
    v.export_presets.insert(1, p);
    v
}

fn quick_labels(v: &StudioView) -> (String, String) {
    let planned = plan(v).unwrap();
    let q = quick_sizes(v, &planned);
    (
        format!("Standard ({})", about(q.standard.unwrap().1)),
        format!("Small file ({})", about(q.small.unwrap().1)),
    )
}

#[test]
fn small_file_is_a_real_choice_next_to_standard_with_honest_sizes() {
    let v = view_with_small(PathBuf::from("rel"));
    let (std_l, small_l) = quick_labels(&v);
    // 1790 s edited: 24-bit mono 48 kHz is about 258 MB; 32 kbps is about 7.2 MB.
    assert_eq!(std_l, "Standard (about 257.8 MB)");
    assert_eq!(small_l, "Small file (about 7.2 MB)");
    let mut h = panel(v);
    h.run();
    h.get_by_role_and_label(Role::RadioButton, &std_l);
    h.get_by_role_and_label(Role::RadioButton, &small_l).click();
    h.run();
    let ex = &h.state().view.export_ui;
    assert_eq!(ex.preset.as_deref(), Some(SMALL_PRESET));
    assert_eq!(ex.format, None);
    assert!(
        h.query_by_label_contains("Episode 13.opus").is_some(),
        "the preview now ends in .opus"
    );
    // The files row says the same size, marked as about.
    assert!(
        h.query_all_by_label_contains("about 7.2 MB").count() >= 2,
        "the choice and the Files row"
    );
    // Back to Standard.
    h.get_by_role_and_label(Role::RadioButton, &std_l).click();
    h.run();
    assert_eq!(
        h.state().view.export_ui.preset.as_deref(),
        Some("youtube-voice-wav")
    );
    assert!(h.query_by_label_contains("Episode 13.wav").is_some());
}

#[test]
fn small_file_is_not_offered_when_the_service_has_no_such_preset() {
    let mut h = panel(view(PathBuf::from("rel")));
    h.run();
    assert!(h.query_by_label_contains("Small file").is_none());
}

#[test]
fn small_file_sizes_follow_chapters_and_lines() {
    let mut v = view_with_small(PathBuf::from("rel"));
    v.export_ui.scope = Scope::Parts;
    let planned = plan(&v).unwrap();
    assert_eq!(planned.len(), 3, "one file per chapter");
    let q = quick_sizes(&v, &planned);
    let (_, small) = q.small.unwrap();
    let total_secs: f64 = planned.iter().map(|f| f.secs).sum();
    let want = (total_secs * 4000.0) as u64;
    assert!(small.abs_diff(want) <= 3, "{small} vs {want}");
    // Picking it names every chapter file .opus.
    v.export_ui.preset = Some(SMALL_PRESET.into());
    let planned = plan(&v).unwrap();
    assert!(
        planned.iter().all(|f| f.name.ends_with(".opus")),
        "{:?}",
        names(&planned)
    );
    // Starting it sends the preset id with no format override.
    let preset = v
        .export_presets
        .iter()
        .find(|p| p.id == SMALL_PRESET)
        .cloned();
    let mut actions = Vec::new();
    start(&mut v, planned, preset.as_ref(), &mut actions);
    let sent = v.requests_for(actions[0].clone());
    let ok = matches!(
        sent.as_slice(),
        [nv_ipc::Request::StudioExportStart { preset: Some(p), format: None, .. }] if p == SMALL_PRESET
    );
    assert!(ok, "{sent:?}");
}

#[test]
fn clean_gaps_between_lines_is_offered_for_read_takes_and_cleans_edited_first() {
    // A take without teleprompter lines has no such switch.
    let mut h = panel(view(PathBuf::from("rel")));
    h.run();
    assert!(
        h.query_by_role_and_label(Role::Switch, "Clean gaps between lines")
            .is_none()
    );

    let mut v = view(PathBuf::from("rel"));
    v.take.as_mut().unwrap().line_takes = vec![nv_ipc::LineTakesGroup {
        line_id: "L-1".into(),
        line_index: 0,
        text: "One".into(),
        takes: vec![nv_ipc::LineTake {
            take_no: 1,
            from_frame: 0,
            to_frame: secs(5.0),
            duration_secs: 5.0,
            chosen: true,
        }],
    }];
    // Off by default: pressing Export only exports.
    assert!(!v.export_ui.clean_gaps);
    let actions = press_export(&mut v.clone());
    assert!(matches!(actions.as_slice(), [StudioAction::Export { .. }]));

    let mut h = panel(v);
    h.run();
    let sw = h.get_by_role_and_label(Role::Switch, "Clean gaps between lines");
    assert!(!sw.accesskit_node().is_disabled());
    sw.click();
    h.run();
    assert!(h.state().view.export_ui.clean_gaps);
    let mut v = h.state().view.clone();
    let actions = press_export(&mut v);
    assert!(
        matches!(
            actions.as_slice(),
            [
                StudioAction::Cleanup(crate::studio::cleanup::CleanupAction::CleanGapsNow),
                StudioAction::Export { edited: true, .. }
            ]
        ),
        "{actions:?}"
    );

    // Original is the take as recorded: nothing is cleaned.
    v.export_ui.version = Version::Original;
    let actions = press_export(&mut v);
    assert!(matches!(
        actions.as_slice(),
        [StudioAction::Export { edited: false, .. }]
    ));
}

#[test]
fn close_after_a_finished_export_closes_the_dialog_and_sends_nothing() {
    let dir = scratch("close");
    let mut v = view(PathBuf::from("rel"));
    running(&mut v);
    let mut j = v.exports[0].clone();
    j.target_dir = dir.clone();
    j.state = ExportJobState::Done;
    j.files = vec![outcome(dir.join("Episode 13.wav"))];
    v.on_event(nv_ipc::Event::StudioExportDone { job: Box::new(j) }, 0.0);
    v.sheet = Some(super::super::state::Sheet::Export);
    let mut h = panel(v);
    h.run();
    assert!(
        h.query_by_label_contains("Export finished: 1 file saved")
            .is_some()
    );
    h.get_by_label("Close").click();
    h.run();
    assert!(h.state().view.sheet.is_none());
    assert!(h.state().actions.is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_cancelled_export_offers_close_not_cancel() {
    let mut v = view(PathBuf::from("rel"));
    running(&mut v);
    let mut j = v.exports[0].clone();
    j.state = ExportJobState::Cancelled;
    v.on_event(nv_ipc::Event::StudioExportDone { job: Box::new(j) }, 0.0);
    let mut h = panel(v);
    h.run();
    assert!(h.query_by_label("Cancel").is_none());
    assert!(h.query_by_label("Close").is_some());
    assert!(h.query_by_label_contains("again").is_none());
}
