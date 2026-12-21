//! Where the app gets its devices from: the service over IPC ([`crate::ipc::IpcBackend`]) or the
//! in-process simulation for `--demo` ([`crate::demo::DemoBackend`]). Both speak `nv_ipc` requests,
//! so the panel code is the same for both.

use eframe::egui;
use nv_core::Value;
use nv_ipc::{Event, Request, Response};
use std::fmt;
use std::time::Duration;

/// Which kind of backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The service `norse-voiced`.
    Service,
    /// Simulated devices inside the app (`--demo`).
    Demo,
}

/// Something that arrived without being asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    /// An event from the service.
    Event(Event),
    /// The connection to the service was lost.
    Lost,
    /// The meter stream of `device` ([`Backend::meters`]) ended by itself or could not start.
    MetersEnded {
        /// The source it was for.
        device: String,
        /// Why, in plain English.
        why: String,
    },
    /// The answer to a [`Backend::waveform`] request.
    Waveform {
        /// What was asked.
        ask: WaveformAsk,
        /// [`Response::StudioWaveform`], or why not.
        answer: Box<Result<Response, BackendError>>,
    },
    /// The answer to a [`Backend::call_later`] request.
    Later {
        /// What was asked.
        ask: LaterAsk,
        /// The answer, or why not.
        answer: Box<Result<Response, BackendError>>,
    },
    /// The answer to a [`Backend::set_param`] request.
    SetDone {
        /// What was sent.
        ask: SetAsk,
        /// [`Response::Set`], or why not.
        answer: Box<Result<Response, BackendError>>,
    },
}

/// One write of a device parameter ([`Request::Set`]), numbered by the window so an answer to an
/// older value is told from the answer to the newest.
#[derive(Clone, Debug, PartialEq)]
pub struct SetAsk {
    /// Counts up for every write the window makes; a bigger number is a newer value.
    pub seq: u64,
    /// Device id.
    pub device: String,
    /// Parameter id.
    pub param: String,
    /// The value to write.
    pub value: Value,
}

impl SetAsk {
    /// The request for the service.
    pub fn request(&self) -> Request {
        Request::Set {
            device: self.device.clone(),
            param: self.param.clone(),
            value: self.value,
        }
    }
}

/// A request the window does not wait for, numbered by the window (a sound being made for the
/// soundboard, D17.44: it can take a moment in the service).
#[derive(Clone, Debug, PartialEq)]
pub struct LaterAsk {
    /// Counts up for every such request the window makes.
    pub seq: u64,
    /// The request.
    pub req: Request,
}

/// One waveform request ([`Request::StudioGetWaveform`]), tagged with the generation of the
/// peak cache that asked, so an answer for a cache that has started over since is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveformAsk {
    /// The asking cache's generation (`waveform::PeakCache::generation`).
    pub generation: u64,
    /// Take id.
    pub take: String,
    /// Track name.
    pub track: String,
    /// First frame.
    pub from_frame: u64,
    /// End frame.
    pub to_frame: u64,
    /// How many bins.
    pub points: u32,
    /// Wake the window when the answer comes; not while a take records (the window draws on
    /// its timer then anyway).
    pub wake: bool,
}

impl WaveformAsk {
    /// The request for the service.
    pub fn request(&self) -> Request {
        Request::StudioGetWaveform {
            take: self.take.clone(),
            track: self.track.clone(),
            from_frame: self.from_frame,
            to_frame: self.to_frame,
            points: self.points,
        }
    }
}

/// A meter stream for one source: what [`Request::Meters`] asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeterStream {
    /// A device id or `"pw:<node.name>"` (D17.30).
    pub device: String,
    /// The meter points; empty for all.
    pub points: Vec<String>,
}

