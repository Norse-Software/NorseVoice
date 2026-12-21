//! Headless tests of "Apply voice effect…" (VX7, egui_kittest, the demo backend): the button in
//! Clean up opens the dialog with the service's effects; Apply is off until one is chosen;
//! amount, tracks and voice settings go into the request; Preview plays and goes off again;
//! progress has Cancel; the finished dialog says what was made, switches between Original and
//! Voice effect, and closes with Close; a refusal is said in the dialog; nothing is drawn when
//! idle (D17.13).

use super::ui_tests::pick;
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{
    Event, ProcessingJobEvent, ProcessingJobResponse, ProcessingJobSpec, ProcessingJobStatus,
    ProcessingKind, ProcessingState, Request, StudioCaller, VoiceFxApply,
};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type H = Harness<'static, NorseVoiceApp>;
type Log = Arc<Mutex<Vec<Request>>>;

/// The demo, writing down the requests. `mode` 1 leaves the job running, 2 refuses it.
struct Logged {
    inner: DemoBackend,
    log: Log,
    mode: Arc<AtomicU8>,
}

fn held(a: &VoiceFxApply, state: ProcessingState) -> ProcessingJobStatus {
    ProcessingJobStatus {
        id: "fx-1".into(),
        kind: ProcessingKind::VoiceFx,
        take: a.take.clone(),
        tracks: vec!["TX1.wav".into(), "Mix.wav".into()],
        model: "voice-fx".into(),
        by: StudioCaller::User,
        state,
        progress: 0.4,
        done_s: 4.0,
        total_s: 10.0,
        eta_s: None,
        backend: None,
        device: None,
        preview: a.preview.is_some(),
        strength: None,
        outputs: Vec::new(),
        version: None,
        versions: None,
        lufs_pair: None,
        error: None,
        note: None,
    }
}

