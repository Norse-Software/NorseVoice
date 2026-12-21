//! The microphone test in `--demo`: the audio sources (both simulated devices, a built-in input
//! and a Bluetooth headset, D17.30), the engine's state with listening through Bluetooth
//! headphones for the Wireless Micro (D17.32 point 12), and a meter stream of made-up speech.
//!
//! Nothing is opened: no audio device, no PipeWire. The readings are a function of the time since
//! the stream opened, and they come only while it is open (the app draws at the meter rate only
//! then, [`TesterDemo::tick`]).

use super::studio::{Handled, StudioDemo};
use crate::backend::{Incoming, MeterStream};
use nv_ipc::{
    AudioNode, AudioSource, AudioStatus, BluetoothProfile, Event, MeterPoint, MonitorMode,
    MonitorStatus, OutputInfo, OutputKind, Request, Response,
};
use std::time::{Duration, Instant};

/// The demo's meter rate: as fast as the service's ([`nv_ipc::MAX_METER_RATE`]).
const FRAME: Duration = Duration::from_millis(1000 / nv_ipc::MAX_METER_RATE as u64);

/// The demo's PodMic USB and Wireless Micro (as `demo/mod.rs` names them).
const PODMIC: &str = "sim-podmic-usb";
const WIRELESS: &str = "sim-wireless-micro";
/// A PipeWire source that is no Norse Voice device.
const BUILT_IN: &str = "pw:alsa_input.pci-0000_00_1f.3.analog-stereo";
const HEADSET: &str = "pw:bluez_input.demo-headset";

/// The open meter stream.
struct Stream {
    req: MeterStream,
    opened: Instant,
    /// Audio seconds of the last reading sent; `None` before the first.
    sent: Option<f64>,
}

/// The microphone test's demo state.
pub struct TesterDemo {
    stream: Option<Stream>,
    monitors: Vec<MonitorStatus>,
}

impl Default for TesterDemo {
    fn default() -> Self {
        TesterDemo {
            stream: None,
            monitors: vec![bluetooth_monitor()],
        }
    }
}

impl TesterDemo {
    /// Opens, replaces or closes the meter stream ([`crate::backend::Backend::meters`]). A source
    /// the demo does not know ends at once, as the service would refuse it.
    pub fn set_stream(&mut self, want: Option<MeterStream>) -> Vec<Incoming> {
        if self.stream.as_ref().map(|s| &s.req) == want.as_ref() {
            return Vec::new();
        }
        self.stream = None;
        let Some(req) = want else {
            return Vec::new();
        };
        if channels(&req.device).is_none() {
            return vec![Incoming::MetersEnded {
                why: format!(
                    "There is no audio source called {}. It may have been unplugged.",
                    req.device
                ),
                device: req.device,
            }];
        }
        self.stream = Some(Stream {
            req,
            opened: Instant::now(),
            sent: None,
        });
        Vec::new()
    }

    /// The next reading when one is due: the first at once, then one per [`FRAME`].
    pub fn frame(&mut self) -> Option<Incoming> {
        let s = self.stream.as_mut()?;
        let t = s.opened.elapsed().as_secs_f64();
        if s.sent.is_some_and(|last| t - last < FRAME.as_secs_f64()) {
            return None;
        }
        s.sent = Some(t);
        let points = readings(&s.req.device, t)
            .into_iter()
            .filter(|p| s.req.points.is_empty() || s.req.points.contains(&p.id))
            .collect();
        Some(Incoming::Event(Event::Meter {
            device: s.req.device.clone(),
            t,
            points,
        }))
    }

    /// How often the window must draw while the stream is open; `None` when it is closed.
    pub fn tick(&self) -> Option<Duration> {
        self.stream.as_ref().map(|_| FRAME)
    }

