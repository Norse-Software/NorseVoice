//! Writes that never make the window wait (set_async.rs): a backend that holds the answers back
//! shows that the window does not wait, that a late answer to an older value does not overwrite
//! a newer one, that a refused write reads the device again, and that the queue keeps only the
//! newest value per parameter (the last one in ipc.rs's tests).

use super::*;
use crate::backend::{MeterStream, SetAsk};
use crate::demo::{DemoBackend, DemoSetup};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PARAM: &str = "input.gain";

#[derive(Clone, Default)]
struct Held {
    /// Writes taken and not answered.
    asks: Arc<Mutex<Vec<SetAsk>>>,
    /// Answers ready to be taken.
    ready: Arc<Mutex<Vec<Incoming>>>,
}

/// The demo, except that writes are held until the test answers them.
struct Slow {
    inner: DemoBackend,
    held: Held,
}

impl Backend for Slow {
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
        out.append(&mut self.held.ready.lock().unwrap());
        out
    }
    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }
    fn set_param(&mut self, ask: SetAsk) -> Option<Incoming> {
        self.held.asks.lock().unwrap().push(ask);
        None
    }
}

fn held_window(fake: &FakeSystem) -> (egui_kittest::Harness<'static, NorseVoiceApp>, Held) {
    let held = Held::default();
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let h = held.clone();
    let harness = egui_kittest::Harness::builder()
        .with_size(vec2(1400.0, 1600.0))
        .build_eframe(move |cc| {
            let backend = Slow {
                inner: DemoBackend::with_guard(guard, DemoSetup::default()),
                held: h,
            };
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    (harness, held)
}

fn shown(app: &NorseVoiceApp) -> Option<Value> {
    app.params.iter().find(|p| p.id == PARAM)?.value
}

fn num(v: f32) -> Value {
    Value::Number(v)
}

fn answer(held: &Held, ask: &SetAsk, r: Result<Response, BackendError>) {
    held.ready.lock().unwrap().push(Incoming::SetDone {
        ask: ask.clone(),
        answer: Box::new(r),
    });
}

#[test]
fn the_window_does_not_wait_for_a_write_and_shows_it_at_once() {
    let fake = FakeSystem::default();
    let (mut h, held) = held_window(&fake);
    h.run();
    let t = Instant::now();
    h.state_mut().set_param(PARAM, num(30.0));
    assert!(t.elapsed() < Duration::from_millis(100));
    assert_eq!(shown(h.state()), Some(num(30.0)), "shown before any answer");
    assert_eq!(held.asks.lock().unwrap().len(), 1);
    assert!(
        !h.state()
            .edited
            .contains(h.state().selected.as_ref().unwrap())
    );
    // The answer settles it.
    let ask = held.asks.lock().unwrap()[0].clone();
    answer(&held, &ask, Ok(Response::Set { value: num(30.0) }));
    h.run();
    assert!(h.state().edited.contains(&ask.device));
    assert!(!h.state().sets.waiting(&ask.device, PARAM));
}

#[test]
fn a_late_answer_to_an_older_value_does_not_overwrite_a_newer_one() {
    let fake = FakeSystem::default();
    let (mut h, held) = held_window(&fake);
    h.run();
    h.state_mut().set_param(PARAM, num(20.0));
    h.state_mut().set_param(PARAM, num(40.0));
    let asks = held.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 2);
    assert!(asks[1].seq > asks[0].seq);
    // The answer to 20 comes after 40 was shown: 40 stays.
    answer(&held, &asks[0], Ok(Response::Set { value: num(20.0) }));
    h.run();
    assert_eq!(shown(h.state()), Some(num(40.0)));
    assert!(h.state().sets.waiting(&asks[0].device, PARAM));
    // The newest answer settles on the value the service kept.
    answer(&held, &asks[1], Ok(Response::Set { value: num(41.0) }));
    h.run();
    assert_eq!(shown(h.state()), Some(num(41.0)));
    assert!(!h.state().sets.waiting(&asks[0].device, PARAM));
}

#[test]
fn a_refused_write_reads_the_device_again_and_says_why() {
    let fake = FakeSystem::default();
    let (mut h, held) = held_window(&fake);
    h.run();
    let before = shown(h.state());
    h.state_mut().set_param(PARAM, num(5.0));
    assert_eq!(shown(h.state()), Some(num(5.0)));
    let ask = held.asks.lock().unwrap()[0].clone();
    answer(&held, &ask, Err(BackendError::Refused("Not now.".into())));
    h.run();
    assert_eq!(shown(h.state()), before, "what the device really has");
    let problem = h.state().problem.as_ref().expect("a notice");
    assert!(problem.why.contains("Not now."));
    assert!(!h.state().edited.contains(&ask.device));
}

#[test]
fn an_error_for_an_older_value_waits_for_the_newer_answer() {
    let fake = FakeSystem::default();
    let (mut h, held) = held_window(&fake);
    h.run();
    h.state_mut().set_param(PARAM, num(20.0));
    h.state_mut().set_param(PARAM, num(40.0));
    let asks = held.asks.lock().unwrap().clone();
    answer(&held, &asks[0], Err(BackendError::Refused("No.".into())));
    h.run();
    assert_eq!(shown(h.state()), Some(num(40.0)));
    assert!(h.state().problem.is_none());
}