impl Backend for Logged {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn experimental(&self) -> nv_ipc::Experimental {
        self.inner.experimental()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
        if let Request::ProcessingStart(s) = &req
            && let ProcessingJobSpec::VoiceFx(a) = &s.job
        {
            match self.mode.load(Ordering::Relaxed) {
                1 => {
                    return Ok(Response::ProcessingJob(ProcessingJobResponse {
                        job: held(a, ProcessingState::Running),
                    }));
                }
                2 => return Err(BackendError::Refused("The track file is missing.".into())),
                _ => {}
            }
        }
        if self.mode.load(Ordering::Relaxed) == 1 && matches!(req, Request::ProcessingCancel(_)) {
            let a = VoiceFxApply::default();
            return Ok(Response::ProcessingJob(ProcessingJobResponse {
                job: held(&a, ProcessingState::Cancelled),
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

fn window(fake: &FakeSystem, size: egui::Vec2, wgpu: bool) -> (H, Log, Arc<AtomicU8>) {
    let guard = GuardBuilder::new("nv-app-apply-fx-test")
        .testkit(fake)
        .start_detached();
    let (log, mode): (Log, Arc<AtomicU8>) = Default::default();
    let (l, m) = (log.clone(), mode.clone());
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let backend = Logged {
            inner: DemoBackend::with_guard(guard, DemoSetup::default()).with_voice_fx(),
            log: l,
            mode: m,
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h.run();
    pick(&mut h, Role::Button, "Clean up");
    h.run();
    (h, log, mode)
}

fn press(h: &mut H, name: &str) {
    let n = h.get_by_role_and_label(Role::Button, name);
    n.scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::Button, name).click();
    h.run();
}

fn open(h: &mut H) {
    press(h, "Apply voice effect\u{2026}");
    h.get_by_role_and_label(Role::Group, "Apply voice effect");
}

fn effect(h: &mut H, name: &str) {
    h.get_by_role_and_label(Role::RadioButton, name).click();
    h.run();
}

fn is_open(h: &H) -> bool {
    h.query_by_role_and_label(Role::Group, "Apply voice effect")
        .is_some()
}

fn shows(h: &H, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

fn sent(log: &Log) -> Vec<VoiceFxApply> {
    log.lock()
        .unwrap()
        .iter()
        .filter_map(|r| match r {
            Request::ProcessingStart(s) => match &s.job {
                ProcessingJobSpec::VoiceFx(a) => Some(a.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn choose_apply_and_close_with_a_clear_end() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = window(&fake, vec2(1280.0, 900.0), false);
    open(&mut h);
    assert!(log.lock().unwrap().contains(&Request::VoiceFxList));
    let off = |h: &H| {
        h.get_by_role_and_label(Role::Button, "Apply")
            .accesskit_node()
            .is_disabled()
    };
    assert!(off(&h), "no effect is chosen yet");
    // Every effect of the service, by its name.
    for e in nv_dsp::VoiceEffect::READY {
        h.get_by_role_and_label(Role::RadioButton, e.name());
    }
    // One the person saved is there too, as on the Live tab, and Disguise is as honest.
    effect(&mut h, "Announcer");
    effect(&mut h, "Disguise");
    assert!(shows(&h, crate::live::fx::DISGUISE_NOTE));
    effect(&mut h, "Robot");
    // The Live tab's slider, not another one.
    h.get_by_role_and_label(Role::Slider, "Tone of the voice effect");
    assert!(!off(&h));
    h.state_mut().studio.apply_fx.amount = 70.0;
    // Without a track there is nothing to do.
    let tick = |h: &mut H, name: &str| {
        h.get_by_role_and_label(Role::CheckBox, name).click();
        h.run();
    };
    tick(&mut h, "PodMic USB");
    tick(&mut h, "TX1");
    assert!(off(&h));
    tick(&mut h, "TX1");
    tick(&mut h, "Use my voice settings from the mixer");
    press(&mut h, "Apply");

    let jobs = sent(&log);
    assert_eq!(jobs.len(), 1);
    let j = &jobs[0];
    assert_eq!((j.effect.as_str(), j.amount), ("robot", Some(70.0)));
    assert_eq!(j.tracks, ["TX1.wav"]);
    assert!(j.select && !j.voice_settings && j.preview.is_none());

    assert!(shows(&h, "Done. Robot is applied to TX1 and the mix."));
    assert!(shows(&h, "Your recording is unchanged."));
    let top = h.get_by_label_contains("Done. Robot").rect().top();
    let bottom = h
        .get_by_role_and_label(Role::Button, "Close voice effect")
        .rect()
        .bottom();
    assert!(
        bottom - top < 220.0,
        "as tall as what it says: {top} to {bottom}"
    );
    // Back to the original, and to the effect again.
    let selected = |h: &H| {
        let s = &h.state().studio;
        s.enhance.selected_for(s.shown_take(), "Mix.wav").to_owned()
    };
    assert_eq!(selected(&h), "voice-fx");
    effect(&mut h, "Use the original");
    assert_eq!(selected(&h), "original");
    assert!(shows(&h, "use the original"));
    effect(&mut h, "Use the voice effect");
    assert_eq!(selected(&h), "voice-fx");
    press(&mut h, "Close voice effect");
    assert!(!is_open(&h));
    // The per-track switch in Clean up has the version too.
    h.get_by_role_and_label(Role::RadioButton, "TX1: Voice effect");
    // Opened again it starts over, with nothing drawn while idle.
    open(&mut h);
    assert!(!shows(&h, "Done."));
    h.run();
    assert!(!h.ctx.has_requested_repaint());
}

#[test]
fn preview_plays_and_goes_off_when_the_dialog_closes() {
    let fake = FakeSystem::new();
    let (mut h, log, mode) = window(&fake, vec2(1280.0, 900.0), false);
    open(&mut h);
    effect(&mut h, "Deeper");
    press(&mut h, "Preview 10 s of the voice effect");
    let jobs = sent(&log);
    let p = jobs[0].preview.expect("a range");
    assert_eq!(p.to_frame - p.from_frame, 480_000);
    assert!(!jobs[0].select);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::StudioPlay { .. }))
    );
    assert!(is_open(&h) && !shows(&h, "Done."), "still choosing");
    log.lock().unwrap().clear();
    h.key_press(Key::Escape);
    h.run();
    assert!(!is_open(&h));
    assert!(log.lock().unwrap().iter().any(|r| matches!(
        r,
        Request::ProcessingStart(s) if matches!(
            s.job,
            ProcessingJobSpec::PreviewAudition { enhanced: false, .. }
        )
    )));
    assert!(
        h.state().studio.sheet.is_some(),
        "Esc closes the dialog, not Clean up under it"
    );

    // A preview that is still being made can be stopped.
    mode.store(1, Ordering::Relaxed);
    open(&mut h);
    press(&mut h, "Preview 10 s of the voice effect");
    log.lock().unwrap().clear();
    press(&mut h, "Cancel preview of the voice effect");
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::ProcessingCancel(c) if c.job == "fx-1"))
    );
    h.get_by_role_and_label(Role::Button, "Preview 10 s of the voice effect");
}

#[test]
fn progress_goes_on_in_the_background_and_can_be_cancelled() {
    let fake = FakeSystem::new();
    let (mut h, log, mode) = window(&fake, vec2(1280.0, 900.0), false);
    mode.store(1, Ordering::Relaxed);
    open(&mut h);
    effect(&mut h, "Cave");
    press(&mut h, "Apply");
    let bar = h.get_by_role_and_label(Role::ProgressIndicator, "Applying the voice effect\u{2026}");
    assert_eq!(bar.accesskit_node().value().as_deref(), Some("40%"));
    // Closed, the job goes on; the section shows it and opens the progress again.
    press(&mut h, "Close voice effect");
    assert!(!is_open(&h));
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::ProcessingCancel(_)))
    );
    press(&mut h, "Show progress\u{2026}");
    assert!(is_open(&h));
    press(&mut h, "Cancel voice effect");
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::ProcessingCancel(c) if c.job == "fx-1"))
    );
    // Back at the choices, with the effect still chosen.
    h.get_by_role_and_label(Role::Button, "Apply");

    // A job that fails says why.
    press(&mut h, "Apply");
    let take = h.state().studio.shown_take().unwrap().to_owned();
    let mut job = held(
        &VoiceFxApply {
            take,
            ..VoiceFxApply::default()
        },
        ProcessingState::Failed,
    );
    job.error = Some("The disk is full.".into());
    h.state_mut().studio.on_event(
        Event::ProcessingFailed(ProcessingJobEvent { job: Box::new(job) }),
        0.0,
    );
    h.run();
    assert!(shows(&h, "The disk is full."));
}

