//! Accessibility audit (`S20`, research 05) and 100% keyboard-only end-to-end tests
//! (`egui_kittest`, demo backend):
//!
//! 1. Every visible interactive control across Device (PodMic USB & Wireless Micro), Profiles,
//!    Settings (Processing, Models + download progress), Recording studio (Simple, Advanced,
//!    Prompter, Tester, Clean up, Enhance, History, Export, Lines, Transcript), and Soundboard has
//!    an explicit AccessKit role, a non-empty unique `(Role, label)` in the active window, zero
//!    `"AI"` wording, and zero idle repaints (`Duration::MAX`).
//! 2. Meters, sliders, scrollbars, and progress indicators expose numeric values, descriptions, and
//!    valid min/max bounds.
//! 3. Full Recording studio workflow driven 100% by keyboard events (zero pointer `.click()` calls):
//!    open Studio -> record -> pause -> resume -> stop -> cut -> select a take for a line -> export
//!    -> also start a fresh recording with `R`.
//! 4. Full Soundboard workflow driven 100% by keyboard events (zero pointer `.click()` calls):
//!    open Soundboard -> navigate pads -> change play mode -> trigger pad -> stop -> edit pad name,
//!    gain, trim handle, cue-only -> adjust soundboard level, headphones routing, and assistant
//!    switch.

