//! The PipeWire backend: capture only (phase 3).
//!
//! Uses only functions that PipeWire 0.3.43 has (Slackware 15.0 ships 0.3.44): the release build
//! links against that version, so a newer function is a link error there. The one newer field that
//! is read, `pw_buffer.requested` (0.3.49), is only trusted when the running PipeWire has it (see
//! [`Demand`]). One `pw_stream` per device, with all of the device's channels interleaved (one
//! callback per cycle keeps the channels in step). pipewire-rs 0.10 has no `pw_filter` wrapper,
//! so the plan's filter node (H3) is a stream for now; for capture alone that is the same.
//!
//! What the stream asks for, and what it never does:
//!
//! * `target.object` (and the older `node.target`) name the device's own node; with
//!   `node.dont-reconnect` and `DONT_RECONNECT` the stream ends rather than moving to another
//!   microphone when the device goes away.
//! * `node.latency = 1024/48000`: a wish that does not pull the graph down. No
//!   `node.force-quantum`, no `node.exclusive`, no `api.alsa.*`, no rate.
//! * The format is F32LE at [`crate::SAMPLE_RATE`] (48 kHz), with channels left open so it gets
//!   the device's channels (`stream.dont-remix`) and PipeWire resamples if the device differs.
//!
//! The process callback uses [`pw::stream::StreamFlags::RT_PROCESS`] so PipeWire invokes it
//! directly on the real-time data thread. It copies the samples into a lock-free ring (`rtrb`)
//! and does nothing else: no allocation, no lock, no I/O. A cycle that does not fit in the ring
//! is dropped whole and its frames are counted.

use crate::backend::{
    AudioBackend, AudioError, BackendInfo, Capture, Format, MonitorSink, Node, VirtualSource,
    channels_from_props, select_node,
};
use crate::monitor::{DEFAULT_MONITOR_QUANTUM, LOWER_DELAY_QUANTUM, OutputInfo};
use crate::proto::Target;
use pipewire as pw;
use pw::spa;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long one question to PipeWire may take before we give up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The ring between the callback and the meter: a second of eight channels at 48 kHz, so a slow
/// meter thread loses nothing.
const RING: usize = 1 << 19;

/// The latency we ask for while only metering (research 04, section 2.2).
const METER_LATENCY: &str = "1024/48000";
const METER_QUANTUM: usize = 1024;

/// Playback channels for live monitoring output.
const MONITOR_CHANNELS: u16 = 2;

/// Chooses the monitor quantum to request: `"Lower delay"` (`128`) is only requested when
/// real-time scheduling is active; otherwise falls back cleanly to `256`.
pub(crate) fn effective_monitor_quantum(requested: u32, realtime_active: bool) -> u32 {
    if requested == LOWER_DELAY_QUANTUM && realtime_active {
        LOWER_DELAY_QUANTUM
    } else {
        DEFAULT_MONITOR_QUANTUM
    }
}

/// Parses `(policy, rt_priority)` from a Linux `/proc/<pid>/stat` (or `/proc/self/task/<tid>/stat`)
/// line. Returns `Some((policy, rt_priority))` where `policy` 1 = `SCHED_FIFO`, 2 = `SCHED_RR`.
pub(crate) fn parse_proc_stat_rt(stat_line: &str) -> Option<(u32, u32)> {
    let rparen = stat_line.rfind(')')?;
    let rest = stat_line.get(rparen + 1..)?.trim_start();
    // Fields after `)` start at field 3 (`state`, index 0):
    // field 40 (`rt_priority`) is index 37; field 41 (`policy`) is index 38.
    let mut fields = rest.split_whitespace();
    let rt_priority = fields.nth(37)?.parse::<u32>().ok()?;
    let policy = fields.next()?.parse::<u32>().ok()?;
    Some((policy, rt_priority))
}

/// Returns `true` when any thread in the current process runs under real-time scheduling
/// (`SCHED_FIFO` = 1 or `SCHED_RR` = 2 with `rt_priority > 0`). Never called from an RT callback.
pub(crate) fn process_has_rt_thread() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return false;
    };
    for entry in entries.flatten() {
        let stat_path = entry.path().join("stat");
        if let Ok(line) = std::fs::read_to_string(stat_path)
            && let Some((policy, prio)) = parse_proc_stat_rt(&line)
            && matches!(policy, 1 | 2)
            && prio > 0
        {
            return true;
        }
    }
    false
}

/// Set when the session's PipeWire is older than 0.3.49. `pw_buffer.requested` means nothing there,
/// and its session manager does not connect a stream that leaves the number of channels open.
static OLD_PIPEWIRE: AtomicBool = AtomicBool::new(false);

/// Whether a PipeWire of this version fills in `pw_buffer.requested` (since 0.3.49). A version
/// that cannot be read counts as new.
fn has_requested(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| {
        let digits = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
        p[..digits].parse::<u32>().ok()
    });
    let mut next = || parts.next().flatten();
    match (next(), next(), next()) {
        (Some(major), Some(minor), Some(micro)) => (major, minor, micro) >= (0, 3, 49),
        _ => true,
    }
}

/// How many frames a playback callback should hand out.
///
/// PipeWire 0.3.49 and newer say it in each buffer. For an older one (Ubuntu 22.04, Slackware
/// 15.0) it is what the graph played since the last callback, read from the stream's clock; the
/// field there is some other part of PipeWire's memory and is never used.
struct Demand {
    trust_requested: bool,
    /// Frames for a cycle whose length is not known yet: the quantum we asked for.
    wish: usize,
    last_ticks: Option<u64>,
    /// What is left after whole frames when the graph runs at another rate, in parts of a frame
    /// (`rate.denom` to a frame), so that not a single frame gets lost over time.
    rest: u128,
}

/// Frames given extra in the first cycle on an old PipeWire. A resampler does not take exactly as
/// much every cycle, and one frame too little is a click.
const HEAD_START: usize = 16;

impl Demand {
    fn new(wish: usize) -> Demand {
        Demand {
            trust_requested: !OLD_PIPEWIRE.load(Ordering::Relaxed),
            wish,
            last_ticks: None,
            rest: 0,
        }
    }

