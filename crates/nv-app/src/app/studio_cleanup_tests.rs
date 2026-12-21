//! Headless tests of Clean up in the whole window (egui_kittest, the demo backend): the drawer
//! opens from the tracks and closes with Esc, its tools and the Enhance slot have roles and names,
//! Find lists what it found and outlines it for the tracks without changing the take, Apply is
//! one undo step, mouth clicks only add markers (D17.29), the loudness check shows pass or fail
//! per rule with the demo's numbers, the running tool shows progress and Cancel, nothing applies
//! while a take is open, keyboard-only use, the drawer fits a small window, and an open drawer
//! draws nothing while idle (D17.13). The model alone is tested in `studio/cleanup/tests.rs`.

use super::ui_tests::{pick, window};
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{Event, Request, StudioAnalysisKind, StudioCaller, StudioTransportState as T};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Log = Arc<Mutex<Vec<Request>>>;

struct Logged {
    inner: DemoBackend,
    log: Log,
    /// When true, `StudioAnalyseStart` does not emit `StudioAnalysisDone` automatically, so tests
    /// can drive progress and cancellation step by step.
    hold_async_analysis: Arc<std::sync::atomic::AtomicBool>,
    /// When true, `ProcessingStart(Enhance)` returns a running job without completing, so tests
    /// can drive progress, waiting-for-recording, and cancellation.
    hold_processing: Arc<std::sync::atomic::AtomicBool>,
}

impl Backend for Logged {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
        if self
            .hold_async_analysis
            .load(std::sync::atomic::Ordering::Relaxed)
            && matches!(req, Request::StudioAnalyseStart { .. })
        {
            return Ok(Response::StudioAnalysisJob {
                job_id: "clean-held-1".into(),
                fraction: 0.0,
            });
        }
        if self
            .hold_processing
            .load(std::sync::atomic::Ordering::Relaxed)
            && let Request::ProcessingStart(ref start) = req
            && let nv_ipc::ProcessingJobSpec::Enhance {
                take,
                track,
                strength,
                preview,
                model,
            } = &start.job
        {
            return Ok(Response::ProcessingJob(nv_ipc::ProcessingJobResponse {
                job: nv_ipc::ProcessingJobStatus {
                    id: "enh-held-1".into(),
                    kind: nv_ipc::ProcessingKind::Enhance,
                    take: take.clone(),
                    tracks: track.clone().into_iter().collect(),
                    model: model.clone().unwrap_or_else(|| "deepfilternet3".into()),
                    by: start.by,
                    state: nv_ipc::ProcessingState::Running,
                    progress: 0.35,
                    done_s: 4.2,
                    total_s: 12.0,
                    eta_s: Some(7.8),
                    backend: Some("cpu".into()),
                    device: Some("CPU (4 threads)".into()),
                    preview: preview.is_some(),
                    strength: *strength,
                    outputs: Vec::new(),
                    version: None,
                    versions: None,
                    lufs_pair: None,
                    error: None,
                    note: None,
                },
            }));
        }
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

fn logged_drawer(
    fake: &FakeSystem,
    size: egui::Vec2,
) -> (
    Harness<'static, NorseVoiceApp>,
    Log,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let l = log.clone();
    let hold_flag = hold.clone();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = Logged {
            inner: DemoBackend::with_guard(guard, DemoSetup::default()),
            log: l,
            hold_async_analysis: hold_flag,
            hold_processing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Clean up");
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Cleanup));
    log.lock().unwrap().clear();
    (h, log, hold)
}

fn logged_drawer_processing(
    fake: &FakeSystem,
    size: egui::Vec2,
) -> (
    Harness<'static, NorseVoiceApp>,
    Log,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let hold_proc = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let l = log.clone();
    let hold_flag = hold_proc.clone();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = Logged {
            inner: DemoBackend::with_guard(guard, DemoSetup::default()),
            log: l,
            hold_async_analysis: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            hold_processing: hold_flag,
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Clean up");
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Cleanup));
    log.lock().unwrap().clear();
    (h, log, hold_proc)
}

/// The window on the studio tab at `size` with Clean up open.
fn drawer(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Clean up");
    assert_eq!(h.state().studio.sheet, Some(studio::Sheet::Cleanup));
    h
}

