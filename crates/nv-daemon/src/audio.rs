//! The audio engine as the service sees it (D17): started for the first meter stream, stopped
//! with the last, restarted after a crash while someone still needs it, and switched off by
//! RustGuard after three crashes.
//!
//! * **Leases.** A `meters` request turns its connection into a meter stream and holds a lease
//!   for as long as the connection is open. The first lease starts `norse-voice-engine`; the
//!   engine opens a device's audio for the first lease on that device and closes it with the
//!   last. When the last lease goes, the engine's standard input is closed (it stops by itself;
//!   after [`STOP_WAIT`] it is killed) and the thread that reads its output ends with it.
//! * **Nothing at rest.** Without a lease there is no engine process and no engine thread. The
//!   only thread is the one reading the engine's output, and it exists exactly as long as the
//!   engine does.
//! * **Crashes.** When the engine's output ends without being asked to stop, it crashed: the
//!   crash counts against `audio.engine`'s breaker, clients get `audio-changed`, and the engine
//!   is started again if leases remain. After the third crash the breaker switches the engine off;
//!   the meter streams are closed after an `audio-changed` that says why. `audio-retry` resets
//!   the breaker.
//! * **The engine protocol** is `nv_audio::proto` over the engine's standard input and output
//!   (see `nv_audio` for why pipes).

mod voice_mix;

use crate::service::{Service, lock};
use norse_rustguard::Source;
use nv_audio::fake::{FakeBackend, FakeSpec, LoopbackSimConfig};
use nv_audio::proto::{self, Command, Probe, Report, Target};
use nv_audio::{EngineLoopback, LoopbackConfig, LoopbackResult as EngineLoopbackResult};
use nv_ipc::{
    AudioNode, AudioSource, AudioStatus, Event, LoopbackResult, LoopbackState, MonitorMode,
    MonitorStatus, PlaybackState, PlaybackStatus, Response,
};
use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Read};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the engine may take to stop after its input is closed before it is killed.
pub const STOP_WAIT: Duration = Duration::from_secs(2);

/// How long a short-lived `--probe` query may take before the child is killed.
pub const PROBE_WAIT: Duration = Duration::from_secs(6);

/// The most meter streams at once (each holds a client thread).
pub const MAX_METER_STREAMS: usize = 16;

/// How long writing `subscribed` to a new meter stream may take.
const LEASE_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Warning attached to `MonitorStatus::warnings` when hardware direct monitoring is on at the
/// same time as software monitoring (`MonitorStatus::enabled`).
pub(crate) const DUAL_MONITOR_WARNING: &str = "Direct monitoring is on in the microphone, so \
    listening here plays your voice twice. Turn off Direct monitoring on the Device tab, or set \
    Listening to Off.";

fn is_dual_monitor_warning(w: &str) -> bool {
    w == DUAL_MONITOR_WARNING || w.contains("Direct monitoring is on in the microphone")
}

/// Sums `latest` up with the same channels in `recent` (see [`Service::mixer_meters_over`]).
/// The mix entry is only averaged with readings of its own kind: measured with measured
/// (`lufs_i` set), estimated with estimated.
fn average_meters(
    latest: Vec<nv_ipc::MixerChannelMeters>,
    recent: &[&[nv_ipc::MixerChannelMeters]],
) -> Vec<nv_ipc::MixerChannelMeters> {
    let floor = nv_ipc::METER_FLOOR_DB;
    let energy_mean = |vals: &[f32]| -> Option<f32> {
        if vals.is_empty() {
            return None;
        }
        let mean = vals
            .iter()
            .map(|v| 10f64.powf(f64::from(*v) / 10.0))
            .sum::<f64>()
            / vals.len() as f64;
        Some(if mean > 0.0 {
            ((10.0 * mean.log10()) as f32).max(floor)
        } else {
            floor
        })
    };
    latest
        .into_iter()
        .map(|mut m| {
            let same: Vec<&nv_ipc::MixerChannelMeters> = recent
                .iter()
                .filter_map(|snap| snap.iter().find(|o| o.channel == m.channel))
                .filter(|o| m.channel != "mix" || o.lufs_i.is_some() == m.lufs_i.is_some())
                .chain(std::iter::once(&m))
                .collect();
            let peak = same.iter().map(|o| o.peak_db).fold(floor, f32::max);
            let rms: Vec<f32> = same.iter().map(|o| o.rms_db).collect();
            let lufs_m: Vec<f32> = same.iter().filter_map(|o| o.lufs_m).collect();
            let lufs_s: Vec<f32> = same.iter().filter_map(|o| o.lufs_s).collect();
            let mut r = m.reduction;
            for o in &same {
                r.pop_guard_db = r.pop_guard_db.min(o.reduction.pop_guard_db);
                r.gate_db = r.gate_db.min(o.reduction.gate_db);
                r.compressor_db = r.compressor_db.min(o.reduction.compressor_db);
                r.de_esser_db = r.de_esser_db.min(o.reduction.de_esser_db);
                r.mix_limiter_db = r.mix_limiter_db.min(o.reduction.mix_limiter_db);
            }
            m.peak_db = peak;
            m.rms_db = energy_mean(&rms).unwrap_or(floor);
            m.lufs_m = energy_mean(&lufs_m);
            m.lufs_s = energy_mean(&lufs_s);
            m.reduction = r;
            m
        })
        .collect()
}

fn sync_dual_monitor_warning(status: &mut MonitorStatus, hw_direct: Option<bool>) -> bool {
    let want = status.enabled && hw_direct == Some(true);
    let had = status.warnings.iter().any(|w| is_dual_monitor_warning(w));
    if want == had {
        return false;
    }
    status.warnings.retain(|w| !is_dual_monitor_warning(w));
    if want {
        status.warnings.push(DUAL_MONITOR_WARNING.to_owned());
    }
    true
}

/// Minimum interval between pushed `Event::StudioMixerMeters` updates (~10 Hz) while active.
const MIXER_METER_INTERVAL: Duration = Duration::from_millis(100);

/// A reading of the recorded mix older than this is not shown (the take paused or stopped).
const MIX_READING_FRESH: Duration = Duration::from_millis(500);

/// The longest window `mixer_meters` averages over.
const MIXER_WINDOW_MAX: Duration = Duration::from_secs(30);

/// How long the meter window is kept after the last request that asked for one.
const MIXER_WINDOW_KEEP: Duration = Duration::from_secs(60);

/// Recent mixer meter snapshots, kept only while a client asks for an averaged reading
/// (`mixer_meters` with `seconds`). Filled from the engine's meter reports, so it needs no
/// timer; dropped a minute after the last request.
#[derive(Default)]
struct MixerWindow {
    asked_at: Option<Instant>,
    entries: VecDeque<(Instant, Vec<nv_ipc::MixerChannelMeters>)>,
}

/// How the service starts the engine (`--engine`, `--audio-fake`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineConfig {
    /// The engine binary; `None` looks next to `norse-voiced`, then in the packages' folders.
    pub program: Option<PathBuf>,
    /// Use the fake backend with this recipe (`nv_audio::fake`): synthetic signals, no audio
    /// device and no PipeWire needed. For tests and demos.
    pub fake: Option<String>,
}

impl EngineConfig {
    fn program(&self) -> Option<PathBuf> {
        if let Some(p) = &self.program {
            return Some(p.clone());
        }
        let beside = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|d| d.join(nv_audio::ENGINE_BINARY)));
        beside
            .into_iter()
            .chain(
                ["/usr/libexec/norse-voice", "/usr/lib/norse-voice"]
                    .iter()
                    .map(|d| PathBuf::from(d).join(nv_audio::ENGINE_BINARY)),
            )
            .find(|p| p.is_file())
    }

    fn backend_arg(&self) -> String {
        match &self.fake {
            Some(spec) if spec.is_empty() => "fake".into(),
            Some(spec) => format!("fake:{spec}"),
            None => "pipewire".into(),
        }
    }
}

/// One client's meter stream.
struct Lease {
    id: u64,
    device: String,
    points: Vec<String>,
    stream: UnixStream,
    /// Its socket was shut down; the client thread removes it soon.
    dead: bool,
}

/// The running engine.
struct Running {
    generation: u64,
    stdin: ChildStdin,
    child: Arc<Mutex<Child>>,
    stopping: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// The engine said it cannot run ([`Report::Failed`]).
    failed: Option<String>,
}

/// Active on-demand loopback measurement state (L3, fake backend).
struct ActiveLoopback {
    id: u64,
    device: String,
    cancel: Arc<AtomicBool>,
    waiter: Option<JoinHandle<()>>,
}

/// Active on-demand loopback measurement forwarded to `norse-voice-engine`.
struct EngineLoopbackState {
    id: u64,
    device: String,
    holds_playback_lease: bool,
}

#[derive(Clone)]
struct LoopbackOutcome {
    id: u64,
    state: LoopbackState,
    result: Option<LoopbackResult>,
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AudioTelemetry {
    pub meters: HashMap<String, Vec<nv_ipc::MeterPoint>>,
    pub reductions: HashMap<String, Vec<nv_dsp::GainReduction>>,
    pub mix_limiter_db: f32,
    pub cpu_pct: Option<f32>,
    /// The recorded mix as the engine measured it, while a take with a Mix track records.
    pub mix: Option<nv_audio::MixReading>,
}

#[derive(Default)]
struct State {
    engine: Option<Running>,
    leases: Vec<Lease>,
    recording_sources: Vec<String>,
    playback_leases: usize,
    audition_lease: bool,
    audition_starting: bool,
    audition_is_scrub: bool,
    loopback: Option<ActiveLoopback>,
    engine_loopback: Option<EngineLoopbackState>,
    next_loopback_id: u64,
    last_loopback: Option<LoopbackOutcome>,
    monitor_seq: u64,
    last_monitor_device: Option<String>,
    playback_seq: u64,
    latest_meters: HashMap<String, Vec<nv_ipc::MeterPoint>>,
    latest_reductions: HashMap<String, Vec<nv_dsp::GainReduction>>,
    latest_mix_limiter_db: HashMap<String, f32>,
    latest_cpu_pct: HashMap<String, f32>,
    last_mixer_meters_at: Option<Instant>,
    last_vad_meter_at: Option<Instant>,
    latest_mix: Option<(Instant, nv_audio::MixReading)>,
    mixer_window: Option<MixerWindow>,
    status: AudioStatus,
    generation: u64,
    /// The "Norse Voice Mix" source (D17.54): its own lease on the engine and the devices.
    voice_mix: voice_mix::VoiceMixState,
}

impl State {
    fn clear_telemetry(&mut self) {
        self.latest_meters.clear();
        self.latest_reductions.clear();
        self.latest_mix_limiter_db.clear();
        self.latest_cpu_pct.clear();
        self.last_mixer_meters_at = None;
        self.latest_mix = None;
        self.mixer_window = None;
    }

    /// The recorded mix's latest reading, unless the take paused or stopped since.
    fn fresh_mix(&self) -> Option<nv_audio::MixReading> {
        self.latest_mix
            .filter(|(at, _)| at.elapsed() < MIX_READING_FRESH)
            .map(|(_, r)| r)
    }

    /// True while someone asked for an averaged reading in the last minute. Drops the window
    /// once nobody has.
    fn mixer_window_alive(&mut self) -> bool {
        let alive = self
            .mixer_window
            .as_ref()
            .and_then(|w| w.asked_at)
            .is_some_and(|at| at.elapsed() < MIXER_WINDOW_KEEP);
        if !alive {
            self.mixer_window = None;
        }
        alive
    }

    fn remove_device_telemetry(&mut self, device: &str) {
        self.latest_meters.remove(device);
        self.latest_reductions.remove(device);
        self.latest_mix_limiter_db.remove(device);
        self.latest_cpu_pct.remove(device);
    }
}

impl State {
    fn device_in_use(&self, device: &str) -> bool {
        self.leases.iter().any(|l| l.device == device)
            || self.recording_sources.iter().any(|s| s == device)
            || self.voice_mix.holds(device)
    }

    fn has_any_leases(&self) -> bool {
        !self.leases.is_empty()
            || !self.recording_sources.is_empty()
            || self.playback_leases > 0
            || self.voice_mix.on
    }
}

/// The service's audio part.
pub struct Audio {
    config: EngineConfig,
    state: Mutex<State>,
    /// The voice-mix switch, readable without the state lock (from `broadcast`, which may run
    /// under the device list's lock).
    voice_mix_on: AtomicBool,
    /// Set by tests whose stand-in engine needs no PipeWire ([`Service::assume_pipewire`]).
    assume_pipewire: AtomicBool,
    next_lease: AtomicU64,
    monitor_cv: Condvar,
    playback_cv: Condvar,
    loopback_cv: Condvar,
}

impl Audio {
    /// No engine yet.
    pub fn new(config: EngineConfig) -> Audio {
        Audio {
            config,
            state: Mutex::new(State::default()),
            voice_mix_on: AtomicBool::new(false),
            assume_pipewire: AtomicBool::new(false),
            next_lease: AtomicU64::new(1),
            monitor_cv: Condvar::new(),
            playback_cv: Condvar::new(),
            loopback_cv: Condvar::new(),
        }
    }
}

/// Sends a line without waiting; `false` when it did not go out whole.
fn send_now(stream: &UnixStream, line: &[u8]) -> bool {
    let flags = rustix::net::SendFlags::DONTWAIT | rustix::net::SendFlags::NOSIGNAL;
    matches!(rustix::net::send(stream, line, flags), Ok(n) if n == line.len())
}

fn line<T: serde::Serialize>(msg: &T) -> Option<Vec<u8>> {
    let mut l = serde_json::to_vec(msg).ok()?;
    l.push(b'\n');
    Some(l)
}

impl Service {
    /// The engine's state now, with what RustGuard says.
    fn audio_status_now(&self, st: &State) -> AudioStatus {
        let engine = &self.sentinel().audio().engine;
        let mut status = st.status.clone();
        status.running = st.engine.is_some();
        status.available = engine.is_enabled();
        status.loop_measure = status.available;
        if !status.available {
            status.reason = engine.reason().or(status.reason);
        }
        status
    }

    /// Looks whether PipeWire is there (or the fake backend makes it unnecessary) and tells the
    /// sentinel. Reads one file's type; connects to nothing.
    pub(crate) fn probe_pipewire(&self) {
        let audio = self.audio();
        if audio.config.fake.is_some() || audio.assume_pipewire.load(Ordering::Relaxed) {
            self.sentinel().pipewire(true, Source::App);
        } else {
            self.sentinel()
                .pipewire(nv_audio::pipewire_present(), Source::Probe);
        }
    }

    /// For tests with a stand-in engine: they must pass on a machine without PipeWire too, such as
    /// a build server.
    #[doc(hidden)]
    pub fn assume_pipewire(&self) {
        self.audio().assume_pipewire.store(true, Ordering::Relaxed);
        self.probe_pipewire();
    }

