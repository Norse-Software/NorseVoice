//! The backend that talks to `norse-voiced` (D3).
//!
//! Two connections: one for requests, owned by a worker thread so a hung service can never freeze
//! the window (each request waits at most [`TIMEOUT`]), and one turned into an event stream with
//! [`Client::into_events`]. The event thread sleeps in a blocking read and wakes the window with
//! `request_repaint` only when the service sends something: no polling, no timers.
//!
//! An event stream from an earlier connection is closed on reconnect and on disconnect (through
//! its `nv_ipc::EventsStop`), so its thread ends at once; anything it delivered before that is
//! ignored by generation.
//!
//! The microphone test's meter stream ([`Backend::meters`]) is a third connection with a thread of
//! its own, there only while the test is open. It wakes the window on each reading (at most
//! `nv_ipc::MAX_METER_RATE` a second) and is closed the same way, with its own generation.
//!
//! Waveform bins ([`Backend::waveform`]) have a fourth connection and thread, started when the
//! first bins are asked for (ytelse.md F2). The window only puts the request in a queue and
//! never waits for it; the thread sleeps on that queue, sends the requests one by one, hands
//! each answer back as [`Incoming::Waveform`] and wakes the window. Requests a newer peak cache
//! (another take) has made pointless are dropped before they are sent, and answers from an
//! earlier connection are ignored by generation like the events.
//!
//! Writes ([`Backend::set_param`]) have a fifth connection ("gui-sets") and thread, started at
//! the first write and sleeping on its queue. The queue keeps only the newest value per device
//! and parameter, in the order the parameters were first written; each answer comes back as
//! [`Incoming::SetDone`] and wakes the window. The service gathers writes to a real device, so
//! one answer can take 200 ms or more: the window never waits for it.

use crate::backend::{
    Backend, BackendError, Incoming, LaterAsk, MeterStream, Mode, SetAsk, WaveformAsk, refused,
};
use eframe::egui;
use nv_ipc::{Client, Events, EventsStop, Experimental, Request, Response};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a request may take before the app gives up on it.
pub const TIMEOUT: Duration = Duration::from_secs(3);

type Job = (Request, Sender<io::Result<Response>>);

/// The connection to the service.
pub struct IpcBackend {
    ctx: egui::Context,
    jobs: Option<Sender<Job>>,
    /// What the service said it has switched on when the request connection was made.
    experimental: Experimental,
    /// Closes the current event stream when replaced or dropped.
    events_stop: Option<EventsStop>,
    incoming_tx: Sender<(u64, Incoming)>,
    incoming_rx: Receiver<(u64, Incoming)>,
    /// Bumped on every connect, so a stream from an earlier connection is ignored.
    generation: u64,
    /// The open meter stream, if any.
    meter: Option<MeterConn>,
    meter_tx: Sender<(u64, Incoming)>,
    meter_rx: Receiver<(u64, Incoming)>,
    /// Bumped whenever a meter stream opens or closes, so a closed one's readings are ignored.
    meter_generation: u64,
    /// The waveform thread's queue, once bins were asked for on this connection.
    waves: Option<Waves>,
    /// The write thread's queue, once a parameter was written on this connection.
    sets: Option<Sender<SetAsk>>,
    /// The queue of requests the window does not wait for, once one was sent on this connection.
    later: Option<Sender<LaterAsk>>,
    /// The service's socket, when not the usual one (tests).
    socket: Option<PathBuf>,
}

/// The waveform thread, as the window sees it.
struct Waves {
    /// Its queue; dropping it ends the thread.
    asks: Sender<WaveformAsk>,
    /// The newest peak cache generation asked for: older requests still queued are dropped.
    newest: Arc<AtomicU64>,
}

/// A meter stream's thread, as the window sees it.
struct MeterConn {
    stream: MeterStream,
    /// Closes the stream once it is open.
    stop: Arc<Mutex<Option<EventsStop>>>,
    /// Set when the window closed it, so a stream that opens late closes at once.
    cancelled: Arc<AtomicBool>,
}

