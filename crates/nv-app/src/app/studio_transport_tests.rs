//! Headless tests of the studio's transport (egui_kittest, the demo backend): Record, Pause as a
//! toggled button (D17.20), Stop and the last take's length, the three ways on from a pause,
//! "Continue this take", requests from the assistant with Allow and Decline (D17.10, D17.29),
//! automatic pause with its reason, keyboard-only use, and no repaints while nothing is recorded.

use super::ui_tests::{pick, window};
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::look_pro;
use egui::accesskit::Toggled;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{AutoPauseNote, PauseOrigin, StudioCaller, StudioTransportState as T};
use std::time::Duration;

/// The window on the studio tab at `size`.
fn studio(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h
}

fn state(h: &Harness<'_, NorseVoiceApp>) -> T {
    h.state().studio.status.state
}

fn has(h: &Harness<'_, NorseVoiceApp>, label: &str) -> bool {
    h.query_all_by_label(label).next().is_some()
}

/// True when some text node contains `part`.
fn shows(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

fn disabled(h: &Harness<'_, NorseVoiceApp>, name: &str) -> bool {
    h.get_by_role_and_label(Role::Button, name)
        .accesskit_node()
        .is_disabled()
}

fn toggled(h: &Harness<'_, NorseVoiceApp>, name: &str) -> Option<Toggled> {
    h.get_by_role_and_label(Role::Button, name)
        .accesskit_node()
        .toggled()
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// Asks the demo service directly, as the assistant (MCP) would.
fn as_assistant(h: &mut Harness<'_, NorseVoiceApp>, req: Request) {
    h.state_mut().backend.call(req).expect("the demo answers");
    h.run();
}

fn ask_to_start(h: &mut Harness<'_, NorseVoiceApp>) {
    as_assistant(
        h,
        Request::StudioRequestStart {
            name: Some("Episode 14".into()),
            sources: Vec::new(),
            count_in_secs: None,
        },
    );
}

#[test]
fn record_pause_resume_and_stop_with_named_buttons() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = studio(&fake, size);
        assert_eq!(state(&h), T::Stopped, "{size:?}: the demo's last take");
        assert!(!disabled(&h, "Record"));
        // No take open: the recording pause is not shown, so Play's Pause is the only one (F5).
        assert!(
            !has(&h, "Pause recording"),
            "{size:?}: nothing to pause yet"
        );
        assert!(disabled(&h, "Stop recording"));
        assert!(disabled(&h, "Add marker") && disabled(&h, "Mark mistake"));

        pick(&mut h, Role::Button, "Record");
        assert_eq!(state(&h), T::Recording, "{size:?}");
        // Record is not a switch: it cannot be pressed again while a take is open.
        assert!(disabled(&h, "Recording"), "{size:?}");
        assert!(!has(&h, "Record"));
        // Play/Pause is hidden while recording.
        assert!(
            !has(&h, "Play take") && !has(&h, "Pause playback"),
            "{size:?}"
        );
        // Pause is a toggled button named for what it does (research 05, S3).
        assert_eq!(toggled(&h, "Pause recording"), Some(Toggled::False));
        assert!(!disabled(&h, "Add marker"));

        pick(&mut h, Role::Button, "Pause recording");
        assert_eq!(state(&h), T::Paused, "{size:?}");
        assert!(
            !has(&h, "Play take") && !has(&h, "Pause playback"),
            "{size:?}"
        );
        assert_eq!(toggled(&h, "Resume recording"), Some(Toggled::True));
        assert!(
            disabled(&h, "Record"),
            "{size:?}: paused is still a live take"
        );
        h.get_by_role_and_label(Role::Group, "Paused");
        assert!(shows(&h, "Paused by you"));
        assert!(shows(&h, "PAUSED"), "colour is never the only sign");
        for way in ["Resume here", "Resume with pre-roll"] {
            assert!(!disabled(&h, way), "{size:?}: {way}");
        }

        pick(&mut h, Role::Button, "Resume recording");
        assert_eq!(state(&h), T::Recording);
        assert!(!has(&h, "Paused"), "the paused row is gone");

        pick(&mut h, Role::Button, "Stop recording");
        assert_eq!(state(&h), T::Stopped);
        assert!(!has(&h, "Pause recording"), "{size:?}: gone again");
        // At rest the time field shows the playhead, with the take's length quietly after it
        // in a window wide enough (night decision 15).
        let (at, len) =
            crate::studio::timeline::playhead_and_length(&h.state().studio, 0.0).expect("a take");
        let clock = look_pro::clock(at);
        assert!(has(&h, &clock), "{size:?}: {clock}");
        if size.x >= 1000.0 {
            let len = format!("/ {}", look_pro::duration(len));
            assert!(has(&h, &len), "{size:?}: {len}");
        }
        assert!(!disabled(&h, "Record"));
    }
}