use super::*;
use crate::backend::{MeterStream, Mode as BackendMode};
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{
    ExportFormatSpec, ExportJobState, ExportJobStatus, ExportStage, ExportWhat, ModelDownloadState,
    ModelDownloadStatus, ProcessingState, SoundboardPlayMode as Mode, StudioCaller, StudioEditOp,
    StudioTransportState as T,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Log = Arc<Mutex<Vec<Request>>>;
type H = Harness<'static, NorseVoiceApp>;

struct Logged {
    inner: DemoBackend,
    log: Log,
}

impl Backend for Logged {
    fn mode(&self) -> BackendMode {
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

fn logged_window(fake: &FakeSystem, size: egui::Vec2, lines_demo: bool) -> (H, Log) {
    let guard = GuardBuilder::new("nv-app-a11y-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let mut demo = DemoBackend::with_guard(guard, DemoSetup::default());
        if lines_demo {
            demo = demo.with_lines_demo();
        }
        NorseVoiceApp::new(
            &cc.egui_ctx,
            Box::new(Logged {
                inner: demo,
                log: l,
            }),
            None,
        )
    });
    settle(&mut h);
    log.lock().unwrap().clear();
    (h, log)
}

fn settle(h: &mut H) {
    let is_animating = |h: &H| {
        h.state().studio.is_live()
            || h.state().studio.edit.play.is_some()
            || h.state().studio.tester.stream.is_some()
            || !h.state().soundboard.status.active_pads.is_empty()
    };
    if is_animating(h) {
        h.run_steps(6);
        return;
    }
    for _ in 0..80 {
        h.step();
        if is_animating(h) {
            h.run_steps(4);
            return;
        }
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
    panic!(
        "the window kept asking for repaints while settling: {:?}",
        h.ctx.repaint_causes()
    );
}

fn press(h: &mut H, key: Key) {
    h.key_press(key);
    settle(h);
}

fn press_mods(h: &mut H, modifiers: Modifiers, key: Key) {
    h.key_press_modifiers(modifiers, key);
    settle(h);
}

fn send_text(h: &mut H, text: &str) {
    h.input_mut().events.push(egui::Event::Text(text.into()));
    settle(h);
}

fn repaint_delay(h: &H) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// Presses `Tab` until an interactive AccessKit node with `(role, label)` has keyboard focus.
fn tab_to(h: &mut H, role: Role, label: &str, max_tabs: usize) {
    tab_to_matching(h, role, |l| l == label, label, false, max_tabs);
}

fn tab_to_prefix(h: &mut H, role: Role, prefix: &str, max_tabs: usize) {
    tab_to_matching(h, role, |l| l.starts_with(prefix), prefix, false, max_tabs);
}

fn tab_back_to(h: &mut H, role: Role, label: &str, max_tabs: usize) {
    tab_to_matching(h, role, |l| l == label, label, true, max_tabs);
}

fn tab_back_to_prefix(h: &mut H, role: Role, prefix: &str, max_tabs: usize) {
    tab_to_matching(h, role, |l| l.starts_with(prefix), prefix, true, max_tabs);
}

fn tab_to_matching(
    h: &mut H,
    role: Role,
    pred: impl Fn(&str) -> bool,
    desc: &str,
    backward: bool,
    max_tabs: usize,
) {
    let is_there = |h: &H| {
        h.query_all_by_role(role)
            .filter(|n| n.is_focused())
            .any(|n| n.accesskit_node().label().is_some_and(|l| pred(&l)))
    };
    if is_there(h) {
        return;
    }
    let mut visited = Vec::new();
    for _ in 0..max_tabs {
        if backward {
            h.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
        } else {
            h.key_press(Key::Tab);
        }
        settle(h);
        if is_there(h) {
            return;
        }
        if let Some(cur) = h.query_all_by(|_| true).find(|n| n.is_focused()).map(|n| {
            let ak = n.accesskit_node();
            format!("{:?}:{:?}", ak.role(), ak.label())
        }) && !visited.contains(&cur)
        {
            visited.push(cur);
        }
    }
    panic!(
        "could not reach ({role:?}, {desc:?}) by {} within {max_tabs} steps; visited: {visited:?}",
        if backward { "Shift+Tab" } else { "Tab" }
    );
}

fn has_ai_word(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "AI")
}

fn audit_screen(h: &mut H, screen: &str, allow_repaints: bool) {
    let interactive = [
        Role::Button,
        Role::RadioButton,
        Role::Switch,
        Role::Slider,
        Role::Tab,
        Role::TextInput,
        Role::CheckBox,
        Role::ComboBox,
    ];
    let mut seen: HashMap<(Role, String), usize> = HashMap::new();
    for n in h.query_all_by(|n| interactive.contains(&n.role())) {
        let node = n.accesskit_node();
        let label = node.label().unwrap_or_default();
        assert!(
            !label.is_empty(),
            "{screen}: interactive {:?} has an empty accessible label",
            node.role()
        );
        assert!(
            !has_ai_word(&label),
            "{screen}: forbidden \"AI\" wording in label {label:?}"
        );
        *seen.entry((node.role(), label)).or_default() += 1;
    }
    let dupes: Vec<_> = seen.into_iter().filter(|(_, c)| *c > 1).collect();
    assert!(
        dupes.is_empty(),
        "{screen}: duplicate (Role, label) entries: {dupes:?}"
    );

    // Every visible node must avoid "AI" wording.
    for n in h.query_all_by(|_| true) {
        let node = n.accesskit_node();
        if let Some(label) = node.label() {
            assert!(
                !has_ai_word(&label),
                "{screen}: forbidden \"AI\" wording in tree label {label:?}"
            );
        }
        if let Some(val) = node.value() {
            assert!(
                !has_ai_word(&val),
                "{screen}: forbidden \"AI\" wording in node value {val:?}"
            );
        }
    }

    // Meters must have a label and either numeric_value or descriptive value text.
    for n in h.query_all_by(|n| n.role() == Role::Meter) {
        let node = n.accesskit_node();
        let label = node.label().unwrap_or_default();
        assert!(!label.is_empty(), "{screen}: meter without label");
        assert!(
            node.numeric_value().is_some() || node.value().is_some(),
            "{screen}: meter {label:?} has neither numeric_value nor text value"
        );
        if node.numeric_value().is_some() {
            assert!(
                node.min_numeric_value().is_some() && node.max_numeric_value().is_some(),
                "{screen}: live meter {label:?} is missing min/max bounds"
            );
        }
    }

    // Progress indicators must expose numeric value + 0..=1 bounds.
    for n in h.query_all_by(|n| n.role() == Role::ProgressIndicator) {
        let node = n.accesskit_node();
        let label = node.label().unwrap_or_default();
        assert!(
            !label.is_empty(),
            "{screen}: progress indicator without label"
        );
        assert!(
            node.numeric_value().is_some()
                && node.min_numeric_value() == Some(0.0)
                && node.max_numeric_value() == Some(1.0),
            "{screen}: progress indicator {label:?} missing numeric value or 0..=1 bounds (val={:?}, min={:?}, max={:?})",
            node.numeric_value(),
            node.min_numeric_value(),
            node.max_numeric_value()
        );
    }

    if !allow_repaints {
        h.step();
        assert_eq!(
            repaint_delay(h),
            Duration::MAX,
            "{screen}: idle screen requested repaint: {:?}",
            h.ctx.repaint_causes()
        );
    }
}

#[test]
fn every_screen_passes_accesskit_roles_unique_labels_meters_and_idle_audit() {
    let fake = FakeSystem::new();

    // 1. Device (PodMic USB Basic & Advanced, Wireless Micro), Profiles, Settings.
    let (mut h, _) = logged_window(&fake, vec2(1280.0, 820.0), false);
    audit_screen(&mut h, "Device PodMic Basic", false);

    // Switch Device mode to Advanced via keyboard.
    tab_to(&mut h, Role::RadioButton, "Advanced", 80);
    press(&mut h, Key::Space);
    audit_screen(&mut h, "Device PodMic Advanced", false);

    // Switch to Wireless Micro via keyboard.
    tab_to(&mut h, Role::ListItem, "Wireless Micro", 80);
    press(&mut h, Key::Enter);
    audit_screen(&mut h, "Device Wireless Micro", false);

    // Profiles tab (Ctrl+4).
    press_mods(&mut h, Modifiers::COMMAND, Key::Num4);
    assert_eq!(h.state().tab, Tab::Profiles);
    audit_screen(&mut h, "Profiles", false);

    // Settings tab (Ctrl+5): verify Use GPU RadioGroup and active model download ProgressIndicator.
    press_mods(&mut h, Modifiers::COMMAND, Key::Num5);
    assert_eq!(h.state().tab, Tab::Settings);
    h.get_by_role_and_label(Role::RadioGroup, "Use GPU");
    let model_id = h
        .state()
        .models
        .catalog
        .as_ref()
        .and_then(|c| c.models.first())
        .map(|m| m.id.clone())
        .expect("demo models catalog");
    h.state_mut().models.apply_download(ModelDownloadStatus {
        id: model_id.clone(),
        title: "Model".into(),
        by: StudioCaller::User,
        state: ModelDownloadState::Running,
        bytes: 45,
        total: 100,
        bytes_per_s: 10.0,
        eta_s: Some(5.0),
        error: None,
    });
    h.run();
    assert!(
        h.query_all_by(|n| n.role() == Role::ProgressIndicator)
            .count()
            >= 1,
        "model download progress indicator should be present"
    );
    audit_screen(&mut h, "Settings with download", false);
    h.state_mut().models.apply_download(ModelDownloadStatus {
        id: model_id,
        title: "Model".into(),
        by: StudioCaller::User,
        state: ModelDownloadState::Cancelled,
        bytes: 0,
        total: 100,
        bytes_per_s: 0.0,
        eta_s: None,
        error: None,
    });
    h.run();

    // 2. Studio (1920x1080 with lines & transcript, Simple + Advanced + sheets + progress bars).
    let (mut h, _) = logged_window(&fake, vec2(1920.0, 1080.0), true);
    press_mods(&mut h, Modifiers::COMMAND, Key::Num2);
    assert_eq!(h.state().tab, Tab::Studio);
    audit_screen(&mut h, "Studio Simple 1920x1080", false);

    // Playhead and Overview expose numeric values and bounds.
    let ph = h
        .get_by_role_and_label(Role::Slider, "Playhead")
        .accesskit_node();
    assert!(ph.numeric_value().is_some());
    assert!(ph.min_numeric_value().is_some() && ph.max_numeric_value().is_some());
    let ov = h
        .get_by_role_and_label(Role::ScrollBar, "Overview")
        .accesskit_node();
    assert!(ov.numeric_value().is_some());
    assert!(ov.min_numeric_value().is_some() && ov.max_numeric_value().is_some());

    // Switch Mixer to Advanced by keyboard.
    tab_to(&mut h, Role::RadioButton, "Advanced", 80);
    press(&mut h, Key::Space);
    assert!(h.state().studio.advanced);
    audit_screen(&mut h, "Studio Advanced 1920x1080", false);

    // Verify all Mixer meters have min/max bounds.
    let meter_count = h.query_all_by(|n| n.role() == Role::Meter).count();
    assert!(meter_count >= 3, "expected mixer meters, got {meter_count}");
    for n in h.query_all_by(|n| n.role() == Role::Meter) {
        let node = n.accesskit_node();
        assert!(
            node.min_numeric_value().is_some() && node.max_numeric_value().is_some(),
            "Studio meter {:?} missing numeric bounds",
            node.label()
        );
    }

    // Active Enhance progress bar exposes 0..=1 bounds inside Clean up.
    let take_id = h.state().studio.take.as_ref().unwrap().summary.id.clone();
    h.state_mut().studio.enhance.job = Some(crate::studio::versions::EnhanceJobUi {
        job_id: Some("j-enh".into()),
        take: take_id,
        preview: false,
        state: ProcessingState::Running,
        fraction: Some(0.55),
        done_s: 55.0,
        total_s: 100.0,
        eta_s: Some(45.0),
        backend: Some("cpu".into()),
        device: Some("CPU".into()),
        note: None,
        preview_range: None,
    });
    tab_to(&mut h, Role::Button, "Clean up", 80);
    press(&mut h, Key::Enter);
    assert!(
        h.query_all_by(|n| n.role() == Role::ProgressIndicator)
            .count()
            >= 1,
        "Enhance progress bar should be present"
    );
    audit_screen(&mut h, "Studio Clean up + Enhance Progress", false);
    press(&mut h, Key::Escape);
    h.state_mut().studio.enhance.job = None;

    // Active Transcript progress bar exposes 0..=1 bounds when a take has no transcript yet.
    h.state_mut().studio_act(studio::StudioAction::OpenTake(
        "2026-12-12_2011_episode-12".into(),
    ));
    settle(&mut h);
    h.state_mut().studio.transcript.job_id = Some("j-tr".into());
    h.state_mut().studio.transcript.job_state = Some(ProcessingState::Running);
    h.state_mut().studio.transcript.job_progress = 0.65;
    h.run();
    assert!(
        h.query_all_by(|n| n.role() == Role::ProgressIndicator)
            .count()
            >= 1,
        "Transcript progress bar should be present"
    );
    audit_screen(&mut h, "Studio Transcript Progress", false);
    h.state_mut().studio.transcript.job_id = None;
    h.state_mut().studio.transcript.job_state = None;
    h.state_mut().studio_act(studio::StudioAction::OpenTake(
        "2026-12-13_1004_episode-13".into(),
    ));
    settle(&mut h);

    // Prompter (Ctrl+T).
    press_mods(&mut h, Modifiers::COMMAND, Key::T);
    assert!(h.state().studio.layout.prompter);
    audit_screen(&mut h, "Studio Prompter", false);
    press_mods(&mut h, Modifiers::COMMAND, Key::T);

    // Transport Play / Pause / Stop playback audit (unique AccessKit labels & zero idle repaints when paused).
    tab_back_to(&mut h, Role::Button, "Play take", 40);
    press(&mut h, Key::Enter);
    assert!(h.state().studio.is_playing());
    audit_screen(&mut h, "Studio Playing 1920x1080", true);
    tab_to(&mut h, Role::Button, "Pause playback", 10);
    press(&mut h, Key::Enter);
    assert!(h.state().studio.is_playback_paused());
    audit_screen(&mut h, "Studio Playback Paused 1920x1080", false);
    tab_back_to(&mut h, Role::Button, "Stop playing", 10);
    press(&mut h, Key::Enter);
    assert!(!h.state().studio.is_playing() && !h.state().studio.is_playback_paused());

    // History drawer (Ctrl+H).
    press_mods(&mut h, Modifiers::COMMAND, Key::H);
    assert!(h.state().studio.edit.history_open);
    audit_screen(&mut h, "Studio History", false);
    press(&mut h, Key::Escape);

    // Export dialog (Ctrl+Shift+E) including active export progress indicator.
    let exp_take = h.state().studio.take.as_ref().unwrap().summary.id.clone();
    press_mods(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::E);
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Export));
    h.state_mut().studio.exports.push(ExportJobStatus {
        job_id: "j-exp".into(),
        take: exp_take,
        preset: None,
        format: Some(ExportFormatSpec::Wav { bits: 24 }),
        what: ExportWhat::Mix,
        target_dir: PathBuf::from("/tmp/export"),
        edited: true,
        state: ExportJobState::Running,
        stage: Some(ExportStage::Encoding),
        fraction: 0.5,
        files_planned: vec![PathBuf::from("Episode 13.wav")],
        files: Vec::new(),
        chapter_timestamps_file: None,
        error: None,
    });
    h.state_mut().studio.export_ui.watching = Some("j-exp".into());
    h.run();
    assert!(
        h.query_all_by(|n| n.role() == Role::ProgressIndicator)
            .count()
            >= 1,
        "Export progress indicator should be present"
    );
    audit_screen(&mut h, "Studio Export Dialog + Progress", false);
    press(&mut h, Key::Escape);

    // Tester sheet ("Test mic"): live meter stream runs while open.
    tab_to(&mut h, Role::Button, "Test mic", 80);
    press(&mut h, Key::Enter);
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Tester));
    audit_screen(&mut h, "Studio Tester Sheet", true);
    press(&mut h, Key::Escape);

    // Studio Compact (640x440): Tracks default, Transcript switch, and Paused transport.
    h.set_size(vec2(640.0, 440.0));
    settle(&mut h);
    audit_screen(&mut h, "Studio Compact Tracks 640x440", false);
    tab_to(&mut h, Role::RadioButton, "Tracks", 80);
    press(&mut h, Key::ArrowRight);
    assert!(h.state().studio.layout.compact_transcript);
    audit_screen(&mut h, "Studio Compact Transcript 640x440", false);
    press(&mut h, Key::ArrowLeft);
    assert!(!h.state().studio.layout.compact_transcript);
    h.set_size(vec2(1920.0, 1080.0));
    settle(&mut h);

    // Soundboard (Ctrl+3) at 1920x1080 and 640x440.
    press_mods(&mut h, Modifiers::COMMAND, Key::Num3);
    assert_eq!(h.state().tab, Tab::Soundboard);
    tab_to(&mut h, Role::Button, "Pad 1, Test Tone", 80);
    press(&mut h, Key::Space);
    h.get_by_role_and_label(Role::RadioGroup, "Play mode");
    audit_screen(&mut h, "Soundboard 1920x1080", false);
    tab_to(&mut h, Role::Button, "More", 80);
    press(&mut h, Key::Enter);
    h.get_by_role_and_label(Role::RadioGroup, "Pad colour");
    let trim_start = h
        .get_by_role_and_label(Role::Slider, "Trim start handle")
        .accesskit_node();
    assert!(trim_start.numeric_value().is_some());
    assert!(trim_start.min_numeric_value().is_some() && trim_start.max_numeric_value().is_some());
    audit_screen(&mut h, "Soundboard 1920x1080 More", false);

    h.set_size(vec2(640.0, 440.0));
    settle(&mut h);
    tab_to(&mut h, Role::Button, "Edit pad", 80);
    press(&mut h, Key::Enter);
    audit_screen(&mut h, "Soundboard Inspector 640x440", false);
}