impl MeterConn {
    fn close(self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(stop) = self.stop.lock().ok().and_then(|mut s| s.take()) {
            stop.stop();
        }
    }
}

impl IpcBackend {
    /// A backend that is not connected yet; call [`Backend::connect`].
    pub fn new(ctx: egui::Context) -> Self {
        let (incoming_tx, incoming_rx) = mpsc::channel();
        let (meter_tx, meter_rx) = mpsc::channel();
        IpcBackend {
            ctx,
            jobs: None,
            experimental: Experimental::default(),
            events_stop: None,
            incoming_tx,
            incoming_rx,
            generation: 0,
            meter: None,
            meter_tx,
            meter_rx,
            meter_generation: 0,
            waves: None,
            sets: None,
            later: None,
            socket: None,
        }
    }

    /// A backend for the service at `socket` instead of the usual one.
    #[cfg(test)]
    pub fn at(ctx: egui::Context, socket: PathBuf) -> Self {
        let mut b = Self::new(ctx);
        b.socket = Some(socket);
        b
    }

    /// Connects to the service, as `client`.
    fn client(socket: Option<&PathBuf>, client: &str) -> io::Result<Client> {
        match socket {
            Some(path) => Client::connect_to(path, client),
            None => Client::connect(client),
        }
    }

    /// Starts the waveform thread (its connection is made on the thread, so the window never
    /// waits for it).
    fn start_waves(&mut self) -> &Waves {
        let (asks, queue) = mpsc::channel::<WaveformAsk>();
        let newest = Arc::new(AtomicU64::new(0));
        let (tx, ctx, generation) = (self.incoming_tx.clone(), self.ctx.clone(), self.generation);
        let (socket, latest) = (self.socket.clone(), newest.clone());
        let spawned = std::thread::Builder::new()
            .name("nv-app-waves".into())
            .spawn(move || {
                let deliver = |ask: WaveformAsk, answer: Result<Response, BackendError>| {
                    let wake = ask.wake;
                    let answer = Box::new(answer);
                    let _ = tx.send((generation, Incoming::Waveform { ask, answer }));
                    if wake {
                        ctx.request_repaint();
                    }
                };
                // Connected when the first request comes, and again after the connection broke.
                let mut client: Option<Client> = None;
                waves_loop(&queue, &latest, |ask| {
                    let c = match client.as_mut() {
                        Some(c) => c,
                        None => match Self::client(socket.as_ref(), "gui-waves") {
                            Ok(c) => client.insert(c),
                            Err(e) => {
                                deliver(ask, Err(BackendError::NotRunning(e.to_string())));
                                return;
                            }
                        },
                    };
                    let r = c.call(&ask.request());
                    if r.is_err() {
                        client = None;
                    }
                    deliver(
                        ask,
                        r.map_err(|e| BackendError::Lost(e.to_string()))
                            .and_then(refused),
                    );
                });
            });
        // Without a thread the queue is closed, and `waveform` answers each request as failed.
        drop(spawned);
        self.waves.insert(Waves { asks, newest })
    }

    /// Starts the write thread (its connection is made on the thread, like the waveform one).
    fn start_sets(&mut self) -> &Sender<SetAsk> {
        let (asks, queue) = mpsc::channel::<SetAsk>();
        let (tx, ctx, generation) = (self.incoming_tx.clone(), self.ctx.clone(), self.generation);
        let socket = self.socket.clone();
        let spawned = std::thread::Builder::new()
            .name("nv-app-sets".into())
            .spawn(move || {
                let mut client: Option<Client> = None;
                sets_loop(&queue, |ask| {
                    let answer = match client.as_mut() {
                        Some(c) => Ok(c),
                        None => match Self::client(socket.as_ref(), "gui-sets") {
                            Ok(c) => Ok(client.insert(c)),
                            Err(e) => Err(BackendError::NotRunning(e.to_string())),
                        },
                    }
                    .and_then(|c| {
                        c.call(&ask.request())
                            .map_err(|e| BackendError::Lost(e.to_string()))
                    });
                    if answer.is_err() {
                        client = None;
                    }
                    let answer = Box::new(answer.and_then(refused));
                    let _ = tx.send((generation, Incoming::SetDone { ask, answer }));
                    ctx.request_repaint();
                });
            });
        // Without a thread the queue is closed, and `set_param` answers each write as failed.
        drop(spawned);
        self.sets.insert(asks)
    }