    /// Frames to write, at most `max`; `None` when PipeWire does not say (fill what fits). `clock`
    /// is `(ticks, rate.num, rate.denom)`; it is only asked for when the buffer does not say.
    fn frames(
        &mut self,
        requested: u64,
        max: usize,
        clock: impl FnOnce() -> Option<(u64, u32, u32)>,
    ) -> Option<usize> {
        if self.trust_requested {
            let n = usize::try_from(requested).unwrap_or(max);
            return (n > 0).then_some(n.min(max));
        }
        let mut frames = self.wish;
        if let Some((ticks, num, denom)) = clock()
            && denom > 0
        {
            if let Some(last) = self.last_ticks {
                let played = u128::from(ticks.saturating_sub(last));
                let parts = played * u128::from(num) * u128::from(crate::SAMPLE_RATE) + self.rest;
                let n = parts / u128::from(denom);
                if n > 0 {
                    self.rest = parts % u128::from(denom);
                    frames = usize::try_from(n).unwrap_or(max);
                }
            } else {
                frames += HEAD_START;
            }
            self.last_ticks = Some(ticks);
        }
        Some(frames.min(max))
    }
}

/// The stream's clock for [`Demand::frames`]. Safe in the real-time callback.
fn stream_clock(stream: &pw::stream::Stream) -> Option<(u64, u32, u32)> {
    let t = stream.time().ok()?;
    Some((t.ticks(), t.rate().num, t.rate().denom))
}

fn pw_error(what: &str, e: impl std::fmt::Display) -> AudioError {
    AudioError(format!("{what}: {e}"))
}

/// A connection to the session's PipeWire, made for one job on the calling thread and closed
/// after it.
struct Conn {
    mainloop: pw::main_loop::MainLoopRc,
    _context: pw::context::ContextRc,
    core: pw::core::CoreRc,
}

impl Conn {
    fn new() -> Result<Conn, AudioError> {
        let mainloop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|e| pw_error("Could not start a PipeWire loop", e))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|e| pw_error("Could not set up PipeWire", e))?;
        let core = context.connect_rc(None).map_err(|e| {
            pw_error(
                "Could not connect to PipeWire (is it running in this session?)",
                e,
            )
        })?;
        Ok(Conn {
            mainloop,
            _context: context,
            core,
        })
    }

    /// Waits until PipeWire has answered everything asked so far, at most [`ANSWER_TIMEOUT`].
    fn roundtrip(&self) -> Result<(), AudioError> {
        let done = Rc::new(Cell::new(false));
        let pending = self
            .core
            .sync(0)
            .map_err(|e| pw_error("PipeWire did not take a question", e))?;
        let _listener = self
            .core
            .add_listener_local()
            .done({
                let done = Rc::clone(&done);
                let mainloop = self.mainloop.clone();
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        done.set(true);
                        mainloop.quit();
                    }
                }
            })
            .register();
        let timed_out = Rc::new(Cell::new(false));
        let timer = self.mainloop.loop_().add_timer({
            let timed_out = Rc::clone(&timed_out);
            let mainloop = self.mainloop.clone();
            move |_| {
                timed_out.set(true);
                mainloop.quit();
            }
        });
        let _ = timer.update_timer(Some(ANSWER_TIMEOUT), None);
        while !done.get() && !timed_out.get() {
            self.mainloop.run();
        }
        if done.get() {
            Ok(())
        } else {
            Err(AudioError(format!(
                "PipeWire did not answer within {} seconds",
                ANSWER_TIMEOUT.as_secs()
            )))
        }
    }
}

fn props_of(dict: Option<&spa::utils::dict::DictRef>) -> BTreeMap<String, String> {
    dict.map(|d| {
        d.iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    })
    .unwrap_or_default()
}

/// The real backend.
pub struct PwBackend {
    version: Option<String>,
}

impl PwBackend {
    /// Connects once to the session's PipeWire to see that it is there and learn its version.
    pub fn new() -> Result<PwBackend, AudioError> {
        pw::init();
        let conn = Conn::new()?;
        let version = Rc::new(RefCell::new(None));
        let _listener = conn
            .core
            .add_listener_local()
            .info({
                let version = Rc::clone(&version);
                move |info| *version.borrow_mut() = Some(info.version().to_owned())
            })
            .register();
        conn.roundtrip()?;
        let version = version.borrow_mut().take();
        let old = version.as_deref().is_some_and(|v| !has_requested(v));
        OLD_PIPEWIRE.store(old, Ordering::Relaxed);
        Ok(PwBackend { version })
    }
}

struct RawNode {
    props: BTreeMap<String, String>,
    output_ports: u32,
}

