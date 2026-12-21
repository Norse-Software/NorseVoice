//! Headless tests of the transcription pane (egui_kittest, demo backend & real transcript.json,
//! phase T3): layout below the tracks, clicking moves the playhead, `Shift+click` syncs selection,
//! striking via `"Strike selected"` / `Delete` / `Backspace` sends one `StudioEditApply`, cut state
//! stays synced across undo/redo, `"Next filler"`, search highlights & hit navigation, `"Transcribe"`
//! on an untranscribed take, real `<take>/transcript.json` loading, recording lock, unique
//! AccessKit names, zero idle repaints, and wgpu snapshots at three sizes when asked.

use super::ui_tests::pick;
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{
    ProcessingJobSpec, Request, StudioCaller, StudioEditOp, StudioTakeState, StudioTransportState,
    TRANSCRIPT_SCHEMA, TranscriptDoc, TranscriptModelRef, TranscriptWord, WordCutState,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const RATE: f64 = 48_000.0;

fn frame_at(secs: f64) -> u64 {
    (secs * RATE).round() as u64
}

struct Logged {
    inner: DemoBackend,
    log: Log,
}

type Log = Arc<Mutex<Vec<Request>>>;

impl Backend for Logged {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }

    fn meter_tick(&self) -> Option<Duration> {
        self.inner.meter_tick()
    }
}

type H = Harness<'static, NorseVoiceApp>;

fn transcript_app(fake: &FakeSystem, size: egui::Vec2, wgpu: bool) -> (H, Log) {
    let guard = GuardBuilder::new("nv-app-transcript-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let backend = Logged {
            inner: DemoBackend::with_guard(guard, DemoSetup::default()),
            log: l,
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    if h.query_by_role_and_label(Role::Group, "Transcript")
        .is_none()
    {
        if h.query_by_role_and_label(Role::RadioButton, "Transcript")
            .is_some()
        {
            pick(&mut h, Role::RadioButton, "Transcript");
        } else {
            pick(&mut h, Role::Button, "Transcript");
        }
        settle(&mut h);
    }
    log.lock().unwrap().clear();
    (h, log)
}

fn settle(h: &mut H) {
    if h.state().studio.is_live() || h.state().studio.edit.play.is_some() {
        h.run_steps(10);
        return;
    }
    for _ in 0..40 {
        h.step();
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
}

fn sent(log: &Log) -> Vec<Request> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn click_at(h: &mut H, pos: egui::Pos2, modifiers: egui::Modifiers) {
    h.event(egui::Event::ModifiersChanged(modifiers));
    h.hover_at(pos);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        });
    }
    settle(h);
    h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    settle(h);
}

fn click_button_containing(h: &mut H, needle: &str, modifiers: egui::Modifiers) {
    let rect = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .is_some_and(|l| l.contains(needle))
        })
        .unwrap_or_else(|| panic!("no button containing {needle:?}"))
        .rect();
    click_at(h, rect.center(), modifiers);
}

fn repaint_delay(h: &H) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

#[test]
fn transcript_sits_below_tracks_moves_playhead_and_syncs_shift_selection() {
    let fake = FakeSystem::new();
    let (mut h, _log) = transcript_app(&fake, egui::vec2(1280.0, 1000.0), false);

    assert!(h.state().studio.layout.transcript);
    assert!(h.state().studio.transcript.data.is_some());
    assert!(
        h.query_by_role_and_label(Role::Group, "Transcript")
            .is_some()
    );

    // Transcript rect sits strictly below tracks rect.
    let tracks_rect = h
        .query_by_role_and_label(Role::Group, "Tracks")
        .unwrap()
        .rect();
    let tr_rect = h
        .query_by_role_and_label(Role::Group, "Transcript")
        .unwrap()
        .rect();
    assert!(
        tr_rect.top() >= tracks_rect.bottom(),
        "{tr_rect:?} vs {tracks_rect:?}"
    );

    // Clicking word 1 ("Plug" at 20.05s) moves the playhead and clears range selection.
    click_button_containing(&mut h, "Word 1:", egui::Modifiers::NONE);
    assert_eq!(h.state().studio.timeline.playhead, frame_at(20.05));
    assert_eq!(h.state().studio.transcript.selected, Some((0, 0)));
    assert!(h.state().studio.selection.is_none());

    // Shift+clicking word 3 ("mic" ending at 21.12s) creates a selection synced with timeline.
    click_button_containing(&mut h, "Word 3:", egui::Modifiers::SHIFT);
    assert_eq!(h.state().studio.transcript.selected, Some((0, 2)));
    let sel = h
        .state()
        .studio
        .selection
        .clone()
        .expect("timeline selection");
    assert_eq!(sel.from, frame_at(20.05));
    assert_eq!(sel.to, frame_at(21.12));

    // Wide screens (1920x1080) show Transcript automatically without pressing the toggle button.
    let (h_wide, _) = transcript_app(&fake, egui::vec2(1920.0, 1080.0), false);
    assert!(
        h_wide
            .query_by_role_and_label(Role::Group, "Transcript")
            .is_some()
    );
    assert!(!h_wide.state().studio.layout.transcript_drawer);
}