/// True when some node's name contains `part`.
fn shows(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn disabled(h: &Harness<'_, NorseVoiceApp>, name: &str) -> bool {
    h.get_by_role_and_label(Role::Button, name)
        .accesskit_node()
        .is_disabled()
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

fn take<'a>(h: &'a Harness<'_, NorseVoiceApp>) -> &'a nv_ipc::StudioTakeDetail {
    h.state().studio.take.as_ref().expect("a take is shown")
}

/// Presses a button with the keyboard (focus, then Enter): it may be further down the drawer
/// than the window shows.
fn press(h: &mut Harness<'_, NorseVoiceApp>, name: &str) {
    h.get_by_role_and_label(Role::Button, name).focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
}

/// Scrolls a control of the drawer into view, then clicks it (the drawer sits lower under the
/// toolbar, so its buttons may start below the fold).
fn pick_seen(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.get_by_role_and_label(role, label).click();
    h.run();
}

/// Opens a tool (closing the one that is open).
fn open_tool(h: &mut Harness<'_, NorseVoiceApp>, name: &str) {
    if h.query_by_role_and_label(Role::Group, name).is_none() {
        press(h, name);
    }
    h.get_by_role_and_label(Role::Group, name);
}

const SIZES: [(f32, f32); 3] = [(640.0, 440.0), (1280.0, 720.0), (1920.0, 1080.0)];
const SCALES: [f32; 3] = [1.0, 1.25, 2.0];

#[test]
fn the_drawer_has_named_tools_and_closes_with_esc() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::Group, "Clean up");
    for name in [
        "Tighten pauses",
        "Room tone",
        "Reduce breaths",
        "Fix pops",
        "Match voice",
        "Mouth clicks",
        "Loudness check",
    ] {
        h.get_by_role_and_label(Role::Button, name);
    }
    // The first tool is open, with its settings by name.
    h.get_by_role_and_label(Role::Group, "Tighten pauses");
    h.get_by_label("Pauses longer than");
    h.get_by_label("Shorten pauses to");
    h.get_by_role_and_label(Role::CheckBox, "Keep breaths at the edges");
    assert!(disabled(&h, "Apply all"), "nothing to apply before Find");
    // Enhance has its live panel, without the word "AI".
    h.get_by_role_and_label(Role::Group, "Enhance voice");
    h.get_by_role_and_label(Role::Button, "Enhance take");
    h.get_by_role_and_label(Role::Button, "Preview 10 s");
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
            .is_none(),
        "no matched A/B to choose before there is a preview (D35)"
    );
    h.get_by_label("Enhance strength");
    assert!(shows(&h, "runs on the CPU"));
    assert!(!shows(&h, "Coming in a later update."));
    assert!(!shows(&h, "AI "));
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(h.state().studio.sheet, None);
}

#[test]
fn find_lists_the_pauses_and_apply_is_one_undo_step() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 900.0));
    let before = take(&h).edits.clone();
    pick_seen(&mut h, Role::Button, "Find");
    let n = h
        .state()
        .studio
        .cleanup
        .found_named("Tighten pauses")
        .map(|f| f.findings.len())
        .expect("the demo answered");
    assert!(n > 0);
    assert_eq!(take(&h).edits, before, "Find changes nothing");
    assert!(shows(&h, &format!("{n} pauses, saves")));
    h.get_by_role_and_label(Role::List, "Found pauses");
    assert_eq!(
        h.state().studio.cleanup.marks.len(),
        n,
        "the tracks get one outline per pause"
    );
    assert_eq!(h.query_all_by_role(Role::ListItem).count().min(6), 6.min(n));

    // Look at the second one and skip it.
    pick_seen(&mut h, Role::Button, "Next");
    pick_seen(&mut h, Role::Button, "Next");
    assert!(
        h.state().studio.cleanup.focus.is_some(),
        "the tracks are asked to look there"
    );
    pick_seen(&mut h, Role::Button, "Skip this one");
    assert!(shows(&h, "1 skipped"));
    h.get_by_role_and_label(Role::Button, "Keep this one");
    assert!(!disabled(&h, "Play"), "Play is wired to StudioPlay");

    pick_seen(&mut h, Role::Button, "Apply all");
    let after = &take(&h).edits;
    assert_eq!(after.version, before.version + 1, "one undo step");
    let added: Vec<_> = after
        .cuts
        .iter()
        .filter(|c| !before.cuts.iter().any(|b| b.id == c.id))
        .collect();
    assert_eq!(added.len(), n - 1, "every pause but the skipped one");
    assert!(added.iter().all(|c| c.why == "pace"));
    assert!(shows(&h, "Applied as one step: Tighten pauses"));
    assert!(
        h.state().studio.cleanup.marks.is_empty(),
        "nothing to outline once applied"
    );
    // The history says so too.
    h.state_mut().studio_act(StudioAction::History);
    let steps = &h.state().studio.history.as_ref().expect("history").steps;
    assert_eq!(
        steps.last().map(|s| s.label.as_str()),
        Some("Tighten pauses")
    );
}

#[test]
fn mouth_clicks_only_add_markers() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = logged_drawer(&fake, vec2(1280.0, 900.0));
    open_tool(&mut h, "Mouth clicks");
    assert!(shows(&h, "only marked, never cut"));
    press(&mut h, "Find");
    let n = h
        .state()
        .studio
        .cleanup
        .found_named("Mouth clicks")
        .map(|f| f.findings.len())
        .expect("found");
    assert!(n > 0);
    let before = take(&h).clone();
    log.lock().unwrap().clear();
    press(&mut h, "Add markers");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioAddTakeMarkers { markers, by: StudioCaller::User, .. } if markers.len() == n
        )),
        "expected one StudioAddTakeMarkers batch, got {sent:?}"
    );
    let after = take(&h);
    assert_eq!(after.edits.cuts, before.edits.cuts, "no cut");
    assert_eq!(
        after.edits.version,
        before.edits.version + 1,
        "one undo step"
    );
    let clicks = after
        .markers
        .iter()
        .filter(|m| m.label == "Mouth click")
        .count();
    assert_eq!(clicks, n, "one marker per click");
}