/// Every audio source node with its full properties, and the properties of its device.
fn list_nodes() -> Result<Vec<Node>, AudioError> {
    let conn = Conn::new()?;
    let registry = conn
        .core
        .get_registry_rc()
        .map_err(|e| pw_error("Could not read the PipeWire graph", e))?;
    let nodes: Rc<RefCell<BTreeMap<u32, RawNode>>> = Rc::default();
    let devices: Rc<RefCell<BTreeMap<u32, BTreeMap<String, String>>>> = Rc::default();
    // Proxies and their listeners must live until the answers came.
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::default();
    let _listener = registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let (nodes, devices, keep) = (Rc::clone(&nodes), Rc::clone(&devices), Rc::clone(&keep));
            move |global| {
                let class = global
                    .props
                    .and_then(|p| p.get("media.class"))
                    .unwrap_or_default();
                match global.type_ {
                    pw::types::ObjectType::Node if class.starts_with("Audio/Source") => {
                        let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                            return;
                        };
                        let id = global.id;
                        nodes.borrow_mut().insert(
                            id,
                            RawNode {
                                props: props_of(global.props),
                                output_ports: 0,
                            },
                        );
                        let nodes = Rc::clone(&nodes);
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                let mut map = nodes.borrow_mut();
                                let entry = map.entry(id).or_insert_with(|| RawNode {
                                    props: BTreeMap::new(),
                                    output_ports: 0,
                                });
                                entry.props.extend(props_of(info.props()));
                                entry.output_ports = info.n_output_ports();
                            })
                            .register();
                        keep.borrow_mut().push(Box::new((node, listener)));
                    }
                    pw::types::ObjectType::Device if class == "Audio/Device" => {
                        let Ok(device) = registry.bind::<pw::device::Device, _>(global) else {
                            return;
                        };
                        let id = global.id;
                        let devices = Rc::clone(&devices);
                        let listener = device
                            .add_listener_local()
                            .info(move |info| {
                                devices.borrow_mut().insert(id, props_of(info.props()));
                            })
                            .register();
                        keep.borrow_mut().push(Box::new((device, listener)));
                    }
                    _ => {}
                }
            }
        })
        .register();
    // First the globals (we bind in their callback), then the bound objects' info.
    conn.roundtrip()?;
    conn.roundtrip()?;
    let devices = devices.borrow();
    let list = nodes
        .borrow()
        .iter()
        // The engine's own "Norse Voice Mix" is never offered as something to capture (D17.54).
        .filter(|(_, raw)| {
            raw.props.get("node.name").map(String::as_str) != Some(crate::VOICE_MIX_NODE)
        })
        .map(|(id, raw)| {
            let channels = channels_from_props(&raw.props)
                .or_else(|| u16::try_from(raw.output_ports).ok().filter(|&c| c > 0));
            Node {
                id: *id,
                name: raw.props.get("node.name").cloned().unwrap_or_default(),
                channels,
                device_props: raw
                    .props
                    .get("device.id")
                    .and_then(|d| d.parse::<u32>().ok())
                    .and_then(|d| devices.get(&d).cloned())
                    .unwrap_or_default(),
                props: raw.props.clone(),
            }
        })
        .collect();
    drop(keep);
    Ok(list)
}

fn parse_default_sink_json(raw: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
}

type PropMap = BTreeMap<String, String>;
type PortMap = BTreeMap<u32, Vec<PropMap>>;

/// Every PipeWire audio output sink with its device and port properties, classified for
/// headphone safety and Bluetooth latency/echo warnings.
fn list_sinks() -> Result<Vec<OutputInfo>, AudioError> {
    let conn = Conn::new()?;
    let registry = conn
        .core
        .get_registry_rc()
        .map_err(|e| pw_error("Could not read the PipeWire graph", e))?;
    let sinks: Rc<RefCell<BTreeMap<u32, RawNode>>> = Rc::default();
    let devices: Rc<RefCell<BTreeMap<u32, PropMap>>> = Rc::default();
    let ports: Rc<RefCell<PortMap>> = Rc::default();
    let default_sink: Rc<RefCell<Option<String>>> = Rc::default();
    let configured_sink: Rc<RefCell<Option<String>>> = Rc::default();
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::default();
    let _listener = registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let (sinks, devices, ports, default_sink, configured_sink, keep) = (
                Rc::clone(&sinks),
                Rc::clone(&devices),
                Rc::clone(&ports),
                Rc::clone(&default_sink),
                Rc::clone(&configured_sink),
                Rc::clone(&keep),
            );
            move |global| {
                let class = global
                    .props
                    .and_then(|p| p.get("media.class"))
                    .unwrap_or_default();
                match global.type_ {
                    pw::types::ObjectType::Node if class.starts_with("Audio/Sink") => {
                        let Ok(node) = registry.bind::<pw::node::Node, _>(global) else {
                            return;
                        };
                        let id = global.id;
                        sinks.borrow_mut().insert(
                            id,
                            RawNode {
                                props: props_of(global.props),
                                output_ports: 0,
                            },
                        );
                        let sinks = Rc::clone(&sinks);
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                let mut map = sinks.borrow_mut();
                                let entry = map.entry(id).or_insert_with(|| RawNode {
                                    props: BTreeMap::new(),
                                    output_ports: 0,
                                });
                                entry.props.extend(props_of(info.props()));
                                entry.output_ports = info.n_input_ports();
                            })
                            .register();
                        keep.borrow_mut().push(Box::new((node, listener)));
                    }
                    pw::types::ObjectType::Device if class == "Audio/Device" => {
                        let Ok(device) = registry.bind::<pw::device::Device, _>(global) else {
                            return;
                        };
                        let id = global.id;
                        let devices = Rc::clone(&devices);
                        let listener = device
                            .add_listener_local()
                            .info(move |info| {
                                devices.borrow_mut().insert(id, props_of(info.props()));
                            })
                            .register();
                        keep.borrow_mut().push(Box::new((device, listener)));
                    }
                    pw::types::ObjectType::Port => {
                        let p = props_of(global.props);
                        if let Some(node_id) = p.get("node.id").and_then(|v| v.parse::<u32>().ok())
                        {
                            ports.borrow_mut().entry(node_id).or_default().push(p);
                        }
                    }
                    pw::types::ObjectType::Metadata
                        if global.props.and_then(|p| p.get("metadata.name")) == Some("default") =>
                    {
                        let Ok(meta) = registry.bind::<pw::metadata::Metadata, _>(global) else {
                            return;
                        };
                        let default_sink = Rc::clone(&default_sink);
                        let configured_sink = Rc::clone(&configured_sink);
                        let listener = meta
                            .add_listener_local()
                            .property(move |_subject, key, _type, value| {
                                match (key, value) {
                                    (Some("default.audio.sink"), Some(val)) => {
                                        *default_sink.borrow_mut() = parse_default_sink_json(val);
                                    }
                                    (Some("default.configured.audio.sink"), Some(val)) => {
                                        *configured_sink.borrow_mut() =
                                            parse_default_sink_json(val);
                                    }
                                    _ => {}
                                }
                                0
                            })
                            .register();
                        keep.borrow_mut().push(Box::new((meta, listener)));
                    }
                    _ => {}
                }
            }
        })
        .register();
    conn.roundtrip()?;
    conn.roundtrip()?;
    let devices = devices.borrow();
    let ports = ports.borrow();
    let default_name = default_sink
        .borrow()
        .clone()
        .or_else(|| configured_sink.borrow().clone());
    let empty_dev = BTreeMap::new();
    let list = sinks
        .borrow()
        .iter()
        .map(|(id, raw)| {
            let sink_name = raw.props.get("node.name").map(String::as_str);
            let dev_props = raw
                .props
                .get("device.id")
                .and_then(|d| d.parse::<u32>().ok())
                .and_then(|d| devices.get(&d))
                .unwrap_or(&empty_dev);
            let port_props = ports.get(id).map(Vec::as_slice).unwrap_or(&[]);
            let is_default = default_name
                .as_deref()
                .is_some_and(|dn| sink_name == Some(dn));
            OutputInfo::from_properties(sink_name, &raw.props, dev_props, port_props, is_default)
        })
        .collect();
    drop(keep);
    Ok(list)
}