#[test]
fn studio_full_recording_cut_line_select_and_export_100_percent_by_keyboard() {
    let fake = FakeSystem::new();
    let (mut h, log) = logged_window(&fake, vec2(1920.0, 1080.0), true);

    // 1. Switch to Recording studio via Ctrl+2.
    press_mods(&mut h, Modifiers::COMMAND, Key::Num2);
    assert_eq!(h.state().tab, Tab::Studio);
    assert_eq!(h.state().studio.status.state, T::Stopped);
    let ep13_id = h.state().studio.take.as_ref().unwrap().summary.id.clone();

    // 2. Continue Episode 13 -> pause -> resume -> stop by keyboard (zero pointer clicks).
    tab_back_to(&mut h, Role::Button, "Continue this take", 40);
    press(&mut h, Key::Enter);
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert!(
        log.lock().unwrap().iter().any(
            |r| matches!(r, Request::StudioContinueTake { take, allow_edited: true, .. } if take == &ep13_id)
        ),
        "Continue this take should start recording Episode 13: {:?}",
        log.lock().unwrap()
    );

    press(&mut h, Key::P);
    assert_eq!(h.state().studio.status.state, T::Paused);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioPause { .. })),
        "P should pause recording"
    );

    press(&mut h, Key::P);
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioResume { .. })),
        "P while paused should resume recording"
    );

    press(&mut h, Key::S);
    assert_eq!(h.state().studio.status.state, T::Stopped);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioStop { .. })),
        "S should stop recording"
    );

    // 3. Make a cut 100% by keyboard: Shift+Tab to transcript word -> Enter to select -> Delete to cut.
    log.lock().unwrap().clear();
    let cuts_before = h.state().studio.take.as_ref().unwrap().edits.cuts.len();
    tab_back_to_prefix(&mut h, Role::Button, "Word ", 80);
    press(&mut h, Key::Enter);
    assert!(
        h.state().studio.transcript.selected.is_some(),
        "Enter on a focused word should select it"
    );
    press(&mut h, Key::Delete);
    let cuts_after = h.state().studio.take.as_ref().unwrap().edits.cuts.len();
    assert_eq!(cuts_after, cuts_before + 1, "Delete should cut the word");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioEditApply { ops, .. }
                if ops.iter().any(|op| matches!(op, StudioEditOp::Cut { .. }))
        )),
        "expected StudioEditApply(Cut): {:?}",
        log.lock().unwrap()
    );

    // 4. Select a take for a line 100% by keyboard: Tab to Lines -> ArrowDown x3 to Line 4 -> Enter -> Tab to "Use take 2 for line 4" -> Enter.
    log.lock().unwrap().clear();
    tab_to_prefix(&mut h, Role::ListItem, "Line 1,", 80);
    for _ in 0..3 {
        press(&mut h, Key::ArrowDown);
    }
    assert_eq!(h.state().studio.lines_ui.selected.as_deref(), Some("L-003"));
    press(&mut h, Key::Enter);
    tab_to(&mut h, Role::Button, "Use take 2 for line 4", 40);
    press(&mut h, Key::Enter);
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioSelectLineTake { line, take_no: 2, .. } if line == "L-003"
        )),
        "expected StudioSelectLineTake(L-003, 2): {:?}",
        log.lock().unwrap()
    );
    press(&mut h, Key::Escape);

    // 5. Export the take 100% by keyboard: Ctrl+Shift+E -> Tab to "Export 1 file" -> Enter -> Esc.
    log.lock().unwrap().clear();
    press_mods(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::E);
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Export));
    tab_to(&mut h, Role::Button, "Export 1 file", 40);
    press(&mut h, Key::Enter);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioExportStart { .. })),
        "expected StudioExportStart request: {:?}",
        log.lock().unwrap()
    );
    let job = h.state().studio.exports.last().expect("export job created");
    assert_eq!(job.state, ExportJobState::Done);
    assert!(
        h.query_by_label_contains("Export finished: 1 file saved")
            .is_some()
    );
    press(&mut h, Key::Escape);
    assert_eq!(h.state().studio.sheet, None);

    // 6. Also verify starting a brand-new recording via keyboard shortcut `R` -> `P` -> `P` -> `S`.
    log.lock().unwrap().clear();
    press(&mut h, Key::R);
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioStart { .. })),
        "R should start a new recording"
    );
    press(&mut h, Key::P);
    assert_eq!(h.state().studio.status.state, T::Paused);
    press(&mut h, Key::P);
    assert_eq!(h.state().studio.status.state, T::Recording);
    press(&mut h, Key::S);
    assert_eq!(h.state().studio.status.state, T::Stopped);
}

