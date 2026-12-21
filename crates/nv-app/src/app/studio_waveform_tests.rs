//! Headless tests of how the studio gets its waveform (ytelse.md F2, F3, F5, F8; egui_kittest
//! and the demo behind a service that answers late or not yet): the window draws on without
//! waiting, answers for a take no longer shown are dropped, nothing is asked or drawn at rest,
//! an overview still being built shows "Building overview…" until `StudioPeaksGrew` brings it,
//! and the view has a chunk ready on each side.

use super::ui_tests::pick;
use super::*;
use crate::backend::{MeterStream, WaveformAsk};
use crate::demo::{DemoBackend, DemoSetup};
use crate::studio::waveform;
use egui_kittest::Harness;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How late the slow service answers.
const LATE: Duration = Duration::from_millis(500);
/// Later still, so a slow test machine opens the next take before anything comes.
const LATER: Duration = Duration::from_millis(1500);

/// What the test can change and see of the service.
#[derive(Clone, Default)]
struct Knobs {
    /// Answers waiting to be taken, as the service's waveform thread leaves them.
    arrived: Arc<Mutex<Vec<Incoming>>>,
    /// The service is building the overviews: waveform answers have no bins.
    building: Arc<AtomicBool>,
    /// Waveform requests sent.
    asked: Arc<AtomicUsize>,
    /// The window, to wake.
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl Knobs {
    fn deliver(&self, inc: Incoming) {
        self.arrived.lock().unwrap().push(inc);
        if let Some(ctx) = self.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }
}

/// The demo, with waveform answers that come `delay` late on a thread of their own.
struct Late {
    inner: DemoBackend,
    delay: Duration,
    knobs: Knobs,
}

impl Backend for Late {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        let mut out = self.inner.take_incoming();
        out.append(&mut self.knobs.arrived.lock().unwrap());
        out
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }

    fn waveform(&mut self, ask: WaveformAsk) -> Option<Incoming> {
        self.knobs.asked.fetch_add(1, Ordering::SeqCst);
        let mut answer = self.inner.call(ask.request());
        if self.knobs.building.load(Ordering::SeqCst)
            && let Ok(Response::StudioWaveform {
                from_frame,
                to_frame,
                bins,
                ..
            }) = &mut answer
        {
            // As the service answers while it builds the overview again (decision 13).
            *to_frame = *from_frame;
            bins.clear();
        }
        let answered = Incoming::Waveform {
            ask,
            answer: Box::new(answer),
        };
        if self.delay.is_zero() {
            self.knobs.deliver(answered);
        } else {
            let (knobs, delay) = (self.knobs.clone(), self.delay);
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                knobs.deliver(answered);
            });
        }
        None
    }

    fn set_waker(&mut self, ctx: egui::Context) {
        *self.knobs.ctx.lock().unwrap() = Some(ctx);
    }
}