    /// Starts the thread for [`Backend::call_later`]: one connection of its own, one request at
    /// a time, in order.
    fn start_later(&mut self) -> &Sender<LaterAsk> {
        let (asks, queue) = mpsc::channel::<LaterAsk>();
        let (tx, ctx, generation) = (self.incoming_tx.clone(), self.ctx.clone(), self.generation);
        let socket = self.socket.clone();
        let spawned = std::thread::Builder::new()
            .name("nv-app-later".into())
            .spawn(move || {
                let mut client: Option<Client> = None;
                while let Ok(ask) = queue.recv() {
                    let answer = match client.as_mut() {
                        Some(c) => Ok(c),
                        None => match Self::client(socket.as_ref(), "gui-later") {
                            Ok(c) => Ok(client.insert(c)),
                            Err(e) => Err(BackendError::NotRunning(e.to_string())),
                        },
                    }
                    .and_then(|c| {
                        c.call(&ask.req)
                            .map_err(|e| BackendError::Lost(e.to_string()))
                    });
                    if answer.is_err() {
                        client = None;
                    }
                    let answer = Box::new(answer.and_then(refused));
                    let _ = tx.send((generation, Incoming::Later { ask, answer }));
                    ctx.request_repaint();
                }
            });
        // Without a thread the queue is closed, and `call_later` answers each request as failed.
        drop(spawned);
        self.later.insert(asks)
    }

    fn disconnect(&mut self) {
        // Dropping the sender ends the request thread and closes its connection; dropping the stop
        // handle closes the event stream, which ends the event thread.
        self.jobs = None;
        self.events_stop = None;
        self.waves = None;
        self.sets = None;
        self.later = None;
        self.close_meters();
    }

    fn close_meters(&mut self) {
        if let Some(m) = self.meter.take() {
            m.close();
            self.meter_generation += 1;
        }
    }

