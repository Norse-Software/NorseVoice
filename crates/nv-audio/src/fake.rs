//! A backend without PipeWire: synthetic signals on a fixed clock (research 04, section 2.3).
//!
//! Every [`Capture::read`] gives exactly one tick of audio (1/[`nv_ipc::MAX_METER_RATE`] s), so
//! a test that reads ten times has read a third of a second, however fast it ran. The engine
//! reads once per tick, so with this backend it also runs in real time.
//!
//! The command line form ([`FakeSpec::parse`]) is a comma separated list of `key=value`:
//! `signal=sine|square|silence`, `level=<dBFS>`, `hz=<Hz>`, `channels=<n>`,
//! `layout=merged|left|right` (which channels carry the signal; the others are silent),
//! `dropout=<start ms>+<length ms>` (silence and no samples at all for that span), and
//! `crash=<ms>` (the engine aborts after that much audio, to test what the service does then).
//! The default is a 1 kHz sine at -20 dBFS on two equal channels.

use crate::backend::{
    AudioBackend, AudioError, BackendInfo, Capture, Format, MonitorSink, Node, VirtualSource,
    select_node,
};
use crate::monitor::{
    BluetoothProfile, DEFAULT_MONITOR_QUANTUM, LOWER_DELAY_QUANTUM, OutputInfo, pull_from_ring,
};
use crate::proto::Target;
use nv_dsp::db_to_lin;
use nv_ipc::OutputKind;
use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The fake's sample rate.
pub const RATE: u32 = crate::SAMPLE_RATE;

/// What the fake channels carry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Signal {
    /// Nothing.
    Silence,
    /// A sine at `dbfs`.
    Sine {
        /// Frequency.
        hz: f64,
        /// Peak level in dBFS.
        dbfs: f64,
    },
    /// A square wave at full scale: it clips.
    Square {
        /// Frequency.
        hz: f64,
    },
}

/// Which channels carry the signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// All channels the same (a Wireless Micro in Merged mode).
    Merged,
    /// Only the first channel.
    Left,
    /// Only the second channel.
    Right,
}

/// A fake capture's recipe.
#[derive(Clone, Debug, PartialEq)]
pub struct FakeSpec {
    /// The signal.
    pub signal: Signal,
    /// Channels.
    pub channels: u16,
    /// Which carry it.
    pub layout: Layout,
    /// A gap without samples: (start, length) in frames.
    pub dropout: Option<(u64, u64)>,
    /// Abort the engine after this many frames.
    pub crash_after: Option<u64>,
}

impl Default for FakeSpec {
    fn default() -> Self {
        FakeSpec {
            signal: Signal::Sine {
                hz: 1000.0,
                dbfs: -20.0,
            },
            channels: 2,
            layout: Layout::Merged,
            dropout: None,
            crash_after: None,
        }
    }
}

fn ms(text: &str, key: &str) -> Result<u64, String> {
    let v: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("{key}={text} is not a number of milliseconds"))?;
    if !(0.0..=86_400_000.0).contains(&v) {
        return Err(format!("{key}={text} is out of range"));
    }
    Ok((v * f64::from(RATE) / 1000.0) as u64)
}

impl FakeSpec {
    /// Parses the command line form (see the module documentation). An empty text is the default.
    pub fn parse(text: &str) -> Result<FakeSpec, String> {
        let mut spec = FakeSpec::default();
        let (mut kind, mut hz, mut level) = ("sine", 1000.0, -20.0);
        for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part
                .split_once('=')
                .ok_or_else(|| format!("{part} is not key=value"))?;
            let num = |v: &str| {
                v.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| format!("{key}={v} is not a number"))
            };
            match key.trim() {
                "signal" => {
                    kind = match value.trim() {
                        "sine" => "sine",
                        "square" => "square",
                        "silence" => "silence",
                        other => {
                            return Err(format!("signal={other}: use sine, square or silence"));
                        }
                    }
                }
                "hz" => hz = num(value)?.clamp(1.0, f64::from(RATE) / 2.0),
                "level" => level = num(value)?.clamp(-120.0, 0.0),
                "channels" => {
                    spec.channels = value
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|c| (1..=8).contains(c))
                        .ok_or_else(|| format!("channels={value}: use 1 to 8"))?;
                }
                "layout" => {
                    spec.layout = match value.trim() {
                        "merged" => Layout::Merged,
                        "left" => Layout::Left,
                        "right" => Layout::Right,
                        other => return Err(format!("layout={other}: use merged, left or right")),
                    }
                }
                "dropout" => {
                    let (start, len) = value
                        .split_once('+')
                        .ok_or_else(|| format!("dropout={value}: use <start ms>+<length ms>"))?;
                    spec.dropout = Some((ms(start, "dropout")?, ms(len, "dropout")?));
                }
                "crash" => spec.crash_after = Some(ms(value, "crash")?),
                other => return Err(format!("unknown fake setting {other}")),
            }
        }
        spec.signal = match kind {
            "square" => Signal::Square { hz },
            "silence" => Signal::Silence,
            _ => Signal::Sine { hz, dbfs: level },
        };
        Ok(spec)
    }
}

