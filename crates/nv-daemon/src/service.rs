//! The service's state: devices, profiles and subscribers, and the answer to every request.
//!
//! Every read and write goes through [`nv_drivers::Device`] (the safety layer) with the sentinel;
//! this module never talks to a driver itself. Events are pushed to subscribers only when something
//! changed; nothing runs while nothing happens.

use crate::audio::{Audio, EngineConfig};
use crate::config;
use crate::hotplug::{Action, Subsystem, Uevent};
use crate::soundboard::{Soundboard, SoundboardConfig};
use crate::studio::{Studio, StudioConfig};

mod kept;
use norse_rustguard::{Feature, Guard};
use nv_audio::proto::ChannelUse;
use nv_core::{Capability, DeviceModel, ParamKind, ParamSpec, Value};
use nv_drivers::Device;
use nv_drivers::detect::Seen;
use nv_drivers::hidraw::{self, SysRoots};
use nv_guard::Sentinel;
use nv_ipc::{
    Blocker, DeviceSummary, Event, ExportConflictPolicy, ParamState, ProfileSummary, Request,
    Response, StudioCaller,
};
use nv_profile::{Profile, Store};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

/// How long writing `subscribed` to a new subscriber may take. Events after that are sent
/// without waiting at all (see `Service::broadcast`).
const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The most event streams open at once. Each holds a thread and a socket in the service; a client
/// in a loop must not exhaust them. The app, the tray and a few `watch`es need a handful.
pub const MAX_SUBSCRIBERS: usize = 32;

/// After a hidraw node appears, how often and how far apart binding is tried while the kernel
/// and udev finish (the node and its permissions come a moment after the event). Bounded, and only
/// after an event: nothing runs while nothing is plugged in.
const BIND_TRIES: u32 = 12;
const BIND_PAUSE: Duration = Duration::from_millis(250);

/// A driver switched off by its breaker is switched on again at most this often per model, and
/// only when a device of that model is plugged in (a USB add, not a hidraw node coming back). A
/// device that crashes because of what we send must not get a fresh breaker every time.
pub const DRIVER_RESET_EVERY: Duration = Duration::from_secs(60);

/// How often the service reads the parameters a device changes without telling: the Wireless
/// Micro's transmitters (D16) and the PodMic USB's wheel mute (D17.50). Only while such a device
/// is bound; otherwise nothing is asked.
pub const WATCH_EVERY: Duration = Duration::from_secs(1);

/// What the watch saw last of one parameter: its value, or why the device could not give it.
type Seen1 = Result<Value, String>;

struct TxTransition {
    device: String,
    param: &'static str,
    dropped: bool,
}

/// Locks a mutex, also after a panic in another thread (one client's panic must not stop the rest).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One device the service knows.
struct Entry {
    id: String,
    kind: Kind,
    /// What the sentinel allowed when we last told the clients.
    allowed: Vec<Capability>,
    /// The profile applied or saved last on this device in this run.
    profile: Option<String>,
    /// A setting was changed after `profile` was applied or saved.
    edited: bool,
    /// The device as seen on the USB bus (`None` for a simulated device).
    usb: Option<Seen>,
    /// A wireless receiver is in Merged mode, as last read (`None`: not read).
    merged: Option<bool>,
    /// For a device that forgets its settings (D17.50): what was done with the kept settings the
    /// last time it connected.
    kept: Option<nv_ipc::KeptStatus>,
}

impl Entry {
    fn port(&self) -> Option<&str> {
        self.usb.as_ref().map(|s| s.port.as_str())
    }
}

enum Kind {
    /// A device with a driver (simulated, or real and bound), behind the safety layer.
    Driven(Handle),
    /// A device seen on the USB bus that no driver talks to; `reason` says why, in plain English.
    /// It is never opened.
    Seen {
        reason: String,
        blocker: Option<Blocker>,
    },
}

/// A device behind the safety layer, shared so that a request can take it out of the device list,
/// let the list go, and then talk to the hardware (F29): a device that answers slowly, or a wait
/// for the write rate, never holds up the other clients. Every access still goes through
/// [`Device`], so the checks (sentinel, verification, firmware, read-back) are the same, and the
/// device's own lock serializes the talk to one device. Lock order: the list first, then at most
/// one device; nothing takes the list while holding a device.
#[derive(Clone)]
struct Handle {
    device: Arc<Mutex<Device>>,
    model: &'static DeviceModel,
    simulated: bool,
    firmware: Option<String>,
    watched: &'static [&'static str],
}

impl Handle {
    fn new(device: Device) -> Self {
        Handle {
            model: device.model(),
            simulated: device.is_simulated(),
            firmware: device.firmware(),
            watched: device.watched(),
            device: Arc::new(Mutex::new(device)),
        }
    }

    fn model(&self) -> &'static DeviceModel {
        self.model
    }

    fn is_simulated(&self) -> bool {
        self.simulated
    }

    fn firmware(&self) -> Option<String> {
        self.firmware.clone()
    }

    fn watched(&self) -> &'static [&'static str] {
        self.watched
    }

    fn read(&self, sentinel: &Sentinel, id: &str) -> Result<Value, nv_drivers::DeviceError> {
        lock(&self.device).read(sentinel, id)
    }

    fn check_write(&self, sentinel: &Sentinel, id: &str) -> Result<(), nv_drivers::DeviceError> {
        lock(&self.device).check_write(sentinel, id)
    }

    fn quantize(&self, id: &str, value: Value) -> Value {
        lock(&self.device).quantize(id, value)
    }

    fn write(
        &self,
        sentinel: &Sentinel,
        id: &str,
        value: Value,
    ) -> Result<Value, nv_drivers::DeviceError> {
        lock(&self.device).write(sentinel, id, value)
    }
}

/// Why a device on the bus was not bound to a driver.
struct Unbound {
    reason: String,
    /// Trying again a moment later may help (the node or its permissions are on the way).
    may_settle: bool,
    /// What the app can offer help with, if anything.
    blocker: Option<Blocker>,
}

impl Unbound {
    fn fixed(reason: impl Into<String>) -> Self {
        Unbound {
            reason: reason.into(),
            may_settle: false,
            blocker: None,
        }
    }
}

/// What one try to bind a listed device gave.
#[derive(Debug, PartialEq, Eq)]
enum Bind {
    /// Bound now, or nothing to do (no such port, already bound, no driver).
    Done,
    /// Not yet; another try a moment later may work.
    Again,
}

/// What [`Service::write_if_needed`] did.
struct Written {
    /// The value the device has now.
    value: Value,
    /// It differs from the value read before (or none could be read).
    changed: bool,
}

/// How long a write to a real device waits for a newer value of the same parameter (a slider
/// dragged in the app sends many; only the last one is written).
const WRITE_SETTLE: Duration = Duration::from_millis(200);

/// The most writes per second to one real device, from all clients together. Some devices store
/// every setting themselves, maybe in flash, so a loop in a script must not be able to wear one.
const MAX_WRITES_PER_SECOND: usize = 5;

/// One value waiting to be written to a real device, and the answer the writer leaves for every
/// request that joined it.
struct Slot {
    state: Mutex<SlotState>,
    done: Condvar,
}

struct SlotState {
    latest: Value,
    answer: Option<Response>,
}

/// Collects and spaces out writes to real devices (never to simulated ones: nothing there can
/// wear out, and the tests would only wait).
struct Pacing {
    /// Milliseconds.
    settle: AtomicU64,
    per_second: AtomicUsize,
    /// The write waiting for its quiet moment, by device and parameter.
    pending: Mutex<HashMap<(String, String), Arc<Slot>>>,
    /// When the last writes to each device were (or are planned to be).
    sent: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Pacing {
    fn new(settle: Duration, per_second: usize) -> Self {
        Pacing {
            settle: AtomicU64::new(settle.as_millis() as u64),
            per_second: AtomicUsize::new(per_second),
            pending: Mutex::new(HashMap::new()),
            sent: Mutex::new(HashMap::new()),
        }
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(self.settle.load(Ordering::Relaxed))
    }

    /// Only ever slower: a longer wait, fewer writes a second (at least one).
    fn tighten(&self, settle: Duration, per_second: usize) {
        self.settle
            .fetch_max(settle.as_millis() as u64, Ordering::Relaxed);
        self.per_second
            .fetch_min(per_second.max(1), Ordering::Relaxed);
    }

    /// Books one write to `device` and says how long to wait before doing it, so that no more
    /// than `per_second` happen in any second.
    fn reserve(&self, device: &str) -> Duration {
        let now = Instant::now();
        let per_second = self.per_second.load(Ordering::Relaxed);
        let mut sent = lock(&self.sent);
        let times = sent.entry(device.to_owned()).or_default();
        let at = if times.len() >= per_second {
            (times[times.len() - per_second] + Duration::from_secs(1)).max(now)
        } else {
            now
        };
        times.push_back(at);
        while times.len() > per_second {
            times.pop_front();
        }
        at.saturating_duration_since(now)
    }
}

/// Leaves an answer for the requests waiting on a slot, also when the writer panics.
struct Publish<'a> {
    slot: &'a Slot,
    answer: Option<Response>,
}

impl Drop for Publish<'_> {
    fn drop(&mut self) {
        let answer = self.answer.take().unwrap_or_else(|| {
            error("The setting was not written: the service failed while writing it.")
        });
        lock(&self.slot.state).answer = Some(answer);
        self.slot.done.notify_all();
    }
}

struct Subscriber {
    id: u64,
    stream: UnixStream,
}

/// The shared state of the service.
pub struct Service {
    sentinel: Sentinel,
    devices: Mutex<Vec<Entry>>,
    subscribers: Mutex<Vec<Subscriber>>,
    next_subscriber: AtomicU64,
    store: Option<Store>,
    config_path: Option<PathBuf>,
    /// `[experimental]` in `config.toml`, as read when the service started (D17.58).
    experimental: nv_ipc::Experimental,
    /// Held while profile files or `config.toml` are checked and changed, so two clients cannot
    /// race (for example two "create only" saves of the same name).
    files: Mutex<()>,
    /// Where to find control nodes; unset means real devices are only listed (`--no-hardware`).
    hardware: OnceLock<SysRoots>,
    /// The USB folder in sysfs for [`Request::Rescan`] (`None`: the real one). Set once at start.
    usb_root: OnceLock<Option<PathBuf>>,
    /// The RustGuard feature of each real driver, by model key.
    drivers: BTreeMap<&'static str, Feature>,
    /// When each driver (by model key) was last switched on again after its breaker tripped.
    driver_resets: Mutex<BTreeMap<&'static str, Instant>>,
    /// Wakes the watch thread when a device that may need watching appears (D16).
    watch_wake: Mutex<mpsc::Sender<()>>,
    /// The audio engine and its meter streams (D17).
    audio: Audio,
    /// The Recording Studio state (D17).
    studio: Arc<Studio>,
    /// The Soundboard manager (D17.33, SB4).
    soundboard: Arc<Soundboard>,
    /// This service, for the threads it starts (the audio engine's reader).
    me: Weak<Service>,
    /// Enhance, transcription and model downloads in the worker process (E1).
    processing: crate::processing::Processing,
    /// Collects and spaces out writes to real devices.
    pacing: Pacing,
    /// The settings kept for devices that forget theirs (D17.50), next to the profiles.
    kept: Option<nv_profile::kept::KeptStore>,
    /// Held while kept settings are read, compared and written back, one device at a time.
    kept_files: Mutex<()>,
    /// How long to wait before putting back a USB audio control (gain), so the system's own
    /// setting on connect has settled first and the two do not fight.
    audio_settle: Mutex<Duration>,
    /// Where to hear that the computer woke up (set once by `run`; unset in tests: no listener).
    resume_target: OnceLock<crate::autopause::LogindTarget>,
    /// The wake-up listener runs (started the first time a device that forgets is bound).
    resume_started: std::sync::Once,
}

impl Service {
    /// A service with no devices yet. `store` is `None` when no profile folder could be found.
    /// Starts one thread that waits (blocking, no polling) for the sentinel to switch a capability
    /// on or off, and tells the subscribers.
    pub fn new(
        sentinel: Sentinel,
        store: Option<Store>,
        config_path: Option<PathBuf>,
    ) -> Arc<Service> {
        Service::with_engine(sentinel, store, config_path, EngineConfig::default())
    }

    /// [`Service::new`] with a choice of how the audio engine is started (`--engine`,
    /// `--audio-fake`). The engine itself starts only when a client asks for meters.
    pub fn with_engine(
        sentinel: Sentinel,
        store: Option<Store>,
        config_path: Option<PathBuf>,
        engine: EngineConfig,
    ) -> Arc<Service> {
        Service::with_studio(
            sentinel,
            store,
            config_path,
            engine,
            StudioConfig::default(),
        )
    }