#[test]
fn the_loudness_check_shows_pass_and_fail_with_the_numbers() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 900.0));
    open_tool(&mut h, "Loudness check");
    assert!(
        h.query_by_role_and_label(Role::Button, "Apply all")
            .is_none(),
        "a check changes nothing"
    );
    press(&mut h, "Check");
    assert!(shows(&h, "Does not meet YouTube voice."));
    h.get_by_role_and_label(Role::List, "Loudness rules");
    h.get_by_role_and_label(
        Role::ListItem,
        "Integrated loudness: \u{2212}17.8 LUFS, needs \u{2212}16.0 LUFS (\u{b1}1.0), fail",
    );
    h.get_by_role_and_label(
        Role::ListItem,
        "True peak: \u{2212}2.3 dBTP, needs \u{2264} \u{2212}1.0 dBTP, pass",
    );
    assert!(shows(&h, "\u{2212}66.0 dB"), "the noise floor");

    // Another target: ACX, with its three rules.
    h.get_by_label("Loudness target").scroll_to_me();
    h.run();
    h.get_by_label("Loudness target").click();
    h.run();
    h.get_by_label_contains("Audiobook (ACX)").click();
    h.run();
    press(&mut h, "Check");
    assert!(shows(&h, "Does not meet Audiobook (ACX)."));
    for rule in [
        "RMS: \u{2212}21.5 dBFS, needs \u{2212}23.0 to \u{2212}18.0 dBFS, pass",
        "Peak: \u{2212}2.3 dBFS, needs \u{2264} \u{2212}3.0 dBFS, fail",
        "Noise floor: \u{2212}66.0 dBFS, needs \u{2264} \u{2212}60.0 dBFS, pass",
    ] {
        h.get_by_role_and_label(Role::ListItem, rule);
    }
}

#[test]
fn a_running_tool_shows_progress_and_cancel() {
    let fake = FakeSystem::new();
    let (mut h, log, hold) = logged_drawer(&fake, vec2(1280.0, 720.0));
    hold.store(true, std::sync::atomic::Ordering::Relaxed);
    pick(&mut h, Role::Button, "Find");
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioAnalyseStart { .. })),
        "Find starts an async analysis job"
    );
    let bar = h.get_by_role_and_label(Role::ProgressIndicator, "Finding pauses");
    assert_eq!(bar.accesskit_node().numeric_value(), Some(0.0));
    // Progress event updates the live progress bar.
    h.state_mut().studio.on_event(
        Event::StudioAnalysisProgress {
            job_id: "clean-held-1".into(),
            fraction: 0.4,
        },
        0.0,
    );
    h.run();
    let bar = h.get_by_role_and_label(Role::ProgressIndicator, "Finding pauses");
    assert_eq!(bar.accesskit_node().numeric_value(), Some(0.4f32 as f64));
    assert!(shows(&h, "Finding pauses\u{2026}"));
    // Every other tool waits.
    open_tool(&mut h, "Reduce breaths");
    assert!(disabled(&h, "Find"));
    open_tool(&mut h, "Tighten pauses");
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Cancel");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioAnalyseCancel { job_id } if job_id == "clean-held-1"
        )),
        "Cancel sends StudioAnalyseCancel"
    );
    assert!(h.state().studio.cleanup.job.is_none());
    assert!(shows(&h, "Cancelled. Nothing was changed."));
    assert!(!disabled(&h, "Find"));

    // Server-side error clears running state and reports the message.
    pick(&mut h, Role::Button, "Find");
    assert!(h.state().studio.cleanup.job.is_some());
    let take_id = take(&h).summary.id.clone();
    h.state_mut().studio.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-held-1".into(),
            take: take_id,
            result: None,
            error: Some("Analysis stopped on error.".into()),
            cancelled: false,
        },
        0.0,
    );
    h.run();
    assert!(h.state().studio.cleanup.job.is_none());
    assert!(shows(&h, "Analysis stopped on error."));
}

#[test]
fn nothing_applies_while_a_take_is_open() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 900.0));
    pick(&mut h, Role::Button, "Find");
    assert!(!disabled(&h, "Apply all"));
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Episode 14".into()),
        count_in_secs: None,
    });
    h.run();
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert!(shows(&h, "Clean up works after recording."));
    assert!(disabled(&h, "Find"), "nothing while recording");
    h.state_mut().studio_act(StudioAction::Pause);
    h.run();
    assert_eq!(h.state().studio.status.state, T::Paused);
    assert!(!disabled(&h, "Find"), "Find works while paused");
    pick(&mut h, Role::Button, "Find");
    assert!(disabled(&h, "Apply all"), "Apply waits until you stop");
    assert!(shows(&h, "Stop the recording to apply."));
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
    pick(&mut h, Role::Button, "Find");
    assert!(
        !shows(&h, "Stop the recording to apply."),
        "stopped: Apply may run"
    );
}

#[test]
fn clean_up_works_with_the_keyboard_alone() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 900.0));
    let before = take(&h).edits.version;
    h.get_by_role_and_label(Role::Button, "Find").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert!(
        h.state()
            .studio
            .cleanup
            .found_named("Tighten pauses")
            .is_some(),
        "Enter on Find runs it"
    );
    // The first finding, then Apply, by focus and keys only.
    // The first finding inside the drawer (the timeline's track cards are list items too).
    let drawer = h.get_by_role_and_label(Role::Group, "Clean up").rect();
    h.query_all_by_role(Role::ListItem)
        .find(|n| drawer.contains_rect(n.rect()))
        .expect("a finding")
        .focus();
    h.run();
    h.key_press(Key::Space);
    h.run();
    assert_eq!(
        h.state()
            .studio
            .cleanup
            .found_named("Tighten pauses")
            .and_then(|f| f.current),
        Some(0)
    );
    h.get_by_role_and_label(Role::Button, "Apply all").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(take(&h).edits.version, before + 1);
    // A tool opens with the keyboard as well.
    h.get_by_role_and_label(Role::Button, "Fix pops").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    h.get_by_role_and_label(Role::Group, "Fix pops");
}