/// Simulated acoustic loopback configuration for [`FakeBackend`] (L3 headless testing).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoopbackSimConfig {
    /// Round-trip delay in samples at [`RATE`] Hz (for example `937` -> `19.5208 ms`).
    pub delay_samples: usize,
    /// Optional additive white noise SNR in dB relative to `signal_rms` (for example `-10.0`).
    pub snr_db: Option<f32>,
    /// Reference RMS amplitude used to calibrate `snr_db` (defaults to `-12 dBFS` sine RMS).
    pub signal_rms: f32,
    /// Deterministic PRNG seed for noise generation.
    pub seed: u64,
}

impl LoopbackSimConfig {
    /// Creates a noiseless loopback simulation delaying output-to-input by `delay_samples`.
    pub fn new(delay_samples: usize) -> Self {
        Self {
            delay_samples,
            snr_db: None,
            signal_rms: db_to_lin(-12.0) * std::f32::consts::FRAC_1_SQRT_2,
            seed: 0x5EED_CAFE_1234_5678,
        }
    }

    /// Sets additive noise SNR in dB relative to `signal_rms` (e.g. `-10.0`).
    pub fn with_snr_db(mut self, snr_db: f32) -> Self {
        self.snr_db = Some(snr_db);
        self
    }
}

#[derive(Clone, Default)]
struct SharedLoopbackRing(Arc<Mutex<Option<rtrb::Consumer<f32>>>>);

impl fmt::Debug for SharedLoopbackRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedLoopbackRing").finish_non_exhaustive()
    }
}

type SharedMonitorRing = Arc<Mutex<Option<rtrb::Consumer<f32>>>>;

/// Test handle for inspecting stereo `f32` audio pushed to [`FakeMonitorSink`]s opened on a
/// [`FakeBackend`].
#[derive(Clone, Default, Debug)]
pub struct FakeMonitorCapture {
    rings: Arc<Mutex<Vec<SharedMonitorRing>>>,
    dropped_tail: Arc<Mutex<Vec<f32>>>,
}

impl FakeMonitorCapture {
    /// Drains all currently queued and previously dropped monitor samples into a newly allocated `Vec<f32>`.
    pub fn drain(&self) -> Vec<f32> {
        let mut out = Vec::new();
        {
            let mut tail = self.dropped_tail.lock().unwrap_or_else(|p| p.into_inner());
            out.append(&mut *tail);
        }
        let rings = self.rings.lock().unwrap_or_else(|p| p.into_inner());
        for ring_arc in rings.iter() {
            let mut guard = ring_arc.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ring) = guard.as_mut() {
                let n = ring.slots();
                if n > 0
                    && let Ok(chunk) = ring.read_chunk(n)
                {
                    let (a, b) = chunk.as_slices();
                    out.extend_from_slice(a);
                    out.extend_from_slice(b);
                    chunk.commit_all();
                }
            }
        }
        out
    }
}

/// Test handle on the "Norse Voice Mix" sources a [`FakeBackend`] published: reads what a
/// program choosing the source would hear.
#[derive(Clone, Default, Debug)]
pub struct FakeVirtualSources {
    ring: SharedMonitorRing,
    open: Arc<AtomicBool>,
    opens: Arc<AtomicUsize>,
    name: Arc<Mutex<Option<(String, String)>>>,
    gone: Arc<AtomicBool>,
}

impl FakeVirtualSources {
    /// Takes the published source away, as a PipeWire restart does.
    pub fn take_away(&self) {
        self.gone.store(true, Ordering::Release);
    }