/// The window on the studio tab, behind a service whose waveform answers come `delay` late.
fn studio_late(
    fake: &FakeSystem,
    delay: Duration,
    knobs: &Knobs,
) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let k = knobs.clone();
    let mut h = Harness::builder()
        .with_size(vec2(1600.0, 900.0))
        .with_step_dt(1.0 / 30.0)
        .build_eframe(move |cc| {
            let backend = Late {
                inner: DemoBackend::with_guard(guard, DemoSetup::default()),
                delay,
                knobs: k,
            };
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    h
}

/// Steps until the window stops asking for frames (at most `limit` of them).
fn settle(h: &mut Harness<'_, NorseVoiceApp>, limit: usize) {
    for _ in 0..limit {
        h.step();
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
    panic!(
        "the window keeps asking to be drawn: {:?}",
        h.ctx.repaint_causes()
    );
}

/// Waits (in real time) until an answer has come and the window wants to show it, then shows it.
fn wait_for_answers(h: &mut Harness<'_, NorseVoiceApp>, knobs: &Knobs, delay: Duration) {
    let start = Instant::now();
    while knobs.arrived.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Let every late answer land.
    std::thread::sleep(delay + Duration::from_millis(300));
    assert!(h.ctx.has_requested_repaint(), "the answer woke the window");
    settle(h, 60);
}

fn drawn(h: &Harness<'_, NorseVoiceApp>) -> Vec<(String, usize, bool)> {
    h.state()
        .studio
        .timeline
        .drawn
        .iter()
        .map(|d| (d.track.clone(), d.vertices, d.building))
        .collect()
}

fn waves_drawn(h: &Harness<'_, NorseVoiceApp>) -> usize {
    h.state()
        .studio
        .timeline
        .drawn
        .iter()
        .filter(|d| d.vertices > 0)
        .count()
}

#[test]
fn the_window_draws_on_while_a_slow_service_reads_the_waveform() {
    let fake = FakeSystem::new();
    let knobs = Knobs::default();
    let mut h = studio_late(&fake, LATE, &knobs);
    let start = Instant::now();
    pick(&mut h, Role::Tab, "Recording studio");
    let took = start.elapsed();
    let asked = knobs.asked.load(Ordering::SeqCst);
    assert!(
        asked > 3,
        "the tracks and the overview were asked for: {asked}"
    );
    // Waiting for each would have taken `asked` × 500 ms.
    assert!(
        took < LATE * 2,
        "the frames did not wait for the service: {took:?} for {asked} requests"
    );
    if took < LATE {
        assert!(knobs.arrived.lock().unwrap().is_empty());
        assert_eq!(waves_drawn(&h), 0, "nothing came yet: {:?}", drawn(&h));
        assert!(!h.ctx.has_requested_repaint(), "no frames while it waits");
    }
    // The answers wake the window, and the waves show.
    wait_for_answers(&mut h, &knobs, LATE);
    let d = drawn(&h);
    assert!(waves_drawn(&h) == d.len() && !d.is_empty(), "{d:?}");
    assert!(d.iter().all(|(_, _, building)| !building), "{d:?}");
    // At rest: nothing asked, nothing drawn.
    let (sent, asked) = (
        h.state().studio.timeline.cache.sent,
        knobs.asked.load(Ordering::SeqCst),
    );
    for _ in 0..5 {
        h.step();
    }
    assert_eq!(h.state().studio.timeline.cache.sent, sent);
    assert_eq!(knobs.asked.load(Ordering::SeqCst), asked);
    assert!(!h.ctx.has_requested_repaint());
    let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert_eq!(delay, Duration::MAX, "no timer");
}

#[test]
fn answers_for_a_take_no_longer_shown_are_dropped() {
    let fake = FakeSystem::new();
    let knobs = Knobs::default();
    let mut h = studio_late(&fake, LATER, &knobs);
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h, 60);
    let first = h.state().studio.shown_take().unwrap().to_owned();
    let asked = knobs.asked.load(Ordering::SeqCst);
    assert!(asked > 0);
    // Another take, before the first one's answers come.
    let other = h
        .state()
        .studio
        .takes
        .iter()
        .find(|t| t.id != first && t.frames > 0)
        .map(|t| t.id.clone())
        .expect("the demo has another take");
    h.state_mut()
        .studio_act(StudioAction::OpenTake(other.clone()));
    settle(&mut h, 60);
    assert_eq!(h.state().studio.shown_take(), Some(other.as_str()));
    assert!(
        knobs.asked.load(Ordering::SeqCst) > asked,
        "its peaks were asked for"
    );
    wait_for_answers(&mut h, &knobs, LATER);
    let cache = &h.state().studio.timeline.cache;
    assert!(
        cache.dropped as usize >= asked,
        "the first take's {asked} answers were dropped, {} were",
        cache.dropped
    );
    assert!(
        !cache.holds(&first, "Mix", 0, 0) && (0..=24).all(|l| !cache.holds(&first, "TX1", l, 0)),
        "nothing of the first take came into the cache"
    );
    assert!(
        waves_drawn(&h) > 0,
        "the other take's waves show: {:?}",
        drawn(&h)
    );
}

#[test]
fn an_overview_still_being_built_shows_when_peaks_grew_comes() {
    let fake = FakeSystem::new();
    let knobs = Knobs::default();
    knobs.building.store(true, Ordering::SeqCst);
    let mut h = studio_late(&fake, Duration::ZERO, &knobs);
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h, 60);
    let d = drawn(&h);
    assert!(!d.is_empty());
    assert_eq!(waves_drawn(&h), 0, "{d:?}");
    assert!(
        d.iter().all(|(_, _, building)| *building),
        "every lane says so: {d:?}"
    );
    // No asking again by itself: the service says when it is done.
    let asked = knobs.asked.load(Ordering::SeqCst);
    for _ in 0..5 {
        h.step();
    }
    assert_eq!(knobs.asked.load(Ordering::SeqCst), asked, "no polling");
    assert!(!h.ctx.has_requested_repaint());
    // The overview is in place: the service says so for the finished take, with no new frames.
    knobs.building.store(false, Ordering::SeqCst);
    let take = h.state().studio.take.as_ref().unwrap().summary.clone();
    let known = h.state().studio.timeline.cache.known_frames(&take.id);
    assert!(known >= take.frames, "the take is finished: {known}");
    knobs.deliver(Incoming::Event(nv_ipc::Event::StudioPeaksGrew {
        take: take.id.clone(),
        frames: take.frames,
    }));
    settle(&mut h, 60);
    assert!(knobs.asked.load(Ordering::SeqCst) > asked, "asked again");
    let d = drawn(&h);
    assert_eq!(waves_drawn(&h), d.len(), "{d:?}");
    assert!(d.iter().all(|(_, _, building)| !building), "{d:?}");
}