#[test]
fn after_stop_the_playhead_and_the_length_show_and_the_take_can_be_continued() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    let last = h
        .state()
        .studio
        .status
        .take_id
        .clone()
        .expect("a last take");
    // The playhead at 12:14.5, and the length after it (night decision 15).
    h.state_mut().studio.timeline.playhead = 734 * 48_000 + 24_000;
    h.run();
    let (at, len) =
        crate::studio::timeline::playhead_and_length(&h.state().studio, 0.0).expect("a take");
    assert!(len > 0.0);
    assert!(has(&h, &look_pro::clock(at)), "{}", look_pro::clock(at));
    assert!(has(&h, &format!("/ {}", look_pro::duration(len))));
    pick(&mut h, Role::Button, "Continue this take");
    assert_eq!(state(&h), T::Recording);
    assert_eq!(
        h.state().studio.status.take_id.as_deref(),
        Some(last.as_str()),
        "the same take goes on"
    );
}

#[test]
fn pick_up_goes_back_to_the_last_marker() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Record");
    pick(&mut h, Role::Button, "Pause recording");
    assert!(
        disabled(&h, "Pick up from last marker"),
        "nothing to go back to yet"
    );
    pick(&mut h, Role::Button, "Resume here");
    std::thread::sleep(Duration::from_millis(30));
    pick(&mut h, Role::Button, "Add marker");
    std::thread::sleep(Duration::from_millis(30));
    pick(&mut h, Role::Button, "Pause recording");
    let (frame, from) = h.state().studio.pick_up_point().expect("the marker");
    assert_eq!(from, "last marker");
    assert!(frame > 0);
    pick(&mut h, Role::Button, "Pick up from last marker");
    assert_eq!(state(&h), T::Recording);
}

#[test]
fn a_request_from_the_assistant_to_record_is_a_row_with_allow_and_decline() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    ask_to_start(&mut h);
    assert_eq!(state(&h), T::Stopped, "nothing starts by itself (D17.10)");
    h.get_by_role_and_label(Role::Group, "Request to record");
    assert!(shows(&h, "The assistant asks to start recording"));
    assert!(
        shows(&h, "Waits until"),
        "the time it waits, without a timer"
    );
    pick(&mut h, Role::Button, "Allow");
    assert_eq!(state(&h), T::Recording, "Allow sends ConfirmPending");
    assert!(h.state().studio.status.pending.is_empty());
    assert!(!has(&h, "Request to record"));
    assert_eq!(
        h.state().studio.status.take_name.as_deref(),
        Some("Episode 14")
    );

    // Decline: nothing is recorded.
    pick(&mut h, Role::Button, "Stop recording");
    ask_to_start(&mut h);
    pick(&mut h, Role::Button, "Decline");
    assert_eq!(state(&h), T::Stopped);
    assert!(h.state().studio.status.pending.is_empty());
}

#[test]
fn allow_pushes_confirm_pending_with_the_requests_id() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    ask_to_start(&mut h);
    let id = h.state().studio.status.pending[0].id.clone();
    // The tab alone, with the window's view and palette: what the panel asks for.
    let view = h.state().studio.clone();
    let pal = h.state().pal;
    let mut ready = false;
    let mut tab = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .build_ui_state(
            move |ui, (view, asked): &mut (StudioView, Vec<StudioAction>)| {
                // The app's fonts and icons first, as the window does at start.
                if !ready {
                    crate::icons::install(ui.ctx());
                    crate::look::apply(ui.ctx(), nv_look::Pack::Seidr);
                    ready = true;
                    ui.ctx().request_repaint();
                    return;
                }
                crate::studio::show(ui, view, &pal, asked);
            },
            (view, Vec::new()),
        );
    tab.run();
    assert!(
        !tab.state().1.iter().any(|a| matches!(
            a,
            StudioAction::ConfirmPending(_) | StudioAction::Record { .. }
        )),
        "nothing is asked for by drawing alone"
    );
    tab.get_by_role_and_label(Role::Button, "Allow").click();
    tab.run();
    assert!(
        tab.state().1.contains(&StudioAction::ConfirmPending(id)),
        "{:?}",
        tab.state().1
    );
}