    /// Takes every stereo sample queued for the source now (as its reader would).
    pub fn drain(&self) -> Vec<f32> {
        let mut out = Vec::new();
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ring) = guard.as_mut() {
            let n = ring.slots();
            if n > 0
                && let Ok(chunk) = ring.read_chunk(n)
            {
                let (a, b) = chunk.as_slices();
                out.extend_from_slice(a);
                out.extend_from_slice(b);
                chunk.commit_all();
            }
        }
        out
    }

    /// Reads exactly `frames` stereo frames, as PipeWire would for one reader: what is queued,
    /// then silence when it runs short.
    pub fn pull(&self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * 2];
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ring) = guard.as_mut() {
            let n = ring.slots().min(out.len());
            if n > 0
                && let Ok(chunk) = ring.read_chunk(n)
            {
                let (a, b) = chunk.as_slices();
                out[..a.len()].copy_from_slice(a);
                out[a.len()..a.len() + b.len()].copy_from_slice(b);
                chunk.commit_all();
            }
        }
        out
    }

    /// True while a source is published.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// How many times a source was published.
    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::Relaxed)
    }

    /// The published `(node.name, node.description)`, while open.
    pub fn name(&self) -> Option<(String, String)> {
        self.name.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// A published fake source: its ring is read by [`FakeVirtualSources::drain`].
struct FakeVirtualSource {
    handle: FakeVirtualSources,
    name: String,
}

impl VirtualSource for FakeVirtualSource {
    fn node_name(&self) -> String {
        self.name.clone()
    }

    fn is_ended(&self) -> bool {
        self.handle.gone.load(Ordering::Acquire)
    }
}

impl Drop for FakeVirtualSource {
    fn drop(&mut self) {
        *self.handle.ring.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.handle.name.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.handle.open.store(false, Ordering::Release);
    }
}

/// The fake backend.
#[derive(Clone, Debug)]
pub struct FakeBackend {
    /// What every capture carries.
    pub spec: FakeSpec,
    /// PipeWire-like source nodes reported by [`AudioBackend::nodes`] and matched by
    /// [`Target::Node`] (and optionally [`Target::Usb`]).
    pub nodes: Vec<Node>,
    /// Simulated output sinks reported by [`AudioBackend::outputs`] for monitor safety checks.
    pub outputs: Vec<OutputInfo>,
    /// Simulated output stream latency in milliseconds.
    pub monitor_latency_ms: f32,
    /// Whether real-time scheduling (`RT_PROCESS`) is simulated as active (`128` quantum allowed).
    pub realtime_scheduling: bool,
    /// Simulated actual graph quantum (`None` mirrors the requested quantum, e.g. `Some(1024)`
    /// simulates another PipeWire client raising the graph quantum).
    pub actual_quantum: Option<u32>,
    /// Optional acoustic loopback delay + noise simulator between `FakeMonitorSink` and `FakeCapture`.
    pub loopback_sim: Option<LoopbackSimConfig>,
    loopback_ring: SharedLoopbackRing,
    capture_opens: Arc<AtomicUsize>,
    monitor_opens: Arc<AtomicUsize>,
    monitor_capture: Option<FakeMonitorCapture>,
    virtual_sources: FakeVirtualSources,
}

impl Default for FakeBackend {
    fn default() -> Self {
        FakeBackend::new(FakeSpec::default())
    }
}

impl FakeBackend {
    /// A default fake wired-headphones output sink (safe for monitoring without extra confirmation).
    pub fn default_headphones_output() -> OutputInfo {
        OutputInfo {
            sink_name: Some("fake-headphones".into()),
            description: Some("Fake Wired Headphones".into()),
            kind: OutputKind::Headphones,
            port_name: Some("analog-output-headphones".into()),
            is_bluetooth: false,
            bluetooth_profile: None,
            is_default: true,
            latency_ms: None,
            warnings: Vec::new(),
        }
    }

    /// A simulated speaker output sink (requires headphone confirmation before monitoring).
    pub fn speaker_output() -> OutputInfo {
        OutputInfo {
            sink_name: Some("fake-speakers".into()),
            description: Some("Fake Built-in Speakers".into()),
            kind: OutputKind::Speaker,
            port_name: Some("analog-output-speaker".into()),
            is_bluetooth: false,
            bluetooth_profile: None,
            is_default: true,
            latency_ms: None,
            warnings: vec![OutputInfo::speaker_warning().into()],
        }
    }

    /// A simulated Bluetooth A2DP headphones output sink (emits latency/echo warning).
    pub fn bluetooth_a2dp_output() -> OutputInfo {
        OutputInfo {
            sink_name: Some("bluez_output.fake_bt.a2dp-sink".into()),
            description: Some("Fake Bluetooth Headphones (A2DP)".into()),
            kind: OutputKind::Headphones,
            port_name: None,
            is_bluetooth: true,
            bluetooth_profile: Some(BluetoothProfile::A2dp),
            is_default: true,
            latency_ms: Some(180),
            warnings: vec![OutputInfo::bluetooth_a2dp_warning().into()],
        }
    }

    /// A simulated Bluetooth HFP headset output sink (emits HFP quality/echo warning).
    pub fn bluetooth_hfp_output() -> OutputInfo {
        OutputInfo {
            sink_name: Some("bluez_output.fake_bt.handsfree-headset".into()),
            description: Some("Fake Bluetooth Headset (HFP)".into()),
            kind: OutputKind::Headphones,
            port_name: None,
            is_bluetooth: true,
            bluetooth_profile: Some(BluetoothProfile::Hfp),
            is_default: true,
            latency_ms: Some(60),
            warnings: vec![OutputInfo::bluetooth_hfp_warning().into()],
        }
    }

    /// A simulated unknown output sink (requires headphone confirmation).
    pub fn unknown_output() -> OutputInfo {
        OutputInfo {
            sink_name: Some("fake-unknown-sink".into()),
            description: Some("Fake Generic Output".into()),
            kind: OutputKind::Unknown,
            port_name: None,
            is_bluetooth: false,
            bluetooth_profile: None,
            is_default: true,
            latency_ms: None,
            warnings: vec![OutputInfo::unknown_output_warning().into()],
        }
    }

    /// A default fake source node (`fake-mic`) matching `channels`.
    pub fn default_node(channels: u16) -> Node {
        let mut props = BTreeMap::new();
        props.insert("node.name".into(), "fake-mic".into());
        props.insert("node.description".into(), "Fake Microphone".into());
        props.insert("object.serial".into(), "1".into());
        props.insert("media.class".into(), "Audio/Source/Virtual".into());
        props.insert("audio.channels".into(), channels.to_string());
        Node {
            id: 1,
            name: "fake-mic".into(),
            channels: Some(channels),
            props,
            device_props: BTreeMap::new(),
        }
    }

    /// A backend whose captures follow `spec`, advertising one default fake source node and
    /// wired headphones output.
    pub fn new(spec: FakeSpec) -> FakeBackend {
        let nodes = vec![FakeBackend::default_node(spec.channels)];
        FakeBackend {
            spec,
            nodes,
            outputs: vec![FakeBackend::default_headphones_output()],
            monitor_latency_ms: 256.0 * 1000.0 / RATE as f32,
            realtime_scheduling: false,
            actual_quantum: None,
            loopback_sim: None,
            loopback_ring: SharedLoopbackRing::default(),
            capture_opens: Arc::new(AtomicUsize::new(0)),
            monitor_opens: Arc::new(AtomicUsize::new(0)),
            monitor_capture: None,
            virtual_sources: FakeVirtualSources::default(),
        }
    }

    /// A backend with an explicit list of source nodes.
    pub fn with_nodes(spec: FakeSpec, nodes: Vec<Node>) -> FakeBackend {
        FakeBackend {
            spec,
            nodes,
            outputs: vec![FakeBackend::default_headphones_output()],
            monitor_latency_ms: 256.0 * 1000.0 / RATE as f32,
            realtime_scheduling: false,
            actual_quantum: None,
            loopback_sim: None,
            loopback_ring: SharedLoopbackRing::default(),
            capture_opens: Arc::new(AtomicUsize::new(0)),
            monitor_opens: Arc::new(AtomicUsize::new(0)),
            monitor_capture: None,
            virtual_sources: FakeVirtualSources::default(),
        }
    }

    /// A backend with explicit source nodes and output sinks.
    pub fn with_outputs(spec: FakeSpec, nodes: Vec<Node>, outputs: Vec<OutputInfo>) -> FakeBackend {
        FakeBackend {
            spec,
            nodes,
            outputs,
            monitor_latency_ms: 256.0 * 1000.0 / RATE as f32,
            realtime_scheduling: false,
            actual_quantum: None,
            loopback_sim: None,
            loopback_ring: SharedLoopbackRing::default(),
            capture_opens: Arc::new(AtomicUsize::new(0)),
            monitor_opens: Arc::new(AtomicUsize::new(0)),
            monitor_capture: None,
            virtual_sources: FakeVirtualSources::default(),
        }
    }

    /// Enables capturing all stereo `f32` audio pushed to any [`FakeMonitorSink`] opened by
    /// this backend and returns a shared [`FakeMonitorCapture`] handle.
    pub fn enable_monitor_capture(&mut self) -> FakeMonitorCapture {
        let cap = self
            .monitor_capture
            .get_or_insert_with(FakeMonitorCapture::default);
        cap.clone()
    }

    /// The handle on the "Norse Voice Mix" sources this backend publishes.
    pub fn virtual_sources(&self) -> FakeVirtualSources {
        self.virtual_sources.clone()
    }

    /// Returns a cloned atomic counter incremented every time [`AudioBackend::open`] succeeds.
    pub fn capture_opens_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.capture_opens)
    }

    /// Returns a cloned atomic counter incremented every time [`AudioBackend::open_monitor`] succeeds.
    pub fn monitor_opens_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.monitor_opens)
    }
}

