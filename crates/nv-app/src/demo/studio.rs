//! The Recording studio in `--demo`: plausible answers to every `Studio*` request (IPC v4), so
//! each panel can be drawn and tested without the service. Nothing is recorded and no file is
//! read or written; a "take" is a few numbers that grow with the clock.
//!
//! One file per area, so each panel's agent changes only its own:
//!
//! | File | Requests |
//! |---|---|
//! | `studio_transport.rs` | status, start, pause, resume, stop, continue, markers while recording, auto pause, pending confirmations |
//! | `studio_takes.rs` | takes, take details, recovery, waveform, markers on a take, the edit list and its history, line takes |
//! | `studio_mixer.rs` | mixer, meters, A/B, mixer undo, voice presets |
//! | `studio_export.rs` | export presets, jobs, known folders |
//! | `studio_prompter.rs` | script and teleprompter |
//! | `studio_cleanup.rs` | analysis and Clean up |
//! | `studio_tester.rs` | the microphone test: audio sources, engine status, the meter stream |
//! | `soundboard.rs` | the Soundboard tab: banks, pads, playing, the level and the assistant switch |
//! | `studio_lines.rs` | the cuts when a line's take is chosen |
//!
//! Each area has `handle(&mut StudioDemo, Request) -> Handled`: it answers its own requests and
//! passes the rest on.

use super::{
    studio_cleanup, studio_export, studio_mixer, studio_models, studio_prompter, studio_takes,
    studio_transcript,
};
// --- soundboard ---
use super::soundboard::{self, SoundboardDemo};
use super::{studio_tester, studio_tester::TesterDemo};
use super::{studio_transport, studio_transport::TransportDemo};
use nv_ipc::{Event, Request, Response};
use studio_export::ExportDemo;
use studio_mixer::MixerDemo;
use studio_models::ModelsDemo;
use studio_prompter::PrompterDemo;
use studio_takes::TakesDemo;
use studio_transcript::TranscriptDemo;

/// The sample rate of every demo take.
pub(super) const RATE: u32 = 48_000;

/// Frames in `secs` seconds at [`RATE`].
pub(super) fn frames(secs: f64) -> u64 {
    (secs * f64::from(RATE)).round() as u64
}

/// What an area did with a request. Made and taken apart once per request, so the size of an
/// answer does not matter here.
#[allow(clippy::large_enum_variant)]
pub(super) enum Handled {
    /// Answered (or refused, with a message that says what, why and what next).
    Done(Result<Response, String>),
    /// Not this area's: the request, for the next one.
    Pass(Request),
}

/// An area's handler.
type Area = fn(&mut StudioDemo, Request) -> Handled;

/// The areas, asked in this order.
const AREAS: [Area; 11] = [
    super::studio_lines::handle, // --- lines --- (before the takes: a take choice cuts first)
    studio_transport::handle,
    studio_takes::handle,
    studio_mixer::handle,
    studio_export::handle,
    studio_prompter::handle,
    studio_cleanup::handle,
    studio_tester::handle,
    studio_transcript::handle,
    // --- soundboard ---
    soundboard::handle,
    studio_models::handle,
];

/// The demo's studio.
pub struct StudioDemo {
    pub(super) transport: TransportDemo,
    pub(super) takes: TakesDemo,
    pub(super) mixer: MixerDemo,
    pub(super) export: ExportDemo,
    pub(super) prompter: PrompterDemo,
    pub(super) tester: TesterDemo,
    pub(super) transcript: TranscriptDemo,
    /// Events for subscribers, collected until the backend takes them.
    pub(super) events: Vec<Event>,
    // --- soundboard ---
    pub(super) soundboard: SoundboardDemo,
    // --- models / processing ---
    pub(super) models: ModelsDemo,
}

impl StudioDemo {
    /// A studio with a few takes, the last one stopped and edited, a script loaded and the mixer
    /// set up for a PodMic USB and one Wireless Micro transmitter.
    pub fn new() -> Self {
        let takes = TakesDemo::new();
        let transport = TransportDemo::new(&takes);
        StudioDemo {
            transport,
            takes,
            mixer: MixerDemo::new(),
            export: ExportDemo::new(),
            prompter: PrompterDemo::new(),
            tester: TesterDemo::default(),
            transcript: TranscriptDemo::default(),
            events: Vec::new(),
            // --- soundboard ---
            soundboard: SoundboardDemo::new(),
            // --- models / processing ---
            models: ModelsDemo::new(),
        }
    }

    /// Answers a studio request.
    pub fn handle(&mut self, req: Request) -> Result<Response, String> {
        let mut req = req;
        for area in AREAS {
            match area(self, req) {
                Handled::Done(r) => return r,
                Handled::Pass(r) => req = r,
            }
        }
        Err(format!(
            "The demo does not know the request {req:?}. Run the app with norse-voiced to use it."
        ))
    }

    /// The events since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub(super) fn emit(&mut self, e: Event) {
        self.events.push(e);
    }
}

impl Default for StudioDemo {
    fn default() -> Self {
        Self::new()
    }
}