    fn status(&self) -> AudioStatus {
        let open = self.stream.as_ref().map(|s| s.req.device.clone());
        AudioStatus {
            running: open.is_some(),
            available: true,
            reason: None,
            backend: Some("fake".into()),
            pipewire_version: Some("1.2.7".into()),
            rate: open.is_some().then_some(48_000),
            nodes: open
                .map(|device| AudioNode {
                    channels: channels(&device),
                    node: None,
                    rate: Some(48_000),
                    error: None,
                    device,
                })
                .into_iter()
                .collect(),
            output: Some(OutputKind::Headphones),
            crashes: 0,
            monitors: self.monitors.clone(),
            playback: None,
            loop_measure: true,
        }
    }
}

/// The sources the demo lists.
fn sources() -> Vec<AudioSource> {
    let source = |name: &str, description: &str, channels: u16, device: Option<&str>| AudioSource {
        name: name.into(),
        serial: None,
        description: description.into(),
        channels: Some(channels),
        device: device.map(str::to_owned),
    };
    vec![
        source(
            "alsa_input.usb-demo-podmic-usb.mono-fallback",
            "PodMic USB",
            1,
            Some(PODMIC),
        ),
        source(
            "alsa_input.usb-demo-wireless-micro.analog-stereo",
            "Wireless Micro",
            2,
            Some(WIRELESS),
        ),
        source(
            "alsa_input.pci-0000_00_1f.3.analog-stereo",
            "Built-in Audio Analog Stereo",
            2,
            None,
        ),
        source("bluez_input.demo-headset", "Headset (Bluetooth)", 1, None),
    ]
}

/// Input channels of a source the demo knows.
fn channels(device: &str) -> Option<u16> {
    match device {
        PODMIC | HEADSET => Some(1),
        WIRELESS | BUILT_IN => Some(2),
        _ => None,
    }
}

/// Listening for the Wireless Micro: direct, through Bluetooth headphones (the delay shows,
/// nothing is blocked, D17.32 point 12).
fn bluetooth_monitor() -> MonitorStatus {
    MonitorStatus {
        device: WIRELESS.into(),
        enabled: true,
        mode: MonitorMode::Direct,
        level_db: -20.0,
        headphones_confirmed: true,
        feedback_tripped: false,
        latency_ms: Some(184.0),
        output: Some(OutputInfo {
            sink_name: Some("bluez_output.demo-headphones.1".into()),
            description: Some("Headphones (Bluetooth)".into()),
            kind: OutputKind::Headphones,
            port_name: None,
            is_bluetooth: true,
            bluetooth_profile: Some(BluetoothProfile::A2dp),
            is_default: true,
            latency_ms: Some(170),
            warnings: Vec::new(),
        }),
        warnings: Vec::new(),
        blocked_reason: None,
        requested_quantum: Some(256),
        actual_quantum: Some(256),
        realtime_priority: Some(true),
        lower_delay_available: Some(true),
    }
}

/// Made-up speech at audio time `t`: phrases of 2.4 s with 0.8 s pauses, syllables at about
/// 4 Hz. `level` is the loudest peak in dBFS.
fn speech(t: f64, level: f32) -> (f32, f32) {
    let phrase = t % 3.2;
    if phrase > 2.4 {
        return (-58.0, -62.0);
    }
    let syllable = ((t * 4.3 * std::f64::consts::TAU).sin().abs() as f32).powf(0.6);
    let swell = ((t * 0.7).sin() as f32) * 2.0;
    let peak = level - 14.0 * (1.0 - syllable) + swell;
    (peak, peak - 8.5)
}

/// One reading per channel of `device` at audio time `t`.
fn readings(device: &str, t: f64) -> Vec<MeterPoint> {
    let point = |id: &str, level: f32| {
        let (peak, rms) = speech(t, level);
        MeterPoint {
            id: id.into(),
            peak_db: peak,
            true_peak_db: Some(peak + 0.3),
            rms_db: rms,
            lufs_m: Some(rms + 1.5),
            lufs_s: Some(level - 11.0),
            clip: false,
        }
    };
    match device {
        // A good level: speech around −18 dBFS.
        PODMIC => vec![point("in.1", -9.0)],
        // TX1 good, TX2 far away from its speaker: too low.
        WIRELESS => vec![point("in.1", -10.0), point("in.2", -31.0)],
        // A laptop microphone: too low.
        BUILT_IN => vec![point("in.1", -28.0), point("in.2", -29.0)],
        HEADSET => vec![point("in.1", -12.0)],
        _ => Vec::new(),
    }
}