/// Fake monitoring output sink consuming stereo `f32` samples from an `rtrb` ringbuffer without
/// touching PipeWire or real audio hardware.
pub struct FakeMonitorSink {
    ring: Arc<Mutex<Option<rtrb::Consumer<f32>>>>,
    dropped_tail: Option<Arc<Mutex<Vec<f32>>>>,
    output: OutputInfo,
    latency_ms: f32,
    requested_quantum: u32,
    actual_quantum: Option<u32>,
    realtime_active: bool,
    underruns: AtomicU64,
}

impl FakeMonitorSink {
    /// Creates a fake sink backed by `ring`.
    pub fn new(output: OutputInfo, latency_ms: f32, ring: rtrb::Consumer<f32>) -> Self {
        Self::with_quantum(
            output,
            latency_ms,
            DEFAULT_MONITOR_QUANTUM,
            Some(DEFAULT_MONITOR_QUANTUM),
            false,
            Arc::new(Mutex::new(Some(ring))),
            None,
        )
    }

    fn with_quantum(
        output: OutputInfo,
        latency_ms: f32,
        requested_quantum: u32,
        actual_quantum: Option<u32>,
        realtime_active: bool,
        ring: Arc<Mutex<Option<rtrb::Consumer<f32>>>>,
        dropped_tail: Option<Arc<Mutex<Vec<f32>>>>,
    ) -> Self {
        Self {
            ring,
            dropped_tail,
            output,
            latency_ms,
            requested_quantum,
            actual_quantum,
            realtime_active,
            underruns: AtomicU64::new(0),
        }
    }