#[test]
fn strike_words_applies_one_undo_step_and_stays_synced_across_undo_redo_and_restore() {
    let fake = FakeSystem::new();
    let (mut h, log) = transcript_app(&fake, egui::vec2(1280.0, 1000.0), false);

    // Words 1..=2 ("Plug" 20.05..20.42, "the" 20.42..20.68) are uncut at start.
    assert_eq!(h.state().studio.transcript.word_cuts[0], WordCutState::Kept);
    assert_eq!(h.state().studio.transcript.word_cuts[1], WordCutState::Kept);
    // Word 8 ("Then", inside 24.0..29.5 retake cut) starts cut.
    assert_eq!(h.state().studio.transcript.word_cuts[7], WordCutState::Cut);

    // Select words 1..=2 and strike via the toolbar button.
    click_button_containing(&mut h, "Word 1:", egui::Modifiers::NONE);
    click_button_containing(&mut h, "Word 2:", egui::Modifiers::SHIFT);
    sent(&log);
    pick(&mut h, Role::Button, "Strike selected");
    settle(&mut h);

    let reqs = sent(&log);
    let applies: Vec<_> = reqs
        .iter()
        .filter(|r| matches!(r, Request::StudioEditApply { .. }))
        .collect();
    assert_eq!(applies.len(), 1, "one undo step per action: {reqs:?}");
    let Request::StudioEditApply { ops, by, .. } = applies[0] else {
        unreachable!();
    };
    assert_eq!(*by, StudioCaller::User);
    assert_eq!(
        ops,
        &vec![StudioEditOp::Cut {
            from: frame_at(20.05),
            to: frame_at(20.68),
            why: "you".into(),
        }]
    );
    assert_eq!(h.state().studio.transcript.word_cuts[0], WordCutState::Cut);
    assert_eq!(h.state().studio.transcript.word_cuts[1], WordCutState::Cut);
    let label0 = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .is_some_and(|l| l.starts_with("Word 1:"))
        })
        .unwrap()
        .accesskit_node()
        .label()
        .unwrap()
        .to_owned();
    assert!(label0.contains(", cut"), "{label0}");

    // Undo restores the words visually in the transcript.
    h.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Z);
    settle(&mut h);
    assert_eq!(h.state().studio.transcript.word_cuts[0], WordCutState::Kept);
    assert_eq!(h.state().studio.transcript.word_cuts[1], WordCutState::Kept);

    // Redo re-strikes the words.
    h.key_press_modifiers(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Z);
    settle(&mut h);
    assert_eq!(h.state().studio.transcript.word_cuts[0], WordCutState::Cut);

    // Restore selected words via the toolbar button.
    click_button_containing(&mut h, "Word 1:", egui::Modifiers::NONE);
    sent(&log);
    pick(&mut h, Role::Button, "Restore selected");
    settle(&mut h);
    let reqs = sent(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioEditApply { ops, .. }
            if matches!(ops.as_slice(), [StudioEditOp::RestoreRange { .. }])
    )));
    assert_eq!(h.state().studio.transcript.word_cuts[0], WordCutState::Kept);

    // Selecting a word and pressing Delete or Backspace strikes it as one step.
    click_button_containing(&mut h, "Word 3:", egui::Modifiers::NONE);
    sent(&log);
    h.key_press(egui::Key::Delete);
    settle(&mut h);
    assert_eq!(h.state().studio.transcript.word_cuts[2], WordCutState::Cut);
    assert_eq!(
        sent(&log)
            .iter()
            .filter(|r| matches!(r, Request::StudioEditApply { .. }))
            .count(),
        1
    );

    click_button_containing(&mut h, "Word 4:", egui::Modifiers::NONE);
    sent(&log);
    h.key_press(egui::Key::Backspace);
    settle(&mut h);
    assert_eq!(h.state().studio.transcript.word_cuts[3], WordCutState::Cut);
}