#[test]
fn a_refusal_is_said_in_the_dialog() {
    let fake = FakeSystem::new();
    let (mut h, _, mode) = window(&fake, vec2(1280.0, 900.0), false);
    mode.store(2, Ordering::Relaxed);
    open(&mut h);
    effect(&mut h, "Robot");
    press(&mut h, "Apply");
    assert!(shows(&h, "The track file is missing."));
    assert!(h.state().problem.is_none(), "not said twice");
    assert!(h.state().studio.apply_fx.job.is_none());
}

/// The demo has one list of effects: a saved one can be applied too.
#[test]
fn a_saved_effect_is_applied_under_its_own_name() {
    let fake = FakeSystem::new();
    let (mut h, log, _) = window(&fake, vec2(1280.0, 900.0), false);
    open(&mut h);
    effect(&mut h, "Announcer");
    press(&mut h, "Apply");
    assert_eq!(sent(&log)[0].effect, "announcer");
    assert_eq!(sent(&log)[0].amount, None, "it has no slider");
    assert!(shows(&h, "Done. Announcer is applied to"));
}

/// In the smallest window Preview and Apply are in view without scrolling.
#[test]
fn preview_and_apply_are_always_in_view() {
    let fake = FakeSystem::new();
    let (mut h, _, _) = window(&fake, vec2(640.0, 440.0), false);
    open(&mut h);
    for name in ["Preview 10 s of the voice effect", "Apply"] {
        let r = h.get_by_role_and_label(Role::Button, name).rect();
        assert!(r.bottom() < 440.0, "{name}: {r:?}");
    }
}

/// PNGs of the dialog's states with `NV_SNAPSHOT_DIR` set (rendered off screen).
#[test]
fn snapshots_of_apply_voice_effect_when_asked() {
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
        let (mut h, _, mode) = window(&fake, size, true);
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut H, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        h.get_by_role_and_label(Role::Button, "Apply voice effect\u{2026}")
            .scroll_to_me();
        h.run();
        save(&mut h, "1-section");
        open(&mut h);
        save(&mut h, "2-open");
        effect(&mut h, "Robot");
        save(&mut h, "3-robot");
        mode.store(2, Ordering::Relaxed);
        press(&mut h, "Apply");
        save(&mut h, "4-refused");
        mode.store(1, Ordering::Relaxed);
        press(&mut h, "Apply");
        save(&mut h, "5-progress");
        press(&mut h, "Cancel voice effect");
        mode.store(0, Ordering::Relaxed);
        press(&mut h, "Apply");
        save(&mut h, "6-done");
        press(&mut h, "Close voice effect");
        h.get_by_role_and_label(Role::RadioButton, "Mix: Voice effect")
            .scroll_to_me();
        h.run();
        save(&mut h, "7-versions");
    }
}