#[test]
fn a_request_that_ran_out_here_shows_as_expired_and_can_be_dismissed() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    ask_to_start(&mut h);
    let id = h.state().studio.status.pending[0].id.clone();
    h.state_mut().studio.transport.pending_seen = vec![(id.clone(), -1000.0)];
    h.run();
    assert!(shows(&h, "The request to start recording expired."));
    assert!(!has(&h, "Allow"), "an expired request cannot be allowed");
    pick(&mut h, Role::Button, "Dismiss");
    assert!(!has(&h, "Request to record"));
    assert_eq!(h.state().studio.transport.pending_hidden, vec![id]);
}

#[test]
fn lost_sound_is_told_until_it_is_dismissed_and_again_when_more_is_lost() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    assert!(!has(&h, "Sound lost"));
    let lose = |h: &mut Harness<'_, NorseVoiceApp>, secs, state| {
        let mut status = h.state().studio.status.clone();
        status.state = state;
        status.take_id = Some("take-1".into());
        status.sound_lost_secs = secs;
        let event = Event::StudioTransportChanged {
            status: Box::new(status),
        };
        h.state_mut().studio.on_event(event, 0.0);
        h.run();
    };
    lose(&mut h, Some(1.2), T::Recording);
    assert!(shows(&h, "1.2 s of sound was lost"));
    // It is still there when the take is stopped.
    lose(&mut h, Some(1.2), T::Stopped);
    assert!(has(&h, "Sound lost"));
    pick(&mut h, Role::Button, "Dismiss lost sound");
    assert!(!has(&h, "Sound lost"));
    lose(&mut h, Some(1.2), T::Stopped);
    assert!(!has(&h, "Sound lost"), "dismissed is dismissed");
    lose(&mut h, Some(2.0), T::Recording);
    assert!(shows(&h, "2.0 s of sound was lost"));
}

#[test]
fn the_assistant_may_pause_but_resuming_asks_the_person() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Record");
    as_assistant(
        &mut h,
        Request::StudioPause {
            by: StudioCaller::Agent,
            reason: None,
        },
    );
    assert_eq!(state(&h), T::Paused);
    assert!(shows(&h, "Paused by the assistant"));
    assert!(shows(&h, "Only you can resume"));
    as_assistant(
        &mut h,
        Request::StudioRequestResume {
            mode: nv_ipc::ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
        },
    );
    assert_eq!(state(&h), T::Paused, "a request, not a resume");
    assert!(shows(&h, "The assistant asks to resume the recording"));
    // While a take is open the window draws anyway, so the time left counts down.
    assert!(shows(&h, "s left"));
    pick(&mut h, Role::Button, "Allow");
    assert_eq!(state(&h), T::Recording);
}

#[test]
fn automatic_pause_says_why_and_never_resumes_by_itself() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Record");
    pick(&mut h, Role::Button, "Pause recording");
    {
        let s = &mut h.state_mut().studio.status;
        s.paused_by = Some(PauseOrigin::Auto);
        s.auto_pause = Some(AutoPauseNote {
            reason: "transmitter_dropout".into(),
            message: "TX1 dropped out at 00:12:31. Press P to resume.".into(),
        });
    }
    for _ in 0..5 {
        h.step();
    }
    assert!(shows(&h, "Paused automatically"));
    assert!(shows(&h, "TX1 dropped out at 00:12:31"));
    assert_eq!(state(&h), T::Paused, "it stays paused");
    assert_eq!(toggled(&h, "Resume recording"), Some(Toggled::True));
}

#[test]
fn the_transport_works_with_the_keyboard_alone() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::Button, "Record").focus();
    h.run();
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(state(&h), T::Recording);
    h.get_by_role_and_label(Role::Button, "Pause recording")
        .focus();
    h.run();
    h.key_press(Key::Space);
    h.run();
    assert_eq!(state(&h), T::Paused);
    // Tab moves on from Resume to Stop.
    h.get_by_role_and_label(Role::Button, "Resume recording")
        .focus();
    h.run();
    h.key_press(Key::Tab);
    h.run();
    assert!(
        h.get_by_role_and_label(Role::Button, "Stop recording")
            .is_focused()
    );
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(state(&h), T::Stopped);
}

#[test]
fn nothing_is_drawn_on_a_timer_while_stopped_even_with_a_request_waiting() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Record");
    pick(&mut h, Role::Button, "Stop recording");
    ask_to_start(&mut h);
    h.get_by_role_and_label(Role::Group, "Request to record");
    if let Err(e) = h.try_run() {
        panic!("the stopped transport keeps asking for repaints: {e}");
    }
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
    assert!(!h.ctx.has_requested_repaint());
}