    /// [`Service::with_engine`] with explicit Recording Studio directories.
    pub fn with_studio(
        sentinel: Sentinel,
        store: Option<Store>,
        config_path: Option<PathBuf>,
        engine: EngineConfig,
        studio_config: StudioConfig,
    ) -> Arc<Service> {
        let drivers = nv_drivers::DRIVERS
            .iter()
            .map(|d| {
                (
                    d.model.key,
                    nv_drivers::hid::register_feature(sentinel.guard(), d.feature, d.explain),
                )
            })
            .collect();
        let (watch_wake, watch_rx) = mpsc::channel::<()>();
        let kept_store = store
            .as_ref()
            .map(|s| nv_profile::kept::KeptStore::beside(s.dir()));
        let experimental = config_path
            .as_deref()
            .and_then(|p| config::load(p).ok())
            .map(|c| c.experimental)
            .unwrap_or_default();
        let service = Arc::new_cyclic(|me| Service {
            sentinel,
            devices: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            next_subscriber: AtomicU64::new(1),
            store,
            config_path,
            experimental,
            files: Mutex::new(()),
            hardware: OnceLock::new(),
            usb_root: OnceLock::new(),
            drivers,
            driver_resets: Mutex::new(BTreeMap::new()),
            watch_wake: Mutex::new(watch_wake),
            audio: Audio::new(engine),
            studio: Arc::new(Studio::new(studio_config)),
            soundboard: Arc::new(Soundboard::new(SoundboardConfig::default())),
            me: me.clone(),
            processing: Default::default(),
            pacing: Pacing::new(WRITE_SETTLE, MAX_WRITES_PER_SECOND),
            kept: kept_store,
            kept_files: Mutex::new(()),
            audio_settle: Mutex::new(kept::AUDIO_SETTLE),
            resume_target: OnceLock::new(),
            resume_started: std::sync::Once::new(),
        });
        service.soundboard.set_voice_fx(experimental.voice_fx);
        Service::start_watch(&service, watch_rx);
        // The callbacks run wherever the state changes (inside a driver call, with the device list
        // locked), so they only wake the thread below.
        let (tx, rx) = mpsc::channel::<()>();
        for feature in service.guard().features() {
            let id = feature.id().as_str();
            if id.starts_with("cap.") || id.starts_with("driver.") {
                let tx = tx.clone();
                feature.on_change(move |_| {
                    let _ = tx.send(());
                });
            }
        }
        drop(tx);
        let weak = Arc::downgrade(&service);
        let _ = std::thread::Builder::new()
            .name("nv-allowed".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    // Several changes in a row (facts arrive together) need one refresh.
                    while rx.try_recv().is_ok() {}
                    match weak.upgrade() {
                        Some(s) => s.refresh_allowed(),
                        None => break,
                    }
                }
            });
        service
    }

    /// The one exception to "no polling" (D16, D17.50): some devices change a setting without a
    /// word, so the service reads those parameters every [`WATCH_EVERY`], but only while such a
    /// device is bound. With none, the thread sleeps in a blocking receive until one is added.
    fn start_watch(service: &Arc<Service>, rx: mpsc::Receiver<()>) {
        let weak = Arc::downgrade(service);
        let _ = std::thread::Builder::new()
            .name("nv-watch".into())
            .spawn(move || {
                let mut last: HashMap<(String, &'static str), Seen1> = HashMap::new();
                loop {
                    let active = match weak.upgrade() {
                        Some(s) => s.needs_watch(),
                        None => return,
                    };
                    let woke = if active {
                        rx.recv_timeout(WATCH_EVERY)
                            .map_err(|e| e == mpsc::RecvTimeoutError::Disconnected)
                    } else {
                        last.clear();
                        rx.recv().map_err(|_| true)
                    };
                    if woke == Err(true) {
                        return;
                    }
                    while rx.try_recv().is_ok() {}
                    match weak.upgrade() {
                        Some(s) => s.watch_once(&mut last),
                        None => return,
                    }
                }
            });
    }

    /// True when a bound device has parameters to watch.
    fn needs_watch(&self) -> bool {
        lock(&self.devices)
            .iter()
            .any(|e| matches!(&e.kind, Kind::Driven(d) if !d.watched().is_empty()))
    }

    /// Reads every watched parameter once and tells the clients what changed since `last`. Only
    /// reads go out, through the same safety layer as any read. A parameter the sentinel or the
    /// firmware check does not let us read is not watched.
    pub(crate) fn watch_once(&self, last: &mut HashMap<(String, &'static str), Seen1>) {
        let (events, transitions) = self.watch_events_with_transitions(last);
        for ev in &events {
            self.broadcast(ev);
        }
        for tr in transitions {
            self.studio_on_tx_transition(&tr.device, tr.param, tr.dropped);
        }
    }

    /// The events of one round of [`watch_once`](Self::watch_once), without sending them.
    #[cfg_attr(not(test), allow(dead_code))]
    fn watch_events(&self, last: &mut HashMap<(String, &'static str), Seen1>) -> Vec<Event> {
        self.watch_events_with_transitions(last).0
    }

    fn watch_events_with_transitions(
        &self,
        last: &mut HashMap<(String, &'static str), Seen1>,
    ) -> (Vec<Event>, Vec<TxTransition>) {
        let mut devices = lock(&self.devices);
        let mut events = Vec::new();
        let mut transitions = Vec::new();
        for entry in devices.iter_mut() {
            let Kind::Driven(d) = &mut entry.kind else {
                continue;
            };
            for &param in d.watched() {
                let now: Seen1 = match d.read(&self.sentinel, param) {
                    Ok(v) => Ok(v),
                    Err(nv_drivers::DeviceError::Driver(e)) => Err(e.0),
                    Err(_) => continue,
                };
                let key = (entry.id.clone(), param);
                let prev = last.get(&key);
                if prev == Some(&now) {
                    continue;
                }
                match prev {
                    Some(Ok(_)) if now.is_err() => transitions.push(TxTransition {
                        device: entry.id.clone(),
                        param,
                        dropped: true,
                    }),
                    Some(Err(_)) if now.is_ok() => transitions.push(TxTransition {
                        device: entry.id.clone(),
                        param,
                        dropped: false,
                    }),
                    _ => {}
                }
                events.push(match &now {
                    Ok(v) => Event::ParamChanged {
                        device: entry.id.clone(),
                        param: param.to_owned(),
                        value: *v,
                    },
                    Err(why) => Event::ParamAbsent {
                        device: entry.id.clone(),
                        param: param.to_owned(),
                        reason: why.clone(),
                    },
                });
                last.insert(key, now);
            }
        }
        last.retain(|(id, _), _| devices.iter().any(|e| &e.id == id));
        (events, transitions)
    }

    /// Tells the watch thread a device may need watching.
    fn wake_watch(&self) {
        let _ = lock(&self.watch_wake).send(());
    }

    /// The RustGuard handle.
    pub fn guard(&self) -> &Guard {
        self.sentinel.guard()
    }

    /// The sentinel.
    pub(crate) fn sentinel(&self) -> &Sentinel {
        &self.sentinel
    }

    /// The audio part.
    pub(crate) fn audio(&self) -> &Audio {
        &self.audio
    }

    /// The studio state.
    pub(crate) fn studio(&self) -> &Studio {
        &self.studio
    }

    /// Cloned handle to the studio state so background timers do not hold `Arc<Service>` across waits.
    pub(crate) fn studio_arc(&self) -> Arc<Studio> {
        Arc::clone(&self.studio)
    }

    /// The soundboard state.
    pub(crate) fn soundboard(&self) -> &Soundboard {
        &self.soundboard
    }

    /// The processing part (E1).
    pub(crate) fn processing(&self) -> &crate::processing::Processing {
        &self.processing
    }

    /// Cloned handle to the soundboard state so background timers do not hold `Arc<Service>` across waits.
    pub(crate) fn soundboard_arc(&self) -> Arc<Soundboard> {
        Arc::clone(&self.soundboard)
    }

    /// Snapshot of connected devices for the Recording Studio.
    pub(crate) fn studio_devices(&self) -> Vec<crate::studio::StudioDeviceInfo> {
        if self.engine_running()
            && let Response::AudioStatus { status } = self.audio_status()
        {
            self.record_open_audio_nodes(&status.nodes);
        }
        let mut devices = lock(&self.devices);
        devices
            .iter_mut()
            .map(|e| {
                let model = match &e.kind {
                    Kind::Driven(d) => d.model().key.to_owned(),
                    Kind::Seen { .. } => e
                        .usb
                        .as_ref()
                        .and_then(|s| s.model)
                        .map_or("unknown", |m| m.key)
                        .to_owned(),
                };
                let name = match &e.kind {
                    Kind::Driven(d) => d.model().name.to_owned(),
                    Kind::Seen { .. } => e
                        .usb
                        .as_ref()
                        .and_then(|s| s.model)
                        .map_or("Unknown device", |m| m.name)
                        .to_owned(),
                };
                let mut transmitters = Vec::new();
                if model == "wireless-micro"
                    && let Kind::Driven(d) = &mut e.kind
                {
                    for (tx_id, param) in [("tx1", "tx1.noise"), ("tx2", "tx2.noise")] {
                        let connected = match d.read(&self.sentinel, param) {
                            Ok(_) => true,
                            Err(nv_drivers::DeviceError::Driver(_)) => false,
                            Err(_) => false,
                        };
                        transmitters.push(nv_ipc::TransmitterState {
                            id: tx_id.to_owned(),
                            connected,
                            // Neither is read from the device yet: say so instead of
                            // reporting "full and unmuted" as if it were measured (F28).
                            battery_pct: None,
                            muted: None,
                        });
                    }
                }
                let channel_use = match e.merged {
                    Some(true) => ChannelUse::OneVoice,
                    Some(false) => ChannelUse::Separate,
                    None => self.read_channel_use(e),
                };
                crate::studio::StudioDeviceInfo {
                    channel_use,
                    id: e.id.clone(),
                    model,
                    name,
                    transmitters,
                }
            })
            .collect()
    }

    /// How the channels of a device belong together. A wireless receiver is asked whether it is in
    /// Merged mode; one we cannot ask counts as separate voices, so nobody is left out.
    fn read_channel_use(&self, e: &mut Entry) -> ChannelUse {
        let Kind::Driven(d) = &mut e.kind else {
            let model = e.usb.as_ref().and_then(|s| s.model);
            return match model {
                Some(m) if m.param("routing").is_some() => ChannelUse::Separate,
                _ => ChannelUse::Linked,
            };
        };
        if d.model().param("routing").is_none() {
            return ChannelUse::Linked;
        }
        e.merged = match d.read(&self.sentinel, "routing") {
            Ok(Value::Choice(at)) => Some(at == 0),
            _ => None,
        };
        match e.merged {
            Some(true) => ChannelUse::OneVoice,
            _ => ChannelUse::Separate,
        }
    }

    /// How the channels of the source `id` belong together, asked again. Any other microphone is
    /// one device with one strip.
    pub(crate) fn channel_use(&self, id: &str) -> ChannelUse {
        let mut devices = lock(&self.devices);
        let entry = devices.iter_mut().find(|e| e.id == id);
        entry.map_or(ChannelUse::Linked, |e| self.read_channel_use(e))
    }

    /// A weak handle to this service, for threads it starts.
    pub(crate) fn me(&self) -> Weak<Service> {
        self.me.clone()
    }

    /// The service's settings file, when it has one.
    pub(crate) fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }

    /// What `config.toml` switched on when the service started (D17.58).
    pub(crate) fn experimental(&self) -> nv_ipc::Experimental {
        self.experimental
    }

    /// The ids of the connected devices, in the list's order.
    pub(crate) fn device_ids(&self) -> Vec<String> {
        lock(&self.devices).iter().map(|e| e.id.clone()).collect()
    }

    /// Whose audio a source id has, for the engine: `"pw:<node.name>"` opens any PipeWire source
    /// node directly (D17.30), a real device opens by its USB vendor, product and port (also one
    /// that is only listed: its sound works without HID control), and a simulated one only
    /// synthetic sound.
    pub(crate) fn audio_target(&self, id: &str) -> Result<nv_audio::proto::Target, String> {
        if let Some(name) = id.strip_prefix(nv_ipc::PW_SOURCE_PREFIX) {
            if name.is_empty() {
                return Err(
                    "PipeWire source id \"pw:\" is missing the node name (use \"pw:<node.name>\")."
                        .into(),
                );
            }
            return Ok(nv_audio::proto::Target::Node {
                name: name.to_owned(),
                serial: None,
            });
        }
        let devices = lock(&self.devices);
        let Some(entry) = devices.iter().find(|e| e.id == id) else {
            return Err(format!(
                "No device called {id} is connected. Ask for the device list to see the ids, or \
                 use \"pw:<node.name>\" for any PipeWire source."
            ));
        };
        Ok(match &entry.usb {
            Some(seen) => nv_audio::proto::Target::Usb {
                vendor: seen.vendor,
                product: seen.product,
                port: seen.port.clone(),
            },
            None => nv_audio::proto::Target::Synthetic,
        })
    }

    /// Reads whether hardware direct monitoring (`monitor.direct`) is currently active on
    /// `device_id` without ever writing to hardware. Returns `None` when the device is not
    /// connected, lacks `monitor.direct`, or cannot be read safely.
    pub(crate) fn hardware_direct_monitor(&self, device_id: &str) -> Option<bool> {
        let mut devices = lock(&self.devices);
        let entry = devices.iter_mut().find(|e| e.id == device_id)?;
        let Kind::Driven(d) = &mut entry.kind else {
            return None;
        };
        d.model().param("monitor.direct")?;
        match d.read(&self.sentinel, "monitor.direct") {
            Ok(Value::Bool(on)) => Some(on),
            _ => None,
        }
    }

    /// Connected USB devices as `(device_id, Target::Usb)` pairs, for optionally overlaying our
    /// device ids onto generic PipeWire sources (D17.30).
    pub(crate) fn usb_device_targets(&self) -> Vec<(String, nv_audio::proto::Target)> {
        lock(&self.devices)
            .iter()
            .filter_map(|e| {
                e.usb.as_ref().map(|seen| {
                    (
                        e.id.clone(),
                        nv_audio::proto::Target::Usb {
                            vendor: seen.vendor,
                            product: seen.product,
                            port: seen.port.clone(),
                        },
                    )
                })
            })
            .collect()
    }

    // ----- devices -------------------------------------------------------------------------------

    /// Adds a simulated device of `model` and applies its default profile.
    pub fn add_simulated(&self, model: &'static DeviceModel) -> String {
        let device = Device::new(Box::new(nv_sim::SimDevice::new(model)));
        let mut devices = lock(&self.devices);
        let id = unique_id(&devices, &format!("sim-{}", model.key));
        self.sentinel.connected(model);
        let allowed = self.sentinel.allowed(model);
        devices.push(Entry {
            merged: None,
            kept: None,
            id: id.clone(),
            kind: Kind::Driven(Handle::new(device)),
            allowed,
            profile: None,
            edited: false,
            usb: None,
        });
        let summary = summary(devices.last().expect("just pushed"));
        self.broadcast(&Event::DeviceAdded { device: summary });
        let last = devices.len() - 1;
        self.apply_default_profile(&mut devices[last]);
        id
    }

    /// Adds a simulated device that pretends to be real hardware (`nv-sim`, for tests): it meets
    /// the same checks a real device does (verified parameters and firmware only) and the same
    /// collecting and spacing of writes. No default profile is applied. This only ever makes a
    /// device stricter than [`add_simulated`](Self::add_simulated).
    #[doc(hidden)]
    pub fn add_simulated_as_hardware(&self, model: &'static DeviceModel) -> String {
        self.add_sim_as_hardware(nv_sim::SimDevice::pretending_real(model))
    }

    /// [`add_simulated_as_hardware`](Self::add_simulated_as_hardware) with a device a test has
    /// set up (another firmware, a handle to change it from outside). Like a real device that
    /// is bound, one that forgets its settings gets the kept ones put back (D17.50), here before
    /// this returns.
    #[doc(hidden)]
    pub fn add_sim_as_hardware(&self, sim: nv_sim::SimDevice) -> String {
        let model = nv_drivers::Driver::model(&sim);
        let id = self.add_device(Device::new(Box::new(sim)));
        if kept::keeps_settings(model) {
            self.restore_kept(&id, kept::Why::Connected);
        }
        id
    }

    /// Makes writes to real devices slower than the built-in limits, for tests: the wait for a
    /// newer value is at least what it is now, and at most `per_second` (but never more than the
    /// built-in [`MAX_WRITES_PER_SECOND`]) writes a second go to one device. Cannot loosen them.
    #[doc(hidden)]
    pub fn tighten_write_limits(&self, settle: Duration, per_second: usize) {
        self.pacing.tighten(settle, per_second);
    }

    /// Adds a device with any driver (tests use a fake one that counts writes).
    pub(crate) fn add_device(&self, device: Device) -> String {
        let model = device.model();
        let mut devices = lock(&self.devices);
        let id = unique_id(&devices, &format!("test-{}", model.key));
        self.sentinel.connected(model);
        let allowed = self.sentinel.allowed(model);
        devices.push(Entry {
            merged: None,
            kept: None,
            id: id.clone(),
            kind: Kind::Driven(Handle::new(device)),
            allowed,
            profile: None,
            edited: false,
            usb: None,
        });
        id
    }

    /// The USB folder in sysfs that [`Request::Rescan`] reads (`None`: `/sys/bus/usb/devices`).
    /// Call it once at start; a second call changes nothing.
    pub fn set_usb_root(&self, usb_root: Option<PathBuf>) {
        let _ = self.usb_root.set(usb_root);
    }

    /// Lets the service bind real devices to their drivers, finding control nodes under `roots`.
    /// Without this call (`--no-hardware`) real devices are only listed. Call it before the first
    /// scan; a second call changes nothing.
    pub fn enable_hardware(&self, roots: SysRoots) {
        let _ = self.hardware.set(roots);
    }

    /// The RustGuard feature of the real driver for the model with key `model`.
    pub fn driver_feature(&self, model: &str) -> Option<&Feature> {
        self.drivers.get(model)
    }

    /// Tries to bind a driver to a device on the bus. Opens nothing and sends nothing: it reads
    /// sysfs and asks the kernel whether the control node may be opened.
    fn bind(&self, seen: &Seen) -> Result<Device, Unbound> {
        if is_bootloader(seen) {
            return Err(Unbound::fixed(
                "it is in firmware update (bootloader) mode, and Norse Voice never talks to a \
                 device in that mode; it shows up as normal once it starts as a microphone again",
            ));
        }
        let Some(model) = seen.model else {
            return Err(Unbound::fixed(
                "Norse Voice does not know this device, so it leaves it alone; there is nothing \
                 to do",
            ));
        };
        let (Some(info), Some(feature)) =
            (nv_drivers::driver_for(model), self.drivers.get(model.key))
        else {
            return Err(Unbound::fixed(format!(
                "Norse Voice has no driver for the {} yet; it still works as a normal USB \
                 microphone, and control comes in a later version",
                model.name
            )));
        };
        let Some(roots) = self.hardware.get() else {
            return Err(Unbound::fixed(
                "the service runs with --no-hardware, so real devices are only listed; start \
                 norse-voiced without --no-hardware to control it",
            ));
        };
        // With RustGuard off nothing would switch a failing driver off (D4): list, never control.
        self.sentinel
            .check_hardware()
            .map_err(|denied| Unbound::fixed(denied.to_string()))?;
        if !feature.is_enabled() {
            // Switched on again only by a USB add (see `reset_driver`), never here.
            return Err(Unbound::fixed(driver_off_reason(feature)));
        }
        // Firmware we have no captures of gets nothing, not even a query (CONTRIBUTING.md):
        // the device is only listed, and never opened.
        if model.verified_firmware.is_empty() {
            return Err(Unbound::fixed(format!(
                "Norse Voice has not tested the {} with its own USB captures yet, so it sends \
                 nothing to it; it still works as a normal USB device, and control comes in a \
                 later version",
                model.name
            )));
        }
        if !model.verified_firmware.contains(&seen.firmware.as_str()) {
            return Err(Unbound {
                reason: firmware_reason(model, &seen.firmware),
                may_settle: false,
                blocker: Some(Blocker::FirmwareNotVerified),
            });
        }
        let settle = |e: hidraw::Unavailable| Unbound {
            may_settle: e.may_settle(),
            blocker: matches!(e, hidraw::Unavailable::NoPermission(_))
                .then_some(Blocker::NeedsAccess),
            reason: with_next_step(&e),
        };
        let node = hidraw::control_node(roots, &seen.port).map_err(settle)?;
        hidraw::accessible(&node).map_err(settle)?;
        let firmware = Some(seen.firmware.clone());
        Ok(Device::new((info.connect)(
            &node,
            firmware,
            feature.clone(),
        )))
    }

    /// Adds a device seen on the bus. When its model has a driver and its control node may be
    /// opened, it is bound (nothing is sent to it, no profile is applied); otherwise it is listed
    /// with the reason.
    pub fn add_seen(&self, seen: Seen) -> String {
        let mut devices = lock(&self.devices);
        self.insert_seen(&mut devices, seen)
    }

    /// [`add_seen`](Self::add_seen) with the device list already locked.
    fn insert_seen(&self, devices: &mut Vec<Entry>, seen: Seen) -> String {
        let id = unique_id(devices, &format!("usb-{}", seen.port));
        let (kind, allowed) = match self.bind(&seen) {
            Ok(device) => {
                let model = device.model();
                self.sentinel.connected(model);
                self.guard().note(
                    "device.bound",
                    format!(
                        "{} on USB port {} (firmware {}): driver bound, nothing sent",
                        model.name, seen.port, seen.firmware
                    ),
                );
                let allowed = self.sentinel.allowed(model);
                self.restore_kept_soon(&id, model);
                (Kind::Driven(Handle::new(device)), allowed)
            }
            Err(e) => {
                let name = seen.model.map_or("an unknown device", |m| m.name);
                self.guard().note(
                    "device.seen",
                    format!(
                        "{name} on USB port {} (firmware {}): left alone, {}",
                        seen.port, seen.firmware, e.reason
                    ),
                );
                (
                    Kind::Seen {
                        reason: e.reason,
                        blocker: e.blocker,
                    },
                    Vec::new(),
                )
            }
        };
        devices.push(Entry {
            merged: None,
            kept: None,
            id: id.clone(),
            kind,
            allowed,
            profile: None,
            edited: false,
            usb: Some(seen),
        });
        self.broadcast(&Event::DeviceAdded {
            device: summary(devices.last().expect("just pushed")),
        });
        id
    }

    /// Tries once to bind the listed device on `port` (after its hidraw node appeared).
    fn bind_listed(&self, port: &str) -> Bind {
        let mut devices = lock(&self.devices);
        let Some(entry) = devices.iter_mut().find(|e| e.port() == Some(port)) else {
            return Bind::Done;
        };
        if matches!(entry.kind, Kind::Driven(_)) {
            return Bind::Done;
        }
        let Some(seen) = entry.usb.clone() else {
            return Bind::Done;
        };
        match self.bind(&seen) {
            Ok(device) => {
                let model = device.model();
                self.sentinel.connected(model);
                entry.allowed = self.sentinel.allowed(model);
                entry.kind = Kind::Driven(Handle::new(device));
                self.guard().note(
                    "device.bound",
                    format!(
                        "{} on USB port {port}: driver bound, nothing sent",
                        model.name
                    ),
                );
                self.broadcast(&Event::DeviceChanged {
                    device: summary(entry),
                });
                self.restore_kept_soon(&entry.id, model);
                Bind::Done
            }
            Err(e) => {
                let again = e.may_settle;
                if let Kind::Seen { reason, blocker } = &mut entry.kind
                    && (*reason != e.reason || *blocker != e.blocker)
                {
                    *reason = e.reason;
                    *blocker = e.blocker;
                }
                if again { Bind::Again } else { Bind::Done }
            }
        }
    }

    /// A real device stops being driven: it is listed as detected, not controllable, with `reason`.
    fn unbind(&self, entry: &mut Entry, reason: String) {
        let Kind::Driven(device) = &entry.kind else {
            return;
        };
        if device.is_simulated() {
            return;
        }
        let model = device.model();
        self.sentinel.disconnected(model);
        self.guard().warn(
            "device.unbound",
            format!("{}: no longer controlled, {reason}", model.name),
        );
        entry.kind = Kind::Seen {
            reason,
            blocker: None,
        };
        entry.allowed.clear();
        self.broadcast(&Event::DeviceChanged {
            device: summary(entry),
        });
    }

    /// Updates the device list for a kernel event. A USB add of a RØDE device reads sysfs again
    /// (`usb_root`, or the real one) and lists it, binding its driver when it can; a USB remove
    /// drops it. A hidraw add binds a listed device whose node was not there yet (tried a few
    /// times while udev sets the permissions); a hidraw remove unbinds it. Nothing is ever sent to
    /// a device. Events for other vendors or ports we do not list change nothing.
    pub fn usb_event(self: &Arc<Self>, event: &Uevent, usb_root: Option<&Path>) {
        if event
            .vendor
            .is_some_and(|v| v != nv_drivers::models::RODE_VENDOR)
        {
            return;
        }
        match (event.subsystem, event.action) {
            (Subsystem::Usb, Action::Add) => {
                let Some(seen) = scan(usb_root).into_iter().find(|s| s.port == event.port) else {
                    // Gone again already; its remove event follows.
                    return;
                };
                // A genuine plug-in: the one place a tripped driver may get a new chance.
                if let Some(model) = seen.model {
                    self.reset_driver(model);
                }
                let mut devices = lock(&self.devices);
                match devices
                    .iter()
                    .position(|e| e.port() == Some(seen.port.as_str()))
                {
                    None => {
                        self.insert_seen(&mut devices, seen);
                    }
                    Some(at)
                        if devices[at]
                            .usb
                            .as_ref()
                            .is_some_and(|old| same_usb(old, &seen)) =>
                    {
                        // A repeat (the scan at start and the event both saw it), or a replug whose
                        // remove was lost: the same device. Bind it if it is not driven.
                        drop(devices);
                        self.bind_listed(&event.port);
                    }
                    Some(at) => {
                        // Another device, or the same one with other firmware or in bootloader
                        // mode, now sits on this port (its remove was lost): never keep the old
                        // binding.
                        self.remove_at(
                            &mut devices,
                            at,
                            "another device (or other firmware) appeared on its port",
                        );
                        self.insert_seen(&mut devices, seen);
                    }
                }
            }
            (Subsystem::Usb, Action::Remove) => {
                let mut devices = lock(&self.devices);
                if let Some(at) = devices
                    .iter()
                    .position(|e| e.port() == Some(event.port.as_str()))
                {
                    self.remove_at(&mut devices, at, "it was unplugged");
                }
            }
            (Subsystem::Hidraw, Action::Add) => {
                if self.bind_listed(&event.port) == Bind::Done {
                    return;
                }
                let weak = Arc::downgrade(self);
                let port = event.port.clone();
                let _ = std::thread::Builder::new()
                    .name("nv-bind".into())
                    .spawn(move || {
                        for _ in 1..BIND_TRIES {
                            std::thread::sleep(BIND_PAUSE);
                            match weak.upgrade() {
                                Some(s) if s.bind_listed(&port) == Bind::Again => {}
                                _ => return,
                            }
                        }
                    });
            }
            (Subsystem::Hidraw, Action::Remove) => {
                // Another HID node of the same device may have gone; only the control node counts.
                if let Some(roots) = self.hardware.get()
                    && hidraw::control_node(roots, &event.port).is_ok()
                {
                    return;
                }
                let mut devices = lock(&self.devices);
                if let Some(entry) = devices
                    .iter_mut()
                    .find(|e| e.port() == Some(event.port.as_str()))
                {
                    self.unbind(
                        entry,
                        "its HID control interface went away (it comes back when the device is \
                         plugged in again)"
                            .into(),
                    );
                }
            }
        }
    }

    /// Removes the entry at `at`, telling the sentinel and the subscribers.
    fn remove_at(&self, devices: &mut Vec<Entry>, at: usize, why: &str) {
        let entry = devices.remove(at);
        if let Kind::Driven(d) = &entry.kind {
            self.sentinel.disconnected(d.model());
        }
        self.guard().note(
            "device.gone",
            format!(
                "The device on USB port {} is no longer listed: {why}",
                entry.port().unwrap_or("?")
            ),
        );
        self.broadcast(&Event::DeviceRemoved { id: entry.id });
    }

    /// Switches a driver that its breaker switched off on again, because a device of `model` was
    /// plugged in. At most once per [`DRIVER_RESET_EVERY`] per model. The breaker belongs to the
    /// model, not the port: plugging in a second device of the model resets it for both.
    fn reset_driver(&self, model: &DeviceModel) {
        let Some(feature) = self.drivers.get(model.key) else {
            return;
        };
        if feature.is_enabled() {
            return;
        }
        let mut resets = lock(&self.driver_resets);
        let now = Instant::now();
        if let Some(last) = resets.get(model.key)
            && now.duration_since(*last) < DRIVER_RESET_EVERY
        {
            self.guard().warn(
                "driver.reset-refused",
                format!(
                    "The {} driver stays off: it was switched on again less than {} s ago",
                    model.name,
                    DRIVER_RESET_EVERY.as_secs()
                ),
            );
            return;
        }
        resets.insert(model.key, now);
        feature.reset();
        self.guard().note(
            "driver.reset",
            format!("The {} driver is on again (device plugged in)", model.name),
        );
    }

    /// Reads the USB devices from sysfs again (`usb_root`, or the real one) and makes the list
    /// match, after kernel events may have been lost (a netlink overflow). Entries whose port is
    /// empty are removed, entries whose port now has another device (or other firmware) are
    /// replaced, new devices are added, and driven devices whose control node went away are
    /// unbound; each change is told to the subscribers. Listed devices that are not driven get
    /// one try to bind. No driver is reset here (that needs a USB add), and nothing is sent to a
    /// device.
    pub fn rescan(&self, usb_root: Option<&Path>) {
        // A folder that cannot be read says nothing about the devices: never empty the list then.
        let root = usb_root.unwrap_or(Path::new("/sys/bus/usb/devices"));
        if let Err(e) = std::fs::read_dir(root) {
            self.guard().warn(
                "hotplug.rescan",
                format!("Could not read {} again: {e}", root.display()),
            );
            return;
        }
        self.reconcile(scan(usb_root));
    }

    fn reconcile(&self, mut seen: Vec<Seen>) {
        let mut retry = Vec::new();
        {
            let mut devices = lock(&self.devices);
            let mut at = 0;
            while at < devices.len() {
                let Some(old) = devices[at].usb.clone() else {
                    at += 1; // simulated
                    continue;
                };
                match seen.iter().position(|s| s.port == old.port) {
                    None => {
                        self.remove_at(&mut devices, at, "it is no longer on the USB bus");
                        continue;
                    }
                    Some(i) if same_usb(&old, &seen[i]) => {
                        seen.remove(i);
                        let entry = &mut devices[at];
                        match &entry.kind {
                            Kind::Seen { .. } => retry.push(old.port),
                            Kind::Driven(_) => {
                                if let Some(roots) = self.hardware.get()
                                    && let Err(e) = hidraw::control_node(roots, &old.port)
                                {
                                    self.unbind(entry, with_next_step(&e));
                                }
                            }
                        }
                        at += 1;
                    }
                    Some(_) => {
                        self.remove_at(
                            &mut devices,
                            at,
                            "another device (or other firmware) is on its port now",
                        );
                    }
                }
            }
            for s in seen {
                self.insert_seen(&mut devices, s);
            }
        }
        for port in retry {
            self.bind_listed(&port);
        }
    }

    /// Removes every device (at shutdown), telling the sentinel and the subscribers.
    pub fn remove_all(&self) {
        let mut devices = lock(&self.devices);
        for entry in devices.drain(..) {
            if let Kind::Driven(d) = &entry.kind {
                self.sentinel.disconnected(d.model());
            }
            self.broadcast(&Event::DeviceRemoved { id: entry.id });
        }
    }

    /// Applies the configured default profile to a simulated device. Never to a real one: nothing
    /// is written to a real device when it connects (the person applies a profile there).
    fn apply_default_profile(&self, entry: &mut Entry) {
        let Kind::Driven(device) = &entry.kind else {
            return;
        };
        if !device.is_simulated() {
            return;
        }
        let model = device.model();
        let Some(path) = &self.config_path else {
            return;
        };
        let cfg = match config::load(path) {
            Ok(c) => c,
            Err(e) => {
                self.guard().warn(
                    "config.unreadable",
                    format!("{e}; using no default profiles"),
                );
                return;
            }
        };
        let Some(name) = cfg.default_profile.get(model.key) else {
            return;
        };
        let Some(profile) = self.store.as_ref().and_then(|s| s.find(name)) else {
            self.guard().warn(
                "profile.default-missing",
                format!(
                    "The default profile {name:?} for {} was not found",
                    model.name
                ),
            );
            return;
        };
        match self.apply(entry, &profile) {
            Ok((applied, skipped)) => self.guard().note(
                "profile.default-applied",
                format!(
                    "Applied {name:?} to {}: {applied} set, {} skipped",
                    model.name,
                    skipped.len()
                ),
            ),
            Err(e) => self.guard().warn("profile.default-failed", e),
        }
    }

    /// Unbinds every real device whose driver RustGuard switched off (its breaker tripped), then
    /// tells the subscribers about every device whose allowed capabilities changed.
    pub fn refresh_allowed(&self) {
        let mut devices = lock(&self.devices);
        for entry in devices.iter_mut() {
            let Kind::Driven(d) = &entry.kind else {
                continue;
            };
            if d.is_simulated() {
                // Simulated devices have no driver feature.
            } else if let Some(feature) = self.drivers.get(d.model().key)
                && !feature.is_enabled()
            {
                self.unbind(entry, driver_off_reason(feature));
                continue;
            }
            let Kind::Driven(d) = &entry.kind else {
                continue;
            };
            let now = self.sentinel.allowed(d.model());
            if now != entry.allowed {
                entry.allowed = now;
                self.broadcast(&Event::AllowedChanged {
                    device: summary(entry),
                });
            }
        }
    }

    // ----- subscribers ---------------------------------------------------------------------------

    /// Makes `stream` a subscriber: sends [`Response::Subscribed`] on it and from then on every
    /// event. Returns the id for [`Service::unsubscribe`]. No event can come before `Subscribed`,
    /// and none is lost after it.
    pub fn subscribe(&self, stream: &UnixStream) -> std::io::Result<u64> {
        let mut writer = stream.try_clone()?;
        let mut subs = lock(&self.subscribers);
        if subs.len() >= MAX_SUBSCRIBERS {
            let _ = nv_ipc::send(
                &mut writer,
                &error(format!(
                    "The service already has {MAX_SUBSCRIBERS} event streams open, which is its \
                     limit. Close a Norse Voice window, tray or 'norse-voice-ctl watch' you do not \
                     need, then try again."
                )),
            );
            return Err(std::io::Error::other("too many subscribers"));
        }
        writer.set_write_timeout(Some(SUBSCRIBER_WRITE_TIMEOUT))?;
        nv_ipc::send(&mut writer, &Response::Subscribed)?;
        let id = self.next_subscriber.fetch_add(1, Ordering::Relaxed);
        subs.push(Subscriber { id, stream: writer });
        Ok(id)
    }

    /// Forgets a subscriber (its connection closed).
    pub fn unsubscribe(&self, id: u64) {
        lock(&self.subscribers).retain(|s| s.id != id);
    }

    /// How many event streams are open.
    pub fn subscriber_count(&self) -> usize {
        lock(&self.subscribers).len()
    }

    /// Sends an event to every subscriber without ever waiting on one: a subscriber whose socket
    /// buffer is full (it stopped reading) is dropped and its connection shut down, so it sees
    /// the end of the stream and can connect again, instead of slowing the service (which holds
    /// the device list while it broadcasts) or getting half an event.
    pub(crate) fn broadcast(&self, event: &Event) {
        if let Event::StudioTransportChanged { status } = event {
            self.processing_transport_changed(status.state);
        }
        if matches!(
            event,
            Event::DeviceAdded { .. } | Event::DeviceChanged { .. } | Event::AllowedChanged { .. }
        ) {
            self.wake_watch();
        }
        if matches!(
            event,
            Event::DeviceAdded { .. } | Event::DeviceRemoved { .. }
        ) {
            // Norse Voice Mix takes in or lets go of the device (D17.54), from its own thread:
            // this may run under the device list's lock.
            self.voice_mix_after_hotplug();
        }
        let mut subs = lock(&self.subscribers);
        if subs.is_empty() {
            return;
        }
        let Ok(mut line) = serde_json::to_vec(event) else {
            return;
        };
        line.push(b'\n');
        subs.retain(|s| {
            let flags = rustix::net::SendFlags::DONTWAIT | rustix::net::SendFlags::NOSIGNAL;
            let sent = rustix::net::send(&s.stream, &line, flags);
            let whole = matches!(sent, Ok(n) if n == line.len());
            if !whole {
                let _ = s.stream.shutdown(std::net::Shutdown::Both);
            }
            whole
        });
    }

    // ----- requests ------------------------------------------------------------------------------

    /// Answers one request as an in-process trusted client. [`Request::Hello`] and
    /// [`Request::Subscribe`] belong to the connection and are handled by the server; here they get
    /// a plain answer.
    pub fn handle(&self, req: Request) -> Response {
        self.handle_for_client(req, "app")
    }

    /// Answers one request with role enforcement based on `client` from [`Request::Hello`].
    pub fn handle_for_client(&self, req: Request, client: &str) -> Response {
        let role = ClientRole::from_hello(client);
        if !self.experimental.voice_fx && req.is_voice_fx() {
            return error(nv_ipc::VOICE_FX_OFF);
        }
        let req = match enforce_client_role(req, role) {
            Ok(req) => req,
            Err(msg) => return error(msg),
        };
        if role == ClientRole::Mcp
            && matches!(req, Request::Set { .. } | Request::ApplyProfile { .. })
            && self.recording_in_progress()
        {
            return error(
                "Refused: the assistant cannot change a device setting, mute or unmute a \
                 microphone, or apply a profile while a recording is running, because that would \
                 change the sound of the take. Ask the person to do it in Norse Voice, or try \
                 again when the recording has stopped.",
            );
        }
        match req {
            Request::Hello { .. } => Response::Hello {
                version: nv_ipc::VERSION,
                experimental: self.experimental,
            },
            Request::Subscribe => error("Subscribe is answered by the connection, not here."),
            Request::Meters { .. } => error("Meters is answered by the connection, not here."),
            Request::AudioStatus => self.audio_status(),
            Request::AudioRetry => self.audio_retry(),
            Request::VoiceMixStatus => self.voice_mix_status(),
            Request::VoiceMixSet { on } => {
                if on
                    && role == ClientRole::Mcp
                    && let Some(why) = self.voice_fx_mix_refusal()
                {
                    return error(why);
                }
                self.voice_mix_set(on)
            }
            Request::VoiceFxStatus { channel } => self.voice_fx_status(channel.as_deref()),
            Request::VoiceFxList => self.voice_fx_list(),
            Request::VoiceFxSet {
                channel,
                effect,
                amount,
                params,
                on,
                by,
            } => self.voice_fx_set(
                channel.as_deref(),
                effect.as_deref(),
                amount,
                &params,
                on,
                by,
            ),
            Request::VoiceFxSave {
                id,
                name,
                channel,
                params,
                overwrite,
                by,
            } => self.voice_fx_save(&id, &name, channel.as_deref(), &params, overwrite, by),
            Request::VoiceFxDelete { id } => self.voice_fx_delete(&id),
            Request::VoiceFxSettings {
                on_fault,
                allow_assistant_live,
            } => self.voice_fx_settings(on_fault, allow_assistant_live),
            Request::VoiceFxRetry => self.voice_fx_retry(),
            Request::AudioSources => {
                let resp = self.audio_sources();
                if let Response::AudioSources { ref sources } = resp {
                    self.record_probed_audio_sources(sources);
                }
                resp
            }
            Request::Rescan => {
                self.rescan(self.usb_root.get().cloned().flatten().as_deref());
                let devices = lock(&self.devices);
                Response::Devices {
                    devices: devices.iter().map(summary).collect(),
                }
            }
            Request::Devices => {
                let devices = lock(&self.devices);
                Response::Devices {
                    devices: devices.iter().map(summary).collect(),
                }
            }
            Request::State { device } => self.state(&device),
            Request::ResolveSettings { device, choice } => self.resolve_settings(&device, choice),
            Request::Set {
                device,
                param,
                value,
            } => self.set(&device, &param, value),
            Request::Profiles => {
                let defaults = self.defaults();
                Response::Profiles {
                    profiles: self
                        .store
                        .as_ref()
                        .map(Store::list)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| ProfileSummary {
                            default: defaults.get(&p.device) == Some(&p.name),
                            name: p.name,
                            device: p.device,
                        })
                        .collect(),
                }
            }
            Request::ApplyProfile { device, name } => self.apply_profile(&device, &name),
            Request::SaveProfile {
                device,
                name,
                create_only,
            } => self.save_profile(&device, &name, create_only),
            Request::DeleteProfile { name } => self.delete_profile(&name),
            Request::SetDefaultProfile { model, name } => {
                self.set_default_profile(&model, name.as_deref())
            }
            Request::StudioPlay {
                take,
                from_frame,
                to_frame,
                speed,
                raw,
            } => self.studio_play(&take, from_frame, to_frame, speed, raw),
            Request::StudioScrub { take, frame, speed } => self.studio_scrub(&take, frame, speed),
            Request::StudioPlayStop => self.studio_play_stop(),
            Request::MonitorSet {
                device,
                enabled,
                mode,
                level_db,
                headphones_confirmed,
                sink,
                lower_delay,
            } => self.monitor_set(
                &device,
                enabled,
                mode,
                level_db,
                headphones_confirmed,
                sink,
                lower_delay,
            ),
            Request::MonitorResetFeedback { device } => self.monitor_reset_feedback(&device),
            Request::LoopMeasure {
                device,
                sink,
                headphones_confirmed,
                lower_delay,
            } => self.loop_measure(&device, sink, headphones_confirmed, lower_delay),
            Request::StudioMeasureLoopback {
                device,
                headphones_confirmed,
                sink,
            } => self.measure_loopback(&device, headphones_confirmed, sink),
            Request::StudioCancelLoopback => self.cancel_loopback(),
            req @ (Request::SoundboardList { .. }
            | Request::SoundboardCreateBank { .. }
            | Request::SoundboardRenameBank { .. }
            | Request::SoundboardDeleteBank { .. }
            | Request::SoundboardConfigurePad { .. }
            | Request::SoundboardConfigureVoiceFx { .. }
            | Request::SoundboardImportClip { .. }
            | Request::SoundboardPutLibraryClip { .. }
            | Request::SoundboardRecipes
            | Request::SoundboardGenerateSound { .. }
            | Request::SoundboardPreviewSound { .. }
            | Request::SoundboardClearPad { .. }
            | Request::SoundboardPlay { .. }
            | Request::SoundboardStop { .. }
            | Request::SoundboardStopAll { .. }
            | Request::SoundboardSetLevel { .. }
            | Request::SoundboardStatus
            | Request::SoundboardOpenSurface { .. }
            | Request::SoundboardLease { .. }
            | Request::SoundboardSetAllowAgent { .. }
            | Request::SoundboardRetry
            | Request::SoundboardSelectBank { .. }
            | Request::SoundboardUndo { .. }
            | Request::SoundboardImportFolder { .. }
            | Request::SoundboardLibraryList { .. }
            | Request::SoundboardSetClipInfo { .. }
            | Request::SoundboardExportBank { .. }
            | Request::SoundboardImportBank { .. }
            | Request::SoundboardCredits { .. }) => self.handle_soundboard_for_client(req, role),
            req @ (Request::ProcessingStart(_)
            | Request::ProcessingCancel(_)
            | Request::ProcessingStatus(_)
            | Request::ModelsList
            | Request::ModelDownloadStart(_)
            | Request::ModelDownloadCancel(_)
            | Request::ModelDelete(_)
            | Request::ModelImport(_)
            | Request::ModelVerify(_)
            | Request::ProcessingSetGpu(_)) => self.handle_processing(req),
            other => self.handle_studio_for_client(other, role),
        }
    }

    /// Held while profile files, saved voice effects or `config.toml` are checked and changed.
    pub(crate) fn files_lock(&self) -> &Mutex<()> {
        &self.files
    }

    /// True while a studio recording runs, counts in or is paused (D17.12, D17.29).
    pub(crate) fn recording_in_progress(&self) -> bool {
        if self.recording_active() {
            return true;
        }
        matches!(
            self.handle_studio_for_client(Request::StudioStatus, ClientRole::App),
            Response::StudioStatus { status }
                if matches!(
                    status.state,
                    nv_ipc::StudioTransportState::Recording
                        | nv_ipc::StudioTransportState::CountIn
                        | nv_ipc::StudioTransportState::Paused
                )
        )
    }

    /// The default profile per model key, from `config.toml` (empty when it cannot be read).
    fn defaults(&self) -> BTreeMap<String, String> {
        self.config_path
            .as_deref()
            .and_then(|p| config::load(p).ok())
            .map(|c| c.default_profile)
            .unwrap_or_default()
    }

    fn delete_profile(&self, name: &str) -> Response {
        let Some(store) = &self.store else {
            return no_store();
        };
        let _files = lock(&self.files);
        let Some(profile) = store.find(name) else {
            return error(format!(
                "There is no profile called {name:?}, so nothing was deleted. Ask for the profile \
                 list to see the saved ones."
            ));
        };
        if let Err(e) = store.delete(&profile.name) {
            return error(format!(
                "The profile {:?} could not be deleted from {}: {e}. Check that the folder can be \
                 written.",
                profile.name,
                store.dir().display()
            ));
        }
        self.guard().note(
            "profile.deleted",
            format!("Deleted the profile {:?}", profile.name),
        );
        // A default that names it would only log a warning at every connect: remove it too. If
        // that fails the profile is still gone, and the stale default is harmless (logged).
        if self.defaults().get(&profile.device) == Some(&profile.name)
            && let Some(path) = &self.config_path
            && let Err(e) = config::set_default_profile(path, &profile.device, None)
        {
            self.guard().warn(
                "config.write",
                format!("The deleted profile is still the default: {e}"),
            );
        }
        {
            let mut devices = lock(&self.devices);
            for entry in devices.iter_mut() {
                if entry.profile.as_deref() == Some(profile.name.as_str()) {
                    entry.profile = None;
                    entry.edited = false;
                    self.broadcast(&Event::DeviceChanged {
                        device: summary(entry),
                    });
                }
            }
        }
        self.broadcast(&Event::ProfilesChanged);
        Response::Deleted { name: profile.name }
    }

    fn set_default_profile(&self, model: &str, name: Option<&str>) -> Response {
        let Some(m) = nv_drivers::models::by_key(model) else {
            let known: Vec<&str> = nv_drivers::models::ALL.iter().map(|m| m.key).collect();
            return error(format!(
                "There is no device model called {model:?}. The models are: {}.",
                known.join(", ")
            ));
        };
        let Some(path) = &self.config_path else {
            return error(
                "No settings folder was found: set XDG_CONFIG_HOME or HOME and restart the \
                 service.",
            );
        };
        let _files = lock(&self.files);
        let name = match name {
            None => None,
            Some(name) => {
                let Some(store) = &self.store else {
                    return no_store();
                };
                let Some(profile) = store.find(name) else {
                    return error(format!(
                        "There is no profile called {name:?}. Ask for the profile list to see the \
                         saved ones."
                    ));
                };
                if profile.device != m.key {
                    return error(format!(
                        "The profile {:?} is for the {} model, not the {}. Choose a profile made \
                         for it.",
                        profile.name, profile.device, m.name
                    ));
                }
                Some(profile.name)
            }
        };
        if let Err(e) = config::set_default_profile(path, m.key, name.as_deref()) {
            self.guard().warn("config.write", e.clone());
            return error(format!("The default profile was not changed: {e}."));
        }
        self.guard().note(
            "profile.default-set",
            match &name {
                Some(n) => format!("Default profile for {} is now {n:?}", m.name),
                None => format!("No default profile for {}", m.name),
            },
        );
        self.broadcast(&Event::ProfilesChanged);
        Response::DefaultSet {
            model: m.key.to_owned(),
            name,
        }
    }

    fn state(&self, id: &str) -> Response {
        // Take the one device out of the list and let the list go before reading it: a device that
        // is slow to answer must not hold up the other clients or the hotplug thread (F29).
        let (device, driven, listed) = {
            let devices = lock(&self.devices);
            let Some(entry) = devices.iter().find(|e| e.id == id) else {
                return no_device(id);
            };
            let driven = match &entry.kind {
                Kind::Driven(d) => Some(d.clone()),
                Kind::Seen { .. } => None,
            };
            let listed: Vec<ParamState> = match (&driven, entry.usb.as_ref().and_then(|s| s.model))
            {
                (None, Some(m)) => m
                    .params
                    .iter()
                    .map(|spec| param_state(spec, None, false))
                    .collect(),
                _ => Vec::new(),
            };
            (summary(entry), driven, listed)
        };
        let params = match &driven {
            Some(d) => {
                let specs = d.model().params;
                specs
                    .iter()
                    .map(|spec| {
                        let (value, absent) = match d.read(&self.sentinel, spec.id) {
                            Ok(v) => (Some(coerce(spec, v)), None),
                            // The device answered that it cannot give it (D16).
                            Err(nv_drivers::DeviceError::Driver(e)) => (None, Some(e.0)),
                            Err(_) => (None, None),
                        };
                        let writable = may_write(&self.sentinel, d, spec);
                        ParamState {
                            absent,
                            ..param_state(spec, value, writable)
                        }
                    })
                    .collect()
            }
            None => listed,
        };
        Response::State { device, params }
    }

    /// Sets one parameter. For a real device the write is collected first: requests for the same
    /// parameter that arrive within [`WRITE_SETTLE`] of each other share one write of the last
    /// value, and every one of them gets its answer. Simulated devices are written at once.
    fn set(&self, id: &str, param: &str, value: Value) -> Response {
        if !self.is_paced(id, param) {
            return self.set_now(id, param, value);
        }
        let key = (id.to_owned(), param.to_owned());
        let slot = {
            let mut pending = lock(&self.pacing.pending);
            if let Some(slot) = pending.get(&key) {
                // Someone is already waiting for the quiet moment: leave the newer value there.
                let slot = Arc::clone(slot);
                lock(&slot.state).latest = value;
                drop(pending);
                let mut state = lock(&slot.state);
                while state.answer.is_none() {
                    state = slot.done.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                return state.answer.clone().expect("checked above");
            }
            let slot = Arc::new(Slot {
                state: Mutex::new(SlotState {
                    latest: value,
                    answer: None,
                }),
                done: Condvar::new(),
            });
            pending.insert(key.clone(), Arc::clone(&slot));
            slot
        };
        let mut publish = Publish {
            slot: &slot,
            answer: None,
        };
        std::thread::sleep(self.pacing.settle());
        // Take the slot out of the map before reading the value: from then on a new request
        // starts a new slot, and none can leave a value that is never written.
        let value = {
            let mut pending = lock(&self.pacing.pending);
            pending.remove(&key);
            lock(&slot.state).latest
        };
        std::thread::sleep(self.pacing.reserve(id));
        publish.answer = Some(self.set_now(id, param, value));
        drop(publish);
        let state = lock(&slot.state);
        state.answer.clone().expect("published")
    }

    /// True when a write of `param` to device `id` is collected and spaced out: a real device
    /// that has such a parameter.
    fn is_paced(&self, id: &str, param: &str) -> bool {
        let devices = lock(&self.devices);
        devices.iter().find(|e| e.id == id).is_some_and(|e| {
            matches!(&e.kind, Kind::Driven(d) if !d.is_simulated() && d.model().param(param).is_some())
        })
    }

    fn set_now(&self, id: &str, param: &str, value: Value) -> Response {
        // The list is held only to find the device; the write itself (which may take a while on
        // real hardware) happens without it.
        let device = {
            let devices = lock(&self.devices);
            let Some(entry) = devices.iter().find(|e| e.id == id) else {
                return no_device(id);
            };
            match &entry.kind {
                Kind::Driven(d) => d.clone(),
                Kind::Seen { .. } => return no_driver(entry),
            }
        };
        let name = device.model().name;
        let Some(spec) = device.model().param(param) else {
            return error(format!(
                "{name} has no setting called {param}. Ask for the device's state to see its settings."
            ));
        };
        let response = match self.write_if_needed(id, &device, spec, value, false) {
            Ok(Written {
                value: read,
                changed,
            }) => {
                self.remember_wanted(&device, &[(spec, read)]);
                if changed {
                    self.broadcast(&Event::ParamChanged {
                        device: id.to_owned(),
                        param: param.to_owned(),
                        value: read,
                    });
                    let mut devices = lock(&self.devices);
                    if let Some(entry) = devices.iter_mut().find(|e| e.id == id)
                        && entry.profile.is_some()
                        && !entry.edited
                    {
                        entry.edited = true;
                        self.broadcast(&Event::DeviceChanged {
                            device: summary(entry),
                        });
                    }
                }
                Response::Set { value: read }
            }
            Err(e) => error(format!("{} on {name} was not changed: {e}.", spec.label)),
        };
        self.refresh_allowed();
        if param == "monitor.direct" {
            self.refresh_monitor_dual_warning(id);
        }
        if param == "routing" {
            self.studio_routing_changed(id);
        }
        response
    }

    /// Writes `value` to one parameter, unless the device already has it (within half a step):
    /// then nothing is sent and its value is returned as if written. We do not know yet whether a
    /// device stores settings in flash on every write, and the GUI sends many while a slider is
    /// dragged. When the safety layer would refuse the value or the write, nothing is read first:
    /// the write is tried and gives the error, before any I/O. With `pace`, a write to a real device
    /// first waits its turn (at most [`MAX_WRITES_PER_SECOND`] a second).
    fn write_if_needed(
        &self,
        id: &str,
        device: &Handle,
        spec: &'static ParamSpec,
        value: Value,
        pace: bool,
    ) -> Result<Written, nv_drivers::DeviceError> {
        let value = coerce(spec, value);
        let may = spec.check(value).is_ok() && device.check_write(&self.sentinel, spec.id).is_ok();
        // What the device would really get (a codec may only send a nearby value).
        let value = if may {
            coerce(spec, device.quantize(spec.id, value))
        } else {
            value
        };
        let before = if may {
            device
                .read(&self.sentinel, spec.id)
                .ok()
                .map(|v| coerce(spec, v))
        } else {
            None
        };
        if let Some(now) = before
            && same_value(spec, now, value)
        {
            return Ok(Written {
                value: now,
                changed: false,
            });
        }
        if pace && !device.is_simulated() {
            // A profile writes many parameters in a row: keep to the device's writes per second.
            // No lock is held here, neither the device list nor the device itself, so the other
            // clients are answered while a big profile waits for its turn.
            std::thread::sleep(self.pacing.reserve(id));
        }
        let read = coerce(spec, device.write(&self.sentinel, spec.id, value)?);
        Ok(Written {
            value: read,
            changed: before != Some(read),
        })
    }

    fn apply_profile(&self, id: &str, name: &str) -> Response {
        let Some(store) = &self.store else {
            return no_store();
        };
        let Some(profile) = store.find(name) else {
            return error(format!(
                "There is no profile called {name:?}. Ask for the profile list to see the saved ones."
            ));
        };
        let device = {
            let devices = lock(&self.devices);
            let Some(entry) = devices.iter().find(|e| e.id == id) else {
                return no_device(id);
            };
            match &entry.kind {
                Kind::Driven(d) => d.clone(),
                Kind::Seen { .. } => return error(no_driver_text(entry)),
            }
        };
        // The writes (and their waits for the write rate) run without the device list.
        let response = match self.apply_values(id, &device, &profile) {
            Ok((applied, skipped)) => {
                let mut devices = lock(&self.devices);
                if let Some(entry) = devices.iter_mut().find(|e| e.id == id) {
                    self.mark_applied(entry, &profile, !skipped.is_empty());
                }
                Response::Applied { applied, skipped }
            }
            Err(e) => error(e),
        };
        self.refresh_allowed();
        self.refresh_monitor_dual_warning(id);
        self.studio_routing_changed(id);
        response
    }

    /// Applies a profile to the entry's device, and marks it (see [`apply_values`](Self::apply_values)
    /// and [`mark_applied`](Self::mark_applied)). For simulated devices, with the list held.
    fn apply(
        &self,
        entry: &mut Entry,
        profile: &Profile,
    ) -> Result<(usize, Vec<(String, String)>), String> {
        let device = match &entry.kind {
            Kind::Driven(d) => d.clone(),
            Kind::Seen { .. } => return Err(no_driver_text(entry)),
        };
        let id = entry.id.clone();
        let (applied, skipped) = self.apply_values(&id, &device, profile)?;
        self.mark_applied(entry, profile, !skipped.is_empty());
        Ok((applied, skipped))
    }

    /// Applies a profile parameter by parameter through the safety layer. Returns how many were
    /// set (or already had the value) and the skipped ones with their reason. One of which nothing
    /// could be applied is an error. Takes no lock of its own that outlasts one read or write, so
    /// the waits for the write rate of a real device hold nothing up (F29).
    fn apply_values(
        &self,
        id: &str,
        device: &Handle,
        profile: &Profile,
    ) -> Result<(usize, Vec<(String, String)>), String> {
        let model = device.model();
        if profile.device != model.key {
            return Err(format!(
                "The profile {:?} is for the {} model, and this is a {}. Choose a profile made for it.",
                profile.name, profile.device, model.name
            ));
        }
        let mut applied = 0;
        let mut wanted = Vec::new();
        // Entries that are not a value at all are never sent; they are listed with the rest.
        let mut skipped: Vec<(String, String)> = profile
            .unreadable
            .iter()
            .map(|(param, why)| (param.clone(), why.clone()))
            .collect();
        for (param, value) in &profile.values {
            let Some(spec) = model.param(param) else {
                skipped.push((
                    param.clone(),
                    format!("{} has no setting called {param}", model.name),
                ));
                continue;
            };
            match self.write_if_needed(id, device, spec, *value, true) {
                Ok(Written {
                    value: read,
                    changed,
                }) => {
                    applied += 1;
                    wanted.push((spec, read));
                    if changed {
                        self.broadcast(&Event::ParamChanged {
                            device: id.to_owned(),
                            param: param.clone(),
                            value: read,
                        });
                    }
                }
                Err(e) => skipped.push((param.clone(), e.to_string())),
            }
        }
        self.remember_wanted(device, &wanted);
        skipped.sort();
        if applied == 0 && !skipped.is_empty() {
            // Nothing was applied: the device is not in this profile's state, so it is not
            // shown as having it.
            let first = &skipped[0];
            return Err(format!(
                "The profile {:?} was not applied: none of its {} settings could be set ({}: {}). \
                 The device keeps the settings it had.",
                profile.name,
                skipped.len(),
                first.0,
                first.1.trim_end_matches('.'),
            ));
        }
        Ok((applied, skipped))
    }

    /// Shows `profile` as the one on the device. A profile that was only partly applied is shown
    /// as edited: the device does not match it as saved.
    fn mark_applied(&self, entry: &mut Entry, profile: &Profile, partial: bool) {
        let changed =
            entry.profile.as_deref() != Some(profile.name.as_str()) || entry.edited != partial;
        entry.profile = Some(profile.name.clone());
        entry.edited = partial;
        if changed {
            self.broadcast(&Event::DeviceChanged {
                device: summary(entry),
            });
        }
    }

    fn save_profile(&self, id: &str, name: &str, create_only: bool) -> Response {
        let Some(store) = &self.store else {
            return no_store();
        };
        let name = name.trim();
        if name.is_empty() {
            return error("A profile needs a name.");
        }
        if name.chars().count() > 64 || name.chars().any(char::is_control) {
            return error("A profile name is at most 64 characters, without line breaks or tabs.");
        }
        // The check and the write below happen under one lock, so two clients saving the same
        // new name cannot both pass the check.
        let _files = lock(&self.files);
        if create_only && store.exists(name) {
            return error(format!(
                "The profile was not saved: a profile called {name:?} already exists. Overwriting \
                 a profile needs the person to confirm it in Norse Voice. Choose another name."
            ));
        }
        // The settings that could not be read when saving.
        let mut omitted: Vec<String> = Vec::new();
        let profile = {
            let device = {
                let devices = lock(&self.devices);
                let Some(entry) = devices.iter().find(|e| e.id == id) else {
                    return no_device(id);
                };
                match &entry.kind {
                    Kind::Driven(d) => d.clone(),
                    Kind::Seen { .. } => return no_driver(entry),
                }
            };
            // The reads happen without the device list (F29).
            let model = device.model();
            let mut values: BTreeMap<String, Value> = BTreeMap::new();
            let mut unread: Vec<&str> = Vec::new();
            for spec in model.params {
                match device.read(&self.sentinel, spec.id) {
                    Ok(v) => {
                        values.insert(spec.id.to_owned(), v);
                    }
                    Err(_) => unread.push(spec.id),
                }
            }
            if values.is_empty() {
                return error(format!(
                    "None of the settings on {} can be read now, so there is nothing to save.",
                    model.name
                ));
            }
            if !unread.is_empty() {
                // A setting that cannot be read now (a transmitter in its case) keeps the value
                // an earlier save of this profile had, so overwriting does not lose it.
                if let Some(old) = store.find(name).filter(|o| o.device == model.key) {
                    for id in &unread {
                        if let Some(v) = old.values.get(*id) {
                            values.insert((*id).to_owned(), *v);
                        }
                    }
                }
                omitted = unread.iter().map(|s| (*s).to_owned()).collect();
            }
            Profile {
                name: name.to_owned(),
                device: model.key.to_owned(),
                values,
                ..Profile::default()
            }
        };
        match store.save(&profile) {
            Ok(_) => {
                // Saving over "Podcast" as "podcast" replaces it, rather than leaving two
                // profiles whose names only differ in case.
                for old in store.list() {
                    if old.name != profile.name
                        && nv_profile::same_name(&old.name, &profile.name)
                        && let Err(e) = store.delete(&old.name)
                    {
                        self.guard().warn(
                            "profile.old-copy",
                            format!(
                                "The profile {:?} was saved, but the older copy {:?} could not \
                                 be removed: {e}",
                                profile.name, old.name
                            ),
                        );
                    }
                }
                if !omitted.is_empty() {
                    self.guard().note(
                        "profile.saved-partial",
                        format!(
                            "Saved {:?} without a current value for {}: they could not be read",
                            profile.name,
                            omitted.join(", ")
                        ),
                    );
                }
                {
                    let mut devices = lock(&self.devices);
                    if let Some(entry) = devices.iter_mut().find(|e| e.id == id) {
                        // A profile saved without some of the settings is shown as edited: the
                        // device does not match it as saved.
                        let partial = !omitted.is_empty();
                        let changed = entry.profile.as_deref() != Some(profile.name.as_str())
                            || entry.edited != partial;
                        entry.profile = Some(profile.name.clone());
                        entry.edited = partial;
                        if changed {
                            self.broadcast(&Event::DeviceChanged {
                                device: summary(entry),
                            });
                        }
                    }
                }
                self.broadcast(&Event::ProfilesChanged);
                Response::Saved { name: profile.name }
            }
            Err(e) => error(format!(
                "The profile could not be saved in {}: {e}. Check that the folder can be written.",
                store.dir().display()
            )),
        }
    }
}

/// Connection role normalized from [`Request::Hello::client`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientRole {
    /// Interactive app, tray, or internal test harness.
    App,
    /// Command-line client (`norse-voice-ctl`).
    Cli,
    /// AI assistant over MCP (`norse-voice-mcp`).
    Mcp,
}

impl ClientRole {
    pub(crate) fn from_hello(client: &str) -> Self {
        match client.trim().to_ascii_lowercase().as_str() {
            "mcp" => Self::Mcp,
            "cli" => Self::Cli,
            _ => Self::App,
        }
    }
}

/// Enforces socket-boundary role rules for `role` before dispatching a request.
fn enforce_client_role(mut req: Request, role: ClientRole) -> Result<Request, String> {
    match role {
        ClientRole::App => Ok(req),
        ClientRole::Cli => {
            match &mut req {
                Request::StudioConfirmPending { .. } => {
                    return Err(
                        "Refused: CLI clients cannot confirm pending requests; confirm in the \
                         Norse Voice app."
                            .into(),
                    );
                }
                Request::StudioStart { by, .. }
                | Request::StudioResume { by, .. }
                | Request::StudioContinueTake { by, .. }
                | Request::StudioRetakeChapter { by, .. } => {
                    // CLI must use request-* + in-app confirmation (D17.29) unless it holds a
                    // valid unused in-app confirmation token.
                    *by = StudioCaller::Agent;
                }
                _ => {}
            }
            Ok(req)
        }
        ClientRole::Mcp => {
            match &mut req {
                Request::StudioConfirmPending { .. } => {
                    return Err(
                        "Refused: MCP clients cannot confirm pending requests; the person must \
                         confirm in the app."
                            .into(),
                    );
                }
                Request::StudioRejectPending { .. } => {
                    return Err(
                        "Refused: MCP clients cannot reject pending requests; the person must \
                         confirm or reject in the app."
                            .into(),
                    );
                }
                Request::StudioExportAllowDir { .. } => {
                    return Err(
                        "Refused: MCP clients cannot approve new export directories; choose \
                         folders in the app."
                            .into(),
                    );
                }
                Request::StudioSetAgentMixerInRecording { .. } => {
                    return Err(
                        "Refused: MCP clients cannot change the assistant mixer recording lock; \
                         only the person can toggle it in the app."
                            .into(),
                    );
                }
                Request::StudioDeleteVoicePreset { .. } => {
                    return Err("Refused: MCP clients cannot delete voice presets.".into());
                }
                Request::StudioTrashTake { .. } => {
                    return Err(
                        "Refused: MCP clients cannot delete or trash takes; trash takes in the \
                         app."
                            .into(),
                    );
                }
                Request::StudioRestoreTake { .. } => {
                    return Err(
                        "Refused: MCP clients cannot restore trashed takes; restore takes in the \
                         app."
                            .into(),
                    );
                }
                Request::StudioRenameVoicePreset { .. } => {
                    return Err("Refused: MCP clients cannot rename voice presets.".into());
                }
                Request::SoundboardSetAllowAgent { .. } => {
                    return Err(
                        "Refused: MCP clients cannot change 'Allow the assistant to trigger \
                         soundboard clips'; only the person can toggle it in the app."
                            .into(),
                    );
                }
                Request::SoundboardDeleteBank { .. } => {
                    return Err(
                        "Refused: MCP clients cannot delete soundboard banks; delete banks in \
                         the app."
                            .into(),
                    );
                }
                Request::SoundboardRenameBank { .. } => {
                    return Err("Refused: MCP clients cannot rename soundboard banks.".into());
                }
                Request::SoundboardPreviewSound { .. } => {
                    return Err(
                        "Refused: MCP clients cannot preview generated sounds; the preview plays \
                         in the person's headphones from the app. Generate the sound instead."
                            .into(),
                    );
                }
                Request::SoundboardRetry => {
                    return Err(
                        "Refused: MCP clients cannot reset the soundboard safety breaker. The person \
                         can press \"Try again\" in the Soundboard tab, or run \
                         `norse-voice-ctl soundboard retry`, after fixing the clip."
                            .into(),
                    );
                }
                Request::DeleteProfile { .. } => {
                    return Err("Refused: MCP clients cannot delete profiles.".into());
                }
                Request::VoiceFxDelete { .. } => {
                    return Err("Refused: MCP clients cannot delete saved voice effects.".into());
                }
                Request::VoiceFxSettings { .. } => {
                    return Err(
                        "Refused: MCP clients cannot change the voice effect settings (\"If a \
                         voice effect fails\", \"Allow the assistant to change voice effects \
                         live\"); only the person can, in the app."
                            .into(),
                    );
                }
                Request::VoiceFxRetry => {
                    return Err(
                        "Refused: MCP clients cannot reset the voice effect safety breaker; the \
                         person can press \"Try again\" in the app."
                            .into(),
                    );
                }
                Request::VoiceFxSet { by, .. } | Request::VoiceFxSave { by, .. } => {
                    *by = StudioCaller::Agent;
                }
                Request::ResolveSettings { .. } => {
                    return Err(
                        "Refused: the assistant cannot choose between the person's Norse Voice \
                         settings and the ones on the microphone. Tell the person; they choose \
                         in the Norse Voice window (\"Use my Norse Voice settings\" or \"Keep \
                         what's on the microphone\")."
                            .into(),
                    );
                }
                Request::SetDefaultProfile { .. } => {
                    return Err("Refused: MCP clients cannot change the default profile.".into());
                }
                Request::SaveProfile {
                    create_only: false, ..
                } => {
                    return Err(
                        "Refused: MCP clients must set create_only=true when saving a profile; \
                         overwriting requires confirmation in the app."
                            .into(),
                    );
                }
                Request::StudioSaveVoicePreset {
                    create_only: false, ..
                } => {
                    return Err(
                        "Refused: MCP clients must set create_only=true when saving a voice \
                         preset; overwriting requires the person in the app."
                            .into(),
                    );
                }
                Request::StudioExportStart {
                    conflict: Some(ExportConflictPolicy::Replace),
                    ..
                } => {
                    return Err(
                        "Refused: MCP clients cannot replace existing export files; omit \
                         conflict or use keep-both."
                            .into(),
                    );
                }
                Request::StudioEditRedo { .. } => {
                    return Err(
                        "Refused: MCP clients cannot redo take edits; only assistant-authored \
                         steps may be undone with studio-edit-undo."
                            .into(),
                    );
                }
                Request::StudioEditRevertAgentSince { .. } => {
                    return Err(
                        "Refused: MCP clients cannot trigger revert-agent-since; use the app."
                            .into(),
                    );
                }
                Request::StudioMixerRedo => {
                    return Err(
                        "Refused: MCP clients cannot redo mixer steps; only assistant-authored \
                         steps may be undone with studio-mixer-undo."
                            .into(),
                    );
                }
                Request::StudioSetAutoPause { .. } => {
                    return Err(
                        "Refused: MCP clients cannot change auto-pause safety settings.".into(),
                    );
                }
                Request::AudioRetry => {
                    return Err(
                        "Refused: MCP clients cannot reset the audio engine safety breaker; use \
                         the app after fixing the cause."
                            .into(),
                    );
                }
                Request::StudioPlay { .. }
                | Request::StudioScrub { .. }
                | Request::StudioPlayStop => {
                    return Err(
                        "Refused: MCP clients cannot start, scrub, or stop studio audition playback."
                            .into(),
                    );
                }
                Request::StudioMixerCompare { .. } | Request::StudioMixerListen { .. } => {
                    return Err(
                        "Refused: MCP clients cannot switch Compare or Listen monitoring.".into(),
                    );
                }
                Request::StudioRestoreVoicePreset { .. } => {
                    return Err("Refused: MCP clients cannot restore deleted voice presets.".into());
                }
                Request::MonitorSet { .. } | Request::MonitorResetFeedback { .. } => {
                    return Err(
                        "Refused: MCP clients cannot change live monitoring or reset the \
                         acoustic feedback guard; confirm headphones in the app."
                            .into(),
                    );
                }
                Request::LoopMeasure { .. }
                | Request::StudioMeasureLoopback { .. }
                | Request::StudioCancelLoopback => {
                    return Err(
                        "Refused: MCP clients cannot run or cancel acoustic loopback \
                         measurements; confirm headphones in the app."
                            .into(),
                    );
                }
                Request::SoundboardSelectBank { .. } => {
                    return Err(
                        "Refused: MCP clients cannot switch the active UI soundboard bank; pass \
                         bank_id to soundboard-list or soundboard-play instead."
                            .into(),
                    );
                }
                Request::SoundboardConfigureVoiceFx { .. } => {
                    return Err(
                        "Refused: MCP clients cannot create or change a voice effect pad; the \
                         person chooses what a pad does to their voice, in the Soundboard tab."
                            .into(),
                    );
                }
                Request::SoundboardOpenSurface { .. } | Request::SoundboardLease { .. } => {
                    return Err(
                        "Refused: MCP clients cannot hold open soundboard surface or playback \
                         leases."
                            .into(),
                    );
                }

                // Always attribute MCP requests to `StudioCaller::Agent`, ignoring any spoofed `by`.
                Request::StudioStart { by, .. }
                | Request::StudioPause { by, .. }
                | Request::StudioResume { by, .. }
                | Request::StudioStop { by }
                | Request::StudioContinueTake { by, .. }
                | Request::StudioRetakeChapter { by, .. }
                | Request::StudioChooseChapterReading { by, .. }
                | Request::StudioRecordMarker { by, .. }
                | Request::StudioAddTakeMarker { by, .. }
                | Request::StudioAddTakeMarkers { by, .. }
                | Request::StudioRemoveTakeMarker { by, .. }
                | Request::StudioEditApply { by, .. }
                | Request::StudioSoundboardHitsEdit { by, .. }
                | Request::StudioMixerSet { by, .. }
                | Request::StudioMixerSetMany { by, .. }
                | Request::StudioMixerSetStage { by, .. }
                | Request::StudioMixerSetControl { by, .. }
                | Request::StudioMixerSelectAb { by, .. }
                | Request::StudioMixerCopyAb { by, .. }
                | Request::StudioApplyVoicePreset { by, .. }
                | Request::StudioSaveVoicePreset { by, .. }
                | Request::StudioExportStart { by, .. }
                | Request::StudioLoadScript { by, .. }
                | Request::StudioPrompterSet { by, .. }
                | Request::StudioNextLine { by }
                | Request::StudioPrevLine { by }
                | Request::StudioRetakeLine { by }
                | Request::StudioSelectLineTake { by, .. }
                | Request::StudioAnalyse { by, .. }
                | Request::StudioAnalyseStart { by, .. }
                | Request::SoundboardPlay { by, .. }
                | Request::SoundboardStop { by, .. }
                | Request::SoundboardStopAll { by, .. }
                | Request::SoundboardConfigurePad { by, .. }
                | Request::SoundboardCreateBank { by, .. }
                | Request::SoundboardImportClip { by, .. }
                | Request::SoundboardPutLibraryClip { by, .. }
                | Request::SoundboardGenerateSound { by, .. }
                | Request::SoundboardClearPad { by, .. }
                | Request::SoundboardImportFolder { by, .. }
                | Request::SoundboardSetClipInfo { by, .. }
                | Request::SoundboardExportBank { by, .. }
                | Request::SoundboardImportBank { by, .. }
                | Request::SoundboardUndo { by } => {
                    *by = StudioCaller::Agent;
                }
                Request::StudioEditUndo { by, .. } | Request::StudioMixerUndo { by } => {
                    *by = Some(StudioCaller::Agent);
                }

                Request::Hello { .. }
                | Request::Devices
                | Request::State { .. }
                | Request::Set { .. }
                | Request::Profiles
                | Request::ApplyProfile { .. }
                | Request::Subscribe
                | Request::SaveProfile {
                    create_only: true, ..
                }
                | Request::Rescan
                | Request::AudioStatus
                | Request::AudioSources
                | Request::VoiceMixStatus
                | Request::VoiceMixSet { .. }
                | Request::VoiceFxStatus { .. }
                | Request::VoiceFxList
                | Request::Meters { .. }
                | Request::StudioStatus
                | Request::StudioRequestStart { .. }
                | Request::StudioRequestResume { .. }
                | Request::StudioRequestContinueTake { .. }
                | Request::StudioRequestRetakeChapter { .. }
                | Request::StudioListChapters { .. }
                | Request::StudioListTakes
                | Request::StudioGetTake { .. }
                | Request::StudioRecoverTake { .. }
                | Request::StudioRenameTake { .. }
                | Request::StudioListSoundboardHits { .. }
                | Request::StudioGetWaveform { .. }
                | Request::StudioPendingList
                | Request::StudioEditHistory { .. }
                | Request::StudioMixerGet
                | Request::StudioMixerMeters { .. }
                | Request::StudioVoicePresets
                | Request::StudioExportPresets
                | Request::StudioExportStatus { .. }
                | Request::StudioExportCancel { .. }
                | Request::StudioExportKnownDirs
                | Request::StudioGetScript
                | Request::StudioPrompterStatus
                | Request::StudioListLineTakes { .. }
                | Request::StudioAnalyseCancel { .. }
                | Request::StudioAnalyseStatus { .. }
                | Request::SoundboardList { .. }
                | Request::SoundboardLibraryList { .. }
                | Request::SoundboardRecipes
                | Request::SoundboardCredits { .. }
                | Request::SoundboardSetLevel { .. }
                | Request::SoundboardStatus => {}
                // Processing (processing.rs, D17.32 point 9): the assistant's jobs and downloads
                // are its own; deleting a model is the person's.
                Request::ProcessingStart(r) => r.by = StudioCaller::Agent,
                Request::ProcessingCancel(r) => r.by = StudioCaller::Agent,
                Request::ModelDownloadStart(r) | Request::ModelDownloadCancel(r) => {
                    r.by = StudioCaller::Agent;
                }
                Request::ModelDelete(_) => {
                    return Err(
                        "Refused: MCP clients cannot delete models; delete them in the app \
                         (Settings › Models)."
                            .into(),
                    );
                }
                Request::ModelImport(_) | Request::ModelVerify(_) => {
                    return Err(
                        "Refused: MCP clients cannot import or verify local model files; do \
                         that in the app (Settings › Models)."
                            .into(),
                    );
                }
                Request::ProcessingStatus(_) | Request::ModelsList => {}
                Request::ProcessingSetGpu(r) => r.by = StudioCaller::Agent,
            }
            Ok(req)
        }
    }
}

/// Why a device on firmware we have not captured is only listed.
fn firmware_reason(model: &DeviceModel, firmware: &str) -> String {
    let known = model.verified_firmware.join(", ");
    format!(
        "it runs firmware {firmware}, and Norse Voice only talks to firmware it has tested with \
         its own USB captures ({known}); until then it sends nothing to the device, not even a \
         question, and the {} still works as a normal USB device",
        model.name
    )
}

/// Why a control node cannot be used, with what the person can do about it (the drivers' text
/// says what; the service adds the next step where the text has none).
fn with_next_step(e: &hidraw::Unavailable) -> String {
    match e {
        hidraw::Unavailable::NoPermission(_) => e.to_string(),
        hidraw::Unavailable::NoHidInterface | hidraw::Unavailable::NoDeviceNode(_) => format!(
            "{e}; unplug the microphone and plug it in again, and check that the udev rule \
             70-norse-voice.rules is installed"
        ),
        _ => format!(
            "{e}. Please report this; the service log has the details (journalctl --user -u \
             norse-voiced)"
        ),
    }
}

/// The RØDE devices in sysfs (`usb_root`, or the real `/sys/bus/usb/devices`).
fn scan(usb_root: Option<&Path>) -> Vec<Seen> {
    match usb_root {
        Some(root) => nv_drivers::detect::scan_in(root),
        None => nv_drivers::detect::scan(),
    }
}

/// The same device as far as the bus can tell: vendor, product and firmware all match.
fn same_usb(a: &Seen, b: &Seen) -> bool {
    a.vendor == b.vendor && a.product == b.product && a.firmware == b.firmware
}

/// A RØDE device in its bootloader (firmware update) mode. Never controllable.
fn is_bootloader(seen: &Seen) -> bool {
    seen.vendor == nv_drivers::models::RODE_VENDOR
        && nv_drivers::models::BOOTLOADER_PRODUCTS.contains(&seen.product)
}

/// Why a device of a model whose driver the breaker switched off is not controlled.
fn driver_off_reason(feature: &Feature) -> String {
    let why = feature
        .reason()
        .unwrap_or_else(|| "it failed too often".into());
    format!(
        "it stopped answering, so its driver was switched off ({why}); unplug it, wait a minute \
         and plug it in again to retry"
    )
}

/// True when `a` and `b` are the same value for `spec` (numbers within half a step), as
/// `nv_drivers::Device::write` judges a read-back.
fn same_value(spec: &ParamSpec, a: Value, b: Value) -> bool {
    match (spec.kind, a, b) {
        (ParamKind::Range { step, .. }, Value::Number(x), Value::Number(y)) => {
            (x - y).abs() <= step / 2.0
        }
        _ => a == b,
    }
}

/// `base`, or `base-2`, `base-3`, ... when it is taken.
fn unique_id(devices: &[Entry], base: &str) -> String {
    let taken = |id: &str| devices.iter().any(|e| e.id == id);
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| !taken(id))
        .expect("an unused id exists")
}