#[test]
fn the_drawer_fits_a_small_window_and_scrolls() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(640.0, 440.0));
    let win = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, 440.0));
    let d = h.get_by_role_and_label(Role::Group, "Clean up").rect();
    assert!(d.width() <= 360.0 + 0.5, "at most 360 wide ({d:?})");
    assert!(win.contains_rect(d), "inside the window ({d:?})");
    let tracks = h.get_by_role_and_label(Role::Group, "Tracks").rect();
    assert!(
        d.left() >= tracks.left() && d.right() <= tracks.right() + 0.5,
        "over the tracks"
    );
    // Find is reachable: scrolled into view, it sits inside the drawer.
    h.get_by_role_and_label(Role::Button, "Find").scroll_to_me();
    h.run();
    let find = h.get_by_role_and_label(Role::Button, "Find").rect();
    assert!(d.contains_rect(find), "Find is reachable ({find:?})");
    // The rest is further down the scroll area, not cut off.
    h.get_by_role_and_label(Role::Group, "Enhance voice");
    pick_seen(&mut h, Role::Button, "Find");
    assert!(shows(&h, "pauses, saves"));
}

#[test]
fn an_open_drawer_asks_for_no_repaints() {
    let fake = FakeSystem::new();
    for (w, ht) in SIZES {
        let mut h = drawer(&fake, vec2(w, ht));
        for step in ["opened", "with results"] {
            if let Err(e) = h.try_run() {
                panic!("{w}x{ht} {step}: Clean up keeps asking for repaints: {e}");
            }
            h.step();
            assert_eq!(
                repaint_delay(&h),
                Duration::MAX,
                "{w}x{ht} {step}: no timer"
            );
            pick(&mut h, Role::Button, "Find");
        }
    }
}

#[test]
fn snapshots_of_clean_up_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = FakeSystem::new();
    for scale in SCALES {
        for (w, ht) in SIZES {
            let size = vec2(w, ht);
            let guard = GuardBuilder::new("nv-app-ui-test")
                .testkit(&fake)
                .start_detached();
            let mut h = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(scale)
                .wgpu()
                .build_eframe(move |cc| {
                    let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                    NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
                });
            h.run();
            pick(&mut h, Role::Tab, "Recording studio");
            pick(&mut h, Role::Button, "Clean up");
            let tag = format!("{w}x{ht}-s{scale}");
            let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
                let img = h.render().expect("render with wgpu");
                super::design_review_tests::on_canvas(&img)
                    .save(out.join(format!("{name}-{tag}.png")))
                    .unwrap();
            };
            if scale == 1.0 {
                save(&mut h, "cleanup");
                pick_seen(&mut h, Role::Button, "Find");
                pick_seen(&mut h, Role::Button, "Next");
                save(&mut h, "cleanup-tighten");
                open_tool(&mut h, "Loudness check");
                pick_seen(&mut h, Role::Button, "Check");
                save(&mut h, "cleanup-loudness");
                open_tool(&mut h, "Room tone");
                press(&mut h, "Capture room tone");
                save(&mut h, "cleanup-roomtone");
                open_tool(&mut h, "Tighten pauses");
                let id = take(&h).summary.id.clone();
                h.state_mut().studio.cleanup.start_service_job(&id, 0.45);
                h.run();
                save(&mut h, "cleanup-progress");
                h.state_mut().studio.cleanup.job = None;
            }
            let id = take(&h).summary.id.clone();
            press(&mut h, "Tighten pauses");
            press(&mut h, "Enhance take");
            h.get_by_role_and_label(Role::Group, "Enhance voice")
                .scroll_to_me();
            h.run();
            save(&mut h, "cleanup-enhance-done");
            press(&mut h, "Preview 10 s");
            h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
                .scroll_to_me();
            h.run();
            save(&mut h, "cleanup-enhance-preview");
            press(&mut h, "Stop preview");
            if scale == 1.0 {
                let take_dir = take(&h).summary.path.clone();
                h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
                    .scroll_to_me();
                h.run();
                h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
                    .click();
                h.run();
                h.state_mut().studio.on_event(
                    Event::PlaybackState {
                        state: Box::new(nv_ipc::PlaybackState {
                            state: nv_ipc::PlaybackStatus::Playing,
                            dir: Some(take_dir),
                            frame: 48_000,
                            total_frames: 960_000,
                            rate: 48_000,
                            range_from: None,
                            range_to: None,
                            raw: false,
                            error: None,
                            warnings: vec![nv_ipc::worker::LISTEN_LAG_WARNING.into()],
                        }),
                    },
                    0.0,
                );
                h.run();
                save(&mut h, "cleanup-listen-enhanced-warn");
                h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
                    .click();
                h.run();
            }
            if scale == 1.0 {
                h.state_mut().studio.enhance.job = Some(studio::versions::EnhanceJobUi {
                    job_id: Some("enh-snap-1".into()),
                    take: id,
                    preview: false,
                    state: nv_ipc::ProcessingState::Running,
                    fraction: Some(0.45),
                    done_s: 5.4,
                    total_s: 12.0,
                    eta_s: Some(6.6),
                    backend: Some("cpu".into()),
                    device: Some("CPU (4 threads)".into()),
                    note: None,
                    preview_range: None,
                });
                h.run();
                h.get_by_role_and_label(Role::Button, "Cancel")
                    .scroll_to_me();
                h.run();
                save(&mut h, "cleanup-progress-enhance");
            }
        }
    }
}