    /// Drains all currently queued interleaved stereo samples into `out` (test helper).
    pub fn drain_available(&mut self, out: &mut Vec<f32>) -> usize {
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        let Some(ring) = guard.as_mut() else {
            return 0;
        };
        let n = ring.slots();
        if n > 0
            && let Ok(chunk) = ring.read_chunk(n)
        {
            let (a, b) = chunk.as_slices();
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            chunk.commit_all();
        }
        n
    }
}

impl Drop for FakeMonitorSink {
    fn drop(&mut self) {
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tail) = &self.dropped_tail
            && let Some(ring) = guard.as_mut()
        {
            let n = ring.slots();
            if n > 0
                && let Ok(chunk) = ring.read_chunk(n)
            {
                let (a, b) = chunk.as_slices();
                let mut t = tail.lock().unwrap_or_else(|p| p.into_inner());
                t.extend_from_slice(a);
                t.extend_from_slice(b);
                chunk.commit_all();
            }
        }
        *guard = None;
    }
}

impl MonitorSink for FakeMonitorSink {
    fn output_info(&self) -> OutputInfo {
        self.output.clone()
    }

    fn format(&self) -> Format {
        Format {
            rate: RATE,
            channels: 2,
        }
    }

    fn requested_quantum(&self) -> u32 {
        self.requested_quantum
    }

    fn actual_quantum(&self) -> Option<u32> {
        self.actual_quantum
    }

    fn realtime_active(&self) -> bool {
        self.realtime_active
    }

    fn latency_ms(&self) -> Option<f32> {
        Some(
            self.output
                .latency_ms
                .map_or(self.latency_ms, |bt| self.latency_ms + bt as f32),
        )
    }

    fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn pull_into(&mut self, out: &mut [f32]) -> usize {
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        let Some(ring) = guard.as_mut() else {
            out.fill(0.0);
            return 0;
        };
        pull_from_ring(ring, out, &self.underruns)
    }
}