#[test]
fn a_request_that_expires_in_the_service_leaves_a_note() {
    let mut v = crate::studio::StudioView::default();
    let pending = nv_ipc::PendingConfirmation {
        id: "p1".into(),
        action: nv_ipc::PendingAction::StartRecording {
            name: None,
            sources: Vec::new(),
            count_in_secs: None,
        },
        requested_by: StudioCaller::Agent,
        client: "mcp".into(),
        summary: "The assistant asks to start recording a new take.".into(),
        created_at: "2026-12-13T11:10:00".into(),
        expires_in_secs: Some(60),
        state: nv_ipc::PendingState::Expired,
    };
    v.on_event(
        Event::StudioPendingResolved {
            pending: Box::new(pending),
        },
        0.0,
    );
    assert_eq!(
        v.transport.note.as_deref(),
        Some("The request to start recording expired.")
    );
    // The next state change clears it.
    let status = nv_ipc::StudioStatus {
        state: T::Recording,
        ..Default::default()
    };
    v.on_event(
        Event::StudioTransportChanged {
            status: Box::new(status),
        },
        0.0,
    );
    assert_eq!(v.transport.note, None);
}

#[test]
fn compact_mode_transport_uses_icon_only_with_names_and_tooltips_except_preroll_and_pickup() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(640.0, 440.0));

    // Stopped: Record, Stop, Play, Add marker, Mark mistake are square icon-only buttons that
    // keep their accessible names and tooltips. The recording pause shows only with a take open.
    assert!(!has(&h, "Pause recording"));
    for (label, tip_part) in [
        ("Record", "Record. Start a new take"),
        ("Stop recording", "Stop recording."),
        ("Play take", "Play take. Play from the playhead"),
        ("Add marker", "Add marker."),
        ("Mark mistake", "Mark mistake."),
    ] {
        let node = h.get_by_role_and_label(Role::Button, label);
        let rect = node.rect();
        assert!(
            rect.width() <= 30.0,
            "{label} should be icon-only in compact mode, got width {}",
            rect.width()
        );
        h.hover_at(rect.center());
        for _ in 0..8 {
            h.step();
        }
        assert!(
            shows(&h, tip_part),
            "{label} should expose tooltip containing {tip_part:?}"
        );
    }

    // Playing in compact mode: Pause playback and Stop playing keep icon-only size, names, and tooltips.
    pick(&mut h, Role::Button, "Play take");
    for (label, tip_part) in [
        ("Pause playback", "Pause playback. Pause playback"),
        ("Stop playing", "Stop playing. Stop playback"),
    ] {
        let node = h.get_by_role_and_label(Role::Button, label);
        let rect = node.rect();
        assert!(
            rect.width() <= 30.0,
            "{label} should be icon-only in compact mode, got width {}",
            rect.width()
        );
        h.hover_at(rect.center());
        for _ in 0..8 {
            h.step();
        }
        assert!(
            shows(&h, tip_part),
            "{label} should expose tooltip containing {tip_part:?}"
        );
    }
    pick(&mut h, Role::Button, "Stop playing");
    assert!(!h.state().studio.is_playing());

    // Recording + marker -> Paused: Pre-roll and Pick up keep their text labels in compact mode.
    pick(&mut h, Role::Button, "Record");
    let rec_rect = h.get_by_role_and_label(Role::Button, "Recording").rect();
    assert!(
        rec_rect.width() <= 30.0,
        "Recording should stay icon-only in compact mode, got {}",
        rec_rect.width()
    );
    std::thread::sleep(Duration::from_millis(20));
    pick(&mut h, Role::Button, "Add marker");
    std::thread::sleep(Duration::from_millis(20));
    pick(&mut h, Role::Button, "Pause recording");

    let resume_btn = h.get_by_role_and_label(Role::Button, "Resume recording");
    assert!(resume_btn.rect().width() <= 30.0);

    for (label, min_w) in [
        ("Resume here", 80.0),
        ("Resume with pre-roll", 64.0),
        ("Pick up from last marker", 64.0),
    ] {
        let rect = h.get_by_role_and_label(Role::Button, label).rect();
        assert!(
            rect.width() >= min_w,
            "{label} must keep its text label in compact mode, got width {}",
            rect.width()
        );
    }

    // Pre-roll and Pick up work in compact mode.
    pick(&mut h, Role::Button, "Resume with pre-roll");
    assert_eq!(state(&h), T::Recording);
    pick(&mut h, Role::Button, "Pause recording");
    pick(&mut h, Role::Button, "Pick up from last marker");
    assert_eq!(state(&h), T::Recording);
    pick(&mut h, Role::Button, "Stop recording");
    assert_eq!(state(&h), T::Stopped);
}