#[test]
fn next_filler_and_search_jump_between_words_and_hits() {
    let fake = FakeSystem::new();
    let (mut h, _log) = transcript_app(&fake, egui::vec2(1280.0, 720.0), false);

    // Next filler selects word 17 (id 16: "um," at 30.05s) then advances to word 34 ("uh," at 36.35s).
    pick(&mut h, Role::Button, "Next filler");
    settle(&mut h);
    assert_eq!(h.state().studio.transcript.selected, Some((16, 16)));
    assert_eq!(h.state().studio.timeline.playhead, frame_at(30.05));

    pick(&mut h, Role::Button, "Next filler");
    settle(&mut h);
    let second_filler = h.state().studio.transcript.selected.unwrap().0;
    assert_eq!(
        second_filler, 33,
        "advanced to second filler word 34 ('uh,')"
    );

    // Search highlights matches and steps with Next / Previous match.
    let search_rect = h
        .query_by_role_and_label(Role::TextInput, "Search transcript")
        .unwrap()
        .rect();
    click_at(&mut h, search_rect.center(), egui::Modifiers::NONE);
    h.state_mut().studio.transcript.search = "Norse".into();
    settle(&mut h);
    let hits = h.state().studio.transcript.search_hits.len();
    assert!(hits >= 2, "expected multiple 'Norse' hits, got {hits}");
    let first_hit = h.state().studio.transcript.search_hits[0];
    let second_hit = h.state().studio.transcript.search_hits[1];

    pick(&mut h, Role::Button, "Next transcript match");
    settle(&mut h);
    assert_eq!(
        h.state().studio.transcript.selected,
        Some((second_hit, second_hit))
    );

    pick(&mut h, Role::Button, "Previous transcript match");
    settle(&mut h);
    assert_eq!(
        h.state().studio.transcript.selected,
        Some((first_hit, first_hit))
    );
}