impl AudioBackend for FakeBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "fake",
            version: None,
        }
    }

    /// The configured nodes, plus the published mix source while it exists (as PipeWire lists
    /// it), so tests can check that the engine never captures it.
    fn nodes(&mut self) -> Result<Vec<Node>, AudioError> {
        let mut nodes = self.nodes.clone();
        if let Some((name, description)) = self.virtual_sources.name() {
            let mut props = BTreeMap::new();
            props.insert("node.name".into(), name.clone());
            props.insert("node.description".into(), description);
            props.insert("media.class".into(), "Audio/Source".into());
            props.insert("audio.channels".into(), "2".into());
            nodes.push(Node {
                id: 9_000,
                name,
                channels: Some(2),
                props,
                device_props: BTreeMap::new(),
            });
        }
        Ok(nodes)
    }

    /// Opens synthetic or node targets: [`Target::Node`] resolves against [`Self::nodes`] using
    /// the same rules as the real PipeWire backend; [`Target::Usb`] and [`Target::Synthetic`]
    /// always succeed so tests without USB node fixtures keep working.
    fn open(&mut self, target: &Target) -> Result<Box<dyn Capture>, AudioError> {
        let (node, channels) = match target {
            Target::Synthetic => (None, self.spec.channels),
            Target::Usb { .. } => {
                let matched = self.nodes.iter().find(|n| n.matches(target));
                (
                    matched.map(|n| n.name.clone()),
                    matched
                        .and_then(Node::channel_count)
                        .unwrap_or(self.spec.channels),
                )
            }
            Target::Node { .. } => {
                let nodes = self.nodes()?;
                let matched = select_node(&nodes, target)?;
                (
                    Some(matched.name.clone()),
                    matched.channel_count().unwrap_or(self.spec.channels),
                )
            }
        };
        let mut spec = self.spec.clone();
        spec.channels = channels;
        let loopback = self.loopback_sim.map(|sim| {
            let noise_rms = sim
                .snr_db
                .map_or(0.0, |snr| sim.signal_rms * 10f32.powf(-snr / 20.0));
            FakeLoopbackCapture {
                ring: Arc::clone(&self.loopback_ring.0),
                delay_line: vec![0.0; sim.delay_samples],
                delay_pos: 0,
                noise_rms,
                rng: sim.seed.max(1),
            }
        });
        self.capture_opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FakeCapture {
            spec,
            frame: 0,
            node,
            actual_quantum: self.actual_quantum.or(Some(DEFAULT_MONITOR_QUANTUM)),
            realtime_active: self.realtime_scheduling,
            loopback,
        }))
    }

    fn outputs(&mut self) -> Result<Vec<OutputInfo>, AudioError> {
        Ok(self.outputs.clone())
    }

    fn open_monitor(
        &mut self,
        sink_name: Option<&str>,
        ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        self.open_monitor_with_quantum(sink_name, ring, DEFAULT_MONITOR_QUANTUM)
    }

    fn open_monitor_with_quantum(
        &mut self,
        sink_name: Option<&str>,
        ring: rtrb::Consumer<f32>,
        quantum: u32,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        let output = self
            .inspect_output(sink_name)?
            .unwrap_or_else(OutputInfo::default);
        let requested_quantum = if quantum == LOWER_DELAY_QUANTUM && self.realtime_scheduling {
            LOWER_DELAY_QUANTUM
        } else {
            DEFAULT_MONITOR_QUANTUM
        };
        let actual_quantum = self.actual_quantum.or(Some(requested_quantum));
        let default_256_ms = 256.0 * 1000.0 / RATE as f32;
        let latency_ms = if (self.monitor_latency_ms - default_256_ms).abs() < 0.01 {
            actual_quantum.unwrap_or(requested_quantum) as f32 * 1000.0 / RATE as f32
        } else {
            self.monitor_latency_ms
        };
        let ring_arc = if self.loopback_sim.is_some() {
            *self
                .loopback_ring
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(ring);
            Arc::clone(&self.loopback_ring.0)
        } else {
            Arc::new(Mutex::new(Some(ring)))
        };
        let dropped_tail = if let Some(cap) = &self.monitor_capture {
            cap.rings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(Arc::clone(&ring_arc));
            Some(Arc::clone(&cap.dropped_tail))
        } else {
            None
        };
        self.monitor_opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FakeMonitorSink::with_quantum(
            output,
            latency_ms,
            requested_quantum,
            actual_quantum,
            self.realtime_scheduling,
            ring_arc,
            dropped_tail,
        )))
    }

    fn open_virtual_source(
        &mut self,
        name: &str,
        description: &str,
        ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn VirtualSource>, AudioError> {
        let handle = self.virtual_sources.clone();
        *handle.ring.lock().unwrap_or_else(|p| p.into_inner()) = Some(ring);
        *handle.name.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((name.to_owned(), description.to_owned()));
        handle.gone.store(false, Ordering::Release);
        handle.open.store(true, Ordering::Release);
        handle.opens.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FakeVirtualSource {
            handle,
            name: name.to_owned(),
        }))
    }

    fn realtime_available(&self) -> bool {
        self.realtime_scheduling
    }
}