impl AudioBackend for PwBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "pipewire",
            version: self.version.clone(),
        }
    }

    fn nodes(&mut self) -> Result<Vec<Node>, AudioError> {
        list_nodes()
    }

    fn open(&mut self, target: &Target) -> Result<Box<dyn Capture>, AudioError> {
        if matches!(target, Target::Synthetic) {
            return Err(AudioError(
                "a simulated device has no audio; start the service with --audio-fake to see \
                 test meters"
                    .into(),
            ));
        }
        let nodes = list_nodes()?;
        let node = select_node(&nodes, target)?.clone();
        PwCapture::open(node)
    }

    fn outputs(&mut self) -> Result<Vec<OutputInfo>, AudioError> {
        list_sinks()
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
        let target_name = sink_name.or(output.sink_name.as_deref());
        let effective = effective_monitor_quantum(quantum, self.realtime_available());
        PwMonitorSink::open(output.clone(), target_name, ring, effective)
    }

    fn realtime_available(&self) -> bool {
        process_has_rt_thread()
    }

    fn open_virtual_source(
        &mut self,
        name: &str,
        description: &str,
        ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn VirtualSource>, AudioError> {
        PwVirtualSource::open(name, description, ring)
    }
}

/// What the stream thread and the meter thread share.
#[derive(Default)]
struct Shared {
    rate: AtomicU32,
    channels: AtomicU32,
    actual_quantum: AtomicU32,
    /// Frames dropped because the ring was full.
    dropped: AtomicU64,
    /// Set when the stream ended by itself, with why.
    ended: Mutex<Option<String>>,
    stopping: AtomicBool,
}

/// What the process callback owns.
struct Callback {
    ring: rtrb::Producer<f32>,
    shared: Arc<Shared>,
    format: spa::param::audio::AudioInfoRaw,
}

/// A capture of one node, running on its own thread.
struct PwCapture {
    ring: rtrb::Consumer<f32>,
    shared: Arc<Shared>,
    node: String,
    stop: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PwCapture {
    fn open(node: Node) -> Result<Box<dyn Capture>, AudioError> {
        let (producer, consumer) = rtrb::RingBuffer::new(RING);
        let shared = Arc::new(Shared::default());
        let (stop_tx, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioError>>();
        let thread = {
            let shared = Arc::clone(&shared);
            let node = node.clone();
            std::thread::Builder::new()
                .name("nv-pipewire".into())
                .spawn(move || stream_thread(node, producer, shared, stop_rx, ready_tx))
                .map_err(|e| pw_error("No thread for the PipeWire stream", e))?
        };
        match ready_rx.recv_timeout(ANSWER_TIMEOUT) {
            Ok(Ok(())) => Ok(Box::new(PwCapture {
                ring: consumer,
                shared,
                node: node.name,
                stop: Some(stop_tx),
                thread: Some(thread),
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                shared.stopping.store(true, Ordering::SeqCst);
                let _ = stop_tx.send(());
                Err(AudioError(
                    "PipeWire did not open the stream in time".into(),
                ))
            }
        }
    }
}

/// Stream flags for the PipeWire capture stream (`RT_PROCESS` for real-time callback).
pub(crate) fn stream_flags() -> pw::stream::StreamFlags {
    pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::DONT_RECONNECT
        | pw::stream::StreamFlags::RT_PROCESS
}

/// The stream's thread: its own loop, until told to stop.
fn stream_thread(
    node: Node,
    ring: rtrb::Producer<f32>,
    shared: Arc<Shared>,
    stop: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<(), AudioError>>,
) {
    nv_dsp::prepare_audio_thread();
    let setup = || -> Result<_, AudioError> {
        let conn = Conn::new()?;
        let mut props = pw::properties::PropertiesBox::new();
        for (k, v) in [
            ("media.type", "Audio"),
            ("media.category", "Capture"),
            ("media.role", "Production"),
            ("node.name", "norse-voice-engine"),
            ("node.description", "Norse Voice meters"),
            ("application.name", "Norse Voice"),
            ("node.latency", METER_LATENCY),
            ("node.dont-reconnect", "true"),
            ("stream.dont-remix", "true"),
            ("target.object", node.name.as_str()),
        ] {
            props.insert(k, v);
        }
        props.insert("node.target", node.id.to_string());
        let stream = pw::stream::StreamRc::new(conn.core.clone(), "norse-voice-meter", props)
            .map_err(|e| pw_error("PipeWire refused the stream", e))?;
        Ok((conn, stream))
    };
    let (conn, stream) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let callback = Callback {
        ring,
        shared: Arc::clone(&shared),
        format: spa::param::audio::AudioInfoRaw::new(),
    };
    let mainloop = conn.mainloop.clone();
    let listener = stream
        .add_local_listener_with_user_data(callback)
        .state_changed({
            let shared = Arc::clone(&shared);
            let mainloop = mainloop.clone();
            move |_, _, old, new| match new {
                pw::stream::StreamState::Error(e) => {
                    *shared.ended.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(format!("PipeWire stopped the audio: {e}"));
                    mainloop.quit();
                }
                pw::stream::StreamState::Unconnected
                    if !matches!(old, pw::stream::StreamState::Unconnected)
                        && !shared.stopping.load(Ordering::SeqCst) =>
                {
                    *shared.ended.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some("the device's audio went away".into());
                    mainloop.quit();
                }
                _ => {}
            }
        })
        .param_changed(|_, cb, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if cb.format.parse(param).is_ok() {
                cb.shared.rate.store(cb.format.rate(), Ordering::SeqCst);
                cb.shared
                    .channels
                    .store(cb.format.channels(), Ordering::SeqCst);
            }
        })
        .process(|stream, cb| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let channels = cb.shared.channels.load(Ordering::Relaxed) as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data() else { return };
            if channels == 0 {
                return;
            }
            let end = offset.saturating_add(size).min(bytes.len());
            let bytes = &bytes[offset.min(end)..end];
            let frame = 4 * channels;
            let whole = &bytes[..bytes.len() / frame * frame];
            if whole.is_empty() {
                return;
            }
            let frames = (whole.len() / frame) as u32;
            cb.shared.actual_quantum.store(frames, Ordering::Relaxed);
            // One chunk, committed at once, so the reader never sees half a frame.
            let Ok(mut chunk) = cb.ring.write_chunk(whole.len() / 4) else {
                cb.shared
                    .dropped
                    .fetch_add(u64::from(frames), Ordering::Relaxed);
                return;
            };
            let (a, b) = chunk.as_mut_slices();
            for (dst, s) in a
                .iter_mut()
                .chain(b.iter_mut())
                .zip(whole.as_chunks::<4>().0)
            {
                *dst = f32::from_le_bytes(*s);
            }
            chunk.commit_all();
        })
        .register();
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(pw_error("PipeWire refused the stream's listener", e)));
            return;
        }
    };

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(crate::SAMPLE_RATE);
    if OLD_PIPEWIRE.load(Ordering::Relaxed) {
        info.set_channels(u32::from(node.channel_count().unwrap_or(2)));
    }
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = match spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let _ = ready.send(Err(pw_error("Could not describe the audio format", e)));
            return;
        }
    };
    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else {
        let _ = ready.send(Err(AudioError(
            "Could not describe the audio format".into(),
        )));
        return;
    };
    let mut params = [pod];
    if let Err(e) = stream.connect(
        spa::utils::Direction::Input,
        None,
        stream_flags(),
        &mut params,
    ) {
        let _ = ready.send(Err(pw_error("PipeWire did not connect the stream", e)));
        return;
    }
    let _stop = stop.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let shared = Arc::clone(&shared);
        move |()| {
            shared.stopping.store(true, Ordering::SeqCst);
            mainloop.quit();
        }
    });
    let _ = ready.send(Ok(()));
    mainloop.run();
    shared.stopping.store(true, Ordering::SeqCst);
    let _ = stream.disconnect();
    drop(listener);
}