#[test]
fn untranscribed_take_starts_transcription_and_real_transcript_json_loads_from_disk() {
    let fake = FakeSystem::new();
    let (mut h, log) = transcript_app(&fake, egui::vec2(1280.0, 720.0), false);

    // Switch to Episode 12 (no transcript yet in demo).
    h.state_mut()
        .studio_act(StudioAction::OpenTake("2026-12-12_2011_episode-12".into()));
    settle(&mut h);
    assert!(h.state().studio.transcript.data.is_none());
    assert!(
        h.query_by_role_and_label(Role::Button, "Transcribe")
            .is_some()
    );

    sent(&log);
    pick(&mut h, Role::Button, "Transcribe");
    for _ in 0..25 {
        h.step();
        if h.state().studio.transcript.data.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    settle(&mut h);

    let reqs = sent(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::ProcessingStart(p) if matches!(p.job, ProcessingJobSpec::Transcribe { .. })
    )));
    assert!(
        h.state().studio.transcript.data.is_some(),
        "transcript loaded after demo job"
    );

    // Real <take>/transcript.json on disk overrides demo fallback.
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir_path = std::env::temp_dir().join(format!(
        "nv-app-transcript-test-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir_path).unwrap();
    let dir = TempDir(dir_path);
    let doc = TranscriptDoc {
        schema: TRANSCRIPT_SCHEMA,
        take: "disk-take".into(),
        track: "Mix.wav".into(),
        language: "nb".into(),
        model: TranscriptModelRef {
            id: "whisper-small".into(),
            sha256: "0".repeat(64),
        },
        device: "cpu".into(),
        rate: 48_000,
        duration: 5.0,
        words: vec![
            TranscriptWord {
                id: 0,
                text: "Hei".into(),
                start: 0.2,
                end: 0.6,
                raw_start: 0.2,
                raw_end: 0.6,
                p: 0.95,
                segment: 0,
                filler: false,
                low: false,
            },
            TranscriptWord {
                id: 1,
                text: "øhm".into(),
                start: 0.6,
                end: 1.0,
                raw_start: 0.6,
                raw_end: 1.0,
                p: 0.85,
                segment: 0,
                filler: true,
                low: false,
            },
        ],
        segments: Vec::new(),
        gaps: Vec::new(),
    };
    std::fs::write(dir.0.join(nv_ipc::worker::TRANSCRIPT_FILE), doc.to_json()).unwrap();
    if let Some(take) = h.state_mut().studio.take.as_mut() {
        take.summary.id = "disk-take".into();
        take.summary.path = dir.0.clone();
    }
    settle(&mut h);
    let loaded = h
        .state()
        .studio
        .transcript
        .data
        .as_ref()
        .expect("disk transcript");
    assert_eq!(loaded.language, "nb");
    assert_eq!(loaded.words[1].text, "øhm");
    assert!(h.query_all_by_role(Role::Button).any(|n| {
        n.accesskit_node()
            .label()
            .is_some_and(|l| l.starts_with("Word 2: øhm"))
    }));
}

#[test]
fn recording_lock_disables_edits_names_are_unique_and_idle_does_not_repaint() {
    let fake = FakeSystem::new();
    let (mut h, _log) = transcript_app(&fake, egui::vec2(1280.0, 720.0), false);

    // Zero idle repaints.
    h.step();
    assert!(
        !h.ctx.has_requested_repaint(),
        "idle transcript must not repaint"
    );
    assert_eq!(repaint_delay(&h), Duration::MAX);

    // Every named interactive node in the whole window is unique.
    let mut seen: BTreeMap<(Role, String), usize> = BTreeMap::new();
    for role in [
        Role::Button,
        Role::TextInput,
        Role::CheckBox,
        Role::RadioButton,
        Role::Slider,
        Role::Tab,
        Role::Group,
    ] {
        for node in h.query_all_by_role(role) {
            if let Some(label) = node.accesskit_node().label()
                && !label.is_empty()
            {
                *seen.entry((role, label.to_owned())).or_default() += 1;
            }
        }
    }
    let dupes: Vec<_> = seen.into_iter().filter(|(_, n)| *n > 1).collect();
    assert!(dupes.is_empty(), "duplicate AccessKit names: {dupes:?}");

    // Recording lock disables both Strike selected (when transcript loaded) and Transcribe (when not).
    click_button_containing(&mut h, "Word 1:", egui::Modifiers::NONE);
    {
        let studio = &mut h.state_mut().studio;
        studio.status.state = StudioTransportState::Recording;
        studio.take.as_mut().unwrap().summary.state = StudioTakeState::Recording;
    }
    settle(&mut h);
    let strike_btn = h
        .query_by_role_and_label(Role::Button, "Strike selected")
        .unwrap();
    assert!(
        strike_btn.accesskit_node().is_disabled(),
        "Strike selected must be disabled while recording"
    );

    h.state_mut()
        .studio_act(StudioAction::OpenTake("2026-12-12_2011_episode-12".into()));
    {
        let studio = &mut h.state_mut().studio;
        studio.status.state = StudioTransportState::Recording;
        studio.take.as_mut().unwrap().summary.state = StudioTakeState::Recording;
    }
    settle(&mut h);
    let tr_btn = h
        .query_by_role_and_label(Role::Button, "Transcribe")
        .unwrap();
    assert!(
        tr_btn.accesskit_node().is_disabled(),
        "Transcribe must be disabled while recording"
    );
}

#[test]
fn compact_mode_switches_between_tracks_and_transcript_and_remembers_choice() {
    use egui::accesskit::Toggled;

    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-app-transcript-compact")
        .testkit(&fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(egui::vec2(640.0, 440.0))
        .build_eframe(move |cc| {
            let backend = DemoBackend::with_guard(guard, DemoSetup::default());
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);

    // Tracks is selected by default in Compact mode; Transcript is absent.
    assert!(!h.state().studio.layout.compact_transcript);
    assert!(h.query_by_role_and_label(Role::Group, "Tracks").is_some());
    assert!(h.query_by_role_and_label(Role::List, "Tracks").is_some());
    assert!(
        h.query_by_role_and_label(Role::Group, "Transcript")
            .is_none()
    );
    assert_eq!(
        h.get_by_role_and_label(Role::RadioButton, "Tracks")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );
    assert_eq!(
        h.get_by_role_and_label(Role::RadioButton, "Transcript")
            .accesskit_node()
            .toggled(),
        Some(Toggled::False)
    );
    let tracks_rect = h.get_by_role_and_label(Role::Group, "Tracks").rect();

    // Switching to Transcript via keyboard ArrowRight replaces Tracks cleanly with full height.
    h.get_by_role_and_label(Role::RadioButton, "Tracks").focus();
    h.run();
    h.key_press(egui::Key::ArrowRight);
    settle(&mut h);
    assert!(h.state().studio.layout.compact_transcript);
    assert!(h.query_by_role_and_label(Role::Group, "Tracks").is_none());
    assert!(h.query_by_role_and_label(Role::List, "Tracks").is_none());
    let tr_rect = h.get_by_role_and_label(Role::Group, "Transcript").rect();
    assert!(
        (tr_rect.height() - tracks_rect.height()).abs() < 2.0,
        "Transcript should occupy the full middle region in compact mode: {tr_rect:?} vs {tracks_rect:?}"
    );
    assert_eq!(
        h.get_by_role_and_label(Role::RadioButton, "Transcript")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );
    assert!(
        h.get_by_role_and_label(Role::RadioButton, "Transcript")
            .is_focused(),
        "focus should stay on the Transcript switch button after switching"
    );

    // Unique AccessKit names in Compact Transcript view & zero idle repaints.
    let mut seen: BTreeMap<(Role, String), usize> = BTreeMap::new();
    for role in [
        Role::Button,
        Role::RadioButton,
        Role::TextInput,
        Role::CheckBox,
        Role::Slider,
        Role::Tab,
        Role::Group,
    ] {
        for node in h.query_all_by_role(role) {
            if let Some(label) = node.accesskit_node().label()
                && !label.is_empty()
            {
                *seen.entry((role, label.to_owned())).or_default() += 1;
            }
        }
    }
    let dupes: Vec<_> = seen.into_iter().filter(|(_, n)| *n > 1).collect();
    assert!(dupes.is_empty(), "duplicate AccessKit names: {dupes:?}");
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);

    // Choice is remembered across tab switches and opening another take during the session.
    pick(&mut h, Role::Tab, "Device");
    settle(&mut h);
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    assert!(h.state().studio.layout.compact_transcript);
    assert!(
        h.query_by_role_and_label(Role::Group, "Transcript")
            .is_some()
    );

    h.state_mut()
        .studio_act(StudioAction::OpenTake("2026-12-12_2011_episode-12".into()));
    settle(&mut h);
    assert!(h.state().studio.layout.compact_transcript);
    assert!(
        h.query_by_role_and_label(Role::Group, "Transcript")
            .is_some()
    );

    // Switching back to Tracks restores Tracks.
    pick(&mut h, Role::RadioButton, "Tracks");
    settle(&mut h);
    assert!(!h.state().studio.layout.compact_transcript);
    assert!(h.query_by_role_and_label(Role::Group, "Tracks").is_some());
    assert!(
        h.query_by_role_and_label(Role::Group, "Transcript")
            .is_none()
    );
}

#[test]
fn snapshots_of_the_transcript_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [
        egui::vec2(640.0, 440.0),
        egui::vec2(1280.0, 720.0),
        egui::vec2(1920.0, 1080.0),
    ] {
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut H, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        let (mut h, _) = transcript_app(&fake, size, true);
        // Strike word 2 ("uhm,") and search for "Norse" so cut, filler, search, and low-p show.
        click_button_containing(&mut h, "Word 2:", egui::Modifiers::NONE);
        pick(&mut h, Role::Button, "Strike selected");
        settle(&mut h);
        h.state_mut().studio.transcript.search = "Norse".into();
        settle(&mut h);
        save(&mut h, "transcript-active");

        // Untranscribed take empty state.
        h.state_mut()
            .studio_act(StudioAction::OpenTake("2026-12-12_2011_episode-12".into()));
        settle(&mut h);
        save(&mut h, "transcript-empty");
    }
}