    /// Returns the directory currently playing or paused in audition playback, if any.
    pub(crate) fn active_playback_dir(&self) -> Option<PathBuf> {
        let st = lock(&self.audio().state);
        st.status.playback.as_ref().and_then(|pb| {
            if pb.state != PlaybackStatus::Stopped {
                pb.dir.clone()
            } else {
                None
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn set_playback_for_test(&self, pb: Option<PlaybackState>) {
        lock(&self.audio().state).status.playback = pb.map(Box::new);
    }

    /// Answers `audio-status`. Starts nothing.
    pub(crate) fn audio_status(&self) -> Response {
        if lock(&self.audio().state).engine.is_none() {
            self.probe_pipewire();
        }
        let st = lock(&self.audio().state);
        Response::AudioStatus {
            status: self.audio_status_now(&st),
        }
    }

    /// Answers `audio-retry`: resets the engine's breaker. Starts nothing.
    pub(crate) fn audio_retry(&self) -> Response {
        self.sentinel().engine_retry();
        self.probe_pipewire();
        self.guard()
            .note("audio.retry", "The audio engine may be started again");
        {
            let st = lock(&self.audio().state);
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }
        // Norse Voice Mix comes back once the engine may run again (D17.54).
        self.voice_mix_sync();
        let st = lock(&self.audio().state);
        Response::AudioStatus {
            status: self.audio_status_now(&st),
        }
    }

    /// Answers `audio-sources`: starts a short-lived engine (`--probe`), lists all PipeWire audio
    /// sources, overlays any matching connected Norse Voice device id, and shuts the engine down
    /// immediately (zero cost at idle).
    pub(crate) fn audio_sources(&self) -> Response {
        if lock(&self.audio().state).engine.is_none() {
            self.probe_pipewire();
        }
        let features = self.sentinel().audio();
        if !features.engine.is_enabled() {
            let why = features
                .engine
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Response::Error {
                message: format!(
                    "The audio sources could not be listed: the audio engine is off ({why}). Use \
                     \"Try again\" (audio-retry) once the cause is fixed."
                ),
            };
        }
        let config = self.audio().config.clone();
        let probe = match probe_engine(&config) {
            Ok(p) => p,
            Err(message) => return Response::Error { message },
        };
        if let Some(version) = &probe.version {
            let mut st = lock(&self.audio().state);
            st.status.pipewire_version = Some(version.clone());
        }
        let usb_devices = self.usb_device_targets();
        let sources = sources_from_probe(&probe, &usb_devices);
        Response::AudioSources { sources }
    }

    /// Sends `audio-changed` to the subscribers and to every meter stream.
    fn tell_audio(&self, st: &State, status: &AudioStatus) {
        let event = Event::AudioChanged {
            status: status.clone(),
        };
        self.broadcast(&event);
        if let Some(l) = line(&event) {
            for lease in st.leases.iter().filter(|l| !l.dead) {
                let _ = send_now(&lease.stream, &l);
            }
        }
    }

    /// Starts a meter stream on `stream` for `device`: checks, starts the engine if needed,
    /// sends `subscribed`, and holds a lease until [`Service::end_meters`]. `Err(Some(message))`
    /// is an answer for the client (the connection stays a normal one); `Err(None)` means the
    /// connection broke.
    pub(crate) fn start_meters(
        &self,
        stream: &UnixStream,
        device: &str,
        points: Vec<String>,
    ) -> Result<u64, Option<String>> {
        let target = self.audio_target(device).map_err(Some)?;
        let audio = self.audio();
        if target == Target::Synthetic && audio.config.fake.is_none() {
            return Err(Some(format!(
                "{device} is a simulated device, so it has no sound to measure. Start \
                 norse-voiced with --audio-fake to see test meters."
            )));
        }
        let mut st = lock(&audio.state);
        if st.engine.is_none() {
            self.probe_pipewire();
        }
        let features = self.sentinel().audio();
        if !features.engine.is_enabled() {
            let why = features
                .engine
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Err(Some(format!(
                "The meters cannot start: the audio engine is off ({why}). Use \"Try again\" \
                 (audio-retry) once the cause is fixed."
            )));
        }
        if !features.meter.is_enabled() {
            let why = features
                .meter
                .reason()
                .unwrap_or_else(|| "they are switched off".into());
            return Err(Some(format!("The meters are off: {why}")));
        }
        if st.leases.len() >= MAX_METER_STREAMS {
            return Err(Some(format!(
                "The service already has {MAX_METER_STREAMS} meter streams open, which is its \
                 limit. Close a Norse Voice window you do not need, then try again."
            )));
        }
        let mut writer = stream.try_clone().map_err(|_| None)?;
        writer
            .set_write_timeout(Some(LEASE_WRITE_TIMEOUT))
            .map_err(|_| None)?;
        let started = if st.engine.is_none() {
            self.spawn_engine(&mut st).map_err(Some)?;
            true
        } else {
            false
        };
        let first = !st.device_in_use(device);
        if nv_ipc::send(&mut writer, &Response::Subscribed).is_err() {
            if started && !st.has_any_leases() {
                let running = st.engine.take();
                drop(st);
                self.stop_engine(running);
            }
            return Err(None);
        }
        let id = audio.next_lease.fetch_add(1, Ordering::Relaxed);
        st.leases.push(Lease {
            id,
            device: device.to_owned(),
            points,
            stream: writer,
            dead: false,
        });
        if first {
            st.status.nodes.push(AudioNode {
                device: device.to_owned(),
                node: None,
                channels: None,
                rate: None,
                error: None,
            });
            self.open_in_engine(&mut st, device, target);
        }
        if started {
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }
        Ok(id)
    }

    /// Ends a meter stream (its connection closed). The last one on a device closes the
    /// device's audio; the last one of all stops the engine.
    pub(crate) fn end_meters(&self, id: u64) {
        let mut st = lock(&self.audio().state);
        let Some(at) = st.leases.iter().position(|l| l.id == id) else {
            return;
        };
        let lease = st.leases.remove(at);
        if !st.has_any_leases() {
            let running = st.engine.take();
            st.status.nodes.clear();
            st.status.rate = None;
            st.status.monitors.clear();
            st.status.playback = None;
            st.clear_telemetry();
            let status = self.audio_status_now(&st);
            drop(st);
            if running.is_some() {
                self.stop_engine(running);
                self.broadcast(&Event::AudioChanged { status });
            }
        } else if !st.device_in_use(&lease.device) {
            st.status.nodes.retain(|n| n.device != lease.device);
            st.status.monitors.retain(|m| m.device != lease.device);
            st.remove_device_telemetry(&lease.device);
            self.engine_command(
                &mut st,
                &Command::Close {
                    device: lease.device,
                },
            );
        }
    }

    /// True when recording should run through `norse-voice-engine` rather than the in-process
    /// `studio_write_frames` test fallback.
    pub(crate) fn engine_configured_for(&self, sources: &[String]) -> bool {
        let cfg = &self.audio().config;
        if cfg.fake.is_some() || cfg.program.is_some() {
            return true;
        }
        if cfg.program().is_none() || sources.is_empty() {
            return false;
        }
        !sources
            .iter()
            .any(|s| matches!(self.audio_target(s), Ok(Target::Synthetic)))
    }

    /// Acquires a recording lease on `sources`, starting `norse-voice-engine` and opening any
    /// source not already opened by a meter stream.
    pub(crate) fn acquire_recording_lease(&self, sources: &[String]) -> Result<(), String> {
        let mut targets = Vec::with_capacity(sources.len());
        let audio = self.audio();
        for src in sources {
            let target = self.audio_target(src)?;
            if target == Target::Synthetic && audio.config.fake.is_none() {
                return Err(format!(
                    "{src} is a simulated device, so it has no sound to record via the engine. \
                     Start norse-voiced with --audio-fake to record simulated devices."
                ));
            }
            targets.push((src.clone(), target));
        }

        let mut st = lock(&audio.state);
        if st.engine.is_none() {
            self.probe_pipewire();
        }
        let features = self.sentinel().audio();
        if !features.engine.is_enabled() {
            let why = features
                .engine
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Err(format!(
                "Recording cannot start: the audio engine is off ({why}). Use \"Try again\" \
                 (audio-retry) once the cause is fixed."
            ));
        }
        let started = if st.engine.is_none() {
            self.spawn_engine(&mut st)?;
            true
        } else {
            false
        };

        for (src, target) in targets {
            if !st.device_in_use(&src) {
                st.status.nodes.push(AudioNode {
                    device: src.clone(),
                    node: None,
                    channels: None,
                    rate: None,
                    error: None,
                });
                self.open_in_engine(&mut st, &src, target);
            }
            if !st.recording_sources.contains(&src) {
                st.recording_sources.push(src);
            }
        }

        if started {
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }
        Ok(())
    }

    /// Releases the recording lease and closes recording-only devices (stopping the engine when no
    /// meter streams remain).
    pub(crate) fn release_recording_lease(&self) {
        let mut st = lock(&self.audio().state);
        let prev = std::mem::take(&mut st.recording_sources);
        if prev.is_empty() {
            return;
        }
        if !st.has_any_leases() {
            let running = st.engine.take();
            st.status.nodes.clear();
            st.status.rate = None;
            st.status.monitors.clear();
            st.status.playback = None;
            st.clear_telemetry();
            let status = self.audio_status_now(&st);
            drop(st);
            if running.is_some() {
                self.stop_engine(running);
                self.broadcast(&Event::AudioChanged { status });
            }
        } else {
            for src in prev {
                if !st.device_in_use(&src) {
                    st.status.nodes.retain(|n| n.device != src);
                    st.status.monitors.retain(|m| m.device != src);
                    st.remove_device_telemetry(&src);
                    self.engine_command(&mut st, &Command::Close { device: src });
                }
            }
        }
    }

    /// Releases the recording lease from the `nv-engine` reader thread without self-joining.
    pub(crate) fn release_recording_lease_async(&self) {
        let mut st = lock(&self.audio().state);
        let prev = std::mem::take(&mut st.recording_sources);
        if prev.is_empty() {
            return;
        }
        if !st.has_any_leases() {
            let (running, status) = self.take_engine_on_idle(&mut st);
            drop(st);
            self.stop_engine_async(running, status);
        } else {
            for src in prev {
                if !st.device_in_use(&src) {
                    st.status.nodes.retain(|n| n.device != src);
                    st.status.monitors.retain(|m| m.device != src);
                    st.remove_device_telemetry(&src);
                    self.engine_command(&mut st, &Command::Close { device: src });
                }
            }
        }
    }

    /// Sends one command to the running audio engine.
    pub(crate) fn send_engine_command(&self, cmd: &Command) -> Result<(), String> {
        let mut st = lock(&self.audio().state);
        let Some(e) = st.engine.as_mut() else {
            return Err("The audio engine is not running.".to_owned());
        };
        nv_ipc::send(&mut e.stdin, cmd)
            .map_err(|err| format!("The audio engine stopped accepting commands: {err}"))
    }

    /// Acquires a playback-only engine lease (zero capture nodes) for the soundboard (SB4).
    ///
    /// Starts `norse-voice-engine` if it is not already running, without opening any microphone
    /// capture stream so the desktop microphone privacy indicator stays off.
    pub(crate) fn acquire_playback_lease(&self) -> Result<(), String> {
        let mut st = lock(&self.audio().state);
        if st.engine.is_none() {
            self.probe_pipewire();
        }
        let features = self.sentinel().audio();
        if !features.engine.is_enabled() {
            let why = features
                .engine
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Err(format!(
                "Soundboard playback cannot start: the audio engine is off ({why}). Use \"Try \
                 again\" (audio-retry) once the cause is fixed."
            ));
        }
        if !features.soundboard.is_enabled() {
            let why = features
                .soundboard
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Err(format!(
                "Soundboard playback cannot start: soundboard is off ({why}). Use \
                 `norse-voice-ctl soundboard retry` (or \"Try again\" in the Soundboard tab) once \
                 the cause is fixed."
            ));
        }
        let started = if st.engine.is_none() {
            self.spawn_engine(&mut st)?;
            true
        } else {
            false
        };
        st.playback_leases += 1;
        if started {
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }
        Ok(())
    }

    fn take_engine_on_idle(&self, st: &mut State) -> (Option<Running>, AudioStatus) {
        let running = st.engine.take();
        st.status.nodes.clear();
        st.status.rate = None;
        st.status.monitors.clear();
        st.status.playback = None;
        st.clear_telemetry();
        let status = self.audio_status_now(st);
        (running, status)
    }

    fn stop_engine_async(&self, running: Option<Running>, status: AudioStatus) {
        let Some(running) = running else {
            return;
        };
        let weak = self.me();
        if let Err(e) = std::thread::Builder::new()
            .name("nv-engine-stop".into())
            .spawn(move || {
                if let Some(svc) = weak.upgrade() {
                    svc.stop_engine(Some(running));
                    svc.broadcast(&Event::AudioChanged { status });
                } else {
                    // Service is already shutting down: still reap child & reader thread.
                    stop_engine_process(running, None);
                }
            })
        {
            eprintln!("norse-voiced: could not spawn nv-engine-stop ({e})");
        }
    }

    /// Releases one soundboard playback-only engine lease, stopping `norse-voice-engine` when no
    /// meter streams, recording leases, or playback leases remain.
    pub(crate) fn release_playback_lease(&self) {
        let mut st = lock(&self.audio().state);
        if st.playback_leases == 0 {
            return;
        }
        st.playback_leases -= 1;
        if !st.has_any_leases() {
            let (running, status) = self.take_engine_on_idle(&mut st);
            drop(st);
            if running.is_some() {
                self.stop_engine(running);
                self.broadcast(&Event::AudioChanged { status });
            }
        }
    }

    /// Async variant of [`Self::release_playback_lease`] for callers on the `nv-engine` reader
    /// thread so stopping an idle engine never attempts a self-join deadlock.
    pub(crate) fn release_playback_lease_async(&self) {
        let mut st = lock(&self.audio().state);
        if st.playback_leases == 0 {
            return;
        }
        st.playback_leases -= 1;
        if !st.has_any_leases() {
            let (running, status) = self.take_engine_on_idle(&mut st);
            drop(st);
            self.stop_engine_async(running, status);
        }
    }

    /// Number of active soundboard playback-only engine leases.
    pub fn playback_leases(&self) -> usize {
        lock(&self.audio().state).playback_leases
    }

    /// Current running engine generation, if any.
    pub(crate) fn engine_generation(&self) -> Option<u64> {
        let st = lock(&self.audio().state);
        st.engine.as_ref().map(|e| e.generation)
    }

    /// Latest per-device meter, gain reduction, and CPU telemetry while a capture/recording is open.
    pub(crate) fn latest_audio_telemetry(&self) -> AudioTelemetry {
        let st = lock(&self.audio().state);
        let mix_limiter_db = st
            .latest_mix_limiter_db
            .values()
            .copied()
            .fold(0.0f32, f32::min);
        let cpu_pct = if !st.latest_cpu_pct.is_empty() {
            Some(
                st.latest_cpu_pct
                    .values()
                    .copied()
                    .sum::<f32>()
                    .clamp(0.0, 100.0),
            )
        } else {
            None
        };
        AudioTelemetry {
            meters: st.latest_meters.clone(),
            reductions: st.latest_reductions.clone(),
            mix_limiter_db,
            cpu_pct,
            mix: st.fresh_mix(),
        }
    }

    fn push_mixer_window(&self, channels: Vec<nv_ipc::MixerChannelMeters>) {
        let mut st = lock(&self.audio().state);
        if let Some(w) = st.mixer_window.as_mut() {
            let now = Instant::now();
            while w
                .entries
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > MIXER_WINDOW_MAX)
            {
                w.entries.pop_front();
            }
            w.entries.push_back((now, channels));
        }
    }

    /// `latest` summed up with what the meters read in the last `seconds` (F6): the highest
    /// peak, the energy average of RMS and LUFS, the deepest gain reduction, the latest
    /// integrated loudness. The window starts at the first request that asks for one and is kept
    /// a minute after the last, so the first answer has only the latest values.
    pub(crate) fn mixer_meters_over(
        &self,
        seconds: u32,
        latest: Vec<nv_ipc::MixerChannelMeters>,
    ) -> Vec<nv_ipc::MixerChannelMeters> {
        let mut st = lock(&self.audio().state);
        let now = Instant::now();
        let w = st.mixer_window.get_or_insert_with(MixerWindow::default);
        w.asked_at = Some(now);
        let span = Duration::from_secs(u64::from(seconds)).min(MIXER_WINDOW_MAX);
        let recent: Vec<&[nv_ipc::MixerChannelMeters]> = w
            .entries
            .iter()
            .filter(|(at, _)| now.duration_since(*at) <= span)
            .map(|(_, c)| c.as_slice())
            .collect();
        average_meters(latest, &recent)
    }

    /// Measured DSP chain CPU usage percentage when the engine has open capture sessions.
    pub(crate) fn latest_audio_cpu_pct(&self) -> Option<f32> {
        let st = lock(&self.audio().state);
        if !st.latest_cpu_pct.is_empty() {
            Some(
                st.latest_cpu_pct
                    .values()
                    .copied()
                    .sum::<f32>()
                    .clamp(0.0, 100.0),
            )
        } else {
            None
        }
    }

    /// A reading of the recorded mix, as if the engine had just sent it.
    #[cfg(test)]
    pub(crate) fn inject_test_mix(&self, reading: nv_audio::MixReading) {
        lock(&self.audio().state).latest_mix = Some((Instant::now(), reading));
    }

    #[cfg(test)]
    pub(crate) fn mixer_window_len(&self) -> Option<usize> {
        lock(&self.audio().state)
            .mixer_window
            .as_ref()
            .map(|w| w.entries.len())
    }

    #[cfg(test)]
    pub(crate) fn inject_test_telemetry(
        &self,
        device: &str,
        meters: Vec<nv_ipc::MeterPoint>,
        reductions: Vec<nv_dsp::GainReduction>,
        mix_limiter_db: f32,
        cpu_pct: f32,
    ) {
        let mut st = lock(&self.audio().state);
        st.latest_meters.insert(device.to_owned(), meters);
        st.latest_reductions.insert(device.to_owned(), reductions);
        st.latest_mix_limiter_db
            .insert(device.to_owned(), mix_limiter_db);
        st.latest_cpu_pct.insert(device.to_owned(), cpu_pct);
    }

    /// True while `audio` holds an active recording lease.
    pub(crate) fn recording_active(&self) -> bool {
        !lock(&self.audio().state).recording_sources.is_empty()
    }

    /// Starts an on-demand L3 acoustic loopback latency measurement for `device`.
    pub(crate) fn measure_loopback(
        &self,
        device: &str,
        headphones_confirmed: bool,
        sink: Option<String>,
    ) -> Response {
        match self.start_loopback(device, headphones_confirmed, sink, false) {
            Ok((resp, _)) => resp,
            Err(message) => Response::Error { message },
        }
    }

    /// Runs an L3 acoustic loopback latency measurement synchronously and returns
    /// `Response::LoopMeasured` or a descriptive `Response::Error`.
    pub(crate) fn loop_measure(
        &self,
        device: &str,
        sink: Option<String>,
        headphones_confirmed: bool,
        lower_delay: bool,
    ) -> Response {
        let (_, lb_id) = match self.start_loopback(device, headphones_confirmed, sink, lower_delay)
        {
            Ok(v) => v,
            Err(message) => return Response::Error { message },
        };

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut st = lock(&self.audio().state);
        loop {
            if let Some(ref outcome) = st.last_loopback
                && outcome.id == lb_id
            {
                let outcome = outcome.clone();
                drop(st);
                return match outcome.state {
                    LoopbackState::Completed => match outcome.result {
                        Some(res) => Response::LoopMeasured {
                            latency_ms: res.latency_ms,
                            sample_rate: res.sample_rate,
                            actual_quantum: res.actual_quantum,
                            confidence: res.confidence,
                            peak_snr_db: res.peak_snr_db,
                            warnings: res.warnings,
                        },
                        None => Response::Error {
                            message: "Loopback measurement finished without a result.".to_owned(),
                        },
                    },
                    LoopbackState::Cancelled => Response::Error {
                        message: "Loopback latency measurement was cancelled.".to_owned(),
                    },
                    LoopbackState::Failed | LoopbackState::Measuring => Response::Error {
                        message: outcome
                            .error
                            .unwrap_or_else(|| "Loopback latency measurement failed.".to_owned()),
                    },
                };
            }
            let now = Instant::now();
            if now >= deadline {
                drop(st);
                let _ = self.cancel_loopback();
                return Response::Error {
                    message: "Loopback latency measurement timed out.".to_owned(),
                };
            }
            let (next_st, _) = self
                .audio()
                .loopback_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    fn start_loopback(
        &self,
        device: &str,
        headphones_confirmed: bool,
        sink: Option<String>,
        lower_delay: bool,
    ) -> Result<(Response, u64), String> {
        let target = self.audio_target(device)?;
        let audio = self.audio();
        if target == Target::Synthetic && audio.config.fake.is_none() {
            return Err(format!(
                "{device} is a simulated device, so it has no sound to measure. Start \
                 norse-voiced with --audio-fake to measure simulated loopback latency."
            ));
        }

        let finished_waiter = {
            let mut st = lock(&audio.state);
            if st.engine.is_none() {
                self.probe_pipewire();
            }
            let features = self.sentinel().audio();
            if !features.engine.is_enabled() {
                let why = features
                    .engine
                    .reason()
                    .unwrap_or_else(|| "it is switched off".into());
                return Err(format!(
                    "Loopback measurement cannot start: the audio engine is off ({why}). Use \
                     \"Try again\" (audio-retry) once the cause is fixed."
                ));
            }
            if st
                .loopback
                .as_ref()
                .is_some_and(|lb| lb.waiter.as_ref().is_some_and(JoinHandle::is_finished))
            {
                st.loopback.take().and_then(|mut lb| lb.waiter.take())
            } else {
                None
            }
        };
        if let Some(w) = finished_waiter {
            let _ = w.join();
        }

        let quantum = if lower_delay {
            nv_audio::LOWER_DELAY_QUANTUM
        } else {
            nv_audio::DEFAULT_MONITOR_QUANTUM
        };

        let mut st = lock(&audio.state);
        if st.loopback.is_some() || st.engine_loopback.is_some() {
            return Err("A loopback latency measurement is already running.".to_owned());
        }
        st.next_loopback_id += 1;
        let lb_id = st.next_loopback_id;

        if audio.config.fake.is_none() {
            let started = st.engine.is_none();
            if started && let Err(msg) = self.spawn_engine(&mut st) {
                return Err(msg);
            }
            st.playback_leases += 1;
            let holds_playback_lease = true;
            if started {
                let status = self.audio_status_now(&st);
                self.tell_audio(&st, &status);
            }
            let tap_device = st.device_in_use(device).then(|| device.to_owned());
            let cfg = LoopbackConfig {
                target,
                sink,
                headphones_confirmed,
                quantum,
                ..LoopbackConfig::default()
            };
            st.engine_loopback = Some(EngineLoopbackState {
                id: lb_id,
                device: device.to_owned(),
                holds_playback_lease,
            });
            if let Err(msg) = st
                .engine
                .as_mut()
                .ok_or_else(|| "The audio engine is not running.".to_owned())
                .and_then(|e| {
                    nv_ipc::send(
                        &mut e.stdin,
                        &Command::MeasureLoopback {
                            device: tap_device,
                            config: cfg,
                        },
                    )
                    .map_err(|err| format!("The audio engine stopped accepting commands: {err}"))
                })
            {
                st.engine_loopback = None;
                drop(st);
                if holds_playback_lease {
                    self.release_playback_lease();
                }
                return Err(msg);
            }
            return Ok((
                Response::StudioLoopback {
                    device: Some(device.to_owned()),
                    state: LoopbackState::Measuring,
                    result: None,
                    error: None,
                },
                lb_id,
            ));
        }

        let spec = FakeSpec::parse("signal=silence,channels=1").unwrap_or_default();
        let mut backend = match sink.as_deref() {
            Some("speaker" | "fake-speaker") => FakeBackend::with_outputs(
                spec,
                vec![FakeBackend::default_node(1)],
                vec![FakeBackend::speaker_output()],
            ),
            _ => FakeBackend::new(spec),
        };
        backend.loopback_sim = Some(LoopbackSimConfig::new(937));
        let cfg = LoopbackConfig {
            target,
            sink,
            headphones_confirmed,
            quantum,
            ..LoopbackConfig::default()
        };
        let lb = match EngineLoopback::start(&mut backend, &cfg) {
            Ok(lb) => lb,
            Err(e) => {
                drop(st);
                self.broadcast(&Event::LoopbackResult {
                    device: device.to_owned(),
                    state: LoopbackState::Failed,
                    result: None,
                    error: Some(e.0.clone()),
                });
                return Err(e.0);
            }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_w = Arc::clone(&cancel);
        let weak = self.me();
        let dev_owned = device.to_owned();
        let waiter = match std::thread::Builder::new()
            .name("nv-loopback-wait".into())
            .spawn(move || run_loopback_waiter(weak, lb_id, dev_owned, lb, cancel_w))
        {
            Ok(w) => w,
            Err(e) => {
                return Err(format!("Could not start loopback waiter thread: {e}"));
            }
        };

        st.loopback = Some(ActiveLoopback {
            id: lb_id,
            device: device.to_owned(),
            cancel,
            waiter: Some(waiter),
        });
        Ok((
            Response::StudioLoopback {
                device: Some(device.to_owned()),
                state: LoopbackState::Measuring,
                result: None,
                error: None,
            },
            lb_id,
        ))
    }

    /// Cancels an active L3 loopback latency measurement and joins its worker cleanly.
    pub(crate) fn cancel_loopback(&self) -> Response {
        let (lb, elb) = {
            let mut st = lock(&self.audio().state);
            let lb = st.loopback.take();
            if lb.is_some() {
                (lb, None)
            } else {
                let elb = st.engine_loopback.take();
                if elb.is_some() {
                    self.engine_command(&mut st, &Command::CancelLoopback);
                }
                (None, elb)
            }
        };
        if let Some(mut lb) = lb {
            lb.cancel.store(true, Ordering::Release);
            if let Some(w) = lb.waiter.take() {
                let _ = w.join();
            }
            {
                let mut st = lock(&self.audio().state);
                st.last_loopback = Some(LoopbackOutcome {
                    id: lb.id,
                    state: LoopbackState::Cancelled,
                    result: None,
                    error: None,
                });
                self.audio().loopback_cv.notify_all();
            }
            return Response::StudioLoopback {
                device: Some(lb.device),
                state: LoopbackState::Cancelled,
                result: None,
                error: None,
            };
        }
        if let Some(elb) = elb {
            {
                let mut st = lock(&self.audio().state);
                st.last_loopback = Some(LoopbackOutcome {
                    id: elb.id,
                    state: LoopbackState::Cancelled,
                    result: None,
                    error: None,
                });
                self.audio().loopback_cv.notify_all();
            }
            if elb.holds_playback_lease {
                self.release_playback_lease();
            }
            self.broadcast(&Event::LoopbackResult {
                device: elb.device.clone(),
                state: LoopbackState::Cancelled,
                result: None,
                error: None,
            });
            return Response::StudioLoopback {
                device: Some(elb.device),
                state: LoopbackState::Cancelled,
                result: None,
                error: None,
            };
        }
        Response::StudioLoopback {
            device: None,
            state: LoopbackState::Cancelled,
            result: None,
            error: None,
        }
    }

    /// Configures or toggles live monitoring on `device` through the running audio engine.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn monitor_set(
        &self,
        device: &str,
        enabled: bool,
        mode: MonitorMode,
        level_db: f32,
        headphones_confirmed: bool,
        sink: Option<String>,
        lower_delay: bool,
    ) -> Response {
        if let Err(message) = self.audio_target(device) {
            return Response::Error { message };
        }
        if !level_db.is_finite() {
            return Response::Error {
                message: "Monitor level_db must be a finite number.".to_owned(),
            };
        }

        let mut st = lock(&self.audio().state);
        if st.engine.is_none() {
            return Response::Error {
                message: format!(
                    "Cannot configure monitoring for {device}: no meter or recording stream is open."
                ),
            };
        }
        let mut seen_seq = st.monitor_seq;
        let cmd = Command::SetMonitor {
            device: device.to_owned(),
            enabled,
            mode: audio_monitor_mode(mode),
            level_db,
            headphones_confirmed,
            sink,
            lower_delay,
        };
        let send_res = st
            .engine
            .as_mut()
            .ok_or_else(|| "The audio engine is not running.".to_owned())
            .and_then(|e| {
                nv_ipc::send(&mut e.stdin, &cmd)
                    .map_err(|err| format!("The audio engine stopped accepting commands: {err}"))
            });
        if let Err(message) = send_res {
            return Response::Error { message };
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if st.monitor_seq != seen_seq {
                seen_seq = st.monitor_seq;
                if st.last_monitor_device.as_deref() == Some(device)
                    && let Some(status) = st
                        .status
                        .monitors
                        .iter()
                        .find(|m| m.device == device)
                        .cloned()
                {
                    return Response::MonitorStatus { status };
                }
            }
            if st.engine.is_none() {
                return Response::Error {
                    message: "The audio engine stopped while configuring monitoring.".to_owned(),
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Response::Error {
                    message: "Timed out waiting for monitor status from audio engine.".to_owned(),
                };
            }
            let (next_st, _) = self
                .audio()
                .monitor_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    /// Clears a tripped acoustic feedback guard on `device`, emits `Event::MonitorStatus`, and
    /// returns `Response::MonitorStatus`.
    pub(crate) fn monitor_reset_feedback(&self, device: &str) -> Response {
        if let Err(message) = self.audio_target(device) {
            return Response::Error { message };
        }
        let (event, status) = {
            let mut st = lock(&self.audio().state);
            if st.engine.is_none() || !st.device_in_use(device) {
                return Response::Error {
                    message: format!(
                        "Cannot reset monitoring feedback for {device}: device capture is not open."
                    ),
                };
            }
            let send_res = st
                .engine
                .as_mut()
                .ok_or_else(|| "The audio engine is not running.".to_owned())
                .and_then(|e| {
                    nv_ipc::send(
                        &mut e.stdin,
                        &Command::ResetMonitorFeedback {
                            device: device.to_owned(),
                        },
                    )
                    .map_err(|err| format!("The audio engine stopped accepting commands: {err}"))
                });
            if let Err(message) = send_res {
                return Response::Error { message };
            }
            let status = if let Some(existing) =
                st.status.monitors.iter_mut().find(|m| m.device == device)
            {
                existing.enabled = false;
                existing.feedback_tripped = false;
                existing.blocked_reason = None;
                existing.warnings = existing
                    .output
                    .as_ref()
                    .map(|o| o.warnings.clone())
                    .unwrap_or_default();
                existing.clone()
            } else {
                let s = MonitorStatus {
                    device: device.to_owned(),
                    enabled: false,
                    mode: MonitorMode::Direct,
                    level_db: nv_audio::DEFAULT_MONITOR_LEVEL_DB,
                    headphones_confirmed: false,
                    feedback_tripped: false,
                    latency_ms: None,
                    output: None,
                    warnings: Vec::new(),
                    blocked_reason: None,
                    requested_quantum: None,
                    actual_quantum: None,
                    realtime_priority: None,
                    lower_delay_available: None,
                };
                st.status.monitors.push(s.clone());
                s
            };
            st.monitor_seq += 1;
            st.last_monitor_device = Some(device.to_owned());
            self.audio().monitor_cv.notify_all();
            let ev = Event::MonitorStatus {
                status: Box::new(status.clone()),
            };
            (ev, status)
        };
        self.broadcast(&event);
        Response::MonitorStatus { status }
    }

    /// Starts edited-time or raw-time audition playback of `take` over `[from_frame, to_frame)` on `nv-audio`.
    pub(crate) fn studio_play(
        &self,
        take: &str,
        from_frame: Option<u64>,
        to_frame: Option<u64>,
        speed: Option<f32>,
        raw: bool,
    ) -> Response {
        let speed = match speed {
            Some(s) if !s.is_finite() => {
                return Response::Error {
                    message: "Playback speed must be a finite number.".to_owned(),
                };
            }
            Some(s) => s.clamp(-4.0, 4.0),
            None => 1.0,
        };
        if speed.abs() < 1e-4 {
            return self.studio_play_stop();
        }
        let from_raw = from_frame.unwrap_or(0);
        if let Some(to) = to_frame
            && to <= from_raw
        {
            return Response::Error {
                message: format!(
                    "Invalid playback range: to_frame ({to}) must be greater than from_frame ({from_raw})."
                ),
            };
        }
        let dir = match self.studio_resolve_take_for_playback(take) {
            Ok(d) => d,
            Err(message) => return Response::Error { message },
        };

        let (from_edited, to_edited) = if speed < 0.0 && to_frame.is_none() {
            (0, from_frame)
        } else {
            (from_raw, to_frame)
        };
        if speed < 0.0 && to_edited == Some(0) {
            let state = PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: Some(dir),
                frame: 0,
                total_frames: 0,
                rate: 0,
                range_from: None,
                range_to: None,
                raw,
                error: None,
                warnings: Vec::new(),
            };
            return Response::PlaybackState { state };
        }

        let (tracks, muted) = self.studio_playback_tracks_for_mixer(&dir);
        let cmd = Command::PlayEdited {
            dir: dir.clone(),
            tracks,
            from_edited,
            to_edited,
            level_db: 0.0,
            cut_fade_ms: nv_audio::DEFAULT_CUT_FADE_MS,
            headphones_confirmed: true,
            sink: None,
            speed,
            muted,
            raw,
        };
        self.dispatch_audition_command(&dir, cmd, false)
    }

    /// Plays a 40 ms crossfaded varispeed scrub slice at `frame` for `take`.
    pub(crate) fn studio_scrub(&self, take: &str, frame: u64, speed: f32) -> Response {
        if !speed.is_finite() {
            return Response::Error {
                message: "Scrub speed must be a finite number.".to_owned(),
            };
        }
        let speed = speed.clamp(-4.0, 4.0);
        let dir = match self.studio_resolve_take_for_playback(take) {
            Ok(d) => d,
            Err(message) => return Response::Error { message },
        };
        if speed.abs() < 1e-4 {
            let resp = self.studio_play_stop();
            return match resp {
                Response::PlaybackState { mut state } => {
                    state.dir = Some(dir);
                    state.frame = frame;
                    Response::PlaybackState { state }
                }
                other => other,
            };
        }
        let (tracks, muted) = self.studio_playback_tracks_for_mixer(&dir);
        let cmd = Command::ScrubEdited {
            dir: dir.clone(),
            tracks,
            frame_edited: frame,
            speed,
            level_db: 0.0,
            cut_fade_ms: nv_audio::DEFAULT_CUT_FADE_MS,
            headphones_confirmed: true,
            sink: None,
            muted,
        };
        self.dispatch_audition_command(&dir, cmd, true)
    }

    fn dispatch_audition_command(
        &self,
        dir: &std::path::Path,
        cmd: Command,
        is_scrub: bool,
    ) -> Response {
        let mut st = lock(&self.audio().state);
        if st.engine.is_none() {
            self.probe_pipewire();
        }
        let features = self.sentinel().audio();
        if !features.engine.is_enabled() {
            let why = features
                .engine
                .reason()
                .unwrap_or_else(|| "it is switched off".into());
            return Response::Error {
                message: format!(
                    "Playback cannot start: the audio engine is off ({why}). Use \"Try again\" \
                     (audio-retry) once the cause is fixed."
                ),
            };
        }
        let started = if st.engine.is_none() {
            if let Err(message) = self.spawn_engine(&mut st) {
                return Response::Error { message };
            }
            true
        } else {
            false
        };
        if !st.audition_lease {
            st.audition_lease = true;
            st.playback_leases += 1;
        }
        st.audition_starting = true;
        if started {
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }

        if (!is_scrub || !st.audition_is_scrub)
            && st
                .status
                .playback
                .as_ref()
                .is_some_and(|p| p.state != PlaybackStatus::Stopped)
        {
            let mut stop_seen = st.playback_seq;
            self.engine_command(&mut st, &Command::StopPlayback);
            let stop_deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if st.playback_seq != stop_seen {
                    stop_seen = st.playback_seq;
                    if st
                        .status
                        .playback
                        .as_ref()
                        .is_none_or(|p| p.state == PlaybackStatus::Stopped)
                    {
                        break;
                    }
                }
                if st.engine.is_none() || Instant::now() >= stop_deadline {
                    break;
                }
                let now = Instant::now();
                let (next_st, _) = self
                    .audio()
                    .playback_cv
                    .wait_timeout(st, stop_deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
            }
        }
        st.audition_is_scrub = is_scrub;

        let mut seen_seq = st.playback_seq;
        if let Err(message) = st
            .engine
            .as_mut()
            .ok_or_else(|| "The audio engine is not running.".to_owned())
            .and_then(|e| {
                nv_ipc::send(&mut e.stdin, &cmd)
                    .map_err(|err| format!("The audio engine stopped accepting commands: {err}"))
            })
        {
            st.audition_starting = false;
            st.audition_is_scrub = false;
            drop(st);
            self.release_audition_lease();
            return Response::Error { message };
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if st.playback_seq != seen_seq {
                seen_seq = st.playback_seq;
                if let Some(pb) = st.status.playback.as_deref()
                    && pb.dir.as_deref() == Some(dir)
                    && (pb.state == PlaybackStatus::Playing
                        || pb.state == PlaybackStatus::Stopped
                        || pb.error.is_some())
                {
                    let state = pb.clone();
                    st.audition_starting = false;
                    let should_release = state.state == PlaybackStatus::Stopped;
                    if should_release {
                        st.audition_is_scrub = false;
                    }
                    drop(st);
                    if should_release {
                        self.release_audition_lease();
                    }
                    return Response::PlaybackState { state };
                }
            }
            if st.engine.is_none() {
                st.audition_starting = false;
                st.audition_is_scrub = false;
                st.audition_lease = false;
                return Response::Error {
                    message: "The audio engine stopped while starting playback.".to_owned(),
                };
            }
            let now = Instant::now();
            if now >= deadline {
                st.audition_starting = false;
                st.audition_is_scrub = false;
                drop(st);
                self.release_audition_lease();
                return Response::Error {
                    message: "Timed out waiting for playback to start.".to_owned(),
                };
            }
            let (next_st, _) = self
                .audio()
                .playback_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    /// Stops active edited-time audition playback and releases any audition engine lease.
    pub(crate) fn studio_play_stop(&self) -> Response {
        let mut st = lock(&self.audio().state);
        if st.engine.is_some()
            && st
                .status
                .playback
                .as_ref()
                .is_some_and(|p| p.state != PlaybackStatus::Stopped)
        {
            let mut seen_seq = st.playback_seq;
            if let Some(e) = st.engine.as_mut() {
                let _ = nv_ipc::send(&mut e.stdin, &Command::StopPlayback);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if st.playback_seq != seen_seq {
                    seen_seq = st.playback_seq;
                    if let Some(pb) = st.status.playback.as_deref()
                        && pb.state == PlaybackStatus::Stopped
                    {
                        let state = pb.clone();
                        drop(st);
                        self.release_audition_lease();
                        return Response::PlaybackState { state };
                    }
                }
                if st.engine.is_none() {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next_st, _) = self
                    .audio()
                    .playback_cv
                    .wait_timeout(st, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
            }
        }

        let prev = st.status.playback.as_deref().cloned();
        let was_active = prev
            .as_ref()
            .is_some_and(|p| p.state != PlaybackStatus::Stopped);
        let state = match prev {
            Some(mut p) => {
                p.state = PlaybackStatus::Stopped;
                p
            }
            None => PlaybackState {
                state: PlaybackStatus::Stopped,
                dir: None,
                frame: 0,
                total_frames: 0,
                rate: 0,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            },
        };
        if was_active {
            let ev = self.apply_playback_state_report(&mut st, state.clone());
            drop(st);
            self.broadcast(&ev);
            self.release_audition_lease();
        } else {
            drop(st);
            self.release_audition_lease();
        }
        Response::PlaybackState { state }
    }

    fn release_audition_lease(&self) {
        let (running, status) = {
            let mut st = lock(&self.audio().state);
            st.audition_starting = false;
            st.audition_is_scrub = false;
            if !st.audition_lease {
                return;
            }
            st.audition_lease = false;
            if st.playback_leases == 0 {
                return;
            }
            st.playback_leases -= 1;
            if st.has_any_leases() {
                return;
            }
            self.take_engine_on_idle(&mut st)
        };
        if running.is_some() {
            self.stop_engine(running);
            self.broadcast(&Event::AudioChanged { status });
        }
    }

    fn release_audition_lease_async(&self) {
        let (running, status) = {
            let mut st = lock(&self.audio().state);
            if !st.audition_lease {
                return;
            }
            st.audition_lease = false;
            if st.playback_leases == 0 {
                return;
            }
            st.playback_leases -= 1;
            if st.has_any_leases() {
                return;
            }
            self.take_engine_on_idle(&mut st)
        };
        self.stop_engine_async(running, status);
    }

    /// Sends a command to the engine only if `device` is currently open in the engine.
    pub(crate) fn send_engine_command_if_open(&self, device: &str, cmd: &Command) {
        let mut st = lock(&self.audio().state);
        if st.device_in_use(device)
            && let Some(e) = st.engine.as_mut()
        {
            let _ = nv_ipc::send(&mut e.stdin, cmd);
        }
    }

    /// How many meter streams are open.
    pub fn meter_streams(&self) -> usize {
        lock(&self.audio().state).leases.len()
    }

    /// True while the engine process runs.
    pub fn engine_running(&self) -> bool {
        lock(&self.audio().state).engine.is_some()
    }

    /// Stops the engine and closes every meter stream (at shutdown).
    pub fn stop_audio(&self) {
        let (running, lb) = {
            let mut st = lock(&self.audio().state);
            st.recording_sources.clear();
            st.voice_mix.sources.clear();
            st.voice_mix.on = false; // only for this run: the saved switch is left as it is
            self.audio().voice_mix_on.store(false, Ordering::Release);
            st.playback_leases = 0;
            st.audition_lease = false;
            st.audition_starting = false;
            st.audition_is_scrub = false;
            st.engine_loopback = None;
            st.clear_telemetry();
            for lease in &mut st.leases {
                let _ = lease.stream.shutdown(std::net::Shutdown::Both);
                lease.dead = true;
            }
            self.audio().monitor_cv.notify_all();
            self.audio().playback_cv.notify_all();
            self.audio().loopback_cv.notify_all();
            (st.engine.take(), st.loopback.take())
        };
        if let Some(mut lb) = lb {
            lb.cancel.store(true, Ordering::Release);
            if let Some(w) = lb.waiter.take() {
                let _ = w.join();
            }
        }
        self.stop_engine(running);
    }

    /// Writes one command to the engine. A broken pipe means it is gone; its reader thread sees
    /// that and handles it.
    fn engine_command(&self, st: &mut State, cmd: &Command) {
        if let Some(e) = st.engine.as_mut() {
            let _ = nv_ipc::send(&mut e.stdin, cmd);
        }
    }

    /// Opens a device, and says at once how its channels belong together.
    fn open_in_engine(&self, st: &mut State, device: &str, target: nv_audio::proto::Target) {
        let device = device.to_owned();
        let channels = self.channel_use(&device);
        let open = Command::Open {
            device: device.clone(),
            target,
        };
        self.engine_command(st, &open);
        // Before the voice effect: it goes to every channel of a stereo microphone only when the
        // engine knows that they belong together.
        let set = Command::SetChannelUse {
            device: device.clone(),
            channels,
        };
        self.engine_command(st, &set);
        for cmd in self.voice_fx_engine_commands(&device, true) {
            self.engine_command(st, &cmd);
        }
    }

    /// Starts the engine process and the thread that reads its output.
    fn spawn_engine(&self, st: &mut State) -> Result<(), String> {
        let config = &self.audio().config;
        let Some(program) = config.program() else {
            return Err(format!(
                "The audio engine ({}) was not found next to norse-voiced or in \
                 /usr/libexec/norse-voice or /usr/lib/norse-voice. Reinstall Norse Voice.",
                nv_audio::ENGINE_BINARY
            ));
        };
        let mut child = std::process::Command::new(&program)
            .arg("--backend")
            .arg(config.backend_arg())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                format!(
                    "The audio engine {} could not be started: {e}. Reinstall Norse Voice.",
                    program.display()
                )
            })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("The audio engine could not be connected.".into());
        };
        st.generation += 1;
        let generation = st.generation;
        let child = Arc::new(Mutex::new(child));
        let stopping = Arc::new(AtomicBool::new(false));
        let reader = {
            let weak = self.me();
            let child = Arc::clone(&child);
            let stopping = Arc::clone(&stopping);
            std::thread::Builder::new()
                .name("nv-engine".into())
                .spawn(move || read_engine(&weak, generation, stdout, &child, &stopping))
        };
        let reader = match reader {
            Ok(r) => r,
            Err(e) => {
                drop(stdin);
                let mut c = lock(&child);
                let _ = c.kill();
                let _ = c.wait();
                return Err(format!("No thread to read the audio engine: {e}"));
            }
        };
        self.guard().note(
            "audio.engine-started",
            format!(
                "Started {} with the {} backend",
                program.display(),
                config.backend_arg()
            ),
        );
        st.engine = Some(Running {
            generation,
            stdin,
            child,
            stopping,
            reader: Some(reader),
            failed: None,
        });
        st.status.backend = Some(
            if config.fake.is_some() {
                "fake"
            } else {
                "pipewire"
            }
            .into(),
        );
        st.status.reason = None;
        Ok(())
    }

    /// Stops an engine taken out of the state: closes its input, waits [`STOP_WAIT`], then kills
    /// it, and waits for its reader thread. Call without the state lock.
    fn stop_engine(&self, running: Option<Running>) {
        let Some(running) = running else {
            return;
        };
        stop_engine_process(running, Some(self.guard()));
    }

    /// Updates `MonitorStatus::warnings` when a device's hardware `monitor.direct` state changes.
    pub(crate) fn refresh_monitor_dual_warning(&self, device: &str) {
        let hw_direct = self.hardware_direct_monitor(device);
        let event = {
            let mut st = lock(&self.audio().state);
            let Some(m) = st.status.monitors.iter_mut().find(|m| m.device == device) else {
                return;
            };
            if !sync_dual_monitor_warning(m, hw_direct) {
                return;
            }
            let updated = m.clone();
            st.monitor_seq += 1;
            st.last_monitor_device = Some(device.to_owned());
            self.audio().monitor_cv.notify_all();
            if updated.enabled && !updated.warnings.is_empty() {
                self.guard().warn(
                    "audio.monitor-warning",
                    format!(
                        "Monitoring on {}: {}",
                        updated.device,
                        updated.warnings.join("; ")
                    ),
                );
            }
            Event::MonitorStatus {
                status: Box::new(updated),
            }
        };
        self.broadcast(&event);
    }

    /// One report from the engine of `generation`.
    fn on_report(&self, generation: u64, report: Report) {
        // Read device state before locking `audio().state` to preserve lock ordering.
        let hw_direct = match &report {
            Report::MonitorStatus {
                device,
                enabled: true,
                ..
            } => self.hardware_direct_monitor(device),
            _ => None,
        };
        let mut st = lock(&self.audio().state);
        if st.engine.as_ref().map(|e| e.generation) != Some(generation) {
            return; // from an engine that is being stopped
        }
        let changed = match report {
            Report::Meter {
                device,
                t,
                points,
                reduction,
                mix_limiter_db,
                cpu_pct,
            } => {
                self.forward_meter(&mut st, device.clone(), t, points.clone());
                let capture_open = !st.recording_sources.is_empty() || !st.leases.is_empty();
                let recording_open = !st.recording_sources.is_empty();
                if capture_open {
                    st.latest_meters.insert(device.clone(), points);
                    if !reduction.is_empty() {
                        st.latest_reductions.insert(device.clone(), reduction);
                    }
                    st.latest_mix_limiter_db
                        .insert(device.clone(), mix_limiter_db);
                    if let Some(pct) = cpu_pct {
                        st.latest_cpu_pct.insert(device, pct);
                    }
                    let max_rms_db = st
                        .latest_meters
                        .values()
                        .flatten()
                        .map(|p| p.rms_db)
                        .fold(nv_ipc::METER_FLOOR_DB, f32::max);
                    let dt_ms = st
                        .last_vad_meter_at
                        .replace(Instant::now())
                        .map_or(33, |prev| (prev.elapsed().as_millis() as u64).clamp(1, 200));
                    let push_event = recording_open && self.subscriber_count() > 0;
                    let window = st.mixer_window_alive();
                    let telemetry = if push_event || window {
                        let now = Instant::now();
                        let due = st
                            .last_mixer_meters_at
                            .is_none_or(|prev| now.duration_since(prev) >= MIXER_METER_INTERVAL);
                        if due {
                            st.last_mixer_meters_at = Some(now);
                            Some(AudioTelemetry {
                                meters: st.latest_meters.clone(),
                                reductions: st.latest_reductions.clone(),
                                mix_limiter_db: st
                                    .latest_mix_limiter_db
                                    .values()
                                    .copied()
                                    .fold(0.0f32, f32::min),
                                cpu_pct: (!st.latest_cpu_pct.is_empty()).then(|| {
                                    st.latest_cpu_pct
                                        .values()
                                        .copied()
                                        .sum::<f32>()
                                        .clamp(0.0, 100.0)
                                }),
                                mix: st.fresh_mix(),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    drop(st);
                    self.on_studio_meter_vad(max_rms_db, dt_ms);
                    if let Some(telemetry) = telemetry {
                        let channels = self.build_studio_mixer_meters(&telemetry);
                        if window {
                            self.push_mixer_window(channels.clone());
                        }
                        if push_event {
                            self.broadcast(&Event::StudioMixerMeters { channels });
                        }
                    }
                    return;
                }
                false
            }
            Report::Ready {
                protocol,
                backend,
                version,
            } => {
                if protocol != proto::PROTOCOL {
                    let why = format!(
                        "the audio engine speaks protocol {protocol} and the service {}; \
                         install the same Norse Voice version for both",
                        proto::PROTOCOL
                    );
                    if let Some(e) = st.engine.as_mut() {
                        e.failed = Some(why);
                        // Its output ends with it; the reader thread handles the rest.
                        let _ = lock(&e.child).kill();
                    }
                }
                st.status.backend = Some(backend);
                if version.is_some() {
                    st.status.pipewire_version = version;
                }
                true
            }
            Report::Opened { device, node } => {
                if let Some(n) = st.status.nodes.iter_mut().find(|n| n.device == device) {
                    n.node = node;
                    n.error = None;
                }
                true
            }
            Report::Format {
                device,
                rate,
                channels,
            } => {
                st.status.rate = Some(rate);
                if let Some(n) = st.status.nodes.iter_mut().find(|n| n.device == device) {
                    n.rate = Some(rate);
                    n.channels = Some(channels);
                }
                true
            }
            Report::Closed { device, error } => match error {
                None => false,
                Some(why) => {
                    self.guard().warn(
                        "audio.meter-ended",
                        format!("The audio of {device} ended: {why}"),
                    );
                    if let Some(n) = st.status.nodes.iter_mut().find(|n| n.device == device) {
                        n.error = Some(why);
                    }
                    st.latest_meters.remove(&device);
                    if st.latest_meters.is_empty() {
                        st.last_vad_meter_at = None;
                    }
                    let status = self.audio_status_now(&st);
                    self.tell_audio(&st, &status);
                    // Those streams have nothing more to show: end them. Their client threads
                    // remove the leases, which stops the engine when they were the last.
                    for lease in st.leases.iter_mut().filter(|l| l.device == device) {
                        let _ = lease.stream.shutdown(std::net::Shutdown::Both);
                        lease.dead = true;
                    }
                    false
                }
            },
            Report::Failed { message } => {
                if let Some(e) = st.engine.as_mut() {
                    e.failed = Some(message);
                }
                false
            }
            Report::RecordingState { .. }
            | Report::RecordingProgress { .. }
            | Report::RecordingMarker { .. }
            | Report::RecordingSoundLost { .. }
            | Report::RecordingError { .. }
            | Report::RecordingPeaksGrew { .. } => {
                drop(st);
                self.on_studio_recording_report(report);
                return;
            }
            Report::MonitorStatus {
                device,
                enabled,
                mode,
                level_db,
                headphones_confirmed,
                feedback_tripped,
                latency_ms,
                output,
                warnings,
                blocked_reason,
                requested_quantum,
                actual_quantum,
                realtime_priority,
                lower_delay_available,
                ..
            } => {
                let mut ipc_status = MonitorStatus {
                    device,
                    enabled,
                    mode: ipc_monitor_mode(mode),
                    level_db,
                    headphones_confirmed,
                    feedback_tripped,
                    latency_ms,
                    output: output.map(ipc_output_info),
                    warnings,
                    blocked_reason,
                    requested_quantum: Some(requested_quantum),
                    actual_quantum,
                    realtime_priority: Some(realtime_priority),
                    lower_delay_available: Some(lower_delay_available),
                };
                sync_dual_monitor_warning(&mut ipc_status, hw_direct);
                let event = self.apply_monitor_status_report(&mut st, ipc_status);
                drop(st);
                self.broadcast(&event);
                return;
            }
            Report::PlaybackState {
                state,
                dir,
                frame,
                total_frames,
                rate,
                range_from,
                range_to,
                raw,
                error,
                warnings,
            } => {
                let ipc_state = PlaybackState {
                    state: ipc_playback_status(state),
                    dir,
                    frame,
                    total_frames,
                    rate,
                    range_from,
                    range_to,
                    raw,
                    error,
                    warnings,
                };
                let release_audition = ipc_state.state == PlaybackStatus::Stopped
                    && st.audition_lease
                    && !st.audition_starting;
                if release_audition {
                    st.audition_is_scrub = false;
                }
                let event = self.apply_playback_state_report(&mut st, ipc_state);
                drop(st);
                self.broadcast(&event);
                if release_audition {
                    self.release_audition_lease_async();
                }
                return;
            }
            Report::LoopbackResult { result, error } => {
                let elb = st.engine_loopback.take();
                let outcome_state = if result.is_some() {
                    LoopbackState::Completed
                } else {
                    LoopbackState::Failed
                };
                let ipc_res = result.map(ipc_loopback_result);
                if let Some(ref elb) = elb {
                    st.last_loopback = Some(LoopbackOutcome {
                        id: elb.id,
                        state: outcome_state,
                        result: ipc_res.clone(),
                        error: error.clone(),
                    });
                    self.audio().loopback_cv.notify_all();
                }
                drop(st);
                if let Some(elb) = elb {
                    let event = Event::LoopbackResult {
                        device: elb.device,
                        state: outcome_state,
                        result: ipc_res.map(Box::new),
                        error,
                    };
                    self.broadcast(&event);
                    if elb.holds_playback_lease {
                        self.release_playback_lease_async();
                    }
                }
                return;
            }
            Report::SoundboardState { bank_id, active } => {
                drop(st);
                self.on_engine_soundboard_state(bank_id, active);
                return;
            }
            Report::SoundboardPadEnded { bank_id, pad_id } => {
                drop(st);
                self.on_engine_soundboard_pad_ended(bank_id, pad_id);
                return;
            }
            Report::SoundboardError { pad_id, message } => {
                drop(st);
                self.on_engine_soundboard_error(pad_id, message);
                return;
            }
            Report::FollowAudio {
                device: _,
                samples_i16,
            } => {
                drop(st);
                self.on_follow_audio(&samples_i16);
                return;
            }
            Report::MixMeter {
                peak_db,
                rms_db,
                lufs_m,
                lufs_s,
                lufs_i,
                limiter_db,
            } => {
                if !st.recording_sources.is_empty() {
                    let reading = nv_audio::MixReading {
                        peak_db,
                        rms_db,
                        lufs_m,
                        lufs_s,
                        lufs_i,
                        limiter_db,
                    };
                    st.latest_mix = Some((Instant::now(), reading));
                }
                false
            }
            Report::StageFault {
                device,
                channel,
                stage,
                reason,
            } => {
                drop(st);
                self.on_engine_stage_fault(&device, channel, stage, &reason);
                return;
            }
            Report::VoiceFxFault {
                device,
                channel,
                reason,
                muted,
            } => {
                drop(st);
                self.on_engine_voice_fx_fault(&device, channel, &reason, muted);
                return;
            }
            Report::VoiceFxState {
                device,
                channel,
                latency_frames,
                monitor_latency_frames,
                rate,
            } => {
                drop(st);
                self.on_engine_voice_fx_state(
                    &device,
                    channel,
                    latency_frames,
                    monitor_latency_frames,
                    rate,
                );
                return;
            }
            Report::VoiceMix {
                on,
                node,
                devices,
                error,
                underruns,
                dropped,
            } => {
                st.voice_mix.engine = Some(voice_mix::EngineMix {
                    on,
                    node,
                    devices,
                    error,
                    underruns,
                    dropped,
                });
                let status = self.voice_mix_status_now(&st);
                drop(st);
                self.broadcast(&Event::VoiceMixChanged { status });
                return;
            }
        };
        if changed {
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        }
    }

    fn apply_monitor_status_report(&self, st: &mut State, status: MonitorStatus) -> Event {
        if status.feedback_tripped {
            let why = status
                .warnings
                .first()
                .map(String::as_str)
                .unwrap_or("acoustic feedback detected");
            self.guard().warn(
                "audio.monitor-feedback",
                format!("Monitoring stopped on {}: {why}", status.device),
            );
        } else if let Some(reason) = status.blocked_reason.as_deref() {
            self.guard().warn(
                "audio.monitor-blocked",
                format!("Monitoring blocked on {}: {reason}", status.device),
            );
        } else if status.enabled && !status.warnings.is_empty() {
            self.guard().warn(
                "audio.monitor-warning",
                format!(
                    "Monitoring on {}: {}",
                    status.device,
                    status.warnings.join("; ")
                ),
            );
        }
        if let Some(out) = status.output.as_ref() {
            st.status.output = Some(out.kind);
        }
        if let Some(existing) = st
            .status
            .monitors
            .iter_mut()
            .find(|m| m.device == status.device)
        {
            *existing = status.clone();
        } else {
            st.status.monitors.push(status.clone());
        }
        st.monitor_seq += 1;
        st.last_monitor_device = Some(status.device.clone());
        self.audio().monitor_cv.notify_all();
        Event::MonitorStatus {
            status: Box::new(status),
        }
    }

    fn apply_playback_state_report(&self, st: &mut State, state: PlaybackState) -> Event {
        if let Some(err) = state.error.as_deref() {
            self.guard()
                .warn("audio.playback-error", format!("Playback error: {err}"));
        } else if !state.warnings.is_empty() {
            self.guard()
                .note("audio.playback-warning", state.warnings.join("; "));
        }
        st.status.playback = Some(Box::new(state.clone()));
        st.playback_seq += 1;
        self.audio().playback_cv.notify_all();
        Event::PlaybackState {
            state: Box::new(state),
        }
    }

    /// Sends one meter reading to the streams of its device, each with the points it asked for.
    fn forward_meter(
        &self,
        st: &mut State,
        device: String,
        t: f64,
        points: Vec<nv_ipc::MeterPoint>,
    ) {
        let all = line(&Event::Meter {
            device: device.clone(),
            t,
            points: points.clone(),
        });
        for lease in st
            .leases
            .iter_mut()
            .filter(|l| l.device == device && !l.dead)
        {
            let text = if lease.points.is_empty() {
                all.clone()
            } else {
                line(&Event::Meter {
                    device: device.clone(),
                    t,
                    points: points
                        .iter()
                        .filter(|p| lease.points.contains(&p.id))
                        .cloned()
                        .collect(),
                })
            };
            // A stream that stops reading is ended, never waited for.
            if !text.is_some_and(|l| send_now(&lease.stream, &l)) {
                let _ = lease.stream.shutdown(std::net::Shutdown::Both);
                lease.dead = true;
            }
        }
    }

    /// The engine of `generation` ended without being asked to: a crash (or it could not run).
    fn on_engine_exit(&self, generation: u64, exit: String) {
        let mut st = lock(&self.audio().state);
        if st.engine.as_ref().map(|e| e.generation) != Some(generation) {
            return;
        }
        let had_recording = !st.recording_sources.is_empty();
        st.recording_sources.clear();
        if st.audition_lease {
            st.audition_lease = false;
            st.audition_starting = false;
            st.audition_is_scrub = false;
            st.playback_leases = st.playback_leases.saturating_sub(1);
        }
        let engine_lb = st.engine_loopback.take();
        if engine_lb
            .as_ref()
            .is_some_and(|elb| elb.holds_playback_lease)
        {
            st.playback_leases = st.playback_leases.saturating_sub(1);
        }
        st.clear_telemetry();
        let running = st.engine.take().expect("checked above");
        st.status.crashes += 1;
        st.status.rate = None;
        st.status.nodes.clear();
        st.status.monitors.clear();
        st.status.playback = None;
        let failed = running.failed.is_some();
        let why = running
            .failed
            .unwrap_or_else(|| format!("the audio engine stopped unexpectedly ({exit})"));
        if let Some(ref elb) = engine_lb {
            st.last_loopback = Some(LoopbackOutcome {
                id: elb.id,
                state: LoopbackState::Failed,
                result: None,
                error: Some(why.clone()),
            });
            self.audio().loopback_cv.notify_all();
        }
        self.audio().monitor_cv.notify_all();
        self.audio().playback_cv.notify_all();
        self.guard().warn("audio.engine-crashed", why.clone());
        let may_run = self.sentinel().engine_failed(&why);
        let live: Vec<String> = {
            let mut d: Vec<String> = st
                .leases
                .iter()
                .filter(|l| !l.dead)
                .map(|l| l.device.clone())
                .collect();
            d.sort();
            d.dedup();
            d
        };
        // The mix's devices are opened again below, with the source.
        st.voice_mix.sources.clear();
        st.voice_mix.engine = None;
        let mix_on = st.voice_mix.on;
        let restarted =
            may_run && !failed && (!live.is_empty() || st.playback_leases > 0 || mix_on) && {
                match self.spawn_engine(&mut st) {
                    Ok(()) => true,
                    Err(e) => {
                        self.guard().warn("audio.engine-restart", e);
                        false
                    }
                }
            };
        if restarted {
            st.status.reason = Some(format!("{why}; it was started again"));
            for device in live {
                let Ok(target) = self.audio_target(&device) else {
                    for lease in st.leases.iter_mut().filter(|l| l.device == device) {
                        let _ = lease.stream.shutdown(std::net::Shutdown::Both);
                        lease.dead = true;
                    }
                    continue;
                };
                st.status.nodes.push(AudioNode {
                    device: device.clone(),
                    node: None,
                    channels: None,
                    rate: None,
                    error: None,
                });
                self.open_in_engine(&mut st, &device, target);
            }
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
        } else {
            st.status.reason = Some(why.clone());
            if mix_on {
                st.voice_mix.error = Some(format!(
                    "Norse Voice Mix is not available: the audio engine stopped ({why})."
                ));
            }
            let status = self.audio_status_now(&st);
            self.tell_audio(&st, &status);
            for lease in &mut st.leases {
                let _ = lease.stream.shutdown(std::net::Shutdown::Both);
                lease.dead = true;
            }
        }
        // `running.reader` is this thread; it ends right after this returns.
        drop(running.stdin);
        let mix_status = self.voice_mix_status_now(&st);
        drop(st);
        if mix_on {
            if restarted {
                // Opens the devices again and publishes the source on the new engine.
                self.voice_mix_sync();
            } else {
                self.broadcast(&Event::VoiceMixChanged { status: mix_status });
            }
        }
        if let Some(elb) = engine_lb {
            self.broadcast(&Event::LoopbackResult {
                device: elb.device,
                state: LoopbackState::Failed,
                result: None,
                error: Some(why.clone()),
            });
        }
        if had_recording {
            self.on_studio_engine_exit(generation, &why);
        }
    }
}

fn audio_monitor_mode(mode: MonitorMode) -> nv_audio::MonitorMode {
    match mode {
        MonitorMode::Direct => nv_audio::MonitorMode::Direct,
        MonitorMode::ProcessedLowLatency => nv_audio::MonitorMode::ProcessedLowLatency,
    }
}

fn ipc_monitor_mode(mode: nv_audio::MonitorMode) -> nv_ipc::MonitorMode {
    match mode {
        nv_audio::MonitorMode::Direct => nv_ipc::MonitorMode::Direct,
        nv_audio::MonitorMode::ProcessedLowLatency => nv_ipc::MonitorMode::ProcessedLowLatency,
    }
}

fn ipc_bluetooth_profile(profile: nv_audio::BluetoothProfile) -> nv_ipc::BluetoothProfile {
    match profile {
        nv_audio::BluetoothProfile::A2dp => nv_ipc::BluetoothProfile::A2dp,
        nv_audio::BluetoothProfile::Hfp => nv_ipc::BluetoothProfile::Hfp,
        nv_audio::BluetoothProfile::Unknown => nv_ipc::BluetoothProfile::Unknown,
    }
}

fn ipc_output_info(info: nv_audio::OutputInfo) -> nv_ipc::OutputInfo {
    nv_ipc::OutputInfo {
        sink_name: info.sink_name,
        description: info.description,
        kind: info.kind,
        port_name: info.port_name,
        is_bluetooth: info.is_bluetooth,
        bluetooth_profile: info.bluetooth_profile.map(ipc_bluetooth_profile),
        is_default: info.is_default,
        latency_ms: info.latency_ms,
        warnings: info.warnings,
    }
}

fn ipc_playback_status(status: proto::PlaybackStatus) -> nv_ipc::PlaybackStatus {
    match status {
        proto::PlaybackStatus::Playing => nv_ipc::PlaybackStatus::Playing,
        proto::PlaybackStatus::Paused => nv_ipc::PlaybackStatus::Paused,
        proto::PlaybackStatus::Stopped => nv_ipc::PlaybackStatus::Stopped,
    }
}

fn ipc_loopback_result(res: EngineLoopbackResult) -> LoopbackResult {
    LoopbackResult {
        latency_samples: res.latency_samples,
        latency_ms: res.latency_ms,
        sample_rate: res.sample_rate,
        snr_db: res.snr_db,
        peak_snr_db: res.peak_snr_db,
        confidence: res.confidence,
        actual_quantum: res.actual_quantum,
        warnings: res.warnings,
    }
}

fn run_loopback_waiter(
    weak: Weak<Service>,
    id: u64,
    device: String,
    mut lb: EngineLoopback,
    cancel: Arc<AtomicBool>,
) {
    let outcome = loop {
        if cancel.load(Ordering::Acquire) {
            lb.cancel_and_join();
            break Err((LoopbackState::Cancelled, None));
        }
        if let Some(res) = lb.reap_if_finished() {
            break match res {
                Ok(r) => Ok(ipc_loopback_result(r)),
                Err(e) => Err((LoopbackState::Failed, Some(e.0))),
            };
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    let Some(svc) = weak.upgrade() else {
        return;
    };
    let (state, result, error) = match outcome {
        Ok(res) => (LoopbackState::Completed, Some(res), None),
        Err((state, error)) => (state, None, error),
    };
    {
        let mut st = lock(&svc.audio().state);
        if st.loopback.as_ref().is_some_and(|cur| cur.id == id)
            && let Some(mut cur) = st.loopback.take()
        {
            cur.waiter = None;
        }
        st.last_loopback = Some(LoopbackOutcome {
            id,
            state,
            result: result.clone(),
            error: error.clone(),
        });
        svc.audio().loopback_cv.notify_all();
    }
    let event = Event::LoopbackResult {
        device,
        state,
        result: result.map(Box::new),
        error,
    };
    svc.broadcast(&event);
}

fn stop_engine_process(mut running: Running, guard: Option<&norse_rustguard::Guard>) {
    running.stopping.store(true, Ordering::SeqCst);
    drop(running.stdin);
    let deadline = Instant::now() + STOP_WAIT;
    loop {
        let mut child = lock(&running.child);
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(g) = guard {
                    g.warn(
                        "audio.engine-killed",
                        format!(
                            "The audio engine did not stop within {} s and was killed",
                            STOP_WAIT.as_secs()
                        ),
                    );
                }
                break;
            }
            Ok(None) => {}
        }
        drop(child);
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(reader) = running.reader.take()
        && reader.thread().id() != std::thread::current().id()
    {
        let _ = reader.join();
    }
    if let Some(g) = guard {
        g.note(
            "audio.engine-stopped",
            "No meter is open: the audio engine stopped",
        );
    }
}

/// The engine's reader thread: hands each report to the service until the engine's output ends,
/// then reaps the process and, unless it was asked to stop, reports the crash.
fn read_engine(
    service: &Weak<Service>,
    generation: u64,
    stdout: ChildStdout,
    child: &Mutex<Child>,
    stopping: &AtomicBool,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        match nv_ipc::recv_limited::<Report>(&mut reader, proto::MAX_LINE) {
            Ok(Some(report)) => match service.upgrade() {
                Some(s) => s.on_report(generation, report),
                None => return,
            },
            Ok(None) => break,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                // A line we cannot read: the engine is broken. Stop it; that counts as a crash.
                eprintln!("norse-voiced: the audio engine wrote something unreadable: {e}");
                let _ = lock(child).kill();
                break;
            }
            Err(_) => break,
        }
    }
    if stopping.load(Ordering::SeqCst) {
        return; // `stop_engine` reaps it
    }
    let exit = match lock(child).wait() {
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    };
    if let Some(s) = service.upgrade() {
        s.on_engine_exit(generation, exit);
    }
}

fn read_capped(mut r: impl Read, max: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = r.by_ref().take(max as u64).read_to_end(&mut out);
    out
}

/// Runs `norse-voice-engine --probe` as a short-lived process and waits for it to exit.
fn probe_engine(config: &EngineConfig) -> Result<Probe, String> {
    let Some(program) = config.program() else {
        return Err(format!(
            "The audio engine ({}) was not found next to norse-voiced or in \
             /usr/libexec/norse-voice or /usr/lib/norse-voice. Reinstall Norse Voice.",
            nv_audio::ENGINE_BINARY
        ));
    };
    let mut child = std::process::Command::new(&program)
        .arg("--backend")
        .arg(config.backend_arg())
        .arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "The audio engine {} could not be started: {e}. Reinstall Norse Voice.",
                program.display()
            )
        })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (status, out_bytes, err_bytes) = std::thread::scope(|s| {
        let out_t = s.spawn(|| {
            stdout
                .map(|r| read_capped(r, nv_ipc::MAX_RESPONSE_LINE))
                .unwrap_or_default()
        });
        let err_t = s.spawn(|| {
            stderr
                .map(|r| read_capped(r, 16 * 1024))
                .unwrap_or_default()
        });
        let deadline = Instant::now() + PROBE_WAIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(Some(st)),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Ok(None);
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => break Err(e),
            }
        };
        let out_bytes = out_t.join().unwrap_or_default();
        let err_bytes = err_t.join().unwrap_or_default();
        (status, out_bytes, err_bytes)
    });
    match status {
        Ok(Some(st)) if st.success() => serde_json::from_slice::<Probe>(&out_bytes)
            .map_err(|e| format!("The audio engine returned unreadable source information: {e}")),
        Ok(Some(st)) => {
            if let Ok(Report::Failed { message }) = serde_json::from_slice::<Report>(&out_bytes) {
                return Err(message);
            }
            let err_text = String::from_utf8_lossy(&err_bytes).trim().to_owned();
            if err_text.is_empty() {
                Err(format!(
                    "The audio engine exited with {st} while listing audio sources."
                ))
            } else {
                Err(err_text)
            }
        }
        Ok(None) => Err(format!(
            "The audio engine did not finish listing audio sources within {} seconds.",
            PROBE_WAIT.as_secs()
        )),
        Err(e) => Err(format!("Could not wait for the audio engine: {e}")),
    }
}

/// Converts probed PipeWire nodes into IPC [`AudioSource`] entries, applying connected Norse Voice
/// USB devices strictly as an optional overlay.
fn sources_from_probe(probe: &Probe, usb_devices: &[(String, Target)]) -> Vec<AudioSource> {
    probe
        .nodes
        .iter()
        .map(|pnode| {
            let node = pnode.to_node();
            let device = usb_devices
                .iter()
                .find(|(_, target)| node.matches(target))
                .map(|(id, _)| id.clone());
            AudioSource {
                name: pnode.name.clone(),
                serial: pnode.serial,
                description: pnode.description.clone(),
                channels: pnode.channels,
                device,
            }
        })
        .collect()
}

/// Test hooks for other modules' tests: a stand-in engine (a short `sleep`, never a real one)
/// whose reports and exit go through the same paths as the real engine's.
#[cfg(test)]
impl Service {
    /// Installs a stand-in engine as the running one and returns its generation.
    pub(crate) fn test_install_stand_in_engine(&self) -> u64 {
        self.test_install_engine_script("sleep 30", std::path::Path::new(""))
    }

    /// Installs `sh -c script` (with `$0` set to `arg`) as the running engine.
    pub(crate) fn test_install_engine_script(&self, script: &str, arg: &std::path::Path) -> u64 {
        let mut st = lock(&self.audio().state);
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg(arg)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn stand-in engine");
        let stdin = child.stdin.take().expect("stand-in stdin");
        st.generation += 1;
        let generation = st.generation;
        if let Some(old) = st.engine.replace(Running {
            generation,
            stdin,
            child: Arc::new(Mutex::new(child)),
            stopping: Arc::new(AtomicBool::new(true)),
            reader: None,
            failed: None,
        }) {
            let _ = lock(&old.child).kill();
        }
        generation
    }

    /// Feeds `report` as if the engine of `generation` had sent it.
    pub(crate) fn test_engine_report(&self, generation: u64, report: Report) {
        self.on_report(generation, report);
    }

    /// Removes and kills the stand-in engine, if one runs.
    pub(crate) fn test_remove_stand_in_engine(&self) {
        let running = lock(&self.audio().state).engine.take();
        if let Some(r) = running {
            let mut child = lock(&r.child);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_guard::Sentinel;
    use nv_ipc::Request;

    fn service(engine: EngineConfig) -> Arc<Service> {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-audio-test").start_detached();
        Service::with_engine(Sentinel::new(guard), None, None, engine)
    }

    fn mix_meters(svc: &Service, seconds: Option<u32>) -> nv_ipc::MixerChannelMeters {
        let Response::StudioMixerMeters { channels } =
            svc.handle(Request::StudioMixerMeters { seconds })
        else {
            panic!("no meters");
        };
        channels.into_iter().find(|c| c.channel == "mix").unwrap()
    }

    /// F6: the mix entry is the engine's measurement when there is a fresh one (with lufs_i
    /// and the recorded mix's limiter), the estimate otherwise; `seconds` sums up a window that
    /// exists only once someone asked for it.
    #[test]
    fn the_mix_entry_is_measured_when_the_engine_measured_it_and_seconds_sums_up_a_window() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-mix-meter").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig::default(),
            crate::studio::StudioConfig {
                recordings_dir: Some(tmp.path().join("recordings")),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: crate::autopause::LogindTarget::Disabled,
            },
        );
        let dev = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        // Two channels, hard left and right in the real mix; the estimate cannot know that.
        let point = |id: &str, db: f32| nv_ipc::MeterPoint {
            id: id.into(),
            peak_db: db,
            rms_db: db - 3.0,
            clip: false,
            lufs_m: Some(db),
            lufs_s: Some(db),
            true_peak_db: None,
        };
        svc.inject_test_telemetry(
            &dev,
            vec![point("in.1", -20.0), point("in.2", -26.0)],
            Vec::new(),
            -0.5,
            3.0,
        );
        let est = mix_meters(&svc, None);
        assert_eq!(est.lufs_i, None, "no measurement: an estimate {est:?}");
        assert_eq!(
            est.reduction.mix_limiter_db, -0.5,
            "the limiter on what is heard"
        );
        // Nobody asked for a window: none is kept.
        assert_eq!(svc.mixer_window_len(), None);

        svc.inject_test_mix(nv_audio::MixReading {
            peak_db: -20.0,
            rms_db: -23.0,
            lufs_m: -22.0,
            lufs_s: -22.1,
            lufs_i: -22.2,
            limiter_db: -2.5,
        });
        let m = mix_meters(&svc, None);
        assert_eq!(m.lufs_i, Some(-22.2), "{m:?}");
        assert_eq!(
            m.lufs_m,
            Some(-22.0),
            "measured, not the loudest channel: {m:?}"
        );
        assert_ne!(m.lufs_m, est.lufs_m);
        assert_eq!(m.reduction.mix_limiter_db, -2.5, "the limiter on Mix.wav");
        assert_eq!(m.noise_floor_db, None);
        assert_eq!(m.voice_activity_pct, None);

        // The first call with seconds starts the window and answers with the latest values.
        let first = mix_meters(&svc, Some(5));
        assert_eq!(first.peak_db, -20.0);
        assert_eq!(svc.mixer_window_len(), Some(0));
        // Two earlier snapshots: a louder peak and a deeper limiter; an estimate is ignored.
        let snap = |peak: f32, lufs_i: Option<f32>, gr: f32| {
            let mut c = m.clone();
            c.peak_db = peak;
            c.lufs_i = lufs_i;
            c.reduction.mix_limiter_db = gr;
            vec![c]
        };
        svc.push_mixer_window(snap(-3.0, Some(-22.0), -6.0));
        svc.push_mixer_window(snap(0.0, None, -9.0));
        assert_eq!(svc.mixer_window_len(), Some(2));
        let avg = mix_meters(&svc, Some(5));
        assert_eq!(avg.peak_db, -3.0, "{avg:?}");
        assert_eq!(avg.reduction.mix_limiter_db, -6.0, "{avg:?}");
        assert_eq!(avg.lufs_i, Some(-22.2), "the latest integrated loudness");
    }

    #[test]
    fn averaging_uses_the_energy_mean_and_keeps_each_channel_apart() {
        let m = |ch: &str, rms: f32| nv_ipc::MixerChannelMeters {
            channel: ch.into(),
            peak_db: rms + 10.0,
            rms_db: rms,
            lufs_m: Some(rms),
            lufs_s: None,
            lufs_i: None,
            noise_floor_db: None,
            voice_activity_pct: None,
            reduction: nv_ipc::MixerGainReduction::default(),
        };
        let a = vec![m("a", -20.0), m("b", -40.0)];
        let out = average_meters(vec![m("a", -120.0), m("b", -40.0)], &[a.as_slice()]);
        // -20 and silence: half the energy of -20, so -23 dB.
        assert!((out[0].rms_db + 23.01).abs() < 0.05, "{out:?}");
        assert!((out[0].lufs_m.unwrap() + 23.01).abs() < 0.05, "{out:?}");
        assert_eq!(out[0].peak_db, -10.0);
        assert!((out[1].rms_db + 40.0).abs() < 0.01, "{out:?}");
        assert_eq!(out[1].lufs_s, None);
    }

    #[test]
    fn nothing_runs_without_a_meter_stream_and_simulated_devices_need_the_fake() {
        let svc = service(EngineConfig::default());
        let id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let err = svc
            .start_meters(&ours, &id, Vec::new())
            .unwrap_err()
            .unwrap();
        assert!(err.contains("simulated"), "{err}");
        let err = svc
            .start_meters(&ours, "nope", Vec::new())
            .unwrap_err()
            .unwrap();
        assert!(err.contains("No device called nope"), "{err}");
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("no status")
        };
        assert!(!status.running, "{status:?}");
        assert!(!svc.engine_running());
        assert_eq!(svc.meter_streams(), 0);
    }

    #[test]
    fn a_missing_engine_is_an_answer_and_leaves_nothing_behind() {
        let svc = service(EngineConfig {
            program: Some(PathBuf::from("/nonexistent/norse-voice-engine")),
            fake: Some(String::new()),
        });
        let id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let err = svc
            .start_meters(&ours, &id, Vec::new())
            .unwrap_err()
            .unwrap();
        assert!(err.contains("could not be started"), "{err}");
        assert!(!svc.engine_running());
        assert_eq!(svc.meter_streams(), 0);
        // Not a crash: the engine may still be started.
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("no status")
        };
        assert!(status.available && status.crashes == 0, "{status:?}");
    }

    #[test]
    fn source_ids_accept_pw_nodes_and_reject_empty_pw_prefix() {
        let svc = service(EngineConfig::default());
        assert_eq!(
            svc.audio_target("pw:alsa_input.pci-0000_00_1f.3.analog-stereo")
                .unwrap(),
            Target::Node {
                name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                serial: None,
            }
        );
        let err = svc.audio_target("pw:").unwrap_err();
        assert!(err.contains("missing the node name"), "{err}");

        let sim = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        assert_eq!(svc.audio_target(&sim).unwrap(), Target::Synthetic);

        let usb = svc.add_seen(nv_drivers::detect::Seen {
            port: "3-2".into(),
            vendor: 0x19f7,
            product: 0x004a,
            firmware: "1.1.9".into(),
            model: Some(&nv_drivers::models::PODMIC_USB),
        });
        assert_eq!(
            svc.audio_target(&usb).unwrap(),
            Target::Usb {
                vendor: 0x19f7,
                product: 0x004a,
                port: "3-2".into(),
            }
        );
    }

    #[test]
    fn audio_sources_overlay_marks_only_matching_connected_rode_devices() {
        use std::collections::BTreeMap;

        let probe = Probe {
            backend: "pipewire".into(),
            version: Some("1.0.0".into()),
            nodes: vec![
                proto::ProbeNode {
                    id: 1,
                    name: "alsa_input.usb-RODE_PodMic_USB-00.mono-fallback".into(),
                    serial: Some(41),
                    description: "PodMic USB".into(),
                    channels: Some(1),
                    props: BTreeMap::new(),
                    device_props: BTreeMap::from([
                        ("device.vendor.id".into(), "0x19f7".into()),
                        ("device.product.id".into(), "0x004a".into()),
                        (
                            "device.sysfs.path".into(),
                            "/devices/pci0000:00/usb3/3-2/3-2:1.0/sound/card1".into(),
                        ),
                    ]),
                },
                proto::ProbeNode {
                    id: 2,
                    name: "bluez_input.11_22_33_44_55_66.0".into(),
                    serial: Some(42),
                    description: "Bluetooth Headset".into(),
                    channels: Some(1),
                    props: BTreeMap::new(),
                    device_props: BTreeMap::new(),
                },
            ],
        };

        let none_connected = sources_from_probe(&probe, &[]);
        assert_eq!(none_connected.len(), 2);
        assert_eq!(none_connected[0].device, None);
        assert_eq!(none_connected[1].device, None);

        let with_podmic = sources_from_probe(
            &probe,
            &[(
                "usb-3-2".into(),
                Target::Usb {
                    vendor: 0x19f7,
                    product: 0x004a,
                    port: "3-2".into(),
                },
            )],
        );
        assert_eq!(with_podmic[0].device.as_deref(), Some("usb-3-2"));
        assert_eq!(with_podmic[0].serial, Some(41));
        assert_eq!(with_podmic[0].channels, Some(1));
        assert_eq!(with_podmic[1].device, None);
        assert_eq!(with_podmic[1].description, "Bluetooth Headset");
    }

    #[test]
    fn audio_sources_handles_missing_engine_without_tripping_breaker() {
        let svc = service(EngineConfig {
            program: Some(PathBuf::from("/nonexistent/norse-voice-engine")),
            fake: Some(String::new()),
        });
        let Response::Error { message } = svc.handle(Request::AudioSources) else {
            panic!("expected error");
        };
        assert!(message.contains("could not be started"), "{message}");
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("no status");
        };
        assert!(status.available && !status.running && status.crashes == 0);
    }

    #[test]
    fn audio_sources_is_refused_when_engine_breaker_is_tripped() {
        let svc = service(EngineConfig {
            program: Some(PathBuf::from("/nonexistent/norse-voice-engine")),
            fake: Some(String::new()),
        });
        svc.sentinel().pipewire(true, Source::App);
        for n in 1..=3 {
            svc.sentinel().engine_failed(&format!("crash {n}"));
        }
        let Response::Error { message } = svc.handle(Request::AudioSources) else {
            panic!("expected error when engine is switched off");
        };
        assert!(message.contains("audio-retry"), "{message}");
    }

    #[test]
    fn leases_and_audio_nodes_are_tracked_per_source_id() {
        let svc = service(EngineConfig {
            program: None,
            fake: Some(String::new()),
        });
        let usb = svc.add_seen(nv_drivers::detect::Seen {
            port: "3-2".into(),
            vendor: 0x19f7,
            product: 0x004a,
            firmware: "1.1.9".into(),
            model: Some(&nv_drivers::models::PODMIC_USB),
        });
        let (s1, _r1) = UnixStream::pair().unwrap();
        let (s2, _r2) = UnixStream::pair().unwrap();
        let (s3, _r3) = UnixStream::pair().unwrap();

        // Simulate two clients on the same pw: source and one on a device id without spawning
        // an external binary.
        {
            let mut st = lock(&svc.audio().state);
            st.leases.push(Lease {
                id: 1,
                device: "pw:laptop-mic".into(),
                points: Vec::new(),
                stream: s1,
                dead: false,
            });
            st.leases.push(Lease {
                id: 2,
                device: "pw:laptop-mic".into(),
                points: Vec::new(),
                stream: s2,
                dead: false,
            });
            st.leases.push(Lease {
                id: 3,
                device: usb.clone(),
                points: Vec::new(),
                stream: s3,
                dead: false,
            });
            st.status.nodes.push(AudioNode {
                device: "pw:laptop-mic".into(),
                node: Some("laptop-mic".into()),
                channels: Some(2),
                rate: Some(48_000),
                error: None,
            });
            st.status.nodes.push(AudioNode {
                device: usb.clone(),
                node: Some("podmic-usb".into()),
                channels: Some(1),
                rate: Some(48_000),
                error: None,
            });
        }
        assert_eq!(svc.meter_streams(), 3);

        // Closing one lease on pw:laptop-mic keeps its AudioNode alive for the second lease.
        svc.end_meters(1);
        assert_eq!(svc.meter_streams(), 2);
        assert_eq!(lock(&svc.audio().state).status.nodes.len(), 2);

        // Closing the second lease on pw:laptop-mic removes only its AudioNode.
        svc.end_meters(2);
        assert_eq!(svc.meter_streams(), 1);
        {
            let st = lock(&svc.audio().state);
            assert_eq!(st.status.nodes.len(), 1);
            assert_eq!(st.status.nodes[0].device, usb);
        }

        // Closing the last lease clears the remaining AudioNode.
        svc.end_meters(3);
        assert_eq!(svc.meter_streams(), 0);
        assert!(lock(&svc.audio().state).status.nodes.is_empty());
    }

    #[test]
    fn engine_crash_mid_recording_notifies_studio_and_trips_breaker_after_three() {
        let engine_bin = std::env::current_exe().ok().and_then(|exe| {
            exe.ancestors().skip(1).find_map(|dir| {
                [
                    dir.join(nv_audio::ENGINE_BINARY),
                    dir.join("debug").join(nv_audio::ENGINE_BINARY),
                ]
                .into_iter()
                .find(|p| p.is_file())
            })
        });
        let Some(engine_bin) = engine_bin else {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "norse-voice-engine binary missing"
            );
            eprintln!("SKIPPED: norse-voice-engine binary not found");
            return;
        };

        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let guard =
            norse_rustguard::GuardBuilder::new("nv-daemon-audio-crash-rec").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig {
                program: Some(engine_bin),
                // The fake engine aborts after this much audio, counted from when the capture
                // opens. 120 ms was shorter than the time a loaded machine (the whole test suite
                // in parallel) can take from opening the capture to acknowledging StartRecording,
                // so the engine sometimes died before the take started and StudioStart failed.
                // 1.5 s leaves room for that and still crashes mid-recording.
                fake: Some("crash=1500".into()),
            },
            crate::studio::StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: crate::autopause::LogindTarget::Disabled,
            },
        );
        let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        for crash_num in 1..=3u32 {
            let resp = svc.handle(Request::StudioStart {
                name: Some(format!("Crash {crash_num}")),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
                by: nv_ipc::StudioCaller::User,
                confirm_token: None,
            });
            let Response::StudioTransport { status } = resp else {
                panic!("expected StudioStart to succeed on attempt {crash_num}, got {resp:?}");
            };
            assert_eq!(status.state, nv_ipc::StudioTransportState::Recording);
            assert!(svc.engine_running());

            // Wait until both halves have seen the crash: the audio side (crash counted, engine
            // gone) and the studio side, which hears about it after the audio lock is released
            // (`on_studio_engine_exit`). Starting the next take before the studio side has run
            // would race with it.
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
                    panic!("expected AudioStatus");
                };
                let Response::StudioStatus { status: sst } = svc.handle(Request::StudioStatus)
                else {
                    panic!("expected StudioStatus");
                };
                if status.crashes >= crash_num
                    && !status.running
                    && sst.state == nv_ipc::StudioTransportState::Stopped
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "crash {crash_num} was not seen in time: {status:?} / {:?}",
                    sst.state
                );
                std::thread::sleep(Duration::from_millis(15));
            }
            let Response::AudioStatus { status: ast } = svc.handle(Request::AudioStatus) else {
                panic!("expected AudioStatus");
            };
            assert_eq!(ast.crashes, crash_num);
            assert!(!ast.running);
            assert!(lock(&svc.audio().state).recording_sources.is_empty());

            let Response::StudioStatus { status: sst } = svc.handle(Request::StudioStatus) else {
                panic!("expected StudioStatus");
            };
            assert_eq!(sst.state, nv_ipc::StudioTransportState::Stopped);
        }

        // After 3 crashes, RustGuard breaker has switched audio.engine and audio.meter off.
        let Response::AudioStatus { status: tripped } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(!tripped.available);
        assert!(!svc.sentinel().audio().engine.is_enabled());
        assert!(!svc.sentinel().audio().meter.is_enabled());
        assert!(svc.acquire_recording_lease(&[dev_id]).is_err());

        // audio-retry resets the breaker cleanly without starting the engine.
        let Response::AudioStatus { status: retried } = svc.handle(Request::AudioRetry) else {
            panic!("expected AudioStatus");
        };
        assert!(retried.available && !retried.running);
    }

    #[test]
    fn monitor_status_and_playback_state_reports_forward_events_update_audio_status_and_clear_on_stop()
     {
        let svc = service(EngineConfig::default());
        let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
        sub_cli
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let sub_id = svc.subscribe(&sub_srv).unwrap();
        let mut reader = BufReader::new(sub_cli);
        assert_eq!(
            nv_ipc::recv::<Response>(&mut reader).unwrap(),
            Some(Response::Subscribed)
        );

        let (lease_a, _ra) = UnixStream::pair().unwrap();
        let (lease_b, _rb) = UnixStream::pair().unwrap();
        {
            let mut st = lock(&svc.audio().state);
            st.leases.push(Lease {
                id: 10,
                device: "sim-podmic-usb".into(),
                points: Vec::new(),
                stream: lease_a,
                dead: false,
            });
            st.leases.push(Lease {
                id: 11,
                device: "pw:usb-mic".into(),
                points: Vec::new(),
                stream: lease_b,
                dead: false,
            });
        }

        // 1. MonitorStatus (Bluetooth headphones, active) -> forwarded & cached.
        let ev1 = {
            let mut st = lock(&svc.audio().state);
            svc.apply_monitor_status_report(
                &mut st,
                MonitorStatus {
                    device: "sim-podmic-usb".into(),
                    enabled: true,
                    mode: nv_ipc::MonitorMode::ProcessedLowLatency,
                    level_db: -18.0,
                    headphones_confirmed: true,
                    feedback_tripped: false,
                    latency_ms: Some(184.0),
                    output: Some(nv_ipc::OutputInfo {
                        sink_name: Some("bluez_output.11_22_33.a2dp-sink".into()),
                        description: Some("Headphones".into()),
                        kind: nv_ipc::OutputKind::Headphones,
                        port_name: None,
                        is_bluetooth: true,
                        bluetooth_profile: Some(nv_ipc::BluetoothProfile::A2dp),
                        is_default: true,
                        latency_ms: Some(180),
                        warnings: vec!["Bluetooth output (A2DP) adds latency".into()],
                    }),
                    warnings: vec!["Bluetooth output (A2DP) adds latency".into()],
                    blocked_reason: None,
                    requested_quantum: Some(256),
                    actual_quantum: Some(256),
                    realtime_priority: Some(true),
                    lower_delay_available: Some(true),
                },
            )
        };
        svc.broadcast(&ev1);

        // 2. MonitorStatus for same device (feedback tripped) -> updates existing entry in AudioStatus.
        let ev2 = {
            let mut st = lock(&svc.audio().state);
            svc.apply_monitor_status_report(
                &mut st,
                MonitorStatus {
                    device: "sim-podmic-usb".into(),
                    enabled: false,
                    mode: nv_ipc::MonitorMode::Direct,
                    level_db: -18.0,
                    headphones_confirmed: true,
                    feedback_tripped: true,
                    latency_ms: None,
                    output: None,
                    warnings: vec!["Listening stopped: feedback".into()],
                    blocked_reason: None,
                    requested_quantum: Some(256),
                    actual_quantum: Some(256),
                    realtime_priority: Some(true),
                    lower_delay_available: Some(true),
                },
            )
        };
        svc.broadcast(&ev2);

        // 3. MonitorStatus for second device (blocked on speakers) -> separate entry in AudioStatus.
        let ev3 = {
            let mut st = lock(&svc.audio().state);
            svc.apply_monitor_status_report(
                &mut st,
                MonitorStatus {
                    device: "pw:usb-mic".into(),
                    enabled: false,
                    mode: nv_ipc::MonitorMode::Direct,
                    level_db: -20.0,
                    headphones_confirmed: false,
                    feedback_tripped: false,
                    latency_ms: None,
                    output: Some(nv_ipc::OutputInfo {
                        sink_name: Some("alsa_output.pci.analog-stereo".into()),
                        description: Some("Built-in Speakers".into()),
                        kind: nv_ipc::OutputKind::Speaker,
                        port_name: None,
                        is_bluetooth: false,
                        bluetooth_profile: None,
                        is_default: true,
                        latency_ms: None,
                        warnings: vec!["Output appears to be speakers".into()],
                    }),
                    warnings: vec!["Output appears to be speakers".into()],
                    blocked_reason: Some("Confirm headphones first".into()),
                    requested_quantum: Some(256),
                    actual_quantum: None,
                    realtime_priority: Some(false),
                    lower_delay_available: Some(false),
                },
            )
        };
        svc.broadcast(&ev3);

        // 4. PlaybackState -> forwarded & cached.
        let ev4 = {
            let mut st = lock(&svc.audio().state);
            svc.apply_playback_state_report(
                &mut st,
                PlaybackState {
                    state: nv_ipc::PlaybackStatus::Playing,
                    dir: Some(PathBuf::from("take-1")),
                    frame: 12_000,
                    total_frames: 96_000,
                    rate: 48_000,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: None,
                    warnings: vec!["Bluetooth latency".into()],
                },
            )
        };
        svc.broadcast(&ev4);

        let ev5 = {
            let mut st = lock(&svc.audio().state);
            svc.apply_playback_state_report(
                &mut st,
                PlaybackState {
                    state: nv_ipc::PlaybackStatus::Stopped,
                    dir: Some(PathBuf::from("take-1")),
                    frame: 12_000,
                    total_frames: 96_000,
                    rate: 48_000,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: Some("Output sink disconnected".into()),
                    warnings: vec![],
                },
            )
        };
        svc.broadcast(&ev5);

        assert_eq!(nv_ipc::recv::<Event>(&mut reader).unwrap(), Some(ev1));
        assert_eq!(nv_ipc::recv::<Event>(&mut reader).unwrap(), Some(ev2));
        assert_eq!(nv_ipc::recv::<Event>(&mut reader).unwrap(), Some(ev3));
        assert_eq!(nv_ipc::recv::<Event>(&mut reader).unwrap(), Some(ev4));
        assert_eq!(nv_ipc::recv::<Event>(&mut reader).unwrap(), Some(ev5));

        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert_eq!(status.monitors.len(), 2);
        assert!(status.monitors[0].feedback_tripped);
        assert_eq!(status.monitors[1].device, "pw:usb-mic");
        assert_eq!(
            status.monitors[1].blocked_reason.as_deref(),
            Some("Confirm headphones first")
        );
        assert_eq!(status.output, Some(nv_ipc::OutputKind::Speaker));
        let pb = status.playback.as_ref().expect("playback cached");
        assert_eq!(pb.state, nv_ipc::PlaybackStatus::Stopped);
        assert_eq!(pb.error.as_deref(), Some("Output sink disconnected"));

        // Ending one device's lease retains only the other device's monitor status.
        svc.end_meters(10);
        let Response::AudioStatus { status: after_one } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert_eq!(after_one.monitors.len(), 1);
        assert_eq!(after_one.monitors[0].device, "pw:usb-mic");

        // Ending the last lease clears cached monitors and playback state.
        svc.end_meters(11);
        let Response::AudioStatus { status: after_all } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(after_all.monitors.is_empty());
        assert!(after_all.playback.is_none());

        svc.unsubscribe(sub_id);
    }

    #[test]
    fn engine_monitor_and_playback_reports_flow_end_to_end_via_fake_backend() {
        let engine_bin = std::env::current_exe().ok().and_then(|exe| {
            exe.ancestors().skip(1).find_map(|dir| {
                [
                    dir.join(nv_audio::ENGINE_BINARY),
                    dir.join("debug").join(nv_audio::ENGINE_BINARY),
                ]
                .into_iter()
                .find(|p| p.is_file())
            })
        });
        let Some(engine_bin) = engine_bin else {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "norse-voice-engine binary missing"
            );
            eprintln!("SKIPPED: norse-voice-engine binary not found");
            return;
        };

        let svc = service(EngineConfig {
            program: Some(engine_bin),
            fake: Some(String::new()),
        });
        let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
        sub_cli
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sub_id = svc.subscribe(&sub_srv).unwrap();
        let mut reader = BufReader::new(sub_cli);
        assert_eq!(
            nv_ipc::recv::<Response>(&mut reader).unwrap(),
            Some(Response::Subscribed)
        );

        let (meter_srv, _meter_cli) = UnixStream::pair().unwrap();
        let lease_id = svc
            .start_meters(&meter_srv, &dev_id, Vec::new())
            .expect("start meters");

        // Wait until the engine reports the device format (open & ready for commands).
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
                panic!("expected AudioStatus");
            };
            if status
                .nodes
                .iter()
                .any(|n| n.device == dev_id && n.rate.is_some())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // Enable live monitoring on fake output sink.
        svc.send_engine_command(&Command::SetMonitor {
            device: dev_id.clone(),
            enabled: true,
            mode: nv_audio::MonitorMode::Direct,
            level_db: -18.0,
            headphones_confirmed: true,
            lower_delay: false,
            sink: None,
        })
        .expect("send SetMonitor");

        // Trigger PlaybackState via PlayEdited on a missing directory (emits PlaybackState::Stopped with error).
        let missing_dir =
            std::env::temp_dir().join(format!("nv-daemon-missing-take-{}", std::process::id()));
        svc.send_engine_command(&Command::PlayEdited {
            dir: missing_dir,
            tracks: vec![],
            from_edited: 0,
            to_edited: None,
            level_db: 0.0,
            cut_fade_ms: 10.0,
            headphones_confirmed: true,
            sink: None,
            speed: 1.0,
            muted: false,
            raw: false,
        })
        .expect("send PlayEdited");

        let mut got_monitor = None;
        let mut got_playback = None;
        let ev_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < ev_deadline && (got_monitor.is_none() || got_playback.is_none()) {
            match nv_ipc::recv::<Event>(&mut reader) {
                Ok(Some(Event::MonitorStatus { status })) => got_monitor = Some(*status),
                Ok(Some(Event::PlaybackState { state })) => got_playback = Some(*state),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => panic!("failed reading subscriber event: {e}"),
            }
        }

        let mon = got_monitor.expect("expected Event::MonitorStatus from engine");
        assert_eq!(mon.device, dev_id);
        assert!(mon.enabled, "{mon:?}");
        assert_eq!(mon.mode, nv_ipc::MonitorMode::Direct);

        let pb = got_playback.expect("expected Event::PlaybackState from engine");
        assert_eq!(pb.state, nv_ipc::PlaybackStatus::Stopped);
        assert!(pb.error.is_some(), "{pb:?}");

        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert_eq!(status.monitors.len(), 1);
        assert_eq!(status.monitors[0].device, dev_id);
        assert!(status.playback.is_some());

        svc.end_meters(lease_id);
        assert!(!svc.engine_running());
        let Response::AudioStatus { status: stopped } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(stopped.monitors.is_empty());
        assert!(stopped.playback.is_none());

        svc.unsubscribe(sub_id);
    }

    #[test]
    fn a3_orders_monitor_playback_and_loop_measure_requests_against_mock_engine() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let rec_dir_path = rec_dir.clone();
        let log_path = tmp.path().join("engine.log");
        let mock_engine = tmp.path().join("mock-engine.sh");
        let script = format!(
            r#"#!/bin/sh
LOG="{}"
echo '{{"msg":"ready","protocol":1,"backend":"pipewire","version":"1.0.0"}}'
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$LOG"
    case "$line" in
        *'"op":"open"'*)
            dev=$(printf '%s\n' "$line" | sed -n 's/.*"device":"\([^"]*\)".*/\1/p')
            printf '{{"msg":"opened","device":"%s","node":"mock-node"}}\n' "$dev"
            printf '{{"msg":"format","device":"%s","rate":48000,"channels":1}}\n' "$dev"
            ;;
        *'"op":"set-monitor"'*)
            dev=$(printf '%s\n' "$line" | sed -n 's/.*"device":"\([^"]*\)".*/\1/p')
            printf '{{"msg":"monitor-status","device":"%s","enabled":true,"mode":"direct","level_db":-12.0,"headphones_confirmed":true,"feedback_tripped":true,"latency_ms":6.5,"warnings":["test warning"]}}\n' "$dev"
            ;;
        *'"op":"play-edited"'*)
            dir=$(printf '%s\n' "$line" | sed -n 's/.*"dir":"\([^"]*\)".*/\1/p')
            printf '{{"msg":"playback-state","state":"playing","dir":"%s","frame":120,"total_frames":4800,"rate":48000,"warnings":[]}}\n' "$dir"
            ;;
        *'"op":"scrub-edited"'*)
            dir=$(printf '%s\n' "$line" | sed -n 's/.*"dir":"\([^"]*\)".*/\1/p')
            frame=$(printf '%s\n' "$line" | sed -n 's/.*"frame_edited":\([0-9]*\).*/\1/p')
            printf '{{"msg":"playback-state","state":"playing","dir":"%s","frame":%s,"total_frames":4800,"rate":48000,"warnings":[]}}\n' "$dir" "${{frame:-0}}"
            ;;
        *'"op":"stop-playback"'*)
            printf '{{"msg":"playback-state","state":"stopped","frame":120,"total_frames":4800,"rate":48000,"warnings":[]}}\n'
            ;;
        *'"op":"measure-loopback"'*)
            if printf '%s' "$line" | grep -q '"headphones_confirmed":false'; then
                echo '{{"msg":"loopback-result","error":"Headphones confirmation is required before loopback measurement."}}'
            elif printf '%s' "$line" | grep -q 'fail-mic'; then
                echo '{{"msg":"loopback-result","error":"Mock loopback failed: signal too quiet."}}'
            else
                echo '{{"msg":"loopback-result","result":{{"latency_samples":600.0,"latency_ms":12.5,"sample_rate":48000,"snr_db":20.0,"peak_snr_db":31.5,"confidence":0.97,"actual_quantum":128,"warnings":["low delay active"]}}}}'
            fi
            ;;
    esac