fn summary(entry: &Entry) -> DeviceSummary {
    match &entry.kind {
        Kind::Driven(d) => DeviceSummary {
            id: entry.id.clone(),
            model: d.model().key.to_owned(),
            name: d.model().name.to_owned(),
            firmware: d.firmware(),
            simulated: d.is_simulated(),
            controllable: true,
            allowed: entry.allowed.clone(),
            profile: entry.profile.clone(),
            edited: entry.edited,
            reason: None,
            blocker: None,
            kept: entry.kept.clone(),
        },
        Kind::Seen { reason, blocker } => DeviceSummary {
            id: entry.id.clone(),
            model: entry
                .usb
                .as_ref()
                .and_then(|s| s.model)
                .map_or("unknown", |m| m.key)
                .to_owned(),
            name: match &entry.usb {
                Some(s) => s.model.map_or_else(
                    || format!("Unknown device {:04x}:{:04x}", s.vendor, s.product),
                    |m| m.name.to_owned(),
                ),
                None => "Unknown device".to_owned(),
            },
            firmware: entry.usb.as_ref().map(|s| s.firmware.clone()),
            simulated: false,
            controllable: false,
            allowed: Vec::new(),
            profile: entry.profile.clone(),
            edited: entry.edited,
            reason: Some(sentence(reason)),
            blocker: *blocker,
            kept: None,
        },
    }
}