impl Capture for PwCapture {
    fn format(&self) -> Option<Format> {
        let rate = self.shared.rate.load(Ordering::SeqCst);
        let channels = self.shared.channels.load(Ordering::SeqCst);
        (rate > 0 && channels > 0).then(|| Format {
            rate,
            channels: u16::try_from(channels).unwrap_or(u16::MAX),
        })
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError> {
        let n = self.ring.slots();
        if n > 0
            && let Ok(chunk) = self.ring.read_chunk(n)
        {
            let (a, b) = chunk.as_slices();
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            chunk.commit_all();
        }
        if let Some(why) = self
            .shared
            .ended
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(AudioError(why));
        }
        Ok(())
    }

    fn take_lost_frames(&mut self) -> u64 {
        let lost = self.shared.dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            eprintln!("norse-voice-engine: {lost} audio frames were not read in time and are lost");
        }
        lost
    }

    fn node(&self) -> Option<String> {
        Some(self.node.clone())
    }

    fn actual_quantum(&self) -> Option<u32> {
        let q = self.shared.actual_quantum.load(Ordering::Relaxed);
        (q > 0).then_some(q)
    }

    fn realtime_active(&self) -> bool {
        process_has_rt_thread()
    }
}

impl Drop for PwCapture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
struct MonitorShared {
    rate: AtomicU32,
    channels: AtomicU32,
    actual_quantum: AtomicU32,
    underruns: AtomicU64,
    latency_ms_x100: AtomicU32,
    stopping: AtomicBool,
    ended: AtomicBool,
}

struct MonitorCallback {
    ring: rtrb::Consumer<f32>,
    shared: Arc<MonitorShared>,
    format: spa::param::audio::AudioInfoRaw,
    demand: Demand,
}