done
"#,
            log_path.display()
        );
        std::fs::write(&mock_engine, script).unwrap();
        std::fs::set_permissions(&mock_engine, std::fs::Permissions::from_mode(0o755)).unwrap();

        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-a3-orders").start_detached();
        let sentinel = Sentinel::new(guard);
        sentinel.pipewire(true, norse_rustguard::Source::App);
        let svc = Service::with_studio(
            sentinel,
            None,
            None,
            EngineConfig {
                program: Some(mock_engine),
                fake: None,
            },
            crate::studio::StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: crate::autopause::LogindTarget::Disabled,
            },
        );

        svc.assume_pipewire();

        let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
        sub_cli
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sub_id = svc.subscribe(&sub_srv).unwrap();
        let mut sub_reader = BufReader::new(sub_cli);
        assert_eq!(
            nv_ipc::recv::<Response>(&mut sub_reader).unwrap(),
            Some(Response::Subscribed)
        );

        let wait_idle = || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if !svc.engine_running() && svc.playback_leases() == 0 {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            false
        };

        // 1. LoopMeasure requires headphones_confirmed = true, then returns Response::LoopMeasured.
        let err = svc.handle(Request::LoopMeasure {
            device: "pw:mock-mic".into(),
            sink: None,
            headphones_confirmed: false,
            lower_delay: true,
        });
        assert!(matches!(err, Response::Error { .. }), "{err:?}");

        let resp = svc.handle(Request::LoopMeasure {
            device: "pw:mock-mic".into(),
            sink: None,
            headphones_confirmed: true,
            lower_delay: true,
        });
        let Response::LoopMeasured {
            latency_ms,
            sample_rate,
            actual_quantum,
            confidence,
            peak_snr_db,
            warnings,
        } = resp
        else {
            panic!("expected LoopMeasured, got {resp:?}");
        };
        assert!((latency_ms - 12.5).abs() < 1e-6);
        assert_eq!(sample_rate, 48_000);
        assert_eq!(actual_quantum, Some(128));
        assert!((confidence - 0.97).abs() < 1e-6);
        assert!((peak_snr_db - 31.5).abs() < 1e-6);
        assert_eq!(warnings, vec!["low delay active"]);
        assert!(wait_idle());

        // 2. LoopMeasure failure returns descriptive Response::Error.
        let err = svc.handle(Request::LoopMeasure {
            device: "pw:fail-mic".into(),
            sink: None,
            headphones_confirmed: true,
            lower_delay: false,
        });
        assert!(
            matches!(err, Response::Error { ref message } if message.contains("signal too quiet")),
            "{err:?}"
        );
        assert!(wait_idle());

        // 3. MonitorSet + MonitorResetFeedback over an open meter stream.
        let mon_dev = "pw:mock-mic".to_owned();
        let (meter_srv, _meter_cli) = UnixStream::pair().unwrap();
        let lease_id = svc
            .start_meters(&meter_srv, &mon_dev, Vec::new())
            .expect("start meters");
        let open_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < open_deadline {
            if matches!(
                svc.handle(Request::AudioStatus),
                Response::AudioStatus { status }
                    if status.nodes.iter().any(|n| n.device == mon_dev && n.rate.is_some())
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        let Response::MonitorStatus { status: mon } = svc.handle(Request::MonitorSet {
            device: mon_dev.clone(),
            enabled: true,
            mode: nv_ipc::MonitorMode::Direct,
            level_db: -12.0,
            headphones_confirmed: true,
            sink: None,
            lower_delay: true,
        }) else {
            panic!("expected MonitorStatus");
        };
        assert_eq!(mon.device, mon_dev);
        assert!(mon.enabled);
        assert!(mon.feedback_tripped);

        let Response::MonitorStatus { status: reset_mon } =
            svc.handle(Request::MonitorResetFeedback { device: mon_dev })
        else {
            panic!("expected MonitorStatus after reset");
        };
        assert!(!reset_mon.enabled);
        assert!(!reset_mon.feedback_tripped);
        svc.end_meters(lease_id);
        assert!(wait_idle());

        // 4. StudioPlay + StudioPlayStop on a take directory.
        let take_id = "2026-12-13_10-00_Audition-Test";
        let take_dir = rec_dir_path.join(take_id);
        {
            use nv_record::Clock as _;
            let now = nv_record::ManualClock::new(nv_record::CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 10,
                minute: 0,
                second: 0,
            });
            let start_time = now.now();
            let mut tr = nv_record::Transport::new(now, nv_record::AutoPauseConfig::default());
            let opts = nv_record::TakeOptions::new(
                take_dir,
                "Audition Test",
                48_000,
                start_time,
                vec![nv_record::TrackSpec {
                    name: "PodMic".into(),
                    file_name: "01 PodMic.wav".into(),
                    sample_format: nv_record::SampleFormat::Float32,
                    channels: 1,
                }],
            );
            tr.start(nv_record::Caller::User, opts, 0.0).unwrap();
            tr.write(0, &vec![0.1f32; 4_800]).unwrap();
            tr.stop(nv_record::Caller::User).unwrap();
        }

        let bad_range = svc.handle(Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(100),
            to_frame: Some(50),
            speed: None,
            raw: false,
        });
        assert!(matches!(bad_range, Response::Error { .. }), "{bad_range:?}");

        let Response::PlaybackState { state: playing } = svc.handle(Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(0),
            to_frame: Some(2_400),
            speed: None,
            raw: false,
        }) else {
            panic!("expected Response::PlaybackState");
        };
        assert_eq!(playing.state, PlaybackStatus::Playing);

        let Response::PlaybackState { state: stopped } = svc.handle(Request::StudioPlayStop) else {
            panic!("expected Response::PlaybackState on stop");
        };
        assert_eq!(stopped.state, PlaybackStatus::Stopped);
        assert!(wait_idle());

        // Verify MonitorStatus and PlaybackState events arrived on subscriber socket.
        let mut saw_mon_ev = false;
        let mut saw_pb_ev = false;
        let _ = sub_reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(100)));
        while let Ok(Some(ev)) = nv_ipc::recv::<Event>(&mut sub_reader) {
            match ev {
                Event::MonitorStatus { .. } => saw_mon_ev = true,
                Event::PlaybackState { .. } => saw_pb_ev = true,
                _ => {}
            }
        }
        assert!(saw_mon_ev, "expected Event::MonitorStatus");
        assert!(saw_pb_ev, "expected Event::PlaybackState");

        let logged = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            logged.contains(r#""op":"reset-monitor-feedback""#),
            "{logged}"
        );
        assert!(logged.contains(r#""op":"play-edited""#), "{logged}");
        assert!(logged.contains(r#""op":"stop-playback""#), "{logged}");
        assert!(logged.contains(r#""quantum":128"#), "{logged}");

        // 5. StudioPlay with varispeed / reverse & StudioScrub.
        let Response::PlaybackState { state: rev_play } = svc.handle(Request::StudioPlay {
            take: take_id.into(),
            from_frame: Some(2_400),
            to_frame: None,
            speed: Some(-2.0),
            raw: false,
        }) else {
            panic!("expected Response::PlaybackState on reverse play");
        };
        assert_eq!(rev_play.state, PlaybackStatus::Playing);

        let Response::PlaybackState { state: scrubbed } = svc.handle(Request::StudioScrub {
            take: take_id.into(),
            frame: 1_200,
            speed: 1.5,
        }) else {
            panic!("expected Response::PlaybackState on scrub");
        };
        assert_eq!(scrubbed.state, PlaybackStatus::Playing);
        assert_eq!(scrubbed.frame, 1_200);
        let _ = svc.handle(Request::StudioPlayStop);
        assert!(wait_idle());

        svc.unsubscribe(sub_id);
        svc.stop_audio();

        let final_log = std::fs::read_to_string(&log_path).unwrap();
        assert!(final_log.contains(r#""speed":-2.0"#), "{final_log}");
        assert!(final_log.contains(r#""op":"scrub-edited""#), "{final_log}");
    }

    #[test]
    fn a5_audio_status_loop_measure_and_monitor_quantum_rt_fields_are_wired() {
        let svc = service(EngineConfig {
            program: None,
            fake: Some(String::new()),
        });
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(status.available);
        assert!(status.loop_measure);

        // When audio.engine fails its breaker, loop_measure turns false.
        for _ in 0..3 {
            let _ = svc.sentinel().engine_failed("simulated crash");
        }
        let Response::AudioStatus { status: disabled } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert!(!disabled.available);
        assert!(!disabled.loop_measure);

        // Reset engine breaker, then test Report::MonitorStatus wiring via on_report.
        let _ = svc.handle(Request::AudioRetry);
        {
            let mut st = lock(&svc.audio().state);
            let dummy_child = std::process::Command::new("sh")
                .arg("-c")
                .arg("sleep 1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut child = dummy_child;
            let stdin = child.stdin.take().unwrap();
            st.engine = Some(Running {
                generation: 1,
                stdin,
                child: Arc::new(Mutex::new(child)),
                stopping: Arc::new(AtomicBool::new(true)),
                reader: None,
                failed: None,
            });
        }
        svc.on_report(
            1,
            Report::MonitorStatus {
                device: "sim-podmic-usb".into(),
                enabled: true,
                mode: nv_audio::MonitorMode::ProcessedLowLatency,
                level_db: -18.0,
                headphones_confirmed: true,
                feedback_tripped: false,
                latency_ms: Some(5.3),
                output: None,
                warnings: vec![],
                blocked_reason: None,
                requested_quantum: 128,
                actual_quantum: Some(128),
                realtime_priority: true,
                lower_delay_available: true,
                latency_breakdown: None,
            },
        );
        let Response::AudioStatus { status: mon_st } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert_eq!(mon_st.monitors.len(), 1);
        assert_eq!(mon_st.monitors[0].requested_quantum, Some(128));
        assert_eq!(mon_st.monitors[0].actual_quantum, Some(128));
        assert_eq!(mon_st.monitors[0].realtime_priority, Some(true));
        assert_eq!(mon_st.monitors[0].lower_delay_available, Some(true));

        let running = lock(&svc.audio().state).engine.take();
        if let Some(r) = running {
            let _ = lock(&r.child).kill();
            let _ = lock(&r.child).wait();
        }
        svc.stop_audio();
    }

    #[test]
    fn a15_dual_monitor_warning_tracks_hardware_direct_monitor_and_clears_on_off() {
        let svc = service(EngineConfig {
            program: None,
            fake: Some(String::new()),
        });
        let podmic_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let wm_id = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
        sub_cli
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let sub_id = svc.subscribe(&sub_srv).unwrap();
        let mut reader = BufReader::new(sub_cli);
        assert_eq!(
            nv_ipc::recv::<Response>(&mut reader).unwrap(),
            Some(Response::Subscribed)
        );

        {
            let mut st = lock(&svc.audio().state);
            let mut child = std::process::Command::new("sh")
                .arg("-c")
                .arg("sleep 2")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            st.engine = Some(Running {
                generation: 1,
                stdin,
                child: Arc::new(Mutex::new(child)),
                stopping: Arc::new(AtomicBool::new(true)),
                reader: None,
                failed: None,
            });
        }

        let mon_report = |dev: &str, enabled: bool| Report::MonitorStatus {
            device: dev.to_owned(),
            enabled,
            mode: nv_audio::MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: true,
            feedback_tripped: false,
            latency_ms: enabled.then_some(5.3),
            output: None,
            warnings: vec![],
            blocked_reason: None,
            requested_quantum: 256,
            actual_quantum: Some(256),
            realtime_priority: true,
            lower_delay_available: true,
            latency_breakdown: None,
        };

        // 1. Simulated PodMic USB starts with monitor.direct = true -> warning attached.
        svc.on_report(1, mon_report(&podmic_id, true));
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        assert_eq!(status.monitors[0].warnings, vec![DUAL_MONITOR_WARNING]);

        // 2. Wireless Micro has no DirectMonitor capability -> no dual-monitor warning.
        svc.on_report(1, mon_report(&wm_id, true));
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        let wm_mon = status.monitors.iter().find(|m| m.device == wm_id).unwrap();
        assert!(wm_mon.warnings.is_empty(), "{wm_mon:?}");

        // 3. Turning off monitor.direct on PodMic USB clears the warning and emits Event::MonitorStatus.
        let resp = svc.handle(Request::Set {
            device: podmic_id.clone(),
            param: "monitor.direct".into(),
            value: nv_core::Value::Bool(false),
        });
        assert!(matches!(
            resp,
            Response::Set {
                value: nv_core::Value::Bool(false)
            }
        ));
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        let pod_mon = status
            .monitors
            .iter()
            .find(|m| m.device == podmic_id)
            .unwrap();
        assert!(pod_mon.warnings.is_empty(), "{pod_mon:?}");

        // 4. Turning monitor.direct back on restores the warning; disabling software monitoring clears it.
        let _ = svc.handle(Request::Set {
            device: podmic_id.clone(),
            param: "monitor.direct".into(),
            value: nv_core::Value::Bool(true),
        });
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        let pod_mon = status
            .monitors
            .iter()
            .find(|m| m.device == podmic_id)
            .unwrap();
        assert_eq!(pod_mon.warnings, vec![DUAL_MONITOR_WARNING]);

        svc.on_report(1, mon_report(&podmic_id, false));
        let Response::AudioStatus { status } = svc.handle(Request::AudioStatus) else {
            panic!("expected AudioStatus");
        };
        let pod_mon = status
            .monitors
            .iter()
            .find(|m| m.device == podmic_id)
            .unwrap();
        assert!(!pod_mon.enabled);
        assert!(pod_mon.warnings.is_empty(), "{pod_mon:?}");

        let mut saw_cleared_ev = false;
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(100)));
        while let Ok(Some(ev)) = nv_ipc::recv::<Event>(&mut reader) {
            if let Event::MonitorStatus { status } = ev
                && status.device == podmic_id
                && status.enabled
                && status.warnings.is_empty()
            {
                saw_cleared_ev = true;
            }
        }
        assert!(
            saw_cleared_ev,
            "expected MonitorStatus event clearing warning"
        );

        let running = lock(&svc.audio().state).engine.take();
        if let Some(r) = running {
            let _ = lock(&r.child).kill();
            let _ = lock(&r.child).wait();
        }
        svc.unsubscribe(sub_id);
        svc.stop_audio();
    }
}