fn default_output(lower_delay: bool) -> OutputInfo {
    OutputInfo {
        sink_name: Some("alsa_output.demo-headphones".into()),
        description: Some("Headphones".into()),
        kind: OutputKind::Headphones,
        port_name: None,
        is_bluetooth: false,
        bluetooth_profile: None,
        is_default: true,
        latency_ms: Some(if lower_delay { 5 } else { 10 }),
        warnings: Vec::new(),
    }
}

fn known_device(device: &str) -> Result<(), String> {
    if sources()
        .iter()
        .any(|src| src.device.as_deref() == Some(device))
        || device
            .strip_prefix(nv_ipc::PW_SOURCE_PREFIX)
            .is_some_and(|pw| sources().iter().any(|src| src.name == pw))
    {
        Ok(())
    } else {
        Err(format!("There is no audio source called {device}."))
    }
}

fn set_monitor(
    s: &mut StudioDemo,
    device: String,
    enabled: bool,
    mode: MonitorMode,
    level_db: f32,
    headphones_confirmed: bool,
    lower_delay: bool,
) -> Result<Response, String> {
    known_device(&device)?;
    let existing = s
        .tester
        .monitors
        .iter()
        .find(|m| m.device == device)
        .cloned();
    let feedback_tripped = existing.as_ref().is_some_and(|m| m.feedback_tripped);
    let output = existing
        .as_ref()
        .and_then(|m| m.output.clone())
        .unwrap_or_else(|| default_output(lower_delay));
    let is_bt = output.is_bluetooth;
    let req_q = Some(if lower_delay { 128 } else { 256 });
    let (actual_enabled, blocked_reason, latency_ms) = if feedback_tripped && enabled {
        (
            false,
            Some(
                "Listening stopped because acoustic feedback was detected. Reset the feedback \
                 guard before enabling monitoring again."
                    .into(),
            ),
            None,
        )
    } else if enabled
        && matches!(output.kind, OutputKind::Speaker | OutputKind::Unknown)
        && !headphones_confirmed
    {
        (
            false,
            Some("Confirm that you are wearing headphones before turning listening on.".into()),
            None,
        )
    } else if !enabled {
        (false, None, None)
    } else if is_bt {
        (true, None, Some(184.0))
    } else {
        (true, None, Some(if lower_delay { 5.3 } else { 10.7 }))
    };
    let status = MonitorStatus {
        device,
        enabled: actual_enabled,
        mode,
        level_db: level_db.clamp(-60.0, 6.0),
        headphones_confirmed,
        feedback_tripped,
        latency_ms,
        output: Some(output),
        warnings: Vec::new(),
        blocked_reason,
        requested_quantum: req_q,
        actual_quantum: req_q,
        realtime_priority: Some(true),
        lower_delay_available: Some(true),
    };
    match s
        .tester
        .monitors
        .iter_mut()
        .find(|m| m.device == status.device)
    {
        Some(m) => *m = status.clone(),
        None => s.tester.monitors.push(status.clone()),
    }
    s.emit(Event::MonitorStatus {
        status: Box::new(status.clone()),
    });
    Ok(Response::MonitorStatus { status })
}