/// PipeWire playback stream for live monitoring (`Direction::Output`, `RT_PROCESS`).
struct PwMonitorSink {
    output: OutputInfo,
    requested_quantum: u32,
    shared: Arc<MonitorShared>,
    stop: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PwMonitorSink {
    fn open(
        output: OutputInfo,
        target_sink: Option<&str>,
        ring: rtrb::Consumer<f32>,
        requested_quantum: u32,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        let shared = Arc::new(MonitorShared::default());
        shared.rate.store(crate::SAMPLE_RATE, Ordering::Relaxed);
        shared
            .channels
            .store(u32::from(MONITOR_CHANNELS), Ordering::Relaxed);
        let (stop_tx, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioError>>();
        let target_owned = target_sink.map(str::to_owned);
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("nv-pw-monitor".into())
                .spawn(move || {
                    monitor_stream_thread(
                        target_owned.as_deref(),
                        requested_quantum,
                        ring,
                        shared,
                        stop_rx,
                        ready_tx,
                    )
                })
                .map_err(|e| pw_error("No thread for the PipeWire monitor stream", e))?
        };
        match ready_rx.recv_timeout(ANSWER_TIMEOUT) {
            Ok(Ok(())) => Ok(Box::new(PwMonitorSink {
                output,
                requested_quantum,
                shared,
                stop: Some(stop_tx),
                thread: Some(thread),
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                shared.stopping.store(true, Ordering::SeqCst);
                let _ = stop_tx.send(());
                Err(AudioError(
                    "PipeWire did not open the monitor output stream in time".into(),
                ))
            }
        }
    }
}

fn monitor_stream_thread(
    target_sink: Option<&str>,
    requested_quantum: u32,
    ring: rtrb::Consumer<f32>,
    shared: Arc<MonitorShared>,
    stop: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<(), AudioError>>,
) {
    nv_dsp::prepare_audio_thread();
    let latency_prop = format!("{requested_quantum}/{}", crate::SAMPLE_RATE);
    let setup = || -> Result<_, AudioError> {
        let conn = Conn::new()?;
        let mut props = pw::properties::PropertiesBox::new();
        for (k, v) in [
            ("media.type", "Audio"),
            ("media.category", "Playback"),
            ("media.role", "Production"),
            ("node.name", "norse-voice-monitor"),
            ("node.description", "Norse Voice monitor"),
            ("application.name", "Norse Voice"),
            ("node.latency", latency_prop.as_str()),
            ("node.dont-reconnect", "true"),
        ] {
            props.insert(k, v);
        }
        if let Some(sink) = target_sink {
            props.insert("target.object", sink);
        }
        let stream = pw::stream::StreamRc::new(conn.core.clone(), "norse-voice-monitor", props)
            .map_err(|e| pw_error("PipeWire refused the monitor stream", e))?;
        Ok((conn, stream))
    };
    let (conn, stream) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let callback = MonitorCallback {
        ring,
        shared: Arc::clone(&shared),
        format: spa::param::audio::AudioInfoRaw::new(),
        demand: Demand::new(requested_quantum as usize),
    };
    let mainloop = conn.mainloop.clone();
    let listener = stream
        .add_local_listener_with_user_data(callback)
        .state_changed({
            let shared = Arc::clone(&shared);
            let mainloop = mainloop.clone();
            move |_, _, old, new| match new {
                pw::stream::StreamState::Error(_) => {
                    shared.ended.store(true, Ordering::Release);
                    mainloop.quit();
                }
                pw::stream::StreamState::Unconnected
                    if !matches!(old, pw::stream::StreamState::Unconnected)
                        && !shared.stopping.load(Ordering::SeqCst) =>
                {
                    shared.ended.store(true, Ordering::Release);
                    mainloop.quit();
                }
                _ => {}
            }
        })
        .param_changed(|_, cb, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if cb.format.parse(param).is_ok() {
                cb.shared.rate.store(cb.format.rate(), Ordering::SeqCst);
                cb.shared
                    .channels
                    .store(cb.format.channels(), Ordering::SeqCst);
            }
        })
        .process(|stream, cb| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let channels = (cb.shared.channels.load(Ordering::Relaxed) as usize).max(1);
            let requested = buffer.requested();
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let stride = 4 * channels;
            let Some(bytes) = data.data() else {
                return;
            };
            let max_frames = bytes.len() / stride;
            let asked = cb
                .demand
                .frames(requested, max_frames, || stream_clock(stream));
            if let Some(n) = asked {
                cb.shared.actual_quantum.store(n as u32, Ordering::Relaxed);
            }
            let frames = asked.unwrap_or(max_frames);
            if frames == 0 {
                return;
            }
            let (out_chunks, _) = bytes[..frames * stride].as_chunks_mut::<4>();
            let avail_raw = cb.ring.slots().min(out_chunks.len());
            let avail = (avail_raw / channels) * channels;
            if avail > 0
                && let Ok(chunk) = cb.ring.read_chunk(avail)
            {
                let (a, b) = chunk.as_slices();
                for (dst, &sample) in out_chunks[..avail].iter_mut().zip(a.iter().chain(b.iter())) {
                    *dst = sample.to_le_bytes();
                }
                chunk.commit_all();
            }
            if avail < out_chunks.len() {
                out_chunks[avail..].fill(0.0f32.to_le_bytes());
                cb.shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
            let chunk_meta = data.chunk_mut();
            *chunk_meta.offset_mut() = 0;
            *chunk_meta.size_mut() = (frames * stride) as u32;
            *chunk_meta.stride_mut() = stride as i32;

            if let Ok(t) = stream.time() {
                let rate = t.rate();
                if rate.denom > 0 {
                    // The resampler's own few frames (`buffered`, 0.3.50) are left out.
                    let total_ticks = t.delay().max(0) as f64;
                    let ms_x100 = (total_ticks * 1000.0 * f64::from(rate.num)
                        / f64::from(rate.denom)
                        * 100.0)
                        .round()
                        .clamp(0.0, f64::from(u32::MAX)) as u32;
                    cb.shared.latency_ms_x100.store(ms_x100, Ordering::Relaxed);
                }
            }
        })
        .register();
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(pw_error(
                "PipeWire refused the monitor stream's listener",
                e,
            )));
            return;
        }
    };

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(crate::SAMPLE_RATE);
    info.set_channels(u32::from(MONITOR_CHANNELS));
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = match spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let _ = ready.send(Err(pw_error(
                "Could not describe the monitor audio format",
                e,
            )));
            return;
        }
    };
    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else {
        let _ = ready.send(Err(AudioError(
            "Could not describe the monitor audio format".into(),
        )));
        return;
    };
    let mut params = [pod];
    if let Err(e) = stream.connect(
        spa::utils::Direction::Output,
        None,
        stream_flags(),
        &mut params,
    ) {
        let _ = ready.send(Err(pw_error(
            "PipeWire did not connect the monitor stream",
            e,
        )));
        return;
    }
    let _stop = stop.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let shared = Arc::clone(&shared);
        move |()| {
            shared.stopping.store(true, Ordering::SeqCst);
            mainloop.quit();
        }
    });
    let _ = ready.send(Ok(()));
    mainloop.run();
    shared.stopping.store(true, Ordering::SeqCst);
    shared.ended.store(true, Ordering::Release);
    let _ = stream.disconnect();
    drop(listener);
}