#[test]
fn snapshots_of_the_transport_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        // Idle / Stopped (clean, with Play button visible).
        save(&mut h, "transport-idle");
        // Playing.
        h.state_mut().studio.timeline.playhead = 48_000 * 10;
        pick(&mut h, Role::Button, "Play take");
        save(&mut h, "transport-playing");
        pick(&mut h, Role::Button, "Stop playing");
        // Stopped, with a request from the assistant waiting.
        ask_to_start(&mut h);
        save(&mut h, "transport-stopped-request");
        pick(&mut h, Role::Button, "Decline");
        // The count-in, and the question when someone spoke in it.
        {
            let now = h.ctx.input(|i| i.time);
            let v = &mut h.state_mut().studio;
            v.status.state = T::CountIn;
            v.status.count_in_left_secs = Some(2.9);
            v.status_at = now;
        }
        h.step();
        save(&mut h, "transport-count-in");
        {
            let v = &mut h.state_mut().studio;
            v.status.state = T::Stopped;
            let take = v.take.as_mut().unwrap();
            v.transport.recorded.push(take.summary.id.clone());
            let cut = take.edits.cuts[0].clone();
            take.early_speech = Some(nv_ipc::StudioEarlySpeech {
                cut_id: cut.id,
                from: cut.from,
                to: cut.to,
                speech_from: cut.from,
                track: "PodMic USB".into(),
            });
        }
        h.run();
        save(&mut h, "transport-early-start");
        h.state_mut().studio.take.as_mut().unwrap().early_speech = None;
        // Recording.
        pick(&mut h, Role::Button, "Record");
        save(&mut h, "transport-recording");
        // The pill in the header on another tab (F4), then back.
        pick(&mut h, Role::Tab, "Device");
        save(&mut h, "header-rec-pill");
        pick(&mut h, Role::Tab, "Recording studio");
        // Paused automatically, and the assistant asks to resume.
        pick(&mut h, Role::Button, "Pause recording");
        {
            let s = &mut h.state_mut().studio.status;
            s.paused_by = Some(PauseOrigin::Auto);
            s.paused_secs = Some(42);
            s.auto_pause = Some(AutoPauseNote {
                reason: "transmitter_dropout".into(),
                message: "TX1 dropped out at 00:12:31. Press P to resume.".into(),
            });
        }
        as_assistant(
            &mut h,
            Request::StudioRequestResume {
                mode: nv_ipc::ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
            },
        );
        save(&mut h, "transport-paused-auto-request");
    }
}

type RequestLog = std::sync::Arc<std::sync::Mutex<Vec<Request>>>;

struct LoggedDemo {
    inner: DemoBackend,
    log: RequestLog,
}

impl Backend for LoggedDemo {
    fn mode(&self) -> crate::backend::Mode {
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
    fn meters(&mut self, stream: Option<crate::backend::MeterStream>) {
        self.inner.meters(stream);
    }
    fn meter_tick(&self) -> Option<Duration> {
        self.inner.meter_tick()
    }
}

fn studio_logged(
    fake: &FakeSystem,
    size: egui::Vec2,
) -> (Harness<'static, NorseVoiceApp>, RequestLog) {
    let guard = GuardBuilder::new("nv-app-transport-log")
        .testkit(fake)
        .start_detached();
    let log: RequestLog = std::sync::Arc::default();
    let l = log.clone();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let inner = DemoBackend::with_guard(guard, DemoSetup::default());
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(LoggedDemo { inner, log: l }), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    log.lock().unwrap().clear();
    (h, log)
}

fn take_reqs(log: &RequestLog) -> Vec<Request> {
    std::mem::take(&mut *log.lock().unwrap())
}

fn frames(secs: f64) -> u64 {
    (secs * 48_000.0).round() as u64
}

#[test]
fn play_button_is_visible_when_idle_or_stopped_and_hidden_in_count_in_recording_and_paused() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    assert_eq!(state(&h), T::Stopped);
    assert!(!disabled(&h, "Play take"));

    // Idle state also shows Play take.
    h.state_mut().studio.status.state = T::Idle;
    h.run();
    assert!(!disabled(&h, "Play take"));
    h.state_mut().studio.status.state = T::Stopped;
    h.run();

    // CountIn hides Play/Pause.
    h.state_mut().studio.status.state = T::CountIn;
    h.run();
    assert_eq!(state(&h), T::CountIn);
    assert!(!has(&h, "Play take") && !has(&h, "Pause playback"));
    h.state_mut().studio.status.state = T::Stopped;
    h.run();
    assert!(!disabled(&h, "Play take"));