/// Why a request did not work.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendError {
    /// The service is not running (or its socket cannot be reached).
    NotRunning(String),
    /// The service did not answer in time.
    Timeout,
    /// The connection broke during the request.
    Lost(String),
    /// The service answered with an error (plain English, what/why/next).
    Refused(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::NotRunning(why) => write!(f, "the service is not running ({why})"),
            BackendError::Timeout => f.write_str("the service did not answer in time"),
            BackendError::Lost(why) => write!(f, "the connection to the service was lost ({why})"),
            BackendError::Refused(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for BackendError {}

/// A source of devices, settings and profiles.
pub trait Backend {
    /// Which kind this is.
    fn mode(&self) -> Mode;

    /// (Re)connects. Called on start and when the user presses "Try again". Never in a loop.
    fn connect(&mut self) -> Result<(), BackendError>;

    /// What the service has switched on (D17.58), as it said when the window last connected.
    /// Nothing until then, and nothing from an older service.
    fn experimental(&self) -> nv_ipc::Experimental {
        nv_ipc::Experimental::default()
    }

    /// Sends a request and waits for the answer. A [`Response::Error`] becomes
    /// [`BackendError::Refused`].
    fn call(&mut self, req: Request) -> Result<Response, BackendError>;

    /// Takes what arrived since the last call. Never blocks.
    fn take_incoming(&mut self) -> Vec<Incoming>;

    /// Opens the meter stream for one source on a connection of its own, in place of the one that
    /// is open, or closes it with `None`. Does nothing when that stream is open already. Never
    /// blocks: the readings ([`Event::Meter`], [`Event::AudioChanged`]) arrive through
    /// [`take_incoming`](Self::take_incoming), and [`Incoming::MetersEnded`] when the stream
    /// ends by itself or cannot start. The service starts its audio engine only while a stream is
    /// open (CONTRIBUTING.md).
    fn meters(&mut self, stream: Option<MeterStream>);

    /// How often the window must draw to pick up readings while a meter stream is open, for a
    /// backend that cannot wake the window itself (the demo). `None` when nothing is open or the
    /// backend wakes the window on each reading (the service's stream does).
    fn meter_tick(&self) -> Option<Duration> {
        None
    }

    /// Asks for waveform bins without waiting for them (ytelse.md F2): the window never waits
    /// for peaks. `None` when the answer comes later as [`Incoming::Waveform`] through
    /// [`take_incoming`](Self::take_incoming), and the backend then wakes the window itself.
    /// By default the request is sent as any other and the answer given back at once (a test
    /// backend that only wraps [`call`](Self::call)).
    fn waveform(&mut self, ask: WaveformAsk) -> Option<Incoming> {
        let answer = Box::new(self.call(ask.request()));
        Some(Incoming::Waveform { ask, answer })
    }

    /// Writes a parameter without making the window wait (the service gathers writes to a real
    /// device, so an answer can take a fifth of a second or more while a slider is dragged).
    /// `None` when the answer comes later as [`Incoming::SetDone`] through
    /// [`take_incoming`](Self::take_incoming), and the backend then wakes the window itself. The
    /// backend sends only the newest value per device and parameter: a value that has not been
    /// sent yet is replaced by a newer one, and then gets no answer. By default the request is
    /// sent as any other and the answer given back at once (the demo and test backends).
    fn set_param(&mut self, ask: SetAsk) -> Option<Incoming> {
        let answer = Box::new(self.call(ask.request()));
        Some(Incoming::SetDone { ask, answer })
    }

    /// Sends a request without making the window wait. `None` when the answer comes later as
    /// [`Incoming::Later`] through [`take_incoming`](Self::take_incoming), and the backend then
    /// wakes the window itself. By default the request is sent as any other and the answer given
    /// back at once (the demo and test backends).
    fn call_later(&mut self, ask: LaterAsk) -> Option<Incoming> {
        let answer = Box::new(self.call(ask.req.clone()));
        Some(Incoming::Later { ask, answer })
    }

    /// The window to wake when something arrives later, for a backend that answers
    /// [`waveform`](Self::waveform) later without a thread of its own (the demo).
    fn set_waker(&mut self, _ctx: egui::Context) {}
}

/// Turns a [`Response::Error`] into an error.
pub fn refused(resp: Response) -> Result<Response, BackendError> {
    match resp {
        Response::Error { message } => Err(BackendError::Refused(message)),
        other => Ok(other),
    }
}