#[test]
fn reduce_breaths_skip_this_one_sends_skip_ids() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = logged_drawer(&fake, vec2(1280.0, 900.0));
    open_tool(&mut h, "Reduce breaths");
    press(&mut h, "Find");
    press(&mut h, "Next");
    let skipped_id = h
        .state()
        .studio
        .cleanup
        .found_named("Reduce breaths")
        .and_then(|f| f.findings.first())
        .expect("breath finding")
        .id
        .clone();
    press(&mut h, "Skip this one");
    assert!(shows(&h, "1 skipped"));
    log.lock().unwrap().clear();
    press(&mut h, "Apply all");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioAnalyse {
                kind: StudioAnalysisKind::ReduceBreaths { skip_ids, preview: false, .. },
                ..
            } if skip_ids == &vec![skipped_id.clone()]
        )),
        "expected ReduceBreaths with skip_ids=[{skipped_id}], got {sent:?}"
    );
}

#[test]
fn match_voice_apply_to_strip_sends_studio_mixer_set_many() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = logged_drawer(&fake, vec2(1280.0, 900.0));
    open_tool(&mut h, "Match voice");
    h.get_by_label("Take to sound like").scroll_to_me();
    h.run();
    h.get_by_label("Take to sound like").click();
    h.run();
    h.get_by_label_contains("Episode 12").click();
    h.run();
    press(&mut h, "Compare");
    assert!(shows(&h, "Suggested for this take:"));
    log.lock().unwrap().clear();
    press(&mut h, "Apply to strip");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioMixerSetMany {
                params,
                label: Some(lbl),
                by: StudioCaller::User,
                ..
            } if !params.is_empty() && lbl == "Match voice"
        )),
        "expected single StudioMixerSetMany, got {sent:?}"
    );
    assert!(shows(&h, "Applied as one step: Match voice"));
}

#[test]
fn room_tone_shows_status_and_capture_only_preserves_fills() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = logged_drawer(&fake, vec2(1280.0, 900.0));
    open_tool(&mut h, "Room tone");
    assert!(shows(&h, "Cuts and silences are digital silence now."));
    assert!(shows(&h, "No room tone captured yet."));

    log.lock().unwrap().clear();
    press(&mut h, "Capture room tone");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioAnalyseStart {
                kind: StudioAnalysisKind::RoomTone {
                    on: false,
                    capture_only: true,
                    ..
                },
                ..
            }
        )),
        "expected capture_only RoomTone job, got {sent:?}"
    );
    assert!(shows(&h, "Captured room tone:"));

    press(&mut h, "Find");
    press(&mut h, "Fill cuts and silences");
    let filled_spans = take(&h).room_tone.as_ref().expect("room_tone").filled_spans;
    assert!(filled_spans > 0);
    assert!(shows(&h, &format!("{filled_spans} stretches are filled")));

    // Capturing again keeps filled_spans intact and sends on: true, capture_only: true.
    log.lock().unwrap().clear();
    press(&mut h, "Capture room tone");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioAnalyseStart {
                kind: StudioAnalysisKind::RoomTone {
                    on: true,
                    capture_only: true,
                    ..
                },
                ..
            }
        )),
        "expected capture_only with current on=true, got {sent:?}"
    );
    assert_eq!(
        take(&h).room_tone.as_ref().map(|rt| rt.filled_spans),
        Some(filled_spans)
    );
}

#[test]
fn finding_play_button_sends_studio_play_and_stop() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = logged_drawer(&fake, vec2(1280.0, 900.0));
    press(&mut h, "Find");
    assert!(disabled(&h, "Play"), "needs a picked finding first");
    press(&mut h, "Next");
    assert!(!disabled(&h, "Play"));

    log.lock().unwrap().clear();
    press(&mut h, "Play");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::StudioPlay {
                from_frame: Some(_),
                to_frame: Some(_),
                speed: None,
                ..
            }
        )),
        "expected StudioPlay, got {sent:?}"
    );
    h.get_by_role_and_label(Role::Button, "Stop");

    log.lock().unwrap().clear();
    press(&mut h, "Stop");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(r, Request::StudioPlayStop)),
        "expected StudioPlayStop, got {sent:?}"
    );
    h.get_by_role_and_label(Role::Button, "Play");
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn accesskit_names_are_globally_unique_in_cleanup_drawer() {
    let fake = FakeSystem::new();
    let mut h = drawer(&fake, vec2(1280.0, 900.0));
    for tool_name in [
        "Tighten pauses",
        "Room tone",
        "Reduce breaths",
        "Fix pops",
        "Match voice",
        "Mouth clicks",
        "Loudness check",
    ] {
        open_tool(&mut h, tool_name);
        let mut seen = BTreeSet::new();
        for node in h.query_all_by_role(Role::Button) {
            let label = node.accesskit_node().label().unwrap_or_default();
            if !label.is_empty() {
                assert!(
                    seen.insert(label.clone()),
                    "duplicate button AccessKit label {label:?} with {tool_name} open"
                );
            }
        }
    }
    press(&mut h, "Enhance take");
    let mut seen_buttons = BTreeSet::new();
    for node in h.query_all_by_role(Role::Button) {
        let label = node.accesskit_node().label().unwrap_or_default();
        if !label.is_empty() {
            assert!(
                seen_buttons.insert(label.clone()),
                "duplicate button AccessKit label {label:?} after Enhance"
            );
        }
    }
    let mut seen_radios = BTreeSet::new();
    for node in h.query_all_by_role(Role::RadioButton) {
        let label = node.accesskit_node().label().unwrap_or_default();
        if !label.is_empty() {
            assert!(
                seen_radios.insert(label.clone()),
                "duplicate radio AccessKit label {label:?} after Enhance"
            );
        }
    }
}