    // Recording & Paused hide Play/Pause.
    pick(&mut h, Role::Button, "Record");
    assert_eq!(state(&h), T::Recording);
    assert!(!has(&h, "Play take") && !has(&h, "Pause playback"));

    pick(&mut h, Role::Button, "Pause recording");
    assert_eq!(state(&h), T::Paused);
    assert!(!has(&h, "Play take") && !has(&h, "Pause playback"));

    pick(&mut h, Role::Button, "Stop recording");
    assert_eq!(state(&h), T::Stopped);
    assert!(!disabled(&h, "Play take"));
}

#[test]
fn play_pause_resume_and_stop_returns_playhead_to_playback_start() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1280.0, 720.0));
    h.state_mut().studio.timeline.playhead = frames(10.0);
    h.run();
    take_reqs(&log);

    // Play starts from the current playhead.
    pick(&mut h, Role::Button, "Play take");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioPlay { from_frame: Some(f), to_frame: None, .. } if *f == frames(10.0)
    )));
    assert!(h.state().studio.is_playing());
    h.get_by_role_and_label(Role::Button, "Pause playback");
    assert!(!disabled(&h, "Stop playing"));

    // Playhead advances during playback.
    h.run_steps(8);
    let advanced = h.state().studio.timeline.playhead;
    assert!(
        advanced > frames(10.0),
        "playhead should advance: {advanced}"
    );

    // Pause stops audio, keeps playhead at the pause position, and asks for zero idle repaints.
    pick(&mut h, Role::Button, "Pause playback");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(r, Request::StudioPlayStop)));
    assert!(!h.state().studio.is_playing());
    assert!(h.state().studio.is_playback_paused());
    let paused_at = h.state().studio.timeline.playhead;
    assert!(paused_at >= advanced, "paused playhead must not jump back");
    assert!(!disabled(&h, "Play take"));
    assert!(!disabled(&h, "Stop playing"));
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
    assert!(!h.ctx.has_requested_repaint());

    // Play again resumes from where it paused.
    pick(&mut h, Role::Button, "Play take");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioPlay { from_frame: Some(f), to_frame: None, .. } if *f == paused_at
    )));
    assert!(h.state().studio.is_playing());
    h.run_steps(6);
    assert!(h.state().studio.timeline.playhead > paused_at);

    // Stop stops playback and returns the playhead to where playback started.
    pick(&mut h, Role::Button, "Stop playing");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(r, Request::StudioPlayStop)));
    assert!(!h.state().studio.is_playing());
    assert!(!h.state().studio.is_playback_paused());
    assert_eq!(h.state().studio.timeline.playhead, frames(10.0));
    assert!(disabled(&h, "Stop recording"));
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX);
}

#[test]
fn play_plays_selection_when_present_and_stop_returns_to_selection_start() {
    let fake = FakeSystem::new();
    let (mut h, log) = studio_logged(&fake, vec2(1280.0, 720.0));
    // Playhead at 5s, selection at 40..45s raw (after the 5.5s cut at 24..29.5s -> 34.5..39.5s edited).
    h.state_mut().studio.timeline.playhead = frames(5.0);
    h.state_mut().studio.selection = Some(crate::studio::state::Selection {
        from: frames(40.0),
        to: frames(45.0),
        track: None,
        anchor: frames(40.0),
    });
    h.run();
    take_reqs(&log);

    pick(&mut h, Role::Button, "Play take");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioPlay { from_frame: Some(a), to_frame: Some(b), .. }
            if *a == frames(34.5) && *b == frames(39.5)
    )));
    assert!(h.state().studio.is_playing());
    h.run_steps(6);

    // Pause, then resume still keeps the selection end boundary.
    pick(&mut h, Role::Button, "Pause playback");
    let paused_raw = h.state().studio.timeline.playhead;
    assert!(paused_raw > frames(40.0) && paused_raw < frames(45.0));
    take_reqs(&log);
    pick(&mut h, Role::Button, "Play take");
    let reqs = take_reqs(&log);
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioPlay { from_frame: Some(a), to_frame: Some(b), .. }
            if *a > frames(34.5) && *b == frames(39.5)
    )));

    // Pause and Stop from paused state also returns playhead to selection start without extra IPC.
    pick(&mut h, Role::Button, "Pause playback");
    take_reqs(&log);
    pick(&mut h, Role::Button, "Stop playing");
    assert!(take_reqs(&log).is_empty());
    assert_eq!(h.state().studio.timeline.playhead, frames(40.0));
    assert!(!h.state().studio.is_playback_paused());
}