#[test]
fn soundboard_full_flow_100_percent_by_keyboard() {
    let fake = FakeSystem::new();
    let (mut h, log) = logged_window(&fake, vec2(1280.0, 820.0), false);

    // 1. Switch to Soundboard tab by keyboard (Ctrl+3).
    press_mods(&mut h, Modifiers::COMMAND, Key::Num3);
    assert_eq!(h.state().tab, Tab::Soundboard);

    // 2. Navigate pads with Tab + Arrow keys, change Play mode to Loop via RadioGroup arrows, trigger with F13, stop with Stop all.
    tab_to(&mut h, Role::Button, "Pad 1, Test Tone", 80);
    press(&mut h, Key::ArrowRight);
    assert!(
        h.get_by_role_and_label(Role::Button, "Empty pad 2")
            .is_focused(),
        "ArrowRight should move focus to Pad 2"
    );
    press(&mut h, Key::ArrowLeft);
    assert!(
        h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone")
            .is_focused(),
        "ArrowLeft should move focus back to Pad 1"
    );
    press(&mut h, Key::Space);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::SoundboardPlay { pad_id, .. } if pad_id == "test-tone")),
        "Space on Pad 1 should play test-tone"
    );
    press(&mut h, Key::Escape);
    log.lock().unwrap().clear();
    tab_to(&mut h, Role::RadioButton, "One-shot", 80);
    press(&mut h, Key::ArrowRight); // Toggle
    press(&mut h, Key::ArrowRight); // Hold
    press(&mut h, Key::ArrowRight); // Loop
    assert_eq!(
        h.state().soundboard.pad_at(0).unwrap().mode,
        Mode::Loop,
        "ArrowRight x3 from One-shot should configure Loop mode"
    );
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardConfigurePad {
            mode: Some(Mode::Loop),
            ..
        }
    )));

    // Trigger Loop pad by keyboard (F13 slot shortcut) and stop with Stop all via Tab + Enter.
    log.lock().unwrap().clear();
    press(&mut h, Key::F13);
    assert!(
        h.state()
            .soundboard
            .status
            .active_pads
            .iter()
            .any(|p| p.pad_id == "test-tone"),
        "F13 should trigger Pad 1"
    );
    tab_to(&mut h, Role::Button, "Stop all", 80);
    press(&mut h, Key::Enter);
    assert!(
        h.state().soundboard.status.active_pads.is_empty(),
        "Stop all via Enter should clear active pads"
    );
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::SoundboardStopAll { .. }))
    );

    // 3. Edit pad settings by keyboard: Pad name, Pad gain, Trim start handle, Cue only.
    log.lock().unwrap().clear();
    tab_to(&mut h, Role::TextInput, "Pad name", 80);
    press_mods(&mut h, Modifiers::COMMAND, Key::A);
    send_text(&mut h, "Intro chime");
    press(&mut h, Key::Enter);
    assert_eq!(h.state().soundboard.pad_at(0).unwrap().label, "Intro chime");
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardConfigurePad { label: Some(l), .. } if l == "Intro chime"
    )));

    log.lock().unwrap().clear();
    tab_to(&mut h, Role::Slider, "Pad gain", 80);
    press(&mut h, Key::ArrowUp);
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardConfigurePad {
            gain_db: Some(_),
            ..
        }
    )));

    log.lock().unwrap().clear();
    tab_to(&mut h, Role::Button, "More", 80);
    press(&mut h, Key::Enter);
    assert!(
        h.state().soundboard.inspector_more,
        "Enter on More should expand inspector details"
    );

    tab_to(&mut h, Role::Slider, "Trim start handle", 80);
    press(&mut h, Key::ArrowRight);
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardConfigurePad {
            trim_start_ms: Some(v),
            ..
        } if *v > 0
    )));

    log.lock().unwrap().clear();
    tab_to(&mut h, Role::Switch, "Cue only", 80);
    press(&mut h, Key::Space);
    assert!(h.state().soundboard.pad_at(0).unwrap().cue_only);
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardConfigurePad {
            cue_only: Some(true),
            ..
        }
    )));

    // 4. Adjust master soundboard level, headphones routing, and assistant permission by keyboard.
    log.lock().unwrap().clear();
    tab_to(&mut h, Role::Slider, "Soundboard level", 80);
    press(&mut h, Key::ArrowLeft);
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardSetLevel {
            gain_db: Some(_),
            ..
        }
    )));

    log.lock().unwrap().clear();
    tab_to(&mut h, Role::Button, "Headphones only", 80);
    press(&mut h, Key::Enter);
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::SoundboardSetLevel {
            cue_only: Some(true),
            ..
        }
    )));

    log.lock().unwrap().clear();
    tab_to(
        &mut h,
        Role::Switch,
        "Allow the assistant to trigger soundboard clips",
        80,
    );
    press(&mut h, Key::Space);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::SoundboardSetAllowAgent { allow: true }))
    );
}