#[test]
fn enhance_progress_cancel_waiting_and_device_line() {
    let fake = FakeSystem::new();
    let (mut h, log, _hold) = logged_drawer_processing(&fake, vec2(1280.0, 900.0));
    let take_id = take(&h).summary.id.clone();

    press(&mut h, "Enhance take");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s) if matches!(
                s.job,
                nv_ipc::ProcessingJobSpec::Enhance { preview: None, .. }
            )
        )),
        "expected Enhance Start request, got {sent:?}"
    );
    let prog = h.get_by_role_and_label(Role::ProgressIndicator, "Enhancing take");
    assert_eq!(prog.accesskit_node().numeric_value(), Some(0.35_f32 as f64));
    assert!(shows(&h, "Runs on CPU"));

    // Simulate WaitingForRecording event from the daemon while another take records.
    h.state_mut().studio.on_event(
        Event::ProcessingProgress(nv_ipc::ProcessingJobEvent {
            job: Box::new(nv_ipc::ProcessingJobStatus {
                id: "enh-held-1".into(),
                kind: nv_ipc::ProcessingKind::Enhance,
                take: take_id.clone(),
                tracks: vec!["Mix.wav".into()],
                model: "deepfilternet3".into(),
                by: StudioCaller::User,
                state: nv_ipc::ProcessingState::WaitingForRecording,
                progress: 0.0,
                done_s: 0.0,
                total_s: 12.0,
                eta_s: None,
                backend: None,
                device: None,
                preview: false,
                strength: Some(0.7),
                outputs: Vec::new(),
                version: None,
                versions: None,
                lufs_pair: None,
                error: None,
                note: Some("Waiting for the recording to finish".into()),
            }),
        }),
        0.0,
    );
    h.run();
    assert!(shows(&h, "Waiting for the recording to finish"));

    log.lock().unwrap().clear();
    press(&mut h, "Cancel");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingCancel(c) if c.job == "enh-held-1"
        )),
        "expected ProcessingCancel, got {sent:?}"
    );
    assert!(h.state().studio.enhance.job.is_none());

    // GPU status line from ProcessingStatus.
    h.state_mut().studio.apply(
        nv_ipc::Response::Processing(nv_ipc::ProcessingStatusResponse {
            status: nv_ipc::ProcessingStatus {
                jobs: Vec::new(),
                gpu: nv_ipc::ProcessingGpuStatus {
                    use_gpu: nv_ipc::UseGpu::Auto,
                    available: true,
                    probed: true,
                    devices: Vec::new(),
                    device: Some("GPU (Vulkan, Test Vulkan GPU)".into()),
                    reason: None,
                    tripped: false,
                },
                worker: nv_ipc::ProcessingWorkerStatus {
                    running: true,
                    pid: Some(42),
                    backend: Some("vulkan".into()),
                    device: Some("GPU (Vulkan, Test Vulkan GPU)".into()),
                    sandbox: None,
                    available: true,
                    reason: None,
                },
                downloads: Vec::new(),
                versions: Vec::new(),
                ..nv_ipc::ProcessingStatus::default()
            },
        }),
        0.0,
    );
    h.run();
    assert!(shows(&h, "GPU (Vulkan, Test Vulkan GPU)"));
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn enhance_preview_ab_loudness_match_strength_and_track_versions() {
    let (og, eg) = studio::versions::loudness_match_gains_db(-18.0, -14.0);
    assert!((og - 0.0).abs() < 0.05);
    assert!(
        (eg - (-4.0)).abs() < 0.05,
        "matches integrated LUFS within ±0.1"
    );

    let fake = FakeSystem::new();
    let (mut h, log, _hold) = logged_drawer(&fake, vec2(1280.0, 900.0));
    // Place playhead at 5.0 s -> preview window should be centered/around playhead (~10 s).
    h.state_mut().studio.timeline.playhead = 48_000 * 5;
    h.run();

    log.lock().unwrap().clear();
    press(&mut h, "Preview 10 s");
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s) if matches!(
                s.job,
                nv_ipc::ProcessingJobSpec::Enhance { preview: Some(_), .. }
            )
        )),
        "expected Preview 10 s Enhance request, got {sent:?}"
    );
    assert!(
        sent.iter().any(|r| matches!(r, Request::StudioPlay { .. })),
        "expected StudioPlay after preview finishes, got {sent:?}"
    );
    h.get_by_role_and_label(Role::Button, "Stop preview");

    // Switch A/B audition to Original (A) -> sends PreviewAudition.
    log.lock().unwrap().clear();
    h.get_by_role_and_label(Role::RadioButton, "A: Original")
        .focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    // Direct click also supported; toggle via click if focus/Enter didn't click egui::interact.
    if !log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::ProcessingStart(s) if matches!(s.job, nv_ipc::ProcessingJobSpec::PreviewAudition { .. })
    )) {
        h.get_by_role_and_label(Role::RadioButton, "A: Original").click();
        h.run();
    }
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s) if matches!(
                s.job,
                nv_ipc::ProcessingJobSpec::PreviewAudition { enhanced: false, .. }
            )
        )),
        "expected PreviewAudition(enhanced=false), got {sent:?}"
    );

    // Toggle Loudness-matched A/B checkbox -> updates audition.
    log.lock().unwrap().clear();
    h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
        .click();
    h.run();
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s) if matches!(
                s.job,
                nv_ipc::ProcessingJobSpec::PreviewAudition { .. }
            )
        )),
        "expected PreviewAudition on Loudness-matched toggle, got {sent:?}"
    );

    press(&mut h, "Stop preview");
    h.get_by_role_and_label(Role::Button, "Preview 10 s");

    // Full Enhance take unlocks per-track Original | Enhanced selectors.
    press(&mut h, "Enhance take");
    assert!(shows(&h, "Track version"));
    let enh_radios: Vec<_> = h
        .query_all_by_role(Role::RadioButton)
        .filter_map(|n| n.accesskit_node().label())
        .filter(|l| l.ends_with(": Enhanced") && !l.starts_with("B:"))
        .collect();
    assert!(
        !enh_radios.is_empty(),
        "expected per-track Enhanced radio buttons"
    );

    log.lock().unwrap().clear();
    let first_enh = enh_radios[0].clone();
    h.get_by_role_and_label(Role::RadioButton, &first_enh)
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::RadioButton, &first_enh)
        .click();
    h.run();
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s) if matches!(
                s.job,
                nv_ipc::ProcessingJobSpec::ChooseVersion { ref version, .. } if version.as_deref() == Some("enhanced")
            )
        )),
        "expected ChooseVersion(enhanced), got {sent:?}"
    );

    // Zero "AI" wording anywhere in AccessKit labels.
    for node in h.query_all_by_label_contains("") {
        if let Some(label) = node.accesskit_node().label() {
            let has_ai_word = label
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case("ai"));
            assert!(!has_ai_word, "forbidden AI wording in label: {label:?}");
        }
    }
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn loudness_matched_label_shows_only_after_preview_lufs_pair() {
    let fake = FakeSystem::new();
    let (mut h, _log, _hold) = logged_drawer(&fake, vec2(1280.0, 900.0));
    // Before a preview the A/B is not matched, so the choice and the label are not shown (F7).
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
            .is_none()
    );
    assert!(!shows(&h, "Loudness matched"));

    // Even after Enhance take (no preview run yet) the A/B between the versions is not matched.
    press(&mut h, "Enhance take");
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
            .is_none(),
        "Enhance take alone has no matched A/B"
    );
    assert!(!shows(&h, "Loudness matched"));

    // After Preview 10 s, lufs_pair is populated and Loudness-matched A/B is checked.
    press(&mut h, "Preview 10 s");
    let (orig, enh) = h
        .state()
        .studio
        .enhance
        .preview_for(Some(&take(&h).summary.id))
        .and_then(|p| p.lufs_pair)
        .expect("the preview measured both");
    // The number is what the service applies: the difference scaled with Strength (F7).
    let strength = h.state().studio.enhance.strength;
    assert!(strength < 1.0, "the default is not full strength");
    let applied = studio::versions::ab_match_gain_db(orig, enh, strength, true);
    let full = studio::versions::loudness_match_gains_db(orig, enh).1;
    assert!(applied < -0.05 && applied > full, "{applied} vs {full}");
    let text = format!("Loudness matched ({applied:.1} dB)");
    assert!(
        shows(&h, &text) || shows(&h, &text.replace('-', "\u{2212}")),
        "after Preview 10 s the label shows what the service applies: {text}"
    );
    assert!(
        !shows(&h, &format!("Loudness matched ({full:.1} dB)")),
        "not the whole difference"
    );

    // Switching to A: Original keeps 'Loudness matched' visible (attenuation is on B, 0.0 dB on A).
    h.get_by_role_and_label(Role::RadioButton, "A: Original")
        .click();
    h.run();
    assert!(shows(&h, "Loudness matched"));

    // Unchecking Loudness-matched A/B hides the label again.
    h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
        .click();
    h.run();
    assert!(!shows(&h, "Loudness matched"));

    // Re-checking with silent/unmeasurable lufs_pair keeps it hidden.
    h.state_mut()
        .studio
        .enhance
        .preview
        .as_mut()
        .unwrap()
        .lufs_pair = Some((-80.0, -75.0));
    h.get_by_role_and_label(Role::CheckBox, "Loudness-matched A/B")
        .click();
    h.run();
    assert!(!shows(&h, "Loudness matched"));

    press(&mut h, "Stop preview");
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