#[test]
fn the_count_in_is_a_large_number_over_the_tracks() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = studio(&fake, size);
        for (since, shown) in [(0.0, 3), (1.5, 2), (2.5, 1), (4.0, 1)] {
            let now = h.ctx.input(|i| i.time);
            let v = &mut h.state_mut().studio;
            v.status.state = T::CountIn;
            v.status.count_in_left_secs = Some(2.9);
            v.status_at = now - since;
            h.step();
            let card = h.get_by_label(&format!("Starting in {shown}")).rect();
            assert!(card.height() >= 100.0, "{size:?}: {card:?}");
            // The transport says it once, in its time field: COUNT-IN and the number (F16).
            let transport = h.get_by_role_and_label(Role::Group, "Transport");
            assert!(transport.query_by_label("COUNT-IN").is_some(), "{size:?}");
            assert!(
                transport.query_by_label(&shown.to_string()).is_some(),
                "{size:?}: {shown} in the time field"
            );
            assert!(!shows(&h, "Starting in a moment"), "{size:?}");
            assert!(!has(&h, "Pause recording"), "no pause during the count-in");
        }
        h.state_mut().studio.status.state = T::Recording;
        h.step();
        assert!(!shows(&h, "Starting in"), "gone when the take runs");
    }
}

#[test]
fn an_early_start_is_asked_about_once_and_keep_restores_the_count_in() {
    let fake = FakeSystem::new();
    for keep in [true, false] {
        let mut h = studio(&fake, vec2(1280.0, 720.0));
        assert!(!shows(&h, "You started early"));
        let v = &mut h.state_mut().studio;
        let take = v.take.as_mut().unwrap();
        let cut = take.edits.cuts[0].clone();
        let id = take.summary.id.clone();
        take.early_speech = Some(nv_ipc::StudioEarlySpeech {
            cut_id: cut.id.clone(),
            from: cut.from,
            to: cut.to,
            speech_from: cut.from + 1000,
            track: "PodMic USB".into(),
        });
        h.run();
        assert!(
            !shows(&h, "You started early"),
            "an older take is not asked about"
        );
        h.state_mut().studio.transport.recorded.push(id);
        h.run();
        assert!(shows(&h, "You started early. Keep it?"));
        if keep {
            pick(&mut h, Role::Button, "Keep early start");
            h.run();
            let cuts = &h.state().studio.take.as_ref().unwrap().edits.cuts;
            assert!(cuts.iter().all(|c| c.id != cut.id), "the cut came back");
        } else {
            pick(&mut h, Role::Button, "Dismiss early start");
            h.run();
            let cuts = &h.state().studio.take.as_ref().unwrap().edits.cuts;
            assert!(cuts.iter().any(|c| c.id == cut.id), "still cut");
        }
        assert!(!shows(&h, "You started early"), "asked once");
    }
}

// ---------------------------------------------------------------------------------------------
// Honest controls (F32, F33)
// ---------------------------------------------------------------------------------------------

fn auto_pause(h: &Harness<'_, NorseVoiceApp>) -> nv_ipc::AutoPauseConfig {
    h.state().studio.status.auto_pause_config
}

fn open_auto_pause(h: &mut Harness<'_, NorseVoiceApp>) {
    pick(h, Role::Button, "Auto-pause rules");
    h.run();
}

#[test]
fn the_auto_pause_rules_are_in_the_transport_and_send_the_whole_set() {
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = studio(&fake, size);
        // The service's set: the script's end and a dropout are on, a long silence is off.
        let start = auto_pause(&h);
        assert!(start.script_end && start.tx_dropout && start.silence_secs.is_none());
        open_auto_pause(&mut h);
        for name in ["Long silence", "End of script", "TX dropout"] {
            h.get_by_role_and_label(Role::Switch, name);
        }
        h.get_by_label("Long silence seconds");
        assert_eq!(
            h.get_by_role_and_label(Role::Switch, "End of script")
                .accesskit_node()
                .toggled(),
            Some(Toggled::True),
            "{size:?}: shown as the service has it"
        );
        assert!(shows(&h, "before the computer sleeps is always on"));

        // Long silence on: 30 s to start with, and the other two as they were.
        pick(&mut h, Role::Switch, "Long silence");
        h.run();
        assert_eq!(
            auto_pause(&h),
            nv_ipc::AutoPauseConfig {
                silence_secs: Some(30),
                ..start
            },
            "{size:?}"
        );
        // End of script off, TX dropout off.
        pick(&mut h, Role::Switch, "End of script");
        h.run();
        pick(&mut h, Role::Switch, "TX dropout");
        h.run();
        let now = auto_pause(&h);
        assert_eq!(now.silence_secs, Some(30), "{size:?}");
        assert!(!now.script_end && !now.tx_dropout, "{size:?}");
        // And the long silence off again.
        pick(&mut h, Role::Switch, "Long silence");
        h.run();
        assert_eq!(auto_pause(&h).silence_secs, None, "{size:?}");
    }
}