    /// Opens a meter stream on its own connection and thread; see [`Backend::meters`].
    fn open_meters(&mut self, stream: MeterStream) {
        self.meter_generation += 1;
        let generation = self.meter_generation;
        let stop = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, ctx) = (self.meter_tx.clone(), self.ctx.clone());
        let (slot, gone, req) = (stop.clone(), cancelled.clone(), stream.clone());
        let spawned = std::thread::Builder::new()
            .name("nv-app-meters".into())
            .spawn(move || {
                let why = match meter_events(&req, &slot, &gone) {
                    Ok(Some(events)) => match listen(events, |inc| {
                        let _ = tx.send((generation, inc));
                        ctx.request_repaint();
                    }) {
                        Ok(()) => "The service closed the meter stream.".to_owned(),
                        Err(e) => e.to_string(),
                    },
                    Ok(None) => return,
                    Err(e) => e.to_string(),
                };
                if !gone.load(Ordering::SeqCst) {
                    let ended = Incoming::MetersEnded {
                        device: req.device,
                        why,
                    };
                    let _ = tx.send((generation, ended));
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            let _ = self.meter_tx.send((
                generation,
                Incoming::MetersEnded {
                    device: stream.device.clone(),
                    why: e.to_string(),
                },
            ));
        }
        self.meter = Some(MeterConn {
            stream,
            stop,
            cancelled,
        });
    }

    fn start_requests(&mut self) -> Result<(), BackendError> {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<Experimental>>();
        let socket = self.socket.clone();
        std::thread::Builder::new()
            .name("nv-app-requests".into())
            .spawn(move || {
                let mut client = match Self::client(socket.as_ref(), "gui") {
                    Ok(c) => {
                        let _ = ready_tx.send(Ok(c.experimental()));
                        c
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Sleeps in recv until the window sends a request; ends when the backend is dropped.
                while let Ok((req, reply)) = jobs_rx.recv() {
                    let r = client.call(&req);
                    let broken = r.is_err();
                    let _ = reply.send(r);
                    if broken {
                        return;
                    }
                }
            })
            .map_err(|e| BackendError::NotRunning(e.to_string()))?;
        match ready_rx.recv_timeout(TIMEOUT) {
            Ok(Ok(experimental)) => {
                self.experimental = experimental;
                self.jobs = Some(jobs_tx);
                Ok(())
            }
            Ok(Err(e)) => Err(BackendError::NotRunning(e.to_string())),
            Err(_) => Err(BackendError::Timeout),
        }
    }

    fn start_events(&mut self) -> Result<(), BackendError> {
        let events = Self::client(self.socket.as_ref(), "gui-events")
            .and_then(Client::into_events)
            .map_err(|e| BackendError::NotRunning(e.to_string()))?;
        let stop = events
            .stopper()
            .map_err(|e| BackendError::NotRunning(e.to_string()))?;
        let tx = self.incoming_tx.clone();
        let ctx = self.ctx.clone();
        let generation = self.generation;
        std::thread::Builder::new()
            .name("nv-app-events".into())
            .spawn(move || {
                let _ = listen(events, |inc| {
                    let _ = tx.send((generation, inc));
                    ctx.request_repaint();
                });
                let _ = tx.send((generation, Incoming::Lost));
                ctx.request_repaint();
            })
            .map_err(|e| BackendError::NotRunning(e.to_string()))?;
        self.events_stop = Some(stop);
        Ok(())
    }
}

/// Connects and turns the connection into the meter stream `req`, leaving its stop handle in
/// `slot`. `Ok(None)` when the window closed it meanwhile (the stream is closed again at once).
fn meter_events(
    req: &MeterStream,
    slot: &Mutex<Option<EventsStop>>,
    cancelled: &AtomicBool,
) -> io::Result<Option<Events>> {
    let events = Client::connect("gui-meters")?.into_meters(&req.device, req.points.clone())?;
    let stop = events.stopper()?;
    let mut slot = slot
        .lock()
        .map_err(|_| io::Error::other("the meter stream's lock broke"))?;
    if cancelled.load(Ordering::SeqCst) {
        return Ok(None);
    }
    *slot = Some(stop);
    Ok(Some(events))
}

/// The waveform thread's loop: sleeps until a request comes, drops those a newer peak cache made
/// pointless, and hands the rest to `send` one by one, until the window drops the queue.
fn waves_loop(
    queue: &Receiver<WaveformAsk>,
    newest: &AtomicU64,
    mut send: impl FnMut(WaveformAsk),
) {
    let mut pending: VecDeque<WaveformAsk> = VecDeque::new();
    loop {
        if pending.is_empty() {
            match queue.recv() {
                Ok(ask) => pending.push_back(ask),
                Err(_) => return,
            }
        }
        pending.extend(queue.try_iter());
        let latest = newest.load(Ordering::SeqCst);
        pending.retain(|a| a.generation >= latest);
        if let Some(ask) = pending.pop_front() {
            send(ask);
        }
    }
}

/// Puts a write in the queue of unsent writes: a newer value for a parameter that is waiting
/// replaces the old one in its place (no answer comes for the old one).
fn queue_set(pending: &mut VecDeque<SetAsk>, ask: SetAsk) {
    match pending
        .iter_mut()
        .find(|p| p.device == ask.device && p.param == ask.param)
    {
        Some(old) => *old = ask,
        None => pending.push_back(ask),
    }
}

/// The write thread's loop: sleeps until a write comes, gathers what else has come meanwhile
/// (the newest value per parameter), and hands the writes to `send` one by one, until the window
/// drops the queue.
fn sets_loop(queue: &Receiver<SetAsk>, mut send: impl FnMut(SetAsk)) {
    let mut pending: VecDeque<SetAsk> = VecDeque::new();
    loop {
        if pending.is_empty() {
            match queue.recv() {
                Ok(ask) => queue_set(&mut pending, ask),
                Err(_) => return,
            }
        }
        for ask in queue.try_iter() {
            queue_set(&mut pending, ask);
        }
        if let Some(ask) = pending.pop_front() {
            send(ask);
        }
    }
}

/// Hands every event to `deliver` until the stream ends.
fn listen(mut events: Events, mut deliver: impl FnMut(Incoming)) -> io::Result<()> {
    while let Some(ev) = events.next_event()? {
        deliver(Incoming::Event(ev));
    }
    Ok(())
}

impl Backend for IpcBackend {
    fn mode(&self) -> Mode {
        Mode::Service
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.disconnect();
        self.generation += 1;
        self.start_requests()?;
        if let Err(e) = self.start_events() {
            self.disconnect();
            return Err(e);
        }
        Ok(())
    }

    fn experimental(&self) -> Experimental {
        self.experimental
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        let Some(jobs) = &self.jobs else {
            return Err(BackendError::NotRunning("not connected".into()));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        if jobs.send((req, reply_tx)).is_err() {
            self.disconnect();
            return Err(BackendError::Lost("the request thread has stopped".into()));
        }
        match reply_rx.recv_timeout(TIMEOUT) {
            Ok(Ok(resp)) => refused(resp),
            Ok(Err(e)) => {
                self.disconnect();
                Err(BackendError::Lost(e.to_string()))
            }
            Err(RecvTimeoutError::Timeout) => {
                // The worker may still be stuck in the call; start over on the next connect.
                self.disconnect();
                Err(BackendError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.disconnect();
                Err(BackendError::Lost("the request thread has stopped".into()))
            }
        }
    }

    fn waveform(&mut self, ask: WaveformAsk) -> Option<Incoming> {
        let waves = match &self.waves {
            Some(w) => w,
            None => self.start_waves(),
        };
        waves.newest.fetch_max(ask.generation, Ordering::SeqCst);
        if let Err(mpsc::SendError(ask)) = waves.asks.send(ask) {
            // The thread could not start or has ended: start over on the next request.
            self.waves = None;
            let answer = Box::new(Err(BackendError::Lost(
                "the waveform thread has stopped".into(),
            )));
            return Some(Incoming::Waveform { ask, answer });
        }
        None
    }

    fn set_param(&mut self, ask: SetAsk) -> Option<Incoming> {
        if self.jobs.is_none() {
            let answer = Box::new(Err(BackendError::NotRunning("not connected".into())));
            return Some(Incoming::SetDone { ask, answer });
        }
        let asks = match &self.sets {
            Some(s) => s,
            None => self.start_sets(),
        };
        if let Err(mpsc::SendError(ask)) = asks.send(ask) {
            // The thread could not start or has ended: start over on the next write.
            self.sets = None;
            let answer = Box::new(Err(BackendError::Lost(
                "the write thread has stopped".into(),
            )));
            return Some(Incoming::SetDone { ask, answer });
        }
        None
    }

    fn call_later(&mut self, ask: LaterAsk) -> Option<Incoming> {
        if self.jobs.is_none() {
            let answer = Box::new(Err(BackendError::NotRunning("not connected".into())));
            return Some(Incoming::Later { ask, answer });
        }
        let asks = match &self.later {
            Some(s) => s,
            None => self.start_later(),
        };
        if let Err(mpsc::SendError(ask)) = asks.send(ask) {
            self.later = None;
            let answer = Box::new(Err(BackendError::Lost(
                "the request thread has stopped".into(),
            )));
            return Some(Incoming::Later { ask, answer });
        }
        None
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        let mut out = Vec::new();
        while let Ok((generation, inc)) = self.incoming_rx.try_recv() {
            if generation != self.generation {
                continue;
            }
            if inc == Incoming::Lost {
                self.disconnect();
            }
            out.push(inc);
        }
        while let Ok((generation, inc)) = self.meter_rx.try_recv() {
            if generation != self.meter_generation {
                continue;
            }
            if matches!(inc, Incoming::MetersEnded { .. }) {
                self.meter = None;
            }
            out.push(inc);
        }
        out
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        if self.meter.as_ref().map(|m| &m.stream) == stream.as_ref() {
            return;
        }
        self.close_meters();
        if let Some(s) = stream {
            self.open_meters(s);
        }
    }
}

impl Drop for IpcBackend {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::testdir::TempDir;
    use nv_core::Value;
    use nv_ipc::Event;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    fn set_ask(seq: u64, device: &str, param: &str, v: f32) -> SetAsk {
        SetAsk {
            seq,
            device: device.into(),
            param: param.into(),
            value: Value::Number(v),
        }
    }

    #[test]
    fn the_write_queue_keeps_the_newest_value_per_parameter_in_order() {
        let (tx, rx) = mpsc::channel();
        for ask in [
            set_ask(1, "d", "gain", 1.0),
            set_ask(2, "d", "pad", 0.0),
            set_ask(3, "d", "gain", 2.0),
            set_ask(4, "e", "gain", 9.0),
            set_ask(5, "d", "gain", 3.0),
        ] {
            tx.send(ask).unwrap();
        }
        drop(tx);
        let mut sent = Vec::new();
        sets_loop(&rx, |a| sent.push((a.seq, a.device, a.param, a.value)));
        // Gain keeps its first place with its last value; the other device's gain is its own.
        let got: Vec<_> = sent
            .iter()
            .map(|s| (s.0, s.1.as_str(), s.2.as_str()))
            .collect();
        assert_eq!(got, [(5, "d", "gain"), (2, "d", "pad"), (4, "e", "gain")]);
        assert_eq!(sent[0].3, Value::Number(3.0));
    }

    #[test]
    fn a_write_without_a_connection_is_answered_at_once() {
        let mut b = IpcBackend::new(egui::Context::default());
        let got = b.set_param(set_ask(1, "d", "gain", 1.0));
        assert!(matches!(
            got,
            Some(Incoming::SetDone { answer, .. }) if matches!(*answer, Err(BackendError::NotRunning(_)))
        ));
        assert!(b.sets.is_none(), "no thread without a connection");
    }

    /// A tiny stand-in for the service: one connection, hello, subscribe, then `events`.
    fn fake_service(listener: UnixListener, events: Vec<Event>) {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let hello: Request = nv_ipc::recv(&mut reader).unwrap().unwrap();
        assert!(matches!(hello, Request::Hello { .. }));
        nv_ipc::send(
            &mut writer,
            &Response::Hello {
                version: nv_ipc::VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        let sub: Request = nv_ipc::recv(&mut reader).unwrap().unwrap();
        assert_eq!(sub, Request::Subscribe);
        nv_ipc::send(&mut writer, &Response::Subscribed).unwrap();
        for ev in events {
            nv_ipc::send(&mut writer, &ev).unwrap();
        }
    }

    #[test]
    fn events_are_delivered_until_the_stream_ends() {
        let tmp = TempDir::new("ipc");
        let path = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let ev = Event::ParamChanged {
            device: "sim-podmic-usb".into(),
            param: "input.gain".into(),
            value: Value::Number(44.0),
        };
        let sent = vec![ev.clone(), Event::ProfilesChanged];
        let t = std::thread::spawn(move || fake_service(listener, sent));
        let events = Client::connect_to(&path, "gui-events")
            .and_then(Client::into_events)
            .unwrap();
        let mut got = Vec::new();
        listen(events, |inc| got.push(inc)).unwrap();
        t.join().unwrap();
        assert_eq!(
            got,
            vec![Incoming::Event(ev), Incoming::Event(Event::ProfilesChanged)]
        );
    }

    /// A service that answers each waveform request on one connection after `delay`, and
    /// tells which it got.
    fn slow_waves(listener: UnixListener, delay: Duration, got: mpsc::Sender<WaveformAsk>) {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let hello: Request = nv_ipc::recv(&mut reader).unwrap().unwrap();
        assert!(matches!(hello, Request::Hello { .. }));
        nv_ipc::send(
            &mut writer,
            &Response::Hello {
                version: nv_ipc::VERSION,
                experimental: Default::default(),
            },
        )
        .unwrap();
        loop {
            let req: Request = match nv_ipc::recv(&mut reader) {
                Ok(Some(r)) => r,
                _ => return,
            };
            let Request::StudioGetWaveform {
                take,
                track,
                from_frame,
                to_frame,
                points,
            } = req
            else {
                panic!("only waveform requests here: {req:?}");
            };
            std::thread::sleep(delay);
            let _ = got.send(WaveformAsk {
                generation: 0,
                take: take.clone(),
                track: track.clone(),
                from_frame,
                to_frame,
                points,
                wake: true,
            });
            let bins = vec![
                nv_ipc::WaveformBin {
                    min: -0.5,
                    max: 0.5,
                    rms: 0.2,
                };
                points as usize
            ];
            let answer = Response::StudioWaveform {
                take,
                track,
                from_frame,
                to_frame,
                bins,
            };
            if nv_ipc::send(&mut writer, &answer).is_err() {
                return;
            }
        }
    }

    fn ask(generation: u64, take: &str, from: u64) -> WaveformAsk {
        WaveformAsk {
            generation,
            take: take.into(),
            track: "TX1".into(),
            from_frame: from,
            to_frame: from + 1024,
            points: 1024,
            wake: true,
        }
    }

    /// Waits up to `limit` for the waveform answers, without blocking in the backend.
    fn answers(b: &mut IpcBackend, n: usize, limit: Duration) -> Vec<WaveformAsk> {
        let start = Instant::now();
        let mut out = Vec::new();
        while out.len() < n && start.elapsed() < limit {
            for inc in b.take_incoming() {
                if let Incoming::Waveform { ask, answer } = inc {
                    assert!(
                        matches!(*answer, Ok(Response::StudioWaveform { .. })),
                        "{answer:?}"
                    );
                    out.push(ask);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        out
    }

    #[test]
    fn waveform_requests_never_wait_for_a_slow_service() {
        let tmp = TempDir::new("ipc-waves");
        let path = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (got_tx, got) = mpsc::channel();
        let delay = Duration::from_millis(500);
        let t = std::thread::spawn(move || slow_waves(listener, delay, got_tx));
        let mut b = IpcBackend::at(egui::Context::default(), path);
        let start = Instant::now();
        assert_eq!(b.waveform(ask(1, "a", 0)), None, "the answer comes later");
        assert!(b.take_incoming().is_empty(), "nothing yet");
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "the window did not wait: {:?}",
            start.elapsed()
        );
        let came = answers(&mut b, 1, Duration::from_secs(5));
        assert_eq!(came, vec![ask(1, "a", 0)]);
        assert!(
            start.elapsed() >= delay,
            "it was the slow service that answered"
        );
        // Requests for an older cache (another take since) that are still queued are never sent.
        assert_eq!(b.waveform(ask(1, "a", 1024)), None);
        assert_eq!(b.waveform(ask(1, "a", 2048)), None);
        assert_eq!(b.waveform(ask(2, "b", 0)), None);
        let came = answers(&mut b, 2, Duration::from_secs(5));
        let froms: Vec<_> = came
            .iter()
            .map(|a| (a.take.as_str(), a.from_frame))
            .collect();
        // The first may already be on its way when the newer one is queued.
        assert!(
            froms == [("a", 1024), ("b", 0)] || froms == [("b", 0)],
            "{froms:?}"
        );
        assert!(answers(&mut b, 1, Duration::from_millis(700)).is_empty());
        let seen: Vec<_> = got.try_iter().map(|a| (a.take, a.from_frame)).collect();
        assert!(
            !seen.contains(&("a".to_owned(), 2048)),
            "a stale request reached the service: {seen:?}"
        );
        drop(b);
        t.join().unwrap();
    }
}