/// The "Norse Voice Mix" source (D17.54): a playback stream whose node is an `Audio/Source`, so
/// programs list it as a microphone. No `target.object`: it is never linked anywhere by us, and
/// never made the default source (D17.9). Only runtime objects; no configuration is written.
struct PwVirtualSource {
    name: String,
    shared: Arc<MonitorShared>,
    stop: Option<pw::channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl PwVirtualSource {
    fn open(
        name: &str,
        description: &str,
        ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn VirtualSource>, AudioError> {
        let shared = Arc::new(MonitorShared::default());
        shared.rate.store(crate::SAMPLE_RATE, Ordering::Relaxed);
        shared
            .channels
            .store(u32::from(MONITOR_CHANNELS), Ordering::Relaxed);
        let (stop_tx, stop_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioError>>();
        let thread = {
            let shared = Arc::clone(&shared);
            let (name, description) = (name.to_owned(), description.to_owned());
            std::thread::Builder::new()
                .name("nv-pw-voice-mix".into())
                .spawn(move || {
                    virtual_source_thread(&name, &description, ring, shared, stop_rx, ready_tx)
                })
                .map_err(|e| pw_error("No thread for the Norse Voice Mix source", e))?
        };
        match ready_rx.recv_timeout(ANSWER_TIMEOUT) {
            Ok(Ok(())) => Ok(Box::new(PwVirtualSource {
                name: name.to_owned(),
                shared,
                stop: Some(stop_tx),
                thread: Some(thread),
            })),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                shared.stopping.store(true, Ordering::SeqCst);
                let _ = stop_tx.send(());
                Err(AudioError(
                    "PipeWire did not publish the Norse Voice Mix source in time".into(),
                ))
            }
        }
    }
}

impl VirtualSource for PwVirtualSource {
    fn node_name(&self) -> String {
        self.name.clone()
    }

    fn is_ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }
}

impl Drop for PwVirtualSource {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The source's thread: its own loop, until told to stop. The process callback only copies
/// from the ring (zero-padded when short): no allocation, no lock, no I/O.
fn virtual_source_thread(
    name: &str,
    description: &str,
    ring: rtrb::Consumer<f32>,
    shared: Arc<MonitorShared>,
    stop: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<(), AudioError>>,
) {
    nv_dsp::prepare_audio_thread();
    let setup = || -> Result<_, AudioError> {
        let conn = Conn::new()?;
        let mut props = pw::properties::PropertiesBox::new();
        for (k, v) in [
            ("media.type", "Audio"),
            ("media.class", "Audio/Source"),
            ("media.role", "Production"),
            ("node.name", name),
            ("node.description", description),
            ("node.nick", description),
            ("application.name", "Norse Voice"),
            ("node.latency", METER_LATENCY),
            // No hardware clock drives this node. Newer PipeWire versions ask for one by themselves;
            // 0.3.48 leaves the source silent without this.
            ("node.want-driver", "true"),
            ("audio.channels", "2"),
            ("audio.position", "FL,FR"),
        ] {
            props.insert(k, v);
        }
        let stream = pw::stream::StreamRc::new(conn.core.clone(), name, props)
            .map_err(|e| pw_error("PipeWire refused the Norse Voice Mix source", e))?;
        Ok((conn, stream))
    };
    let (conn, stream) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let callback = MonitorCallback {
        ring,
        shared: Arc::clone(&shared),
        format: spa::param::audio::AudioInfoRaw::new(),
        demand: Demand::new(METER_QUANTUM),
    };
    let mainloop = conn.mainloop.clone();
    let listener = stream
        .add_local_listener_with_user_data(callback)
        .state_changed({
            let shared = Arc::clone(&shared);
            let mainloop = mainloop.clone();
            move |_, _, old, new| match new {
                pw::stream::StreamState::Error(_) => {
                    shared.ended.store(true, Ordering::Release);
                    mainloop.quit();
                }
                pw::stream::StreamState::Unconnected
                    if !matches!(old, pw::stream::StreamState::Unconnected)
                        && !shared.stopping.load(Ordering::SeqCst) =>
                {
                    shared.ended.store(true, Ordering::Release);
                    mainloop.quit();
                }
                _ => {}
            }
        })
        .param_changed(|_, cb, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if cb.format.parse(param).is_ok() {
                cb.shared.rate.store(cb.format.rate(), Ordering::SeqCst);
                cb.shared
                    .channels
                    .store(cb.format.channels(), Ordering::SeqCst);
            }
        })
        .process(|stream, cb| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let channels = (cb.shared.channels.load(Ordering::Relaxed) as usize).max(1);
            let requested = buffer.requested();
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let stride = 4 * channels;
            let Some(bytes) = data.data() else {
                return;
            };
            let max_frames = bytes.len() / stride;
            let frames = cb
                .demand
                .frames(requested, max_frames, || stream_clock(stream))
                .unwrap_or(max_frames);
            if frames == 0 {
                return;
            }
            let (out_chunks, _) = bytes[..frames * stride].as_chunks_mut::<4>();
            let avail_raw = cb.ring.slots().min(out_chunks.len());
            let avail = (avail_raw / channels) * channels;
            if avail > 0
                && let Ok(chunk) = cb.ring.read_chunk(avail)
            {
                let (a, b) = chunk.as_slices();
                for (dst, &sample) in out_chunks[..avail].iter_mut().zip(a.iter().chain(b.iter())) {
                    *dst = sample.to_le_bytes();
                }
                chunk.commit_all();
            }
            if avail < out_chunks.len() {
                out_chunks[avail..].fill(0.0f32.to_le_bytes());
                cb.shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
            let chunk_meta = data.chunk_mut();
            *chunk_meta.offset_mut() = 0;
            *chunk_meta.size_mut() = (frames * stride) as u32;
            *chunk_meta.stride_mut() = stride as i32;
        })
        .register();
    let listener = match listener {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(pw_error(
                "PipeWire refused the Norse Voice Mix source's listener",
                e,
            )));
            return;
        }
    };

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(crate::SAMPLE_RATE);
    info.set_channels(u32::from(MONITOR_CHANNELS));
    let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = match spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let _ = ready.send(Err(pw_error(
                "Could not describe the Norse Voice Mix audio format",
                e,
            )));
            return;
        }
    };
    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else {
        let _ = ready.send(Err(AudioError(
            "Could not describe the Norse Voice Mix audio format".into(),
        )));
        return;
    };
    let mut params = [pod];
    // AUTOCONNECT as `pw-loopback` does for its source side: a node of class Audio/Source is a
    // device to the session manager, so nothing is linked to it until a program chooses it.
    if let Err(e) = stream.connect(
        spa::utils::Direction::Output,
        None,
        stream_flags(),
        &mut params,
    ) {
        let _ = ready.send(Err(pw_error(
            "PipeWire did not connect the Norse Voice Mix source",
            e,
        )));
        return;
    }
    let _stop = stop.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let shared = Arc::clone(&shared);
        move |()| {
            shared.stopping.store(true, Ordering::SeqCst);
            mainloop.quit();
        }
    });
    let _ = ready.send(Ok(()));
    mainloop.run();
    shared.stopping.store(true, Ordering::SeqCst);
    shared.ended.store(true, Ordering::Release);
    let _ = stream.disconnect();
    drop(listener);
}