#[test]
fn the_auto_pause_menu_shows_what_the_service_has_when_a_script_is_loaded() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    // The service switches "End of script" on when a script is loaded (D29).
    h.state_mut().studio.status.auto_pause_config = nv_ipc::AutoPauseConfig {
        tx_dropout: false,
        silence_secs: Some(45),
        script_end: true,
    };
    h.run();
    open_auto_pause(&mut h);
    let on = |h: &Harness<'_, NorseVoiceApp>, n: &str| {
        h.get_by_role_and_label(Role::Switch, n)
            .accesskit_node()
            .toggled()
    };
    assert_eq!(on(&h, "Long silence"), Some(Toggled::True));
    assert_eq!(on(&h, "End of script"), Some(Toggled::True));
    assert_eq!(on(&h, "TX dropout"), Some(Toggled::False));
}

#[test]
fn continue_this_take_is_offered_for_the_shown_take_after_a_restart() {
    let fake = FakeSystem::new();
    // Not in the compact window: there it is in the take menu (the tracks' heading).
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let mut h = studio(&fake, size);
        let id = h
            .state()
            .studio
            .shown_take()
            .expect("a shown take")
            .to_owned();
        // After a restart: nothing is open, nothing was stopped in this run.
        {
            let v = &mut h.state_mut().studio;
            v.status.state = T::Idle;
            v.status.take_id = None;
        }
        h.run();
        assert!(
            has(&h, "Continue this take"),
            "{size:?}: not only after Stop"
        );
        pick(&mut h, Role::Button, "Continue this take");
        assert_eq!(state(&h), T::Recording, "{size:?}: the service takes it");
        assert_eq!(
            h.state().studio.status.take_id.as_deref(),
            Some(id.as_str())
        );
        // Not while a take is open.
        assert!(!has(&h, "Continue this take"), "{size:?}");
    }
}

#[test]
fn the_timer_never_overlaps_continue_this_take() {
    let fake = FakeSystem::new();
    // 640 px is the compact window: the button is in the take menu there, so it is only
    // checked when it is shown.
    for size in [
        vec2(640.0, 440.0),
        vec2(900.0, 600.0),
        vec2(1000.0, 700.0),
        vec2(1100.0, 720.0),
        vec2(1280.0, 720.0),
        vec2(1500.0, 800.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio(&fake, size);
        {
            let v = &mut h.state_mut().studio;
            v.status.state = T::Idle;
            v.status.take_id = None;
        }
        h.state_mut().studio.timeline.playhead = 734 * 48_000 + 24_000;
        h.run();
        let (at, len) =
            crate::studio::timeline::playhead_and_length(&h.state().studio, 0.0).expect("a take");
        let timer = h.get_by_label(&look_pro::clock(at)).rect();
        let mut others = vec![(
            "Stop",
            h.get_by_role_and_label(Role::Button, "Stop recording"),
        )];
        others.push(("Record", h.get_by_role_and_label(Role::Button, "Record")));
        if let Some(cont) = h
            .query_all_by_role_and_label(Role::Button, "Continue this take")
            .next()
        {
            let r = cont.rect();
            assert!(
                !timer.intersects(r),
                "{size:?}: the timer {timer:?} overlaps Continue this take {r:?}"
            );
            if let Some(l) = h
                .query_all_by_label(&format!("/ {}", look_pro::duration(len)))
                .next()
            {
                assert!(
                    !l.rect().intersects(r),
                    "{size:?}: the length overlaps Continue this take"
                );
            }
            for (name, o) in &others {
                assert!(
                    !o.rect().intersects(r),
                    "{size:?}: {name} overlaps Continue this take"
                );
            }
            assert!(r.right() <= size.x, "{size:?}: the button is cut off");
        }
    }
}

#[test]
fn snapshots_of_the_transport_with_auto_pause_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(1280.0, 720.0),
        vec2(640.0, 440.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(out.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "transport");
        open_auto_pause(&mut h);
        save(&mut h, "transport-auto-pause");
    }
}