#[test]
fn a_chunk_is_ready_on_each_side_of_the_view() {
    let fake = FakeSystem::new();
    let knobs = Knobs::default();
    let mut h = studio_late(&fake, Duration::ZERO, &knobs);
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h, 60);
    pick(&mut h, Role::RadioButton, "Original view");
    settle(&mut h, 60);
    // Close in on the middle of the take.
    let len = h.state().studio.take.as_ref().unwrap().summary.frames as f64;
    for _ in 0..6 {
        h.state_mut().studio_act(StudioAction::Timeline(
            crate::studio::state::TimelineCmd::ZoomIn,
        ));
        settle(&mut h, 60);
    }
    let (start, window, spp) = {
        let tl = &h.state().studio.timeline;
        (tl.start, tl.window(), tl.spp)
    };
    if start <= 0.0 {
        // Zoom keeps the playhead; move the view to the middle.
        let tl = &mut h.state_mut().studio.timeline;
        tl.start = len / 2.0;
        tl.follow = false;
        settle(&mut h, 60);
    }
    let tl = &h.state().studio.timeline;
    let (a0, a1) = (tl.start, tl.start + window);
    let level = waveform::level_for(spp);
    let span = waveform::chunk_span(level) as f64;
    let take = h.state().studio.shown_take().unwrap().to_owned();
    assert!(
        a0 > span && a1 + span < len,
        "room on both sides: {a0}..{a1} of {len}"
    );
    let cache = &tl.cache;
    let track = &tl.drawn[0].track;
    let before = (a0 - span * 0.5) as u64;
    let after = (a1 + span * 0.5) as u64;
    assert!(
        cache.holds(&take, track, level, before),
        "one chunk before the view"
    );
    assert!(
        cache.holds(&take, track, level, after),
        "one chunk after the view"
    );
    let beyond = (a1 + span * 2.5) as u64;
    assert!(
        !cache.holds(&take, track, level, beyond),
        "not more while standing still"
    );
}