/// Strength while "Listen enhanced" is on is what you hear; the take's `versions.toml` is only
/// written when the person keeps the enhanced version (F8).
#[test]
fn strength_does_not_write_the_version_while_listen_enhanced_is_on() {
    let fake = FakeSystem::new();
    let (mut h, log, _hold) = logged_drawer(&fake, vec2(1280.0, 900.0));
    press(&mut h, "Enhance take");
    assert!(
        h.state()
            .studio
            .enhance
            .has_any_enhanced(h.state().studio.shown_take()),
        "the take has an enhanced version"
    );
    let writes = |sent: &[Request]| {
        sent.iter().any(|r| {
            matches!(
                r,
                Request::ProcessingStart(s)
                    if matches!(s.job, nv_ipc::ProcessingJobSpec::ChooseVersion { .. })
            )
        })
    };
    // Off: Strength is saved with the take, as before.
    log.lock().unwrap().clear();
    h.state_mut().studio_act(StudioAction::Enhance(
        studio::versions::EnhanceAction::SetStrength(0.5),
    ));
    h.run();
    assert!(writes(&log.lock().unwrap()), "off: the strength is saved");

    // On: it only changes what you hear.
    h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
        .click();
    h.run();
    assert!(h.state().studio.listen_enhanced);
    log.lock().unwrap().clear();
    h.state_mut().studio_act(StudioAction::Enhance(
        studio::versions::EnhanceAction::SetStrength(0.3),
    ));
    h.run();
    h.state_mut()
        .studio_act(StudioAction::ListenEnhancedStrength(0.35));
    h.run();
    let sent = log.lock().unwrap().clone();
    assert!(
        !writes(&sent),
        "nothing is written while listening: {sent:?}"
    );
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s)
                if matches!(s.job, nv_ipc::ProcessingJobSpec::ListenEnhanced { .. })
        )),
        "the audition follows the strength: {sent:?}"
    );
    // The slider, by keyboard, does the same.
    log.lock().unwrap().clear();
    let slider = h.get_by_label("Enhance strength");
    slider.scroll_to_me();
    h.run();
    h.get_by_label("Enhance strength").focus();
    h.run();
    h.key_press(Key::ArrowRight);
    h.run();
    assert!(
        !writes(&log.lock().unwrap()),
        "the slider writes nothing either"
    );
    // Keep enhanced version saves it.
    log.lock().unwrap().clear();
    let keep = h.get_by_role_and_label(Role::Button, "Keep enhanced version");
    keep.scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::Button, "Keep enhanced version")
        .click();
    h.run();
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s)
                if matches!(s.job, nv_ipc::ProcessingJobSpec::Enhance { preview: None, .. })
        )),
        "Keep saves what you chose"
    );
}