struct FakeLoopbackCapture {
    ring: Arc<Mutex<Option<rtrb::Consumer<f32>>>>,
    delay_line: Vec<f32>,
    delay_pos: usize,
    noise_rms: f32,
    rng: u64,
}

impl FakeLoopbackCapture {
    #[inline]
    fn next_u01(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        ((x >> 40) as f32) / ((1u32 << 24) as f32)
    }

    #[inline]
    fn next_noise(&mut self) -> f32 {
        if self.noise_rms <= 0.0 {
            return 0.0;
        }
        // Central limit approximation (variance 1.0) from 12 uniform [0, 1) draws.
        let mut sum = -6.0f32;
        for _ in 0..12 {
            sum += self.next_u01();
        }
        sum * self.noise_rms
    }

    fn pull_and_delay(&mut self, frames: usize, out_mono: &mut Vec<f32>) {
        out_mono.clear();
        let mut guard = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        let mut pulled_frames = 0usize;
        if let Some(ring) = guard.as_mut() {
            let avail_frames = (ring.slots() / 2).min(frames);
            if avail_frames > 0
                && let Ok(chunk) = ring.read_chunk(avail_frames * 2)
            {
                let (a, b) = chunk.as_slices();
                let mut iter = a.iter().chain(b.iter());
                for _ in 0..avail_frames {
                    let l = *iter.next().unwrap_or(&0.0);
                    let r = *iter.next().unwrap_or(&0.0);
                    out_mono.push(0.5 * (l + r));
                }
                chunk.commit_all();
                pulled_frames = avail_frames;
            }
        }
        drop(guard);
        while pulled_frames < frames {
            out_mono.push(0.0);
            pulled_frames += 1;
        }
        for s in out_mono.iter_mut() {
            let delayed = if self.delay_line.is_empty() {
                *s
            } else {
                let d = self.delay_line[self.delay_pos];
                self.delay_line[self.delay_pos] = *s;
                self.delay_pos += 1;
                if self.delay_pos == self.delay_line.len() {
                    self.delay_pos = 0;
                }
                d
            };
            *s = delayed + self.next_noise();
        }
    }
}

/// A fake capture.
pub struct FakeCapture {
    spec: FakeSpec,
    /// Frames made so far (the fixed clock).
    frame: u64,
    node: Option<String>,
    actual_quantum: Option<u32>,
    realtime_active: bool,
    loopback: Option<FakeLoopbackCapture>,
}

impl FakeCapture {
    /// Frames of one tick.
    pub const TICK: u64 = (RATE / nv_ipc::MAX_METER_RATE) as u64;

    fn sample(&self, n: u64) -> f32 {
        let t = n as f64 / f64::from(RATE);
        match self.spec.signal {
            Signal::Silence => 0.0,
            Signal::Sine { hz, dbfs } => (10f64.powf(dbfs / 20.0) * (TAU * hz * t).sin()) as f32,
            Signal::Square { hz } => {
                if (hz * t).fract() < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
        }
    }
}

impl Capture for FakeCapture {
    fn format(&self) -> Option<Format> {
        Some(Format {
            rate: RATE,
            channels: self.spec.channels,
        })
    }

    /// Aborts the whole process once `crash=` is reached: that is the point of it.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
        if self.spec.crash_after.is_some_and(|at| self.frame >= at) {
            eprintln!("norse-voice-engine: the fake backend crashes now (crash= was given)");
            std::process::abort();
        }
        let channels = usize::from(self.spec.channels);
        let mut lb_mono = Vec::new();
        if let Some(lb) = self.loopback.as_mut() {
            lb.pull_and_delay(Self::TICK as usize, &mut lb_mono);
        }
        for (idx, n) in (self.frame..self.frame + Self::TICK).enumerate() {
            if self
                .spec
                .dropout
                .is_some_and(|(start, len)| n >= start && n < start + len)
            {
                continue; // a gap: no samples at all, as when a device stalls
            }
            let x = self.sample(n) + lb_mono.get(idx).copied().unwrap_or(0.0);
            for c in 0..channels {
                let on = match self.spec.layout {
                    Layout::Merged => true,
                    Layout::Left => c == 0,
                    Layout::Right => c == 1,
                };
                out.push(if on { x } else { 0.0 });
            }
        }
        self.frame += Self::TICK;
        Ok(())
    }