fn reset_feedback(s: &mut StudioDemo, device: String) -> Result<Response, String> {
    known_device(&device)?;
    let status = if let Some(m) = s.tester.monitors.iter_mut().find(|m| m.device == device) {
        m.enabled = false;
        m.feedback_tripped = false;
        m.blocked_reason = None;
        m.clone()
    } else {
        let fresh = MonitorStatus {
            device,
            enabled: false,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: false,
            feedback_tripped: false,
            latency_ms: None,
            output: Some(default_output(false)),
            warnings: Vec::new(),
            blocked_reason: None,
            requested_quantum: Some(256),
            actual_quantum: Some(256),
            realtime_priority: Some(true),
            lower_delay_available: Some(true),
        };
        s.tester.monitors.push(fresh.clone());
        fresh
    };
    s.emit(Event::MonitorStatus {
        status: Box::new(status.clone()),
    });
    Ok(Response::MonitorStatus { status })
}

/// Answers the engine's requests for the test: sources, status, monitoring, loop measurement
/// and retry. The meter stream does not go through requests ([`TesterDemo::set_stream`]).
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    let r = match req {
        Request::AudioSources => Ok(Response::AudioSources { sources: sources() }),
        Request::AudioStatus | Request::AudioRetry => Ok(Response::AudioStatus {
            status: s.tester.status(),
        }),
        Request::MonitorSet {
            device,
            enabled,
            mode,
            level_db,
            headphones_confirmed,
            sink: _,
            lower_delay,
        } => set_monitor(
            s,
            device,
            enabled,
            mode,
            level_db,
            headphones_confirmed,
            lower_delay,
        ),
        Request::MonitorResetFeedback { device } => reset_feedback(s, device),
        Request::LoopMeasure {
            device,
            sink: _,
            headphones_confirmed: _,
            lower_delay,
        } => known_device(&device).map(|()| Response::LoopMeasured {
            latency_ms: if lower_delay { 12.5 } else { 19.5 },
            sample_rate: 48_000,
            actual_quantum: Some(if lower_delay { 128 } else { 256 }),
            confidence: 0.82,
            peak_snr_db: 28.4,
            warnings: if device == WIRELESS {
                vec!["Bluetooth output adds delay.".into()]
            } else {
                Vec::new()
            },
        }),
        Request::Meters { .. } => {
            Err("A meter stream needs a connection of its own; the window opens one.".into())
        }
        other => return Handled::Pass(other),
    };
    Handled::Done(r)
}

/// What the loop measurement answers in tests.
#[cfg(test)]
pub fn loop_answer() -> crate::studio::state::LoopResult {
    crate::studio::state::LoopResult {
        latency_ms: 19.5,
        sample_rate: 48_000,
        quantum: Some(256),
        confidence: 0.82,
        peak_snr_db: 28.4,
        warnings: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(device: &str) -> Option<MeterStream> {
        Some(MeterStream {
            device: device.into(),
            points: Vec::new(),
        })
    }

    #[test]
    fn readings_come_only_while_the_stream_is_open() {
        let mut d = TesterDemo::default();
        assert!(d.frame().is_none() && d.tick().is_none(), "closed: nothing");
        assert!(d.set_stream(stream(WIRELESS)).is_empty());
        let Some(Incoming::Event(Event::Meter { device, points, .. })) = d.frame() else {
            panic!("the first reading comes at once");
        };
        assert_eq!(device, WIRELESS);
        assert_eq!(points.len(), 2, "one point per channel");
        assert!(d.frame().is_none(), "the next waits for its frame");
        assert_eq!(d.tick(), Some(FRAME));
        d.set_stream(None);
        assert!(d.frame().is_none() && d.tick().is_none(), "closed again");
    }

    #[test]
    fn an_unknown_source_ends_at_once() {
        let mut d = TesterDemo::default();
        let ended = d.set_stream(stream("pw:nothing"));
        assert!(matches!(ended.as_slice(), [Incoming::MetersEnded { .. }]));
        assert!(d.tick().is_none());
    }

    #[test]
    fn speech_pauses_and_stays_below_full_scale() {
        for i in 0..3200 {
            let (peak, rms) = speech(f64::from(i) / 1000.0, -9.0);
            assert!(peak < -0.1 && rms < peak, "{i}: {peak} {rms}");
        }
        assert!(speech(2.8, -9.0).0 < -50.0, "a pause between phrases");
    }
}