#[test]
fn listen_enhanced_syncs_timeline_and_drawer_updates_strength_warns_and_keeps_version() {
    use egui::accesskit::Toggled;
    let fake = FakeSystem::new();
    let (mut h, log, _hold) = logged_drawer(&fake, vec2(1280.0, 900.0));

    // Timeline bar button and Clean up drawer checkbox start Off and stay in sync.
    let tl_btn = h.get_by_role_and_label(Role::Button, "Listen enhanced");
    assert_eq!(tl_btn.accesskit_node().toggled(), Some(Toggled::False));
    let drawer_cb = h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing");
    assert_eq!(drawer_cb.accesskit_node().toggled(), Some(Toggled::False));

    // Click timeline toggle -> turns Listen enhanced On in both timeline and Clean up drawer.
    tl_btn.click();
    h.run();
    assert!(h.state().studio.listen_enhanced);
    assert_eq!(
        h.get_by_role_and_label(Role::Button, "Listen enhanced")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );
    assert_eq!(
        h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
            .accesskit_node()
            .toggled(),
        Some(Toggled::True)
    );

    // Every visible AccessKit (Role, label) remains globally unique and free of "AI".
    let mut seen = BTreeSet::new();
    for node in h.query_all_by_label_contains("") {
        if let Some(label) = node.accesskit_node().label() {
            let role = node.accesskit_node().role();
            if !label.is_empty() {
                assert!(
                    seen.insert((role, label.to_owned())),
                    "duplicate AccessKit ({role:?}, {label:?})"
                );
            }
            let has_ai = label
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case("ai"));
            assert!(!has_ai, "forbidden AI wording in label: {label:?}");
        }
    }

    // Clicking "Keep enhanced version" starts a standard non-destructive Enhance job.
    log.lock().unwrap().clear();
    let keep = h.get_by_role_and_label(Role::Button, "Keep enhanced version");
    keep.scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::Button, "Keep enhanced version")
        .click();
    h.run();
    let sent = log.lock().unwrap().clone();
    assert!(
        sent.iter().any(|r| matches!(
            r,
            Request::ProcessingStart(s)
                if matches!(s.job, nv_ipc::ProcessingJobSpec::Enhance { preview: None, .. })
        )),
        "expected standard Enhance job from Keep enhanced version, got {sent:?}"
    );

    // Lag warning from playback state surfaces in both UI locations without idle repaints.
    let take_dir = take(&h).summary.path.clone();
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(nv_ipc::PlaybackState {
                state: nv_ipc::PlaybackStatus::Playing,
                dir: Some(take_dir),
                frame: 48_000,
                total_frames: 960_000,
                rate: 48_000,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: vec![nv_ipc::worker::LISTEN_LAG_WARNING.into()],
            }),
        },
        0.0,
    );
    h.run();
    assert!(shows(&h, "playing original"));

    // Turning Listen enhanced Off via drawer checkbox clears it everywhere;
    // stopping playback returns to zero idle repaints (Duration::MAX).
    h.get_by_role_and_label(Role::CheckBox, "Listen enhanced while playing")
        .click();
    h.state_mut().studio.on_event(
        Event::PlaybackState {
            state: Box::new(nv_ipc::PlaybackState {
                state: nv_ipc::PlaybackStatus::Stopped,
                dir: None,
                frame: 0,
                total_frames: 960_000,
                rate: 48_000,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }),
        },
        0.0,
    );
    h.run();
    assert!(!h.state().studio.listen_enhanced);
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
}