    fn node(&self) -> Option<String> {
        self.node.clone()
    }

    fn actual_quantum(&self) -> Option<u32> {
        self.actual_quantum
    }

    fn realtime_active(&self) -> bool {
        self.realtime_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spec_reads_like_the_documentation() {
        assert_eq!(FakeSpec::parse("").unwrap(), FakeSpec::default());
        let s = FakeSpec::parse("signal=square, hz=100, layout=left, crash=500, dropout=100+50")
            .unwrap();
        assert_eq!(s.signal, Signal::Square { hz: 100.0 });
        assert_eq!(s.layout, Layout::Left);
        assert_eq!(s.crash_after, Some(24_000));
        assert_eq!(s.dropout, Some((4_800, 2_400)));
        assert!(FakeSpec::parse("signal=noise").is_err());
        assert!(FakeSpec::parse("channels=0").is_err());
        assert!(FakeSpec::parse("level").is_err());
        assert!(FakeSpec::parse("crash=-5").is_err());
    }

    #[test]
    fn one_read_is_one_tick_and_the_layout_is_kept() {
        let mut b = FakeBackend::new(FakeSpec::parse("layout=right,level=-6").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let mut out = Vec::new();
        cap.read(&mut out).unwrap();
        assert_eq!(out.len(), 1600 * 2);
        assert!(out.chunks(2).all(|f| f[0] == 0.0));
        assert!(out.chunks(2).any(|f| f[1] != 0.0));
    }

    #[test]
    fn a_dropout_gives_no_samples() {
        let mut b = FakeBackend::new(FakeSpec::parse("dropout=0+40").unwrap());
        let mut cap = b.open(&Target::Synthetic).unwrap();
        let mut out = Vec::new();
        cap.read(&mut out).unwrap(); // 0..33 ms: all inside the gap
        assert!(out.is_empty());
        cap.read(&mut out).unwrap(); // 33..67 ms: 40 ms on, the rest has samples
        assert_eq!(out.len(), (3200 - 1920) * 2);
    }

    fn fake_node(id: u32, name: &str, serial: &str, desc: &str, channels: u16) -> Node {
        let mut props = BTreeMap::new();
        props.insert("node.name".into(), name.into());
        props.insert("node.description".into(), desc.into());
        props.insert("object.serial".into(), serial.into());
        props.insert("media.class".into(), "Audio/Source".into());
        Node {
            id,
            name: name.into(),
            channels: Some(channels),
            props,
            device_props: BTreeMap::new(),
        }
    }

    #[test]
    fn node_targets_resolve_against_fake_nodes_and_overlay_usb() {
        let mut rode = fake_node(
            10,
            "alsa_input.usb-RODE_PodMic_USB-00.mono-fallback",
            "101",
            "PodMic USB Mono",
            1,
        );
        rode.device_props
            .insert("device.vendor.id".into(), "0x19f7".into());
        rode.device_props
            .insert("device.product.id".into(), "0x004a".into());
        rode.device_props.insert(
            "device.sysfs.path".into(),
            "/devices/pci0000:00/usb3/3-2/3-2:1.0/sound/card1".into(),
        );
        let generic = fake_node(
            11,
            "alsa_input.pci-0000_00_1f.3.analog-stereo",
            "102",
            "Laptop Microphone",
            2,
        );
        let mut b = FakeBackend::with_nodes(FakeSpec::default(), vec![rode, generic]);
        assert_eq!(b.nodes().unwrap().len(), 2);

        // Generic PipeWire source by name (no RØDE metadata).
        let cap = b
            .open(&Target::Node {
                name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                serial: None,
            })
            .unwrap();
        assert_eq!(
            cap.node().as_deref(),
            Some("alsa_input.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(cap.format().unwrap().channels, 2);

        // RØDE device opened via USB overlay target picks up its mono channel count and node.
        let cap = b
            .open(&Target::Usb {
                vendor: 0x19f7,
                product: 0x004a,
                port: "3-2".into(),
            })
            .unwrap();
        assert_eq!(
            cap.node().as_deref(),
            Some("alsa_input.usb-RODE_PodMic_USB-00.mono-fallback")
        );
        assert_eq!(cap.format().unwrap().channels, 1);

        // Missing PipeWire node returns a plain-English error.
        let err = b
            .open(&Target::Node {
                name: "no-such-mic".into(),
                serial: None,
            })
            .err()
            .unwrap();
        assert!(err.0.contains("no-such-mic"), "{err}");
    }
}