impl MonitorSink for PwMonitorSink {
    fn output_info(&self) -> OutputInfo {
        self.output.clone()
    }

    fn format(&self) -> Format {
        Format {
            rate: self.shared.rate.load(Ordering::Relaxed).max(1),
            channels: u16::try_from(self.shared.channels.load(Ordering::Relaxed)).unwrap_or(2),
        }
    }

    fn requested_quantum(&self) -> u32 {
        self.requested_quantum
    }

    fn actual_quantum(&self) -> Option<u32> {
        let q = self.shared.actual_quantum.load(Ordering::Relaxed);
        (q > 0).then_some(q)
    }

    fn realtime_active(&self) -> bool {
        process_has_rt_thread()
    }

    fn latency_ms(&self) -> Option<f32> {
        let x100 = self.shared.latency_ms_x100.load(Ordering::Relaxed);
        let stream_ms = (x100 > 0).then(|| x100 as f32 / 100.0);
        match (stream_ms, self.output.latency_ms) {
            (Some(s), Some(bt)) => Some(s.max(bt as f32)),
            (Some(s), None) => Some(s),
            (None, Some(bt)) => Some(bt as f32),
            (None, None) => None,
        }
    }

    fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    fn is_ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }
}

impl Drop for PwMonitorSink {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_stream_requests_rt_process_without_exclusive_access() {
        let flags = stream_flags();
        assert!(flags.contains(pw::stream::StreamFlags::RT_PROCESS));
        assert!(flags.contains(pw::stream::StreamFlags::AUTOCONNECT));
        assert!(flags.contains(pw::stream::StreamFlags::MAP_BUFFERS));
        assert!(flags.contains(pw::stream::StreamFlags::DONT_RECONNECT));
        assert!(!flags.contains(pw::stream::StreamFlags::EXCLUSIVE));
        assert!(!flags.contains(pw::stream::StreamFlags::ALLOC_BUFFERS));
    }

    #[test]
    fn only_pipewire_0_3_49_and_newer_say_how_much_they_want() {
        for old in ["0.3.43", "0.3.48", "0.2.7"] {
            assert!(!has_requested(old), "{old}");
        }
        for new in ["0.3.49", "0.3.65", "1.0.5", "1.6.12", "1.5.81-rc1", "", "x"] {
            assert!(has_requested(new), "{new}");
        }
    }

    #[test]
    fn an_old_pipewire_gets_as_many_frames_as_it_played() {
        let demand = |trust_requested| Demand {
            trust_requested,
            wish: 256,
            last_ticks: None,
            rest: 0,
        };
        let mut new = demand(true);
        let no_clock = || panic!("the clock is only for old versions");
        assert_eq!(new.frames(480, 8192, no_clock), Some(480));
        assert_eq!(new.frames(9000, 8192, no_clock), Some(8192));
        assert_eq!(new.frames(0, 8192, no_clock), None);

        // What an old version has in the place of `requested`.
        let garbage = 3 << 32;
        let mut old = demand(false);
        let mut at = |ticks, rate| old.frames(garbage, 8192, || Some((ticks, 1, rate)));
        // Not known yet: what we asked for and a little. Then the clock's own step.
        assert_eq!(at(10_000, 48_000), Some(256 + HEAD_START));
        assert_eq!(at(11_024, 48_000), Some(1024));
        // A clock that stands still or jumps never gives nothing or too much.
        assert_eq!(at(11_024, 48_000), Some(256));
        assert_eq!(at(u64::MAX, 1), Some(8192));
        assert_eq!(old.frames(garbage, 8192, || None), Some(256));

        // At another rate every frame counts: a second of the graph is a second of ours.
        let mut old = demand(false);
        let mut at = |ticks| old.frames(0, 8192, || Some((ticks, 1, 44_100))).unwrap();
        at(0);
        let given: usize = (1..=441).map(|cycle| at(cycle * 100)).sum();
        assert_eq!(given, 48_000);
    }

    #[test]
    fn lower_delay_128_requires_realtime_and_proc_stat_parser_handles_comm_spaces() {
        assert_eq!(effective_monitor_quantum(128, false), 256);
        assert_eq!(effective_monitor_quantum(128, true), 128);
        assert_eq!(effective_monitor_quantum(256, true), 256);
        assert_eq!(effective_monitor_quantum(1024, true), 256);

        // Simulated `/proc/<tid>/stat` for a normal SCHED_OTHER thread (`policy = 0`, `rt_priority = 0`).
        let normal = "100 (nv-meter) S 1 100 100 0 -1 4194304 10 0 0 0 0 0 0 0 20 0 4 0 123 1024 100 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 2 0 0 0 0 0";
        assert_eq!(parse_proc_stat_rt(normal), Some((0, 0)));

        // Simulated `/proc/<tid>/stat` for PipeWire `data-loop` under `SCHED_FIFO` (`policy = 1`, `rt_priority = 83`)
        // with spaces and parentheses in comm!
        let rt = "101 (pw data (0)) S 1 100 100 0 -1 4194304 10 0 0 0 0 0 0 0 -84 0 4 0 123 1024 100 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 3 83 1 0 0 0";
        assert_eq!(parse_proc_stat_rt(rt), Some((1, 83)));
    }
}