/// A reason as a sentence: capital first letter, full stop at the end.
fn sentence(reason: &str) -> String {
    let mut chars = reason.trim().chars();
    let mut s: String = match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

fn param_state(spec: &ParamSpec, value: Option<Value>, writable: bool) -> ParamState {
    ParamState {
        id: spec.id.to_owned(),
        capability: spec.capability,
        label: spec.label.to_owned(),
        kind: spec.kind,
        choices: spec.choices.iter().map(|c| (*c).to_owned()).collect(),
        verification: spec.verification,
        value,
        writable,
        absent: None,
    }
}

/// Would [`Device::write`] be allowed now? Mirrors its checks (sentinel, verification, firmware)
/// without writing anything. The value check is left out: it depends on the value.
fn may_write(sentinel: &Sentinel, device: &Handle, spec: &ParamSpec) -> bool {
    device.check_write(sentinel, spec.id).is_ok()
}

/// Turns a whole number into a choice for a choice parameter. `Value` is untagged, so a choice
/// sent as JSON (`1`) or stored in TOML arrives as `Number(1.0)`; without this no choice could ever
/// be set over the socket or from a profile.
pub fn coerce(spec: &ParamSpec, value: Value) -> Value {
    spec.normalize(value)
}

fn error(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

fn no_device(id: &str) -> Response {
    error(format!(
        "No device called {id} is connected. Ask for the device list to see the ids."
    ))
}

fn no_driver_text(entry: &Entry) -> String {
    let reason = match &entry.kind {
        Kind::Seen { reason, .. } => reason.as_str(),
        Kind::Driven(_) => "it has no driver",
    };
    format!(
        "{} is detected, but Norse Voice cannot control it, so it is left alone: {reason}.",
        summary(entry).name
    )
}

fn no_driver(entry: &Entry) -> Response {
    error(no_driver_text(entry))
}

fn no_store() -> Response {
    error("No profile folder was found: set XDG_CONFIG_HOME or HOME and restart the service.")
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop_processing();
        self.studio.shutdown();
        self.soundboard.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_numbers_become_choices_only_for_choice_parameters() {
        let models = &nv_drivers::models::PODMIC_USB;
        let mode = models.param("processing.mode").unwrap();
        let gain = models.param("input.gain").unwrap();
        assert_eq!(coerce(mode, Value::Number(1.0)), Value::Choice(1));
        assert_eq!(coerce(mode, Value::Number(1.5)), Value::Number(1.5));
        assert_eq!(coerce(gain, Value::Number(40.0)), Value::Number(40.0));
    }

    // ----- T3: a value the device already has is not written again -------------------------------

    use nv_drivers::{Driver, DriverError};
    use std::collections::HashMap;

    /// A fake driver (no device, no transport) that counts writes. It says it is simulated so the
    /// safety layer lets it write unverified parameters; the service code under test is the same.
    struct Counting {
        values: HashMap<&'static str, Value>,
        writes: Arc<Mutex<Vec<(&'static str, Value)>>>,
    }

    impl Driver for Counting {
        fn model(&self) -> &'static DeviceModel {
            &nv_drivers::models::PODMIC_USB
        }
        fn firmware(&self) -> Option<String> {
            None
        }
        fn is_simulated(&self) -> bool {
            true
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            Ok(*self.values.get(p.id).unwrap_or(&p.default))
        }
        fn write(&mut self, p: &ParamSpec, v: Value) -> Result<(), DriverError> {
            lock(&self.writes).push((p.id, v));
            self.values.insert(p.id, v);
            Ok(())
        }
    }

    type Writes = Arc<Mutex<Vec<(&'static str, Value)>>>;

    fn counting_service(store: Option<Store>) -> (Arc<Service>, String, Writes) {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-test").start_detached();
        let svc = Service::new(Sentinel::new(guard), store, None);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let id = svc.add_device(Device::new(Box::new(Counting {
            values: HashMap::new(),
            writes: Arc::clone(&writes),
        })));
        (svc, id, writes)
    }

    fn set(svc: &Service, id: &str, param: &str, value: Value) -> Response {
        svc.handle(Request::Set {
            device: id.into(),
            param: param.into(),
            value,
        })
    }

    #[test]
    fn set_skips_the_write_when_the_device_already_has_the_value() {
        let (svc, id, writes) = counting_service(None);
        // The default gain is 40 dB: the same value, and one within half a step (0.5 dB).
        let r = set(&svc, &id, "input.gain", Value::Number(40.0));
        assert_eq!(
            r,
            Response::Set {
                value: Value::Number(40.0)
            }
        );
        let r = set(&svc, &id, "input.gain", Value::Number(40.2));
        assert_eq!(
            r,
            Response::Set {
                value: Value::Number(40.0)
            }
        );
        // A choice sent as a number, equal to the current choice.
        let mode = nv_drivers::models::PODMIC_USB
            .param("processing.mode")
            .unwrap()
            .default;
        let Value::Choice(c) = mode else {
            panic!("processing.mode is a choice")
        };
        assert!(matches!(
            set(&svc, &id, "processing.mode", Value::Number(f32::from(c))),
            Response::Set { .. }
        ));
        assert!(lock(&writes).is_empty(), "{:?}", lock(&writes));

        // A real change is written once; repeating it is not.
        set(&svc, &id, "input.gain", Value::Number(45.0));
        set(&svc, &id, "input.gain", Value::Number(45.0));
        assert_eq!(*lock(&writes), [("input.gain", Value::Number(45.0))]);

        // A refused value is still refused, without a write.
        assert!(matches!(
            set(&svc, &id, "input.gain", Value::Number(99.0)),
            Response::Error { .. }
        ));
        assert_eq!(lock(&writes).len(), 1);
    }

    #[test]
    fn a_profile_writes_only_the_values_that_differ() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let mut values = BTreeMap::new();
        values.insert("input.gain".to_owned(), Value::Number(40.0)); // already so
        values.insert("input.mute".to_owned(), Value::Bool(true)); // differs
        store
            .save(&Profile {
                name: "Voice".into(),
                device: "podmic-usb".into(),
                values,
                ..Profile::default()
            })
            .unwrap();
        let (svc, id, writes) = counting_service(Some(store));
        let r = svc.handle(Request::ApplyProfile {
            device: id.clone(),
            name: "Voice".into(),
        });
        assert_eq!(
            r,
            Response::Applied {
                applied: 2,
                skipped: Vec::new()
            }
        );
        assert_eq!(*lock(&writes), [("input.mute", Value::Bool(true))]);
        // Applying it again writes nothing.
        svc.handle(Request::ApplyProfile {
            device: id,
            name: "Voice".into(),
        });
        assert_eq!(lock(&writes).len(), 1);
    }

    // ----- Pacing of writes to real devices, and honest partial profiles -----------------------

    type RealWrites = Arc<Mutex<Vec<(&'static str, Value, Instant)>>>;

    /// A fake Wireless Micro that says it is real (not simulated), on verified firmware, and
    /// records when each write happened.
    struct FakeReal {
        values: HashMap<&'static str, Value>,
        writes: RealWrites,
    }

    impl Driver for FakeReal {
        fn model(&self) -> &'static DeviceModel {
            &nv_drivers::models::WIRELESS_MICRO
        }
        fn firmware(&self) -> Option<String> {
            Some("2.3.1".into())
        }
        fn is_simulated(&self) -> bool {
            false
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            if p.id == "tx2.noise" {
                return Err(DriverError("transmitter 2 is not connected".into()));
            }
            Ok(*self.values.get(p.id).unwrap_or(&p.default))
        }
        fn write(&mut self, p: &ParamSpec, v: Value) -> Result<(), DriverError> {
            if p.id == "tx2.noise" {
                return Err(DriverError("transmitter 2 is not connected".into()));
            }
            lock(&self.writes).push((p.id, v, Instant::now()));
            self.values.insert(p.id, v);
            Ok(())
        }
    }

    fn real_service(store: Option<Store>) -> (Arc<Service>, String, RealWrites) {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-real-test").start_detached();
        let svc = Service::new(Sentinel::new(guard), store, None);
        let writes: RealWrites = Arc::new(Mutex::new(Vec::new()));
        let id = svc.add_device(Device::new(Box::new(FakeReal {
            values: HashMap::new(),
            writes: Arc::clone(&writes),
        })));
        (svc, id, writes)
    }

    #[test]
    fn quick_sets_of_one_real_parameter_write_only_the_last_value() {
        let (svc, id, writes) = real_service(None);
        let mut handles = Vec::new();
        for level in [0u8, 2, 0, 2] {
            let svc = Arc::clone(&svc);
            let id = id.clone();
            handles.push(std::thread::spawn(move || {
                let r = set(&svc, &id, "output.level", Value::Choice(level));
                std::thread::sleep(Duration::from_millis(1));
                r
            }));
            std::thread::sleep(Duration::from_millis(20));
        }
        let answers: Vec<Response> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let w = lock(&writes);
        assert_eq!(
            w.len(),
            1,
            "{:?}",
            w.iter().map(|x| x.1).collect::<Vec<_>>()
        );
        assert_eq!(w[0].1, Value::Choice(2));
        for a in answers {
            assert_eq!(
                a,
                Response::Set {
                    value: Value::Choice(2)
                }
            );
        }
    }

    #[test]
    fn a_real_device_gets_at_most_five_writes_a_second() {
        let (svc, id, writes) = real_service(None);
        let start = Instant::now();
        // Different parameters, so nothing is collected; the rate limit alone spaces them.
        let params = ["output.level", "tx1.noise", "routing"];
        for round in 0..3u8 {
            for p in params {
                let v = if round % 2 == 0 { 1 } else { 0 };
                let _ = set(&svc, &id, p, Value::Choice(v));
            }
        }
        let w = lock(&writes);
        assert!(w.len() >= 6, "{}", w.len());
        // No window of one second holds more than five writes.
        for i in 0..w.len().saturating_sub(5) {
            let span = w[i + 5].2.duration_since(w[i].2);
            assert!(span >= Duration::from_millis(990), "{span:?}");
        }
        assert!(start.elapsed() >= Duration::from_millis(990));
    }

    #[test]
    fn a_profile_that_could_only_partly_be_applied_is_shown_as_edited() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf());
        let mut values = BTreeMap::new();
        values.insert("output.level".to_owned(), Value::Choice(2));
        values.insert("tx2.noise".to_owned(), Value::Choice(1));
        store
            .save(&Profile {
                name: "Interview".into(),
                device: "wireless-micro".into(),
                values,
                ..Profile::default()
            })
            .unwrap();
        let mut only_tx2 = BTreeMap::new();
        only_tx2.insert("tx2.noise".to_owned(), Value::Choice(1));
        store
            .save(&Profile {
                name: "Case".into(),
                device: "wireless-micro".into(),
                values: only_tx2,
                ..Profile::default()
            })
            .unwrap();
        let (svc, id, _w) = real_service(Some(store));
        let summary_of = |svc: &Service| {
            let Response::Devices { devices } = svc.handle(Request::Devices) else {
                panic!("devices")
            };
            devices.into_iter().next().unwrap()
        };
        // Nothing can be applied: an error, and no profile is shown as active.
        let r = svc.handle(Request::ApplyProfile {
            device: id.clone(),
            name: "Case".into(),
        });
        assert!(matches!(r, Response::Error { .. }), "{r:?}");
        assert_eq!(summary_of(&svc).profile, None);
        // Partly applied: active, but edited.
        let r = svc.handle(Request::ApplyProfile {
            device: id,
            name: "Interview".into(),
        });
        assert!(matches!(r, Response::Applied { applied: 1, .. }), "{r:?}");
        let d = summary_of(&svc);
        assert_eq!(d.profile.as_deref(), Some("Interview"));
        assert!(d.edited);
    }

    // ----- D16: watching what a device changes without telling --------------------------------

    /// A receiver whose transmitter 1 comes and goes (`connected`), like a Wireless Micro whose
    /// transmitter is put in its case. Only reads; says it is simulated so no hardware checks
    /// apply, the service code under test is the same.
    struct Receiver {
        connected: Arc<Mutex<bool>>,
        reads: Arc<Mutex<usize>>,
    }

    impl Driver for Receiver {
        fn model(&self) -> &'static DeviceModel {
            &nv_drivers::models::WIRELESS_MICRO
        }
        fn firmware(&self) -> Option<String> {
            Some("2.3.1".into())
        }
        fn is_simulated(&self) -> bool {
            true
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            *lock(&self.reads) += 1;
            if p.id == "tx1.noise" && !*lock(&self.connected) {
                return Err(DriverError(
                    "transmitter 1 is not connected (in its case or out of range)".into(),
                ));
            }
            Ok(p.default)
        }
        fn write(&mut self, _: &ParamSpec, _: Value) -> Result<(), DriverError> {
            panic!("the watch never writes")
        }
        fn watched(&self) -> &'static [&'static str] {
            &["tx1.noise"]
        }
    }

    type Shared<T> = Arc<Mutex<T>>;

    fn receiver_service() -> (Arc<Service>, String, Shared<bool>, Shared<usize>) {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-watch-test").start_detached();
        let svc = Service::new(Sentinel::new(guard), None, None);
        let connected = Arc::new(Mutex::new(false));
        let reads = Arc::new(Mutex::new(0));
        let id = svc.add_device(Device::new(Box::new(Receiver {
            connected: Arc::clone(&connected),
            reads: Arc::clone(&reads),
        })));
        (svc, id, connected, reads)
    }

    #[test]
    fn a_transmitter_taken_from_its_case_is_noticed_and_put_back_too() {
        let (svc, id, connected, _) = receiver_service();
        assert!(svc.needs_watch());
        // In its case: the state says why, not just "unknown".
        let Response::State { params, .. } = svc.handle(Request::State { device: id.clone() })
        else {
            panic!("no state")
        };
        let tx1 = params.iter().find(|p| p.id == "tx1.noise").unwrap();
        assert_eq!(tx1.value, None);
        assert!(tx1.absent.as_deref().unwrap().contains("not connected"));
        assert_eq!(
            params.iter().find(|p| p.id == "routing").unwrap().absent,
            None
        );

        let mut last = HashMap::new();
        let ev = svc.watch_events(&mut last);
        assert!(
            matches!(&ev[..], [Event::ParamAbsent { param, reason, .. }] if param == "tx1.noise" && reason.contains("not connected")),
            "{ev:?}"
        );
        assert!(
            svc.watch_events(&mut last).is_empty(),
            "nothing new, nothing said"
        );
        // Taken out: it connects.
        *lock(&connected) = true;
        let ev = svc.watch_events(&mut last);
        assert!(
            matches!(&ev[..], [Event::ParamChanged { param, value: Value::Choice(_), .. }] if param == "tx1.noise"),
            "{ev:?}"
        );
        assert!(svc.watch_events(&mut last).is_empty());
        // Back in the case.
        *lock(&connected) = false;
        assert!(matches!(
            &svc.watch_events(&mut last)[..],
            [Event::ParamAbsent { .. }]
        ));
        // Unplugged receiver: forgotten.
        svc.remove_all();
        assert!(!svc.needs_watch());
        assert!(svc.watch_events(&mut last).is_empty());
        assert!(last.is_empty());
    }

    #[test]
    fn the_watch_thread_asks_only_while_such_a_device_is_bound() {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-watch-idle").start_detached();
        let svc = Service::new(Sentinel::new(guard), None, None);
        // A device that needs no watching: the thread stays asleep.
        svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        assert!(!svc.needs_watch());

        let (svc, _id, _connected, reads) = receiver_service();
        let (ours, theirs) = UnixStream::pair().unwrap();
        svc.subscribe(&ours).unwrap();
        svc.wake_watch();
        theirs.set_read_timeout(Some(WATCH_EVERY * 4)).unwrap();
        let mut r = std::io::BufReader::new(theirs);
        let mut line = String::new();
        let mut seen = false;
        while std::io::BufRead::read_line(&mut r, &mut line).unwrap_or(0) > 0 {
            if line.contains("tx1.noise") && line.contains("not connected") {
                seen = true;
                break;
            }
            line.clear();
        }
        assert!(seen, "the watch told the subscriber");
        let before = *lock(&reads);
        std::thread::sleep(WATCH_EVERY + WATCH_EVERY / 2);
        let after = *lock(&reads);
        assert!(
            after > before && after - before <= 3,
            "{before} -> {after}: about once a second"
        );
        // Gone: no more reads.
        svc.remove_all();
        std::thread::sleep(WATCH_EVERY + WATCH_EVERY / 4);
        let gone = *lock(&reads);
        std::thread::sleep(WATCH_EVERY + WATCH_EVERY / 2);
        assert_eq!(
            *lock(&reads),
            gone,
            "nothing is asked without such a device"
        );
    }
}
