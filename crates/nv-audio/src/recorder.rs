//! Engine recording driver backed by `nv_record::transport::Transport`, `PeakWriter`,
//! `nv_record::disk`, and lock-free `rtrb` audio taps.
//!
//! # Real-time safety
//!
//! [`RecorderTap::push_raw`] and [`RecorderTap::push_processed`] are called from the audio
//! thread and perform **zero heap allocations, zero locks, and zero I/O**: they only check atomic
//! flags, copy whole frames into pre-allocated `rtrb` ringbuffers, and unpark the dedicated
//! writer thread.
//!
//! # When the disk cannot keep up
//!
//! The rings hold [`RECORDING_RING_FRAMES`]. Sound that does not fit is lost, but its length is
//! not: a [`Gap`] tells the writer how much is missing and where, and it writes that much silence.
//! Every track keeps its place in time and against the others. The hole gets a marker in
//! `take.toml` and a [`Report::RecordingSoundLost`].
//!
//! # Zero cost at idle
//!
//! No writer thread exists when recording is stopped. [`EngineRecorder::start`] (or
//! [`EngineRecorder::continue_take`]) spawns the `nv-record` thread, and stopping or a disk-full
//! auto-stop finishes all WAV/peak/journal files and joins the thread cleanly.

use crate::backend::AudioError;
use crate::mix_bus::{MixBus, new_panners};
use crate::mix_meter::{MixMeter, MixReading};
use crate::proto::{
    ChannelUse, RecordingAutoPause, RecordingDiskStatus, RecordingTrackSpec,
    RecordingTransportState, Report, TrackKind,
};
use crate::soundboard::{RecordingSoundboard, SOUNDBOARD_CHUNK_FRAMES, SoundboardControl};
use nv_dsp::{GainPan, LimiterParams};
use nv_record::disk::{self, DiskStatus};
use nv_record::peaks::{PeakWriter, Pyramid, peaks_path};
use nv_record::{
    AutoPauseConfig, AutoPauseEvent, AutoPauseNote, Caller, Clock, ContinueOptions,
    DEFAULT_RF64_LIMIT, Format as WavFormat, Journal, LocalClock, Marker, MarkerKind, PreRoll,
    ResumeOptions, Resumed, Stopped, TakeOptions, TrackSpec, Transport, TransportState,
};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

/// Header flush interval while recording (research 04 §5.3).
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// `fdatasync` and disk-space check interval while recording (D17.13).
pub const SYNC_INTERVAL: Duration = Duration::from_secs(2);

/// Lock-free recording ringbuffer capacity in frames per device (10 seconds at 48 kHz, 3.8 MB for
/// each stereo ring): a disk that is busy with something else can keep `fdatasync` waiting for
/// several seconds.
pub const RECORDING_RING_FRAMES: usize = crate::SAMPLE_RATE as usize * 10;

/// Holes a ring can tell the writer about before it reads them. One more waits until there is room.
const GAP_RING: usize = 64;

/// Readings of the recorded mix per second of audio (the service's mixer meters run at 10 Hz).
const MIX_READINGS_PER_SEC: u32 = 10;

/// Maximum frames popped per writer-thread pass.
const WRITER_CHUNK_FRAMES: usize = 4096;

/// Free-space query callback (defaults to [`nv_record::disk::free_space`]; injectable for tests).
pub type FreeSpaceProvider = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// Result of [`EngineRecorder::continue_take_with_preroll`]: device taps plus optional tail
/// pre-roll window.
pub type ContinuedTaps = (Vec<(String, RecorderTap)>, Option<PreRoll>);

/// Configuration for [`Recorder`] and [`EngineRecorder`].
#[derive(Clone)]
pub struct RecorderConfig {
    /// How often WAV and peak headers are flushed while recording.
    pub flush_interval: Duration,
    /// How often `fdatasync` and disk-space checks run while recording (D17.13: 2 s).
    pub sync_interval: Duration,
    /// Automatic pause configuration.
    pub auto_pause: AutoPauseConfig,
    /// Filesystem free-space query function.
    pub free_space: FreeSpaceProvider,
    /// The fader of the whole mix, in dB.
    pub mix_fader: Arc<Control>,
    /// The switch and ceiling of the limiter on the mix bus (`Mix.wav`).
    pub mix_limiter: Arc<MixLimiterControl>,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            flush_interval: FLUSH_INTERVAL,
            sync_interval: SYNC_INTERVAL,
            auto_pause: AutoPauseConfig::default(),
            free_space: Arc::new(disk::free_space),
            mix_fader: Arc::default(),
            mix_limiter: Arc::default(),
        }
    }
}

/// Format metadata for an open capture device contributing audio to a recording.
#[derive(Clone, Debug)]
pub struct DeviceAudioInput {
    /// Device id (matching [`RecordingTrackSpec::device`]).
    pub device: String,
    /// Sample rate in Hz (must match `crate::SAMPLE_RATE`).
    pub rate: u32,
    /// Number of interleaved channels produced by this capture.
    pub channels: u16,
    /// Where its channels go in the mix. Can change during a take.
    pub mix: Arc<DeviceMix>,
}

/// A number the engine's control thread sets and the writer thread reads (0 from the start).
#[derive(Debug, Default)]
pub struct Control(AtomicU32);

impl Control {
    pub fn new(value: f32) -> Self {
        Self(AtomicU32::new(value.to_bits()))
    }

    pub fn set(&self, value: f32) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// The ceiling the mix limiter gets when it is switched off: far above any sample, so it never
/// acts, but its look-ahead delay stays and `Mix.wav` keeps its place against the other tracks.
const MIX_LIMITER_OFF_CEILING_DB: f32 = 120.0;

/// The mix limiter's switch and parameters, set by the engine's control thread and read by the
/// writer thread before every block (D17.6; on at -1 dB from the start).
#[derive(Debug)]
pub struct MixLimiterControl {
    enabled: AtomicBool,
    ceiling_db: Control,
    release_ms: Control,
}

impl Default for MixLimiterControl {
    fn default() -> Self {
        let params = LimiterParams::default();
        Self {
            enabled: AtomicBool::new(true),
            ceiling_db: Control::new(params.ceiling_db),
            release_ms: Control::new(params.release_ms),
        }
    }
}

impl MixLimiterControl {
    pub fn set(&self, enabled: bool, params: LimiterParams) {
        self.ceiling_db.set(params.ceiling_db);
        self.release_ms.set(params.release_ms);
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether it is on, and its parameters.
    pub fn get(&self) -> (bool, LimiterParams) {
        (
            self.enabled.load(Ordering::Relaxed),
            LimiterParams {
                ceiling_db: self.ceiling_db.get(),
                release_ms: self.release_ms.get(),
            },
        )
    }

    /// The parameters the limiter runs with: when it is off, a ceiling it never reaches.
    pub fn effective(&self) -> LimiterParams {
        let (enabled, mut params) = self.get();
        if !enabled {
            params.ceiling_db = MIX_LIMITER_OFF_CEILING_DB;
        }
        params
    }
}

/// The most channels of one device that can have a strip of their own.
const MAX_STRIPS: usize = 8;

/// The mixer strips of one device, as the mix needs them.
#[derive(Debug, Default)]
pub struct DeviceMix {
    channel_use: AtomicU8,
    /// Gain in dB and pan of each strip. Minus infinity is muted.
    strips: [(Control, Control); MAX_STRIPS],
}

impl DeviceMix {
    pub fn set_channel_use(&self, channels: ChannelUse) {
        self.channel_use.store(channels as u8, Ordering::Relaxed);
    }

    pub fn set_strip(&self, channel: u16, gain_db: f32, pan: f32, mute: bool) {
        if let Some((gain, at)) = self.strips.get(usize::from(channel)) {
            gain.set(if mute { f32::NEG_INFINITY } else { gain_db });
            at.set(pan);
        }
    }

    /// Gain in dB and pan of channel `ch` of `n`. `first` is the first channel that has not
    /// dropped out.
    pub(crate) fn place(&self, ch: usize, n: usize, first: usize) -> (f32, f32) {
        let strip = |i: usize| {
            let strip = self.strips.get(i);
            strip.map_or((0.0, 0.0), |(gain, pan)| (gain.get(), pan.get()))
        };
        let used = self.channel_use.load(Ordering::Relaxed);
        if used == ChannelUse::OneVoice as u8 {
            let (gain, pan) = strip(0);
            (if ch == first { gain } else { f32::NEG_INFINITY }, pan)
        } else if used == ChannelUse::Linked as u8 {
            let (gain, pan) = strip(0);
            (gain - 20.0 * (n.max(1) as f32).log10(), pan)
        } else {
            strip(ch)
        }
    }
}

/// Snapshot of the recorder's current transport state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingSnapshot {
    pub state: TransportState,
    pub dir: Option<PathBuf>,
    pub frames: u64,
    pub rate: u32,
    pub auto_pause: Option<AutoPauseNote>,
}

impl RecordingSnapshot {
    /// Converts this snapshot into [`Report::RecordingState`].
    pub fn to_report(&self) -> Report {
        Report::RecordingState {
            state: self.state.into(),
            dir: self.dir.clone(),
            frames: self.frames,
            rate: self.rate,
            auto_pause: self.auto_pause.clone().map(Into::into),
        }
    }
}

/// Outcome of [`Recorder::tick_maintenance`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceOutcome {
    pub flushed: bool,
    pub synced: bool,
    pub disk_free_bytes: Option<u64>,
    pub disk_status: Option<DiskStatus>,
    pub auto_stopped: Option<Stopped>,
}

/// Outcome of [`Recorder::transmitter_dropout`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxDropoutOutcome {
    pub marker: Marker,
    pub auto_paused: Option<AutoPauseNote>,
}

/// One resolved track validated against the active capture devices.
struct TrackRuntime {
    spec: RecordingTrackSpec,
    device_idx: Option<usize>,
    peaks: PeakWriter,
    dropped: bool,
    mix_panners: Vec<Vec<GainPan>>,
    /// The bus of a Mix track (shared with the live Norse Voice Mix, D17.54).
    mix_bus: Option<MixBus>,
    /// The meter on what this Mix track writes (only on the take's main Mix track).
    mix_meter: Option<MixMeter>,
}

fn err(msg: impl Into<String>) -> AudioError {
    AudioError(msg.into())
}

fn map_record_err(e: nv_record::Error) -> AudioError {
    AudioError(e.to_string())
}

/// Finds the nearest existing directory at or above `path` so `statvfs` works before `Take::create`
/// creates a new take folder.
fn existing_ancestor(path: &Path) -> &Path {
    let mut cur = path;
    while !cur.exists() {
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => return Path::new("."),
        }
    }
    cur
}

struct ValidatedTracks {
    specs: Vec<TrackSpec>,
    device_indices: Vec<Option<usize>>,
    formats: Vec<WavFormat>,
}

fn validate_and_build_specs(
    tracks: &[RecordingTrackSpec],
    devices: &[DeviceAudioInput],
    rate: u32,
) -> Result<ValidatedTracks, AudioError> {
    if tracks.is_empty() {
        return Err(err("a take needs at least one track"));
    }
    if devices.is_empty() {
        return Err(err("no open audio device is available for recording"));
    }
    for d in devices {
        if d.rate != rate || d.channels == 0 {
            return Err(err(format!(
                "device {:?} has incompatible format ({} Hz, {} ch; expected {} Hz)",
                d.device, d.rate, d.channels, rate
            )));
        }
    }

    let mut nv_specs = Vec::with_capacity(tracks.len());
    let mut dev_indices = Vec::with_capacity(tracks.len());
    let mut wav_formats = Vec::with_capacity(tracks.len());

    for t in tracks {
        let fmt = t.effective_sample_format();
        let dev_idx = match &t.kind {
            TrackKind::Raw { channels } | TrackKind::Processed { channels } => {
                if channels.is_empty() {
                    return Err(err(format!("track {:?} has no channels selected", t.name)));
                }
                let idx = devices
                    .iter()
                    .position(|d| d.device == t.device)
                    .ok_or_else(|| err(format!("device {:?} is not open", t.device)))?;
                let dev_ch = devices[idx].channels;
                for &ch in channels {
                    if ch >= dev_ch {
                        return Err(err(format!(
                            "track {:?} requested channel {} on device {:?} which has {} channel(s)",
                            t.name, ch, t.device, dev_ch
                        )));
                    }
                }
                Some(idx)
            }
            TrackKind::Mix | TrackKind::Soundboard => {
                if t.device.is_empty() || matches!(t.kind, TrackKind::Soundboard) {
                    None
                } else {
                    let idx = devices
                        .iter()
                        .position(|d| d.device == t.device)
                        .ok_or_else(|| err(format!("device {:?} is not open", t.device)))?;
                    Some(idx)
                }
            }
        };
        let ch = t.channel_count();
        nv_specs.push(TrackSpec {
            name: t.name.clone(),
            file_name: t.file_name.clone(),
            sample_format: fmt,
            channels: ch,
        });
        wav_formats.push(WavFormat {
            sample_format: fmt,
            channels: ch,
            rate,
        });
        dev_indices.push(dev_idx);
    }
    Ok(ValidatedTracks {
        specs: nv_specs,
        device_indices: dev_indices,
        formats: wav_formats,
    })
}

fn build_track_runtimes(
    dir: &Path,
    rate: u32,
    tracks: &[RecordingTrackSpec],
    dev_indices: &[Option<usize>],
    devices: &[DeviceAudioInput],
) -> Result<Vec<TrackRuntime>, AudioError> {
    let mut out = Vec::with_capacity(tracks.len());
    for (spec, &device_idx) in tracks.iter().zip(dev_indices.iter()) {
        let channels = spec.channel_count();
        let peaks = PeakWriter::create(&peaks_path(dir, &spec.file_name), channels, rate)
            .map_err(map_record_err)?;

        let (mix_panners, mix_bus) = match spec.kind {
            TrackKind::Mix => {
                let panners = devices
                    .iter()
                    .enumerate()
                    .map(|(d_idx, d)| {
                        if device_idx.is_none_or(|only| only == d_idx) {
                            new_panners(rate, &d.mix, usize::from(d.channels))
                        } else {
                            Vec::new()
                        }
                    })
                    .collect();
                // D17.6: stereo limiter on the mix bus; the switch and ceiling come from
                // `RecorderConfig::mix_limiter` before every block.
                (panners, Some(MixBus::new(rate, WRITER_CHUNK_FRAMES)))
            }
            _ => (Vec::new(), None),
        };

        out.push(TrackRuntime {
            spec: spec.clone(),
            device_idx,
            peaks,
            dropped: false,
            mix_panners,
            mix_bus,
            mix_meter: None,
        });
    }
    // F6: the meter goes on the Mix track of all devices, else on the first Mix track.
    let is_mix = |t: &TrackRuntime| matches!(t.spec.kind, TrackKind::Mix);
    let main = out
        .iter()
        .position(|t| is_mix(t) && t.device_idx.is_none())
        .or_else(|| out.iter().position(is_mix));
    if let Some(i) = main {
        out[i].mix_meter = Some(MixMeter::new(rate, MIX_READINGS_PER_SEC));
    }
    Ok(out)
}

/// Non-RT recording state machine and file/peak/disk driver wrapping [`Transport`].
pub struct Recorder<C: Clock> {
    clock: C,
    transport: Transport<C>,
    config: RecorderConfig,
    rate: u32,
    devices: Vec<DeviceAudioInput>,
    tracks: Vec<TrackRuntime>,
    track_scratch: Vec<f32>,
    tx_markers: Vec<(u64, MarkerKind, String)>,
    last_flush: Instant,
    last_sync: Instant,
    bytes_per_sec: u64,
    /// The hole being written, until a second of sound has followed it.
    hole: Option<Hole>,
    /// Frames of silence written for lost sound since the recording was started or continued.
    lost_frames: u64,
    /// What to tell about finished holes ([`Self::take_loss_reports`]).
    loss_reports: Vec<Report>,
}

/// Silence written in place of lost sound.
#[derive(Clone, Copy, Debug)]
struct Hole {
    from: u64,
    to: u64,
    /// Silent frames in it: holes with less than a second between them are told about as one.
    frames: u64,
}

impl<C: Clock + Clone> Recorder<C> {
    /// Creates an idle recorder with the given clock and configuration.
    pub fn new(clock: C, config: RecorderConfig) -> Self {
        let auto_pause = config.auto_pause;
        let now = Instant::now();
        Self {
            clock: clock.clone(),
            transport: Transport::new(clock, auto_pause),
            config,
            rate: 0,
            devices: Vec::new(),
            tracks: Vec::new(),
            track_scratch: vec![0.0; WRITER_CHUNK_FRAMES * 2],
            tx_markers: Vec::new(),
            last_flush: now,
            last_sync: now,
            bytes_per_sec: 0,
            hole: None,
            lost_frames: 0,
            loss_reports: Vec::new(),
        }
    }

    pub fn state(&self) -> TransportState {
        self.transport.state()
    }

    pub fn take_dir(&self) -> Option<&Path> {
        self.transport.dir()
    }

    pub fn frames(&self) -> u64 {
        self.transport.position()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Frames of silence written for lost sound since the recording was started or continued.
    pub fn lost_frames(&self) -> u64 {
        self.lost_frames
    }

    pub fn bytes_per_second(&self) -> u64 {
        self.bytes_per_sec
    }

    pub fn set_auto_pause(&mut self, config: AutoPauseConfig) {
        self.config.auto_pause = config;
        self.transport.set_config(config);
    }

    pub fn snapshot(&self) -> RecordingSnapshot {
        let status = self.transport.status();
        RecordingSnapshot {
            state: status.state,
            dir: self.transport.dir().map(Path::to_path_buf),
            frames: status.position,
            rate: self.rate,
            auto_pause: status.auto_pause,
        }
    }

    /// Starts a new take in `dir` after verifying disk space and track mappings.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        caller: Caller,
        dir: PathBuf,
        name: String,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        count_in_secs: f32,
        rf64_limit: Option<u64>,
        now_time: Instant,
    ) -> Result<(RecordingSnapshot, Option<DiskStatus>), AudioError> {
        let validated = validate_and_build_specs(&tracks, &devices, rate)?;
        let bps = disk::bytes_per_second(&validated.formats);
        let check_dir = existing_ancestor(&dir);
        let disk_status = disk::check(check_dir, bps, &*self.config.free_space)
            .map_err(|e| err(format!("could not check disk space: {e}")))?;
        if disk_status.should_stop() {
            return Err(err(
                "cannot start recording: the disk is almost full (under 500 MB free)",
            ));
        }

        let civil_now = self.clock.now();
        let mut take_opts = TakeOptions::new(dir.clone(), &name, rate, civil_now, validated.specs);
        take_opts.rf64_limit = rf64_limit.unwrap_or(DEFAULT_RF64_LIMIT);

        self.transport
            .start(caller, take_opts, count_in_secs)
            .map_err(map_record_err)?;

        let runtimes =
            match build_track_runtimes(&dir, rate, &tracks, &validated.device_indices, &devices) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.transport.stop(Caller::User);
                    return Err(e);
                }
            };

        self.rate = rate;
        self.devices = devices;
        self.tracks = runtimes;
        self.tx_markers.clear();
        self.bytes_per_sec = bps;
        self.last_flush = now_time;
        self.last_sync = now_time;
        self.hole = None;
        self.lost_frames = 0;

        Ok((self.snapshot(), Some(disk_status)))
    }

    /// Reopens a stopped take in `dir` to append more audio ("Continue this take").
    #[allow(clippy::too_many_arguments)]
    pub fn continue_take(
        &mut self,
        caller: Caller,
        dir: &Path,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        rf64_limit: Option<u64>,
        allow_edited: bool,
        now_time: Instant,
    ) -> Result<(RecordingSnapshot, Option<DiskStatus>), AudioError> {
        let validated = validate_and_build_specs(&tracks, &devices, rate)?;
        let bps = disk::bytes_per_second(&validated.formats);
        let check_dir = existing_ancestor(dir);
        let disk_status = disk::check(check_dir, bps, &*self.config.free_space)
            .map_err(|e| err(format!("could not check disk space: {e}")))?;
        if disk_status.should_stop() {
            return Err(err(
                "cannot continue recording: the disk is almost full (under 500 MB free)",
            ));
        }

        let opts = ContinueOptions {
            rf64_limit: rf64_limit.unwrap_or(DEFAULT_RF64_LIMIT),
            expect_tracks: Some(validated.specs.iter().map(|t| t.name.clone()).collect()),
            allow_edited,
        };
        if let Ok(j) = Journal::read(dir)
            && j.rate != rate
        {
            return Err(err(format!(
                "cannot continue recording: take rate is {} Hz, open device rate is {} Hz",
                j.rate, rate
            )));
        }
        self.transport
            .continue_take(caller, dir, &opts)
            .map_err(map_record_err)?;

        let existing_frames = self.transport.position();
        // The overviews from before: read now, the new peak writers replace the files.
        let old_peaks: Vec<Option<Pyramid>> = tracks
            .iter()
            .map(|t| Pyramid::read(&peaks_path(dir, &t.file_name)).ok())
            .collect();
        let mut runtimes =
            match build_track_runtimes(dir, rate, &tracks, &validated.device_indices, &devices) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.transport.stop(Caller::User);
                    return Err(e);
                }
            };
        if let Err(e) =
            seed_peaks_from_existing_wavs(dir, rate, existing_frames, &old_peaks, &mut runtimes)
        {
            let _ = self.transport.stop(Caller::User);
            return Err(e);
        }

        self.rate = rate;
        self.devices = devices;
        self.tracks = runtimes;
        self.tx_markers.clear();
        self.bytes_per_sec = bps;
        self.last_flush = now_time;
        self.last_sync = now_time;
        self.hole = None;
        self.lost_frames = 0;

        Ok((self.snapshot(), Some(disk_status)))
    }

    /// Reopens a stopped take ("Continue this take") and optionally computes a [`PreRoll`] over
    /// the tail of the existing recording (`0.0..=10.0` s).
    #[allow(clippy::too_many_arguments)]
    pub fn continue_take_with_preroll(
        &mut self,
        caller: Caller,
        dir: &Path,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        rf64_limit: Option<u64>,
        allow_edited: bool,
        preroll_secs: f32,
        now_time: Instant,
    ) -> Result<(RecordingSnapshot, Option<DiskStatus>, Option<PreRoll>), AudioError> {
        if !preroll_secs.is_finite() || !(0.0..=10.0).contains(&preroll_secs) {
            return Err(err("pre-roll is 0 to 10 seconds"));
        }
        let (snap, disk_status) = self.continue_take(
            caller,
            dir,
            rate,
            devices,
            tracks,
            rf64_limit,
            allow_edited,
            now_time,
        )?;
        let preroll = if preroll_secs > 0.0 && snap.frames > 0 {
            let n = (f64::from(preroll_secs) * f64::from(rate)) as u64;
            let frames = n.min(snap.frames);
            (frames > 0).then_some(PreRoll {
                from: snap.frames - frames,
                frames,
            })
        } else {
            None
        };
        Ok((snap, disk_status, preroll))
    }

    /// Writes `frames` interleaved frames from `raw_by_device` and `proc_by_device` into every
    /// track's WAV and live `.nvpk` peak file.
    ///
    /// Does **nothing** when paused (`TransportState::Paused`), idle, or stopped (D17.20).
    pub fn write_device_frames(
        &mut self,
        frames: usize,
        raw_by_device: &[&[f32]],
        proc_by_device: &[&[f32]],
    ) -> Result<u64, AudioError> {
        self.write_device_frames_with_soundboard(frames, raw_by_device, proc_by_device, None)
    }

    /// Like [`Self::write_device_frames`], also mixing optional non-`cue_only` stereo soundboard
    /// frames (`frames * 2` samples) into `Mix.wav` (before the `-1 dBTP` mix limiter) and
    /// writing them into `Soundboard.wav` (`TrackKind::Soundboard`).
    pub fn write_device_frames_with_soundboard(
        &mut self,
        frames: usize,
        raw_by_device: &[&[f32]],
        proc_by_device: &[&[f32]],
        soundboard_mix: Option<&[f32]>,
    ) -> Result<u64, AudioError> {
        if self.transport.state() != TransportState::Recording || frames == 0 {
            return Ok(self.frames());
        }
        if raw_by_device.len() != self.devices.len() || proc_by_device.len() != self.devices.len() {
            return Err(err("device slice count mismatch in recorder"));
        }
        if let Some(sb) = soundboard_mix
            && sb.len() < frames * 2
        {
            return Err(err("soundboard slice too short in recorder"));
        }

        // Snapshot which (device_idx, channel) pairs are silenced by a dropped transmitter.
        let n_tracks = self.tracks.len();
        for t_idx in 0..n_tracks {
            if self.tracks[t_idx].dropped {
                self.transport
                    .write_silence(t_idx, frames as u64)
                    .map_err(map_record_err)?;
                self.tracks[t_idx].peaks.push_silence(frames as u64);
                continue;
            }

            let kind = self.tracks[t_idx].spec.kind.clone();
            let dev_idx_opt = self.tracks[t_idx].device_idx;
            match kind {
                TrackKind::Raw { ref channels } => {
                    let dev_idx = dev_idx_opt.expect("raw track has device_idx");
                    let dev_ch = usize::from(self.devices[dev_idx].channels);
                    let src = raw_by_device[dev_idx];
                    let out_ch = channels.len();
                    let need = frames * out_ch;
                    if self.track_scratch.len() < need {
                        self.track_scratch.resize(need, 0.0);
                    }
                    extract_channels(
                        src,
                        dev_ch,
                        channels,
                        frames,
                        &mut self.track_scratch[..need],
                    );
                    self.transport
                        .write(t_idx, &self.track_scratch[..need])
                        .map_err(map_record_err)?;
                    self.tracks[t_idx].peaks.push(&self.track_scratch[..need]);
                }
                TrackKind::Processed { ref channels } => {
                    let dev_idx = dev_idx_opt.expect("processed track has device_idx");
                    let dev_ch = usize::from(self.devices[dev_idx].channels);
                    let src = proc_by_device[dev_idx];
                    let out_ch = channels.len();
                    let need = frames * out_ch;
                    if self.track_scratch.len() < need {
                        self.track_scratch.resize(need, 0.0);
                    }
                    extract_channels(
                        src,
                        dev_ch,
                        channels,
                        frames,
                        &mut self.track_scratch[..need],
                    );
                    self.transport
                        .write(t_idx, &self.track_scratch[..need])
                        .map_err(map_record_err)?;
                    self.tracks[t_idx].peaks.push(&self.track_scratch[..need]);
                }
                TrackKind::Mix => {
                    let need = frames * 2;
                    if self.track_scratch.len() < need {
                        self.track_scratch.resize(need, 0.0);
                    }
                    let mix_buf = &mut self.track_scratch[..need];
                    mix_buf.fill(0.0);
                    // Taken out for the block, so the drop-out check can read the tracks.
                    let Some(mut bus) = self.tracks[t_idx].mix_bus.take() else {
                        return Err(err("a Mix track without its bus"));
                    };
                    let mut panners_all = std::mem::take(&mut self.tracks[t_idx].mix_panners);
                    for d_idx in 0..self.devices.len() {
                        if dev_idx_opt.is_some_and(|only| only != d_idx) {
                            continue;
                        }
                        let Some(panners) = panners_all.get_mut(d_idx) else {
                            continue;
                        };
                        let dev = &self.devices[d_idx];
                        let tracks = &self.tracks;
                        // A channel whose own track dropped out (a transmitter) is muted in the
                        // mix as well.
                        bus.add_device(
                            mix_buf,
                            frames,
                            &dev.mix,
                            usize::from(dev.channels),
                            proc_by_device[d_idx],
                            panners,
                            |ch| is_channel_dropped(tracks, d_idx, ch as u16),
                        );
                    }
                    let limiter_db = bus.finish(
                        mix_buf,
                        frames,
                        soundboard_mix,
                        self.config.mix_fader.get(),
                        self.config.mix_limiter.effective(),
                    );
                    self.tracks[t_idx].mix_bus = Some(bus);
                    self.tracks[t_idx].mix_panners = panners_all;
                    if let Some(meter) = self.tracks[t_idx].mix_meter.as_mut() {
                        meter.process(mix_buf, limiter_db);
                    }
                    self.transport
                        .write(t_idx, mix_buf)
                        .map_err(map_record_err)?;
                    self.tracks[t_idx].peaks.push(mix_buf);
                }
                TrackKind::Soundboard => {
                    if let Some(sb) = soundboard_mix {
                        let sb_buf = &sb[..frames * 2];
                        self.transport
                            .write(t_idx, sb_buf)
                            .map_err(map_record_err)?;
                        self.tracks[t_idx].peaks.push(sb_buf);
                    } else {
                        self.transport
                            .write_silence(t_idx, frames as u64)
                            .map_err(map_record_err)?;
                        self.tracks[t_idx].peaks.push_silence(frames as u64);
                    }
                }
            }
        }

        Ok(self.transport.position())
    }

    /// A reading of the recorded mix when about 1/10 s of it was written since the last one
    /// (F6). `None` while nothing is written or the take has no Mix track.
    pub fn take_mix_reading(&mut self) -> Option<MixReading> {
        self.tracks
            .iter_mut()
            .find_map(|t| t.mix_meter.as_mut())
            .and_then(MixMeter::take_reading)
    }

    /// Notes that `frames` of the frames just written, from `from` on, are silence for sound that was
    /// lost.
    fn note_lost(&mut self, from: u64, frames: u64) -> Result<(), AudioError> {
        self.lost_frames += frames;
        let to = from + frames;
        if let Some(hole) = self.hole.as_mut()
            && from < hole.to + u64::from(self.rate)
        {
            hole.to = to;
            hole.frames += frames;
            return Ok(());
        }
        self.finish_hole()?;
        self.hole = Some(Hole { from, to, frames });
        Ok(())
    }

    /// Finishes the hole once a second of sound has followed it.
    fn settle_hole(&mut self) -> Result<(), AudioError> {
        match self.hole {
            Some(hole) if self.frames() >= hole.to + u64::from(self.rate) => self.finish_hole(),
            _ => Ok(()),
        }
    }

    /// Marks the hole in the take and queues what to tell about it.
    fn finish_hole(&mut self) -> Result<(), AudioError> {
        let Some(hole) = self.hole.take() else {
            return Ok(());
        };
        let secs = hole.frames as f64 / f64::from(self.rate.max(1));
        let label = format!("Sound lost ({:.1} s)", secs.max(0.1));
        self.transport
            .add_marker_at(hole.from, MarkerKind::Dropout, &label)
            .map_err(map_record_err)?;
        self.loss_reports.push(Report::RecordingMarker {
            frame: hole.from,
            kind: MarkerKind::Dropout,
            label,
        });
        self.loss_reports.push(Report::RecordingSoundLost {
            frames: hole.frames,
            total_frames: self.lost_frames,
        });
        Ok(())
    }

    /// The reports about holes finished since the last call.
    pub fn take_loss_reports(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.loss_reports)
    }

    /// Pauses the recording (nothing is written while paused; syncs immediately).
    pub fn pause(&mut self, caller: Caller) -> Result<RecordingSnapshot, AudioError> {
        self.finish_hole()?;
        self.transport.pause(caller).map_err(map_record_err)?;
        for t in &mut self.tracks {
            t.peaks.flush().map_err(map_record_err)?;
        }
        Ok(self.snapshot())
    }

    /// Resumes a paused recording (writes a `"Pick up"` splice marker when `pick_up_from` is set).
    pub fn resume(
        &mut self,
        caller: Caller,
        opts: ResumeOptions,
    ) -> Result<(RecordingSnapshot, Resumed), AudioError> {
        let is_pick_up = opts.pick_up_from.is_some();
        let resumed = self
            .transport
            .resume(caller, opts)
            .map_err(map_record_err)?;
        if is_pick_up {
            self.transport
                .add_marker("Pick up")
                .map_err(map_record_err)?;
        }
        Ok((self.snapshot(), resumed))
    }

    /// Resumes a paused recording in Pick-up mode from `pick_up_from` with optional `preroll_secs`.
    pub fn resume_pick_up(
        &mut self,
        caller: Caller,
        pick_up_from: u64,
        preroll_secs: f32,
    ) -> Result<(RecordingSnapshot, Resumed), AudioError> {
        self.resume(
            caller,
            ResumeOptions::pick_up(pick_up_from).with_preroll(preroll_secs),
        )
    }

    /// Stops the recording, finishes WAV files, finishes `.nvpk` peak pyramids, and writes final
    /// journal markers.
    pub fn stop(&mut self, caller: Caller) -> Result<Stopped, AudioError> {
        self.stop_internal(caller)
    }

    fn stop_internal(&mut self, caller: Caller) -> Result<Stopped, AudioError> {
        // A marker that cannot be saved must not keep the files from being finished.
        if let Err(e) = self.finish_hole() {
            eprintln!("norse-voice-engine: could not mark lost sound: {}", e.0);
        }
        let stopped = self.transport.stop(caller).map_err(map_record_err)?;
        for t in self.tracks.drain(..) {
            t.peaks.finish().map_err(map_record_err)?;
        }
        if !self.tx_markers.is_empty() {
            patch_tx_marker_kinds(&stopped.dir, &self.tx_markers)?;
            self.tx_markers.clear();
        }
        Ok(stopped)
    }

    /// Adds a user marker at the current write position (while recording or paused).
    pub fn add_marker(&mut self, label: &str) -> Result<Marker, AudioError> {
        self.transport.add_marker(label).map_err(map_record_err)?;
        let frame = self.transport.position();
        Ok(Marker {
            frame,
            kind: MarkerKind::User,
            label: label.to_owned(),
        })
    }

    /// Adds a soundboard trigger marker (`MarkerKind::Soundboard`) at the current write position.
    pub fn add_soundboard_marker(&mut self, label: &str) -> Result<Marker, AudioError> {
        self.transport
            .add_marker_with_kind(MarkerKind::Soundboard, label)
            .map_err(map_record_err)?;
        let frame = self.transport.position();
        Ok(Marker {
            frame,
            kind: MarkerKind::Soundboard,
            label: label.to_owned(),
        })
    }

    /// Records a wireless transmitter dropout (`dropped = true`) or reconnect (`dropped = false`)
    /// marker (D16) in the take journal, marks the affected track for silence writing if
    /// `track` is `Some`, and triggers auto-pause when `dropped && auto_pause.tx_dropout`.
    pub fn transmitter_dropout(
        &mut self,
        _device: &str,
        tx: &str,
        dropped: bool,
        track: Option<usize>,
    ) -> Result<TxDropoutOutcome, AudioError> {
        if !matches!(
            self.transport.state(),
            TransportState::Recording | TransportState::Paused
        ) {
            return Err(err("cannot record transmitter dropout: no take is open"));
        }
        if let Some(t_idx) = track
            && let Some(t) = self.tracks.get_mut(t_idx)
        {
            t.dropped = dropped;
        }
        let frame = self.transport.position();
        let (kind, label) = if dropped {
            (MarkerKind::TxDropped, format!("{tx} dropped"))
        } else {
            (MarkerKind::TxBack, format!("{tx} back"))
        };
        // Persist through `Transport` right away so crash recovery & WAV `cue ` chunks include it.
        self.transport.add_marker(&label).map_err(map_record_err)?;
        self.tx_markers.push((frame, kind, label.clone()));

        let auto_paused = if dropped {
            self.transport
                .auto_pause(AutoPauseEvent::TransmitterDropout { tx: tx.to_owned() })
                .map_err(map_record_err)?
        } else {
            None
        };
        if auto_paused.is_some() {
            for t in &mut self.tracks {
                t.peaks.flush().map_err(map_record_err)?;
            }
        }

        Ok(TxDropoutOutcome {
            marker: Marker { frame, kind, label },
            auto_paused,
        })
    }

    /// Periodic maintenance: flushes WAV & peak headers every [`RecorderConfig::flush_interval`]
    /// (1 s) and `fdatasync`s + checks disk space every [`RecorderConfig::sync_interval`] (2 s,
    /// D17.13). If disk space drops below [`nv_record::disk::STOP_BELOW_BYTES`], cleanly stops the
    /// take and finishes all files.
    pub fn tick_maintenance(
        &mut self,
        now: Instant,
    ) -> Result<Option<MaintenanceOutcome>, AudioError> {
        if self.transport.state() != TransportState::Recording {
            return Ok(None);
        }
        if now.duration_since(self.last_sync) >= self.config.sync_interval {
            self.transport.sync().map_err(map_record_err)?;
            for t in &mut self.tracks {
                t.peaks.flush().map_err(map_record_err)?;
            }
            self.last_sync = now;
            self.last_flush = now;

            let dir = self
                .transport
                .dir()
                .ok_or_else(|| err("no take directory while recording"))?;
            let free_bytes = (self.config.free_space)(dir)
                .map_err(|e| err(format!("could not check disk space: {e}")))?;
            let status = disk::assess(free_bytes, self.bytes_per_sec);
            let auto_stopped = if status.should_stop() {
                Some(self.stop_internal(Caller::User)?)
            } else {
                None
            };
            return Ok(Some(MaintenanceOutcome {
                flushed: true,
                synced: true,
                disk_free_bytes: Some(free_bytes),
                disk_status: Some(status),
                auto_stopped,
            }));
        }
        if now.duration_since(self.last_flush) >= self.config.flush_interval {
            self.transport.flush().map_err(map_record_err)?;
            for t in &mut self.tracks {
                t.peaks.flush().map_err(map_record_err)?;
            }
            self.last_flush = now;
            return Ok(Some(MaintenanceOutcome {
                flushed: true,
                synced: false,
                disk_free_bytes: None,
                disk_status: None,
                auto_stopped: None,
            }));
        }
        Ok(None)
    }
}

/// Seeds newly created [`PeakWriter`]s for frames `0..existing_frames` of an existing take when
/// continuing a stopped take, so live `.nvpk` peak pyramids cover the full recording. The part
/// the old pyramid (`old`, per track) already has is copied; only the tail after its last whole
/// top-level bucket is read again from the WAV (F6), not the whole recording. Returns the frames
/// read from the WAV files.
fn seed_peaks_from_existing_wavs(
    dir: &Path,
    rate: u32,
    existing_frames: u64,
    old: &[Option<Pyramid>],
    runtimes: &mut [TrackRuntime],
) -> Result<u64, AudioError> {
    if existing_frames == 0 {
        return Ok(0);
    }
    let mut read = 0;
    for (i, rt) in runtimes.iter_mut().enumerate() {
        let (writer, n) = PeakWriter::resume(
            &peaks_path(dir, &rt.spec.file_name),
            &dir.join(&rt.spec.file_name),
            rt.peaks.builder().channels(),
            rate,
            old.get(i).and_then(Option::as_ref),
            existing_frames,
        )
        .map_err(map_record_err)?;
        rt.peaks = writer;
        read += n;
    }
    Ok(read)
}

fn is_channel_dropped(tracks: &[TrackRuntime], device_idx: usize, channel: u16) -> bool {
    tracks.iter().any(|t| {
        t.dropped
            && t.device_idx == Some(device_idx)
            && match &t.spec.kind {
                TrackKind::Raw { channels } | TrackKind::Processed { channels } => {
                    channels.contains(&channel)
                }
                TrackKind::Mix | TrackKind::Soundboard => false,
            }
    })
}

fn extract_channels(
    src: &[f32],
    src_channels: usize,
    channels: &[u16],
    frames: usize,
    dst: &mut [f32],
) {
    let out_ch = channels.len();
    for f in 0..frames {
        let src_base = f * src_channels;
        let dst_base = f * out_ch;
        for (i, &ch) in channels.iter().enumerate() {
            dst[dst_base + i] = src.get(src_base + usize::from(ch)).copied().unwrap_or(0.0);
        }
    }
}

/// Updates the `kind` of transmitter markers recorded via `Transport::add_marker` in `take.toml`
/// once the take closes so `MarkerKind::TxDropped` / `MarkerKind::TxBack` are preserved cleanly.
fn patch_tx_marker_kinds(
    dir: &Path,
    tx_markers: &[(u64, MarkerKind, String)],
) -> Result<(), AudioError> {
    let mut journal = Journal::read(dir).map_err(map_record_err)?;
    for &(frame, kind, ref label) in tx_markers {
        if let Some(m) = journal
            .markers
            .iter_mut()
            .find(|m| m.frame == frame && m.label == *label && m.kind == MarkerKind::User)
        {
            m.kind = kind;
        }
    }
    journal.write(dir).map_err(map_record_err)
}

// -----------------------------------------------------------------------------------------------
// Lock-free RT Audio Tap + Dedicated Writer Thread (`EngineRecorder`)
// -----------------------------------------------------------------------------------------------

/// Sound that never reached a ring: `frames` of it, after the first `after` frames pushed.
#[derive(Clone, Copy, Debug)]
struct Gap {
    after: u64,
    frames: u64,
}

/// One ring with its gaps, for the audio thread.
struct RingWriter {
    samples: rtrb::Producer<f32>,
    gaps: rtrb::Producer<Gap>,
    /// Frames pushed so far.
    pushed: u64,
    /// Frames lost since the last push that worked. The writer thread takes them itself when the
    /// recording stops or pauses, since no push follows then.
    pending: Arc<AtomicU64>,
}

/// The other end of a [`RingWriter`], for the writer thread. It reads the lost frames as silence.
struct RingReader {
    samples: rtrb::Consumer<f32>,
    gaps: rtrb::Consumer<Gap>,
    channels: usize,
    /// Frames read from `samples` so far.
    popped: u64,
    /// What is left of the gap being read.
    left: u64,
    /// The gap at the very end of the recording ([`Self::end`]).
    last: Option<Gap>,
    pending: Arc<AtomicU64>,
}

fn recording_ring(frames: usize, channels: u16) -> (RingWriter, RingReader) {
    let channels = usize::from(channels.max(1));
    let samples = frames.max(1) * channels;
    let (mut samples_tx, mut samples_rx) = rtrb::RingBuffer::<f32>::new(samples);
    // Write it full once, so the audio thread never waits for the kernel to find the memory.
    if let Ok(chunk) = samples_tx.write_chunk(samples) {
        chunk.commit_all();
    }
    if let Ok(chunk) = samples_rx.read_chunk(samples) {
        chunk.commit_all();
    }
    let (gaps_tx, gaps_rx) = rtrb::RingBuffer::new(GAP_RING);
    let pending = Arc::new(AtomicU64::new(0));
    let writer = RingWriter {
        samples: samples_tx,
        gaps: gaps_tx,
        pushed: 0,
        pending: Arc::clone(&pending),
    };
    let reader = RingReader {
        samples: samples_rx,
        gaps: gaps_rx,
        channels,
        popped: 0,
        left: 0,
        last: None,
        pending,
    };
    (writer, reader)
}

impl RingWriter {
    /// Copies the whole frames of `samples` into the ring, or notes them as lost. Never allocates or
    /// blocks. Returns the frames lost.
    fn push(&mut self, samples: &[f32], channels: u16) -> u64 {
        let ch = usize::from(channels.max(1));
        let whole = (samples.len() / ch) * ch;
        let frames = (whole / ch) as u64;
        if whole == 0 {
            return 0;
        }
        // After a loss, wait for a quarter of the ring: one hole, not a row of short ones.
        let room = if self.pending.load(Ordering::Relaxed) > 0 {
            whole.max(self.samples.buffer().capacity() / 4)
        } else {
            whole
        };
        if self.samples.slots() < room || !self.tell_gap() {
            self.lose(frames);
            return frames;
        }
        if let Ok(mut chunk) = self.samples.write_chunk(whole) {
            let (a, b) = chunk.as_mut_slices();
            let split = a.len().min(whole);
            a[..split].copy_from_slice(&samples[..split]);
            b[..whole - split].copy_from_slice(&samples[split..whole]);
            chunk.commit_all();
            self.pushed += frames;
        }
        0
    }

    fn lose(&mut self, frames: u64) {
        self.pending.fetch_add(frames, Ordering::AcqRel);
    }

    /// Tells the reader about the lost frames, before the sound that follows them. False when it
    /// has not read the earlier gaps yet.
    fn tell_gap(&mut self) -> bool {
        let frames = self.pending.swap(0, Ordering::AcqRel);
        if frames == 0 {
            return true;
        }
        let after = self.pushed;
        let told = self.gaps.push(Gap { after, frames }).is_ok();
        if !told {
            self.lose(frames);
        }
        told
    }
}

impl RingReader {
    fn next_gap(&self) -> Option<Gap> {
        self.gaps.peek().ok().copied().or(self.last)
    }

    /// Frames that can be read now, lost ones included.
    fn available(&mut self) -> usize {
        // The sound first: a gap is always told before the sound that follows it.
        let ready = (self.samples.slots() / self.channels) as u64;
        let reached = self.popped + ready;
        let mut frames = self.left + ready;
        if let Ok(gaps) = self.gaps.read_chunk(self.gaps.slots()) {
            let (a, b) = gaps.as_slices();
            let here = a.iter().chain(b).take_while(|g| g.after <= reached);
            frames += here.map(|g| g.frames).sum::<u64>();
        }
        frames += self.last.map_or(0, |g| g.frames);
        usize::try_from(frames).unwrap_or(usize::MAX)
    }

    /// Fills `dst` with the next frames, lost ones as silence. Returns the first and the last-plus-one
    /// silent frame in it, if any.
    fn pop(&mut self, dst: &mut [f32]) -> Option<(usize, usize)> {
        let ch = self.channels;
        let frames = dst.len() / ch;
        let mut silent: Option<(usize, usize)> = None;
        let mut at = 0;
        while at < frames {
            if self.left == 0
                && let Some(gap) = self.next_gap()
                && gap.after <= self.popped
            {
                self.left = gap.frames;
                if self.gaps.pop().is_err() {
                    self.last = None;
                }
            }
            let room = frames - at;
            if self.left > 0 {
                let n = usize::try_from(self.left).unwrap_or(room).min(room);
                dst[at * ch..(at + n) * ch].fill(0.0);
                silent = Some((silent.map_or(at, |s| s.0), at + n));
                self.left -= n as u64;
                at += n;
                continue;
            }
            let until = self.next_gap().map_or(u64::MAX, |g| g.after - self.popped);
            let n = usize::try_from(until).unwrap_or(room).min(room);
            pop_exact(&mut self.samples, &mut dst[at * ch..(at + n) * ch]);
            self.popped += n as u64;
            at += n;
        }
        silent
    }

    /// The recording ends here: what was lost after the last sound becomes a gap too.
    fn end(&mut self) {
        let frames = self.pending.swap(0, Ordering::AcqRel);
        if frames > 0 {
            let after = self.popped + (self.samples.slots() / self.channels) as u64;
            self.last = Some(Gap { after, frames });
        }
    }

    /// Forgets everything pushed so far, sound and gaps.
    fn discard(&mut self) {
        self.pending.store(0, Ordering::Release);
        let n = self.samples.slots();
        if let Ok(chunk) = self.samples.read_chunk(n) {
            chunk.commit_all();
            self.popped += (n / self.channels) as u64;
        }
        while self.gaps.peek().is_ok_and(|g| g.after <= self.popped) {
            let _ = self.gaps.pop();
        }
        self.left = 0;
        self.last = None;
    }
}

/// Audio-thread side of a recording tap for one capture device.
///
/// All methods are strictly lock-free and allocation-free.
pub struct RecorderTap {
    raw_tx: Option<RingWriter>,
    proc_tx: Option<RingWriter>,
    paused: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    wake: Thread,
    channels: u16,
}

impl RecorderTap {
    /// Creates a lock-free tap pair for direct audio-path testing without spawning a thread.
    #[allow(clippy::type_complexity)]
    pub fn new_ring(
        channels: u16,
        ring_frames: usize,
        wake: Thread,
    ) -> (
        Self,
        rtrb::Consumer<f32>,
        rtrb::Consumer<f32>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let (raw_tx, raw_rx) = recording_ring(ring_frames, channels);
        let (proc_tx, proc_rx) = recording_ring(ring_frames, channels);
        let paused = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(true));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let tap = Self {
            raw_tx: Some(raw_tx),
            proc_tx: Some(proc_tx),
            paused: Arc::clone(&paused),
            active: Arc::clone(&active),
            dropped_frames,
            wake,
            channels,
        };
        (tap, raw_rx.samples, proc_rx.samples, paused, active)
    }

    /// True while a recording session owns the consumer side of this tap.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// True while the recording is paused (frames are skipped without touching the ring).
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Frames that did not fit in a full ring, counted for the raw and the processed ring each.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// Pushes raw (pre-DSP) interleaved `f32` samples into the recording ringbuffer without
    /// allocating or locking. Skips immediately when paused or inactive.
    pub fn push_raw(&mut self, samples: &[f32]) {
        if !self.active.load(Ordering::Acquire) || self.paused.load(Ordering::Acquire) {
            return;
        }
        if let Some(tx) = self.raw_tx.as_mut() {
            let lost = tx.push(samples, self.channels);
            self.dropped_frames.fetch_add(lost, Ordering::Relaxed);
            self.wake.unpark();
        }
    }

    /// Pushes post-DSP processed interleaved `f32` samples into the recording ringbuffer without
    /// allocating or locking. Skips immediately when paused or inactive.
    pub fn push_processed(&mut self, samples: &[f32]) {
        if !self.active.load(Ordering::Acquire) || self.paused.load(Ordering::Acquire) {
            return;
        }
        if let Some(tx) = self.proc_tx.as_mut() {
            let lost = tx.push(samples, self.channels);
            self.dropped_frames.fetch_add(lost, Ordering::Relaxed);
            self.wake.unpark();
        }
    }

    /// Notes `frames` the capture lost before they got here (see
    /// [`crate::backend::Capture::take_lost_frames`]), after everything pushed so far.
    pub fn push_lost(&mut self, frames: u64) {
        if frames == 0 || !self.is_active() || self.is_paused() {
            return;
        }
        for tx in [self.raw_tx.as_mut(), self.proc_tx.as_mut()]
            .into_iter()
            .flatten()
        {
            tx.lose(frames);
        }
    }
}

struct DeviceConsumer {
    channels: u16,
    raw_rx: Option<RingReader>,
    proc_rx: Option<RingReader>,
    raw_buf: Vec<f32>,
    proc_buf: Vec<f32>,
    closed: bool,
}

impl DeviceConsumer {
    fn available_frames(&mut self) -> usize {
        let raw = self.raw_rx.as_mut().map(RingReader::available);
        let processed = self.proc_rx.as_mut().map(RingReader::available);
        match (raw, processed) {
            (Some(a), Some(b)) => a.min(b),
            (Some(n), None) | (None, Some(n)) => n,
            (None, None) => 0,
        }
    }

    /// Reads `frames` into the buffers. Returns where they hold silence for lost sound.
    fn pop_frames(&mut self, frames: usize) -> Option<(usize, usize)> {
        let samples = frames * usize::from(self.channels.max(1));
        self.raw_buf.resize(samples, 0.0);
        self.proc_buf.resize(samples, 0.0);
        let read = |rx: &mut Option<RingReader>, buf: &mut [f32]| match rx {
            Some(rx) => rx.pop(buf),
            None => {
                buf.fill(0.0);
                None
            }
        };
        let raw = read(&mut self.raw_rx, &mut self.raw_buf);
        let processed = read(&mut self.proc_rx, &mut self.proc_buf);
        join(raw, processed)
    }

    fn rings(&mut self) -> impl Iterator<Item = &mut RingReader> {
        self.raw_rx.iter_mut().chain(self.proc_rx.iter_mut())
    }

    fn is_abandoned(&self) -> bool {
        let rings = self.raw_rx.iter().chain(&self.proc_rx);
        rings.into_iter().any(|r| r.samples.is_abandoned())
    }
}

/// The stretch that covers both.
fn join(a: Option<(usize, usize)>, b: Option<(usize, usize)>) -> Option<(usize, usize)> {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        (one, other) => one.or(other),
    }
}

fn pop_exact(rx: &mut rtrb::Consumer<f32>, dst: &mut [f32]) {
    let n = dst.len();
    if n == 0 {
        return;
    }
    if let Ok(chunk) = rx.read_chunk(n) {
        let (a, b) = chunk.as_slices();
        let split = a.len().min(n);
        dst[..split].copy_from_slice(&a[..split]);
        if split < n {
            dst[split..].copy_from_slice(&b[..n - split]);
        }
        chunk.commit_all();
    } else {
        dst.fill(0.0);
    }
}

enum WriterCmd {
    Pause {
        by: Caller,
        ack: mpsc::Sender<Result<(), AudioError>>,
    },
    Resume {
        by: Caller,
        opts: ResumeOptions,
        ack: mpsc::Sender<Result<Resumed, AudioError>>,
    },
    Stop {
        by: Caller,
        ack: mpsc::Sender<Result<Stopped, AudioError>>,
    },
    Marker {
        label: String,
        ack: mpsc::Sender<Result<Marker, AudioError>>,
    },
    TxDropout {
        device: String,
        tx: String,
        dropped: bool,
        track: Option<usize>,
        ack: mpsc::Sender<Result<TxDropoutOutcome, AudioError>>,
    },
    SetAutoPause {
        config: AutoPauseConfig,
        ack: mpsc::Sender<()>,
    },
    DeviceClosed {
        device: String,
    },
    SoundboardControl {
        ctrl: SoundboardControl,
        marker_label: Option<String>,
    },
}

/// Manages the dedicated `nv-record` background writer thread while a take is open.
///
/// When stopped (or before starting), no writer thread exists (**zero idle threads**).
pub struct EngineRecorder {
    active_writer: Option<ActiveWriter>,
}

struct ActiveWriter {
    cmd_tx: mpsc::Sender<WriterCmd>,
    dir: PathBuf,
    tracks: Vec<RecordingTrackSpec>,
    rate: u32,
    paused: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Default for EngineRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineRecorder {
    /// Creates an idle [`EngineRecorder`] with zero background threads.
    pub fn new() -> Self {
        Self {
            active_writer: None,
        }
    }

    /// True if a recording session's writer thread is currently active (not yet stopped).
    pub fn is_active(&mut self) -> bool {
        self.reap_if_finished();
        self.active_writer.is_some()
    }

    /// True when the recording is currently paused.
    pub fn is_paused(&self) -> bool {
        self.active_writer
            .as_ref()
            .is_some_and(|w| w.paused.load(Ordering::Relaxed))
    }

    /// Directory of the currently open take, if any.
    pub fn active_dir(&self) -> Option<&Path> {
        self.active_writer.as_ref().map(|w| w.dir.as_path())
    }

    /// Track specifications of the currently open take.
    pub fn active_tracks(&self) -> &[RecordingTrackSpec] {
        self.active_writer
            .as_ref()
            .map_or(&[], |w| w.tracks.as_slice())
    }

    /// Sample rate (Hz) of the currently open take, or `0` when idle.
    pub fn active_rate(&self) -> u32 {
        self.active_writer.as_ref().map_or(0, |w| w.rate)
    }

    /// Frames that did not fit in the active session's rings, counted for the raw and the processed
    /// ring each (`0` when idle).
    pub fn dropped_frames(&self) -> u64 {
        self.active_writer
            .as_ref()
            .map_or(0, |w| w.dropped_frames.load(Ordering::Relaxed))
    }

    fn reap_if_finished(&mut self) {
        let done = self
            .active_writer
            .as_ref()
            .is_some_and(|w| w.finished.load(Ordering::Acquire));
        if done
            && let Some(mut w) = self.active_writer.take()
            && let Some(h) = w.thread.take()
        {
            let _ = h.join();
        }
    }

    /// Starts a new take using `LocalClock` and spawns the `nv-record` writer thread.
    #[allow(clippy::too_many_arguments)]
    pub fn start<F>(
        &mut self,
        caller: Caller,
        dir: PathBuf,
        name: String,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        count_in_secs: f32,
        rf64_limit: Option<u64>,
        config: RecorderConfig,
        emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_with_soundboard(
            caller,
            dir,
            name,
            rate,
            devices,
            tracks,
            count_in_secs,
            rf64_limit,
            config,
            None,
            emit,
        )
    }

    /// Starts a new take with an attached [`RecordingSoundboard`] driven in sample lockstep.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_soundboard<F>(
        &mut self,
        caller: Caller,
        dir: PathBuf,
        name: String,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        count_in_secs: f32,
        rf64_limit: Option<u64>,
        config: RecorderConfig,
        soundboard: Option<RecordingSoundboard>,
        emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_with_clock_and_soundboard(
            LocalClock,
            caller,
            dir,
            name,
            rate,
            devices,
            tracks,
            count_in_secs,
            rf64_limit,
            config,
            soundboard,
            emit,
        )
    }

    /// Like [`Self::start`] with an injectable [`Clock`] (used in deterministic tests).
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_clock<C, F>(
        &mut self,
        clock: C,
        caller: Caller,
        dir: PathBuf,
        name: String,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        count_in_secs: f32,
        rf64_limit: Option<u64>,
        config: RecorderConfig,
        emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.start_with_clock_and_soundboard(
            clock,
            caller,
            dir,
            name,
            rate,
            devices,
            tracks,
            count_in_secs,
            rf64_limit,
            config,
            None,
            emit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_clock_and_soundboard<C, F>(
        &mut self,
        clock: C,
        caller: Caller,
        dir: PathBuf,
        name: String,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        count_in_secs: f32,
        rf64_limit: Option<u64>,
        config: RecorderConfig,
        soundboard: Option<RecordingSoundboard>,
        emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.reap_if_finished();
        if self.active_writer.is_some() {
            if let Some(sb) = soundboard {
                sb.return_mixer();
            }
            return Err(err("a recording is already active"));
        }
        let mut recorder = Recorder::new(clock, config);
        let (snap, disk_status) = match recorder.start(
            caller,
            dir,
            name,
            rate,
            devices.clone(),
            tracks.clone(),
            count_in_secs,
            rf64_limit,
            Instant::now(),
        ) {
            Ok(res) => res,
            Err(e) => {
                if let Some(sb) = soundboard {
                    sb.return_mixer();
                }
                return Err(e);
            }
        };
        self.spawn_writer(
            recorder,
            devices,
            tracks,
            snap,
            disk_status,
            soundboard,
            emit,
        )
    }

    /// Reopens a stopped take ("Continue this take") and spawns the `nv-record` writer thread.
    #[allow(clippy::too_many_arguments)]
    pub fn continue_take<C, F>(
        &mut self,
        clock: C,
        caller: Caller,
        dir: &Path,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        rf64_limit: Option<u64>,
        allow_edited: bool,
        config: RecorderConfig,
        emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        let (taps, _) = self.continue_take_with_preroll(
            clock,
            caller,
            dir,
            rate,
            devices,
            tracks,
            rf64_limit,
            allow_edited,
            0.0,
            config,
            emit,
        )?;
        Ok(taps)
    }

    /// Reopens a stopped take ("Continue this take") with an optional tail [`PreRoll`] and spawns
    /// the `nv-record` writer thread.
    #[allow(clippy::too_many_arguments)]
    pub fn continue_take_with_preroll<C, F>(
        &mut self,
        clock: C,
        caller: Caller,
        dir: &Path,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        rf64_limit: Option<u64>,
        allow_edited: bool,
        preroll_secs: f32,
        config: RecorderConfig,
        emit: F,
    ) -> Result<ContinuedTaps, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.continue_take_with_preroll_and_soundboard(
            clock,
            caller,
            dir,
            rate,
            devices,
            tracks,
            rf64_limit,
            allow_edited,
            preroll_secs,
            config,
            None,
            emit,
        )
    }

    /// Like [`Self::continue_take_with_preroll`] with an attached [`RecordingSoundboard`].
    #[allow(clippy::too_many_arguments)]
    pub fn continue_take_with_preroll_and_soundboard<C, F>(
        &mut self,
        clock: C,
        caller: Caller,
        dir: &Path,
        rate: u32,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        rf64_limit: Option<u64>,
        allow_edited: bool,
        preroll_secs: f32,
        config: RecorderConfig,
        soundboard: Option<RecordingSoundboard>,
        emit: F,
    ) -> Result<ContinuedTaps, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.reap_if_finished();
        if self.active_writer.is_some() {
            if let Some(sb) = soundboard {
                sb.return_mixer();
            }
            return Err(err("a recording is already active"));
        }
        let mut recorder = Recorder::new(clock, config);
        let (snap, disk_status, preroll) = match recorder.continue_take_with_preroll(
            caller,
            dir,
            rate,
            devices.clone(),
            tracks.clone(),
            rf64_limit,
            allow_edited,
            preroll_secs,
            Instant::now(),
        ) {
            Ok(res) => res,
            Err(e) => {
                if let Some(sb) = soundboard {
                    sb.return_mixer();
                }
                return Err(e);
            }
        };
        let taps = self.spawn_writer(
            recorder,
            devices,
            tracks,
            snap,
            disk_status,
            soundboard,
            emit,
        )?;
        Ok((taps, preroll))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_writer<C, F>(
        &mut self,
        recorder: Recorder<C>,
        devices: Vec<DeviceAudioInput>,
        tracks: Vec<RecordingTrackSpec>,
        snap: RecordingSnapshot,
        disk_status: Option<DiskStatus>,
        soundboard: Option<RecordingSoundboard>,
        mut emit: F,
    ) -> Result<Vec<(String, RecorderTap)>, AudioError>
    where
        C: Clock + Clone + Send + 'static,
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        let paused = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(true));
        let finished = Arc::new(AtomicBool::new(false));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel::<WriterCmd>();

        // Determine per-device whether raw and/or processed ringbuffers are needed.
        let mut need_raw = vec![false; devices.len()];
        let mut need_proc = vec![false; devices.len()];
        for t in &tracks {
            match &t.kind {
                TrackKind::Raw { .. } => {
                    if let Some(i) = devices.iter().position(|d| d.device == t.device) {
                        need_raw[i] = true;
                    }
                }
                TrackKind::Processed { .. } => {
                    if let Some(i) = devices.iter().position(|d| d.device == t.device) {
                        need_proc[i] = true;
                    }
                }
                TrackKind::Mix | TrackKind::Soundboard => {
                    for (i, d) in devices.iter().enumerate() {
                        if matches!(t.kind, TrackKind::Mix)
                            && (t.device.is_empty() || d.device == t.device)
                        {
                            need_proc[i] = true;
                        }
                    }
                }
            }
        }

        let mut raw_txs = Vec::with_capacity(devices.len());
        let mut proc_txs = Vec::with_capacity(devices.len());
        let mut consumers = Vec::with_capacity(devices.len());
        for (i, d) in devices.iter().enumerate() {
            let ring = || recording_ring(RECORDING_RING_FRAMES, d.channels);
            let (raw_tx, raw_rx) = need_raw[i].then(ring).unzip();
            let (proc_tx, proc_rx) = need_proc[i].then(ring).unzip();
            raw_txs.push(raw_tx);
            proc_txs.push(proc_tx);
            consumers.push(DeviceConsumer {
                channels: d.channels,
                raw_rx,
                proc_rx,
                raw_buf: Vec::with_capacity(WRITER_CHUNK_FRAMES * usize::from(d.channels)),
                proc_buf: Vec::with_capacity(WRITER_CHUNK_FRAMES * usize::from(d.channels)),
                closed: !need_raw[i] && !need_proc[i],
            });
        }

        let active_dir = snap.dir.clone().unwrap_or_default();
        let active_rate = snap.rate;
        let device_names: Vec<String> = devices.iter().map(|d| d.device.clone()).collect();
        let (paused_w, active_w, finished_w) = (
            Arc::clone(&paused),
            Arc::clone(&active),
            Arc::clone(&finished),
        );
        let handle = std::thread::Builder::new()
            .name("nv-record".into())
            .spawn(move || {
                let _ = emit(&snap.to_report());
                if let Some(DiskStatus::Low { seconds_left }) = disk_status {
                    let _ = emit(&Report::RecordingProgress {
                        frames: snap.frames,
                        rate: snap.rate,
                        disk_free_bytes: None,
                        disk_left_secs: Some(seconds_left),
                        disk_status: RecordingDiskStatus::Low,
                    });
                }
                writer_loop(
                    recorder,
                    device_names,
                    consumers,
                    cmd_rx,
                    paused_w,
                    active_w,
                    finished_w,
                    soundboard,
                    emit,
                );
            })
            .map_err(|e| err(format!("no thread for the recorder: {e}")))?;

        let wake = handle.thread().clone();
        let mut taps = Vec::with_capacity(devices.len());
        for (i, d) in devices.into_iter().enumerate() {
            taps.push((
                d.device,
                RecorderTap {
                    raw_tx: raw_txs[i].take(),
                    proc_tx: proc_txs[i].take(),
                    paused: Arc::clone(&paused),
                    active: Arc::clone(&active),
                    dropped_frames: Arc::clone(&dropped_frames),
                    wake: wake.clone(),
                    channels: d.channels,
                },
            ));
        }

        self.active_writer = Some(ActiveWriter {
            cmd_tx,
            dir: active_dir,
            tracks,
            rate: active_rate,
            paused,
            active,
            finished,
            dropped_frames,
            thread: Some(handle),
        });
        Ok(taps)
    }

    pub fn pause(&mut self, caller: Caller) -> Result<(), AudioError> {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return Err(err("cannot pause: nothing is recording"));
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        w.cmd_tx
            .send(WriterCmd::Pause {
                by: caller,
                ack: ack_tx,
            })
            .map_err(|_| err("recording writer thread stopped"))?;
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        ack_rx
            .recv()
            .map_err(|_| err("recording writer thread stopped"))?
    }

    pub fn resume(&mut self, caller: Caller, opts: ResumeOptions) -> Result<Resumed, AudioError> {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return Err(err("cannot resume: no take is open"));
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        w.cmd_tx
            .send(WriterCmd::Resume {
                by: caller,
                opts,
                ack: ack_tx,
            })
            .map_err(|_| err("recording writer thread stopped"))?;
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        ack_rx
            .recv()
            .map_err(|_| err("recording writer thread stopped"))?
    }

    /// Resumes a paused recording in Pick-up mode from `pick_up_from` with optional `preroll_secs`.
    pub fn resume_pick_up(
        &mut self,
        caller: Caller,
        pick_up_from: u64,
        preroll_secs: f32,
    ) -> Result<Resumed, AudioError> {
        self.resume(
            caller,
            ResumeOptions::pick_up(pick_up_from).with_preroll(preroll_secs),
        )
    }

    pub fn stop(&mut self, caller: Caller) -> Result<Stopped, AudioError> {
        self.reap_if_finished();
        let Some(mut w) = self.active_writer.take() else {
            return Err(err("cannot stop: nothing is recording"));
        };
        w.active.store(false, Ordering::SeqCst);
        let (ack_tx, ack_rx) = mpsc::channel();
        let send_res = w.cmd_tx.send(WriterCmd::Stop {
            by: caller,
            ack: ack_tx,
        });
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        let res = match send_res {
            Ok(()) => ack_rx
                .recv()
                .map_err(|_| err("recording writer thread stopped"))?,
            Err(_) => Err(err("recording writer thread already exited")),
        };
        if let Some(h) = w.thread.take() {
            let _ = h.join();
        }
        res
    }

    pub fn add_marker(&mut self, label: &str) -> Result<Marker, AudioError> {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return Err(err("cannot add a marker: no take is open"));
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        w.cmd_tx
            .send(WriterCmd::Marker {
                label: label.to_owned(),
                ack: ack_tx,
            })
            .map_err(|_| err("recording writer thread stopped"))?;
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        ack_rx
            .recv()
            .map_err(|_| err("recording writer thread stopped"))?
    }

    pub fn transmitter_dropout(
        &mut self,
        device: &str,
        tx: &str,
        dropped: bool,
        track: Option<usize>,
    ) -> Result<TxDropoutOutcome, AudioError> {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return Err(err("cannot record transmitter dropout: no take is open"));
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        w.cmd_tx
            .send(WriterCmd::TxDropout {
                device: device.to_owned(),
                tx: tx.to_owned(),
                dropped,
                track,
                ack: ack_tx,
            })
            .map_err(|_| err("recording writer thread stopped"))?;
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        ack_rx
            .recv()
            .map_err(|_| err("recording writer thread stopped"))?
    }

    pub fn set_auto_pause(&mut self, config: RecordingAutoPause) {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        if w.cmd_tx
            .send(WriterCmd::SetAutoPause {
                config: config.into(),
                ack: ack_tx,
            })
            .is_ok()
        {
            if let Some(h) = w.thread.as_ref() {
                h.thread().unpark();
            }
            let _ = ack_rx.recv();
        }
    }

    /// Notifies the writer thread that a capture device closed or disconnected.
    pub fn device_closed(&mut self, device: &str) {
        self.reap_if_finished();
        if let Some(w) = self.active_writer.as_ref() {
            let _ = w.cmd_tx.send(WriterCmd::DeviceClosed {
                device: device.to_owned(),
            });
            if let Some(h) = w.thread.as_ref() {
                h.thread().unpark();
            }
        }
    }

    /// Sends a [`SoundboardControl`] command to the active recording's [`SoundboardMixer`].
    pub fn send_soundboard(
        &mut self,
        ctrl: SoundboardControl,
        marker_label: Option<String>,
    ) -> Result<(), AudioError> {
        self.reap_if_finished();
        let Some(w) = self.active_writer.as_ref() else {
            return Err(err("no recording is active"));
        };
        w.cmd_tx
            .send(WriterCmd::SoundboardControl { ctrl, marker_label })
            .map_err(|_| err("recording writer thread stopped"))?;
        if let Some(h) = w.thread.as_ref() {
            h.thread().unpark();
        }
        Ok(())
    }
}

impl Drop for EngineRecorder {
    fn drop(&mut self) {
        if self.is_active() {
            let _ = self.stop(Caller::User);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn writer_loop<C: Clock + Clone, F: FnMut(&Report) -> bool>(
    mut recorder: Recorder<C>,
    device_names: Vec<String>,
    mut consumers: Vec<DeviceConsumer>,
    cmd_rx: mpsc::Receiver<WriterCmd>,
    paused: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    mut soundboard: Option<RecordingSoundboard>,
    mut emit: F,
) {
    let mut last_peaks_frames = recorder.frames();
    'outer: loop {
        // 1. Handle any pending control commands. What was said before a command is written first: a
        // slow disk can have left seconds of it in the rings, and it belongs to the take, before
        // the pause or the marker.
        while let Ok(cmd) = cmd_rx.try_recv() {
            if recorder.state() == TransportState::Recording {
                let ends = match cmd {
                    WriterCmd::Stop { .. } => {
                        active.store(false, Ordering::SeqCst);
                        true
                    }
                    WriterCmd::Pause { .. } => {
                        paused.store(true, Ordering::SeqCst);
                        true
                    }
                    _ => false,
                };
                if ends {
                    consumers
                        .iter_mut()
                        .flat_map(DeviceConsumer::rings)
                        .for_each(RingReader::end);
                }
                if !drain_consumers(&mut recorder, &mut consumers, &mut soundboard, &mut emit) {
                    active.store(false, Ordering::SeqCst);
                    break 'outer;
                }
            }
            match cmd {
                WriterCmd::Pause { by, ack } => {
                    paused.store(true, Ordering::SeqCst);
                    discard_all(&mut consumers);
                    let res = recorder.pause(by);
                    emit_losses(&mut recorder, &mut emit);
                    match &res {
                        Ok(snap) => {
                            let _ = emit(&snap.to_report());
                        }
                        Err(_) => {
                            paused.store(
                                recorder.state() == TransportState::Paused,
                                Ordering::SeqCst,
                            );
                        }
                    }
                    let _ = ack.send(res.map(|_| ()));
                }
                WriterCmd::Resume { by, opts, ack } => {
                    discard_all(&mut consumers);
                    let is_pick_up = opts.pick_up_from.is_some();
                    let res = recorder.resume(by, opts);
                    if let Ok((snap, resumed)) = &res {
                        paused.store(false, Ordering::SeqCst);
                        let _ = emit(&snap.to_report());
                        if is_pick_up {
                            let _ = emit(&Report::RecordingMarker {
                                frame: resumed.at,
                                kind: MarkerKind::User,
                                label: "Pick up".into(),
                            });
                        }
                    }
                    let _ = ack.send(res.map(|(_, r)| r));
                }
                WriterCmd::Stop { by, ack } => {
                    active.store(false, Ordering::SeqCst);
                    discard_all(&mut consumers);
                    let _ = ack.send(stop_and_report(&mut recorder, by, &mut emit));
                    break 'outer;
                }
                WriterCmd::Marker { label, ack } => {
                    let res = recorder.add_marker(&label);
                    if let Ok(m) = &res {
                        let _ = emit(&Report::RecordingMarker {
                            frame: m.frame,
                            kind: m.kind,
                            label: m.label.clone(),
                        });
                    }
                    let _ = ack.send(res);
                }
                WriterCmd::TxDropout {
                    device,
                    tx,
                    dropped,
                    track,
                    ack,
                } => {
                    let res = recorder.transmitter_dropout(&device, &tx, dropped, track);
                    if let Ok(out) = &res {
                        let _ = emit(&Report::RecordingMarker {
                            frame: out.marker.frame,
                            kind: out.marker.kind,
                            label: out.marker.label.clone(),
                        });
                        if let Some(note) = &out.auto_paused {
                            paused.store(true, Ordering::SeqCst);
                            discard_all(&mut consumers);
                            let _ = emit(&Report::RecordingState {
                                state: RecordingTransportState::Paused,
                                dir: recorder.take_dir().map(Path::to_path_buf),
                                frames: recorder.frames(),
                                rate: recorder.rate(),
                                auto_pause: Some(note.clone().into()),
                            });
                        }
                    }
                    let _ = ack.send(res);
                }
                WriterCmd::SetAutoPause { config, ack } => {
                    recorder.set_auto_pause(config);
                    let _ = ack.send(());
                }
                WriterCmd::DeviceClosed { device } => {
                    if let Some(idx) = device_names.iter().position(|n| *n == device) {
                        consumers[idx].closed = true;
                        if consumers.iter().all(|c| c.closed) {
                            active.store(false, Ordering::SeqCst);
                            let _ = stop_and_report(&mut recorder, Caller::User, &mut emit);
                            break 'outer;
                        }
                    }
                }
                WriterCmd::SoundboardControl { ctrl, marker_label } => {
                    if let Some(sb) = soundboard.as_mut() {
                        let started = sb.mixer.apply_control(ctrl);
                        if started
                            && let Some(label) = marker_label
                            && recorder.state() == TransportState::Recording
                        {
                            match recorder.add_soundboard_marker(&label) {
                                Ok(m) => {
                                    let _ = emit(&Report::RecordingMarker {
                                        frame: m.frame,
                                        kind: m.kind,
                                        label: m.label,
                                    });
                                }
                                Err(e) => {
                                    let _ = emit(&Report::RecordingError { message: e.0 });
                                }
                            }
                        }
                    }
                }
            }
        }

        // Detect devices whose capture thread exited unexpectedly (dropped rtrb producer).
        if stop_if_all_abandoned(&mut recorder, &mut consumers, &active, &mut emit) {
            break 'outer;
        }

        // 2. Drain audio frames from ringbuffers.
        if recorder.state() == TransportState::Recording {
            if !drain_consumers(&mut recorder, &mut consumers, &mut soundboard, &mut emit) {
                active.store(false, Ordering::SeqCst);
                break 'outer;
            }
            // Re-check abandoned producers immediately after draining their last buffered frames
            // so we stop right away instead of sleeping up to `flush_interval`.
            if stop_if_all_abandoned(&mut recorder, &mut consumers, &active, &mut emit) {
                break 'outer;
            }
        } else {
            discard_all(&mut consumers);
            // While paused, soundboard monitoring/audition still plays to Monitor without writing
            // any WAV frames (D17.20).
            if let Some(sb) = soundboard.as_mut() {
                tick_soundboard_chunk(sb, SOUNDBOARD_CHUNK_FRAMES, &mut emit);
            }
        }

        // 3. Periodic 1 s flush & 2 s sync + disk-space check (D17.13).
        let now = Instant::now();
        match recorder.tick_maintenance(now) {
            Ok(Some(m)) => {
                if m.flushed && m.auto_stopped.is_none() {
                    let cur_frames = recorder.frames();
                    if cur_frames > last_peaks_frames {
                        last_peaks_frames = cur_frames;
                        let _ = emit(&Report::RecordingPeaksGrew { frames: cur_frames });
                    }
                }
                if m.synced {
                    let disk_status = m
                        .disk_status
                        .map(Into::into)
                        .unwrap_or(RecordingDiskStatus::Ok);
                    let disk_left_secs = m.disk_status.map(|s| s.seconds_left());
                    let _ = emit(&Report::RecordingProgress {
                        frames: recorder.frames(),
                        rate: recorder.rate(),
                        disk_free_bytes: m.disk_free_bytes,
                        disk_left_secs,
                        disk_status,
                    });
                }
                if let Some(stopped) = m.auto_stopped {
                    active.store(false, Ordering::SeqCst);
                    emit_losses(&mut recorder, &mut emit);
                    let _ = emit(&Report::RecordingError {
                        message: "Recording stopped: the disk is almost full. Everything up to now is saved.".into(),
                    });
                    let _ = emit(&Report::RecordingState {
                        state: RecordingTransportState::Stopped,
                        dir: Some(stopped.dir),
                        frames: stopped.frames,
                        rate: recorder.rate(),
                        auto_pause: None,
                    });
                    break 'outer;
                }
            }
            Ok(None) => {}
            Err(e) => {
                active.store(false, Ordering::SeqCst);
                let _ = emit(&Report::RecordingError { message: e.0 });
                let _ = stop_and_report(&mut recorder, Caller::User, &mut emit);
                break 'outer;
            }
        }

        // 4. Park until unparked by audio/command or until next flush/sync deadline.
        if recorder.state() == TransportState::Recording {
            let next_flush = recorder.last_flush + recorder.config.flush_interval;
            let next_sync = recorder.last_sync + recorder.config.sync_interval;
            let deadline = next_flush.min(next_sync);
            let now = Instant::now();
            if deadline > now {
                std::thread::park_timeout(deadline - now);
            }
        } else if soundboard
            .as_ref()
            .is_some_and(|sb| sb.mixer.has_active_audio())
        {
            std::thread::park_timeout(Duration::from_millis(10));
        } else {
            std::thread::park();
        }
    }

    if let Some(mut sb) = soundboard.take() {
        if sb.was_active {
            let _ = emit(&Report::SoundboardState {
                bank_id: sb.bank_id.clone(),
                active: Vec::new(),
            });
            sb.was_active = false;
        }
        sb.active_voices.store(0, Ordering::Release);
        sb.return_mixer();
    }
    active.store(false, Ordering::SeqCst);
    finished.store(true, Ordering::Release);
}

fn tick_soundboard_chunk<F: FnMut(&Report) -> bool>(
    sb: &mut RecordingSoundboard,
    frames: usize,
    emit: &mut F,
) -> bool {
    let need = frames * 2;
    if sb.mix_scratch.len() < need {
        sb.mix_scratch.resize(need, 0.0);
    }
    if sb.mon_scratch.len() < need {
        sb.mon_scratch.resize(need, 0.0);
    }
    let act = sb
        .mixer
        .process(&mut sb.mix_scratch[..need], &mut sb.mon_scratch[..need]);
    sb.active_voices.store(act.active_voices, Ordering::Release);

    if let Some(tx) = sb.monitor_tx.as_mut() {
        let cur_slots = tx.slots();
        if cur_slots > sb.last_slots {
            sb.ever_drained = true;
        }
        if !tx.is_abandoned() && (act.monitor_has_audio || sb.ever_drained) && cur_slots >= need {
            if let Ok(mut wchunk) = tx.write_chunk(need) {
                let (a, b) = wchunk.as_mut_slices();
                let split = a.len().min(need);
                a[..split].copy_from_slice(&sb.mon_scratch[..split]);
                if split < need {
                    b[..need - split].copy_from_slice(&sb.mon_scratch[split..need]);
                }
                wchunk.commit_all();
            }
            sb.last_slots = tx.slots();
        }
    }

    let now = Instant::now();
    let report_interval = Duration::from_nanos(1_000_000_000 / nv_ipc::MAX_METER_RATE as u64);
    if act.active_voices > 0 {
        if !sb.was_active || now.duration_since(sb.last_report_at) >= report_interval {
            sb.mixer.collect_active_reports(&mut sb.active_reports);
            let _ = emit(&Report::SoundboardState {
                bank_id: sb.bank_id.clone(),
                active: sb.active_reports.clone(),
            });
            sb.last_report_at = now;
            sb.was_active = true;
        }
    } else if sb.was_active {
        let _ = emit(&Report::SoundboardState {
            bank_id: sb.bank_id.clone(),
            active: Vec::new(),
        });
        sb.was_active = false;
    }

    act.mix_has_audio
}

fn discard_all(consumers: &mut [DeviceConsumer]) {
    let rings = consumers.iter_mut().flat_map(DeviceConsumer::rings);
    rings.for_each(RingReader::discard);
}

/// Tells about the holes that are finished: in the engine's log and to the service.
fn emit_losses<C: Clock + Clone, F: FnMut(&Report) -> bool>(
    recorder: &mut Recorder<C>,
    emit: &mut F,
) {
    for report in recorder.take_loss_reports() {
        if let Report::RecordingSoundLost { frames, .. } = &report {
            eprintln!(
                "norse-voice-engine: {frames} audio frames did not fit and are silence in the take"
            );
        }
        let _ = emit(&report);
    }
}

fn stop_and_report<C: Clock + Clone, F: FnMut(&Report) -> bool>(
    recorder: &mut Recorder<C>,
    by: Caller,
    emit: &mut F,
) -> Result<Stopped, AudioError> {
    let res = recorder.stop(by);
    emit_losses(recorder, emit);
    if let Ok(stopped) = &res {
        let _ = emit(&Report::RecordingState {
            state: RecordingTransportState::Stopped,
            dir: Some(stopped.dir.clone()),
            frames: stopped.frames,
            rate: recorder.rate(),
            auto_pause: None,
        });
    }
    res
}

fn stop_if_all_abandoned<C: Clock + Clone, F: FnMut(&Report) -> bool>(
    recorder: &mut Recorder<C>,
    consumers: &mut [DeviceConsumer],
    active: &AtomicBool,
    emit: &mut F,
) -> bool {
    for c in consumers.iter_mut() {
        if !c.closed && c.is_abandoned() && c.available_frames() == 0 {
            c.closed = true;
        }
    }
    if consumers.iter().all(|c| c.closed) {
        active.store(false, Ordering::SeqCst);
        let _ = stop_and_report(recorder, Caller::User, emit);
        return true;
    }
    false
}

fn drain_consumers<C: Clock + Clone, F: FnMut(&Report) -> bool>(
    recorder: &mut Recorder<C>,
    consumers: &mut [DeviceConsumer],
    soundboard: &mut Option<RecordingSoundboard>,
    emit: &mut F,
) -> bool {
    loop {
        let avail = consumers
            .iter_mut()
            .filter(|c| !c.closed)
            .map(DeviceConsumer::available_frames)
            .min()
            .unwrap_or(0);
        if avail == 0 {
            return true;
        }
        let n = avail.min(WRITER_CHUNK_FRAMES);
        let mut silent = None;
        for c in consumers.iter_mut() {
            if c.closed {
                let samples = n * usize::from(c.channels.max(1));
                c.raw_buf.resize(samples, 0.0);
                c.raw_buf.fill(0.0);
                c.proc_buf.resize(samples, 0.0);
                c.proc_buf.fill(0.0);
            } else {
                silent = join(silent, c.pop_frames(n));
            }
        }
        let sb_has_mix = soundboard
            .as_mut()
            .is_some_and(|sb| tick_soundboard_chunk(sb, n, emit));
        let sb_slice = if sb_has_mix {
            soundboard.as_ref().map(|sb| &sb.mix_scratch[..n * 2])
        } else {
            None
        };
        let raw_refs: Vec<&[f32]> = consumers
            .iter()
            .map(|c| &c.raw_buf[..n * usize::from(c.channels.max(1))])
            .collect();
        let proc_refs: Vec<&[f32]> = consumers
            .iter()
            .map(|c| &c.proc_buf[..n * usize::from(c.channels.max(1))])
            .collect();
        let at = recorder.frames();
        let written = recorder
            .write_device_frames_with_soundboard(n, &raw_refs, &proc_refs, sb_slice)
            .and_then(|_| match silent {
                Some((from, to)) => recorder.note_lost(at + from as u64, (to - from) as u64),
                None => recorder.settle_hole(),
            });
        if let Err(e) = written {
            let _ = emit(&Report::RecordingError { message: e.0 });
            let _ = stop_and_report(recorder, Caller::User, emit);
            return false;
        }
        emit_losses(recorder, emit);
        if let Some(r) = recorder.take_mix_reading() {
            let _ = emit(&r.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SAMPLE_RATE;
    use nv_record::disk::STOP_BELOW_BYTES;
    use nv_record::peaks::{Pyramid, peaks_path, rebuild_from_wav};
    use nv_record::{CivilTime, ManualClock, TakeState};
    use std::f64::consts::TAU;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "nv-audio-rec-test-{}-{n}-{tag}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn start_civil() -> CivilTime {
        CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 19,
            minute: 30,
            second: 0,
        }
    }

    fn sine_stereo(frames: usize, hz: f64, dbfs: f64) -> Vec<f32> {
        let amp = 10f64.powf(dbfs / 20.0);
        (0..frames)
            .flat_map(|n| {
                let s = (amp * (TAU * hz * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                [s, s * 0.5]
            })
            .collect()
    }

    fn default_devices() -> Vec<DeviceAudioInput> {
        vec![DeviceAudioInput {
            device: "d".into(),
            rate: SAMPLE_RATE,
            channels: 2,
            mix: Arc::default(),
        }]
    }

    fn split_tracks() -> Vec<RecordingTrackSpec> {
        vec![
            RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "d", 0),
            RecordingTrackSpec::raw_mono("TX2", "02 TX2.wav", "d", 1),
            RecordingTrackSpec::mix("Mix", "Mix.wav", "d"),
        ]
    }

    fn free_space_ok() -> FreeSpaceProvider {
        Arc::new(|_| Ok(100_000_000_000))
    }

    #[test]
    fn pause_writes_zero_frames_to_wav_and_peaks() {
        let tmp = TmpDir::new("pause");
        let take_dir = tmp.path().join("take");
        let clock = ManualClock::new(start_civil());
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(clock.clone(), cfg);
        let t0 = Instant::now();
        rec.start(
            Caller::User,
            take_dir.clone(),
            "Pause Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            t0,
        )
        .unwrap();

        let block = sine_stereo(4_800, 1000.0, -20.0);
        assert_eq!(
            rec.write_device_frames(4_800, &[&block], &[&block])
                .unwrap(),
            4_800
        );

        rec.pause(Caller::User).unwrap();
        assert_eq!(rec.state(), TransportState::Paused);

        let sizes_before: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
            .iter()
            .map(|f| fs::metadata(take_dir.join(f)).unwrap().len())
            .collect();
        let peak_sizes_before: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
            .iter()
            .map(|f| fs::metadata(peaks_path(&take_dir, f)).unwrap().len())
            .collect();

        clock.advance_secs(5);
        // Writing during pause writes 0 frames and leaves WAV and peak files untouched.
        assert_eq!(
            rec.write_device_frames(4_800, &[&block], &[&block])
                .unwrap(),
            4_800
        );
        assert!(
            rec.tick_maintenance(t0 + Duration::from_secs(10))
                .unwrap()
                .is_none()
        );

        let sizes_after: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
            .iter()
            .map(|f| fs::metadata(take_dir.join(f)).unwrap().len())
            .collect();
        let peak_sizes_after: Vec<u64> = ["01 TX1.wav", "02 TX2.wav", "Mix.wav"]
            .iter()
            .map(|f| fs::metadata(peaks_path(&take_dir, f)).unwrap().len())
            .collect();
        assert_eq!(sizes_before, sizes_after);
        assert_eq!(peak_sizes_before, peak_sizes_after);

        // Resume and record another 4,800 frames -> total 9,600 frames.
        rec.resume(Caller::User, ResumeOptions::here()).unwrap();
        assert_eq!(
            rec.write_device_frames(4_800, &[&block], &[&block])
                .unwrap(),
            9_600
        );
        let stopped = rec.stop(Caller::User).unwrap();
        assert_eq!(stopped.frames, 9_600);

        for f in ["01 TX1.wav", "02 TX2.wav", "Mix.wav"] {
            let wav_dur = hound::WavReader::open(take_dir.join(f)).unwrap().duration();
            assert_eq!(wav_dur, 9_600, "{f}");
            let pyr = Pyramid::read(&peaks_path(&take_dir, f)).unwrap();
            assert!(pyr.complete);
            assert_eq!(pyr.frames, 9_600, "{f}");
        }
    }

    #[test]
    fn live_peaks_match_recorded_wav_audio() {
        let tmp = TmpDir::new("peaks");
        let take_dir = tmp.path().join("take");
        let clock = ManualClock::new(start_civil());
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(clock, cfg);
        rec.start(
            Caller::User,
            take_dir.clone(),
            "Peaks Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();

        let frames = 16_384;
        let audio = sine_stereo(frames, 1000.0, -20.0);
        rec.write_device_frames(frames, &[&audio], &[&audio])
            .unwrap();
        rec.stop(Caller::User).unwrap();

        // Mix (32-bit float) matches rebuilt pyramid bit-for-bit.
        let mix_live = Pyramid::read(&peaks_path(&take_dir, "Mix.wav")).unwrap();
        let mix_rebuilt = rebuild_from_wav(&take_dir.join("Mix.wav"), None, &mut |_, _| true)
            .unwrap()
            .unwrap();
        assert_eq!(mix_live, mix_rebuilt);
        // After the 1.5 ms (72-frame) mix limiter look-ahead delay, bucket 2 carries the sine peak.
        assert!(mix_live.peak(0, 2, 0).max > 1_000);

        // Raw 24-bit PCM matches rebuilt pyramid within 1 LSB quantization rounding.
        let tx1_live = Pyramid::read(&peaks_path(&take_dir, "01 TX1.wav")).unwrap();
        let tx1_rebuilt = rebuild_from_wav(&take_dir.join("01 TX1.wav"), None, &mut |_, _| true)
            .unwrap()
            .unwrap();
        assert_eq!(tx1_live.frames, tx1_rebuilt.frames);
        assert_eq!(tx1_live.levels.len(), tx1_rebuilt.levels.len());
        for (lvl_a, lvl_b) in tx1_live.levels.iter().zip(tx1_rebuilt.levels.iter()) {
            assert_eq!(lvl_a.len(), lvl_b.len());
            for (a, b) in lvl_a.iter().zip(lvl_b.iter()) {
                assert!((i32::from(a.min) - i32::from(b.min)).abs() <= 1);
                assert!((i32::from(a.max) - i32::from(b.max)).abs() <= 1);
                assert!((i32::from(a.rms) - i32::from(b.rms)).abs() <= 2);
            }
        }
    }

    #[test]
    fn two_second_sync_checks_disk_and_auto_stops_when_nearly_full() {
        let tmp = TmpDir::new("disk");
        let take_dir = tmp.path().join("take");
        let free = Arc::new(AtomicU64::new(100_000_000_000));
        let free_cl = Arc::clone(&free);
        let cfg = RecorderConfig {
            free_space: Arc::new(move |_| Ok(free_cl.load(Ordering::SeqCst))),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(ManualClock::new(start_civil()), cfg);
        let t0 = Instant::now();
        rec.start(
            Caller::User,
            take_dir.clone(),
            "Disk Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            t0,
        )
        .unwrap();

        let audio = sine_stereo(4_800, 440.0, -18.0);
        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();

        // At +1 s: header flush only, no sync.
        let m1 = rec
            .tick_maintenance(t0 + Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert!(m1.flushed);
        assert!(!m1.synced);

        // At +2 s: sync + disk Ok.
        let m2 = rec
            .tick_maintenance(t0 + Duration::from_secs(2))
            .unwrap()
            .unwrap();
        assert!(m2.synced);
        assert!(matches!(m2.disk_status, Some(DiskStatus::Ok { .. })));
        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.tracks[0].frames_synced, 4_800);

        // Lower disk space below 30 min -> DiskStatus::Low, still recording.
        let low_bytes = STOP_BELOW_BYTES + rec.bytes_per_second() * 600;
        free.store(low_bytes, Ordering::SeqCst);
        let m3 = rec
            .tick_maintenance(t0 + Duration::from_secs(4))
            .unwrap()
            .unwrap();
        assert!(matches!(m3.disk_status, Some(DiskStatus::Low { .. })));
        assert!(m3.auto_stopped.is_none());
        assert_eq!(rec.state(), TransportState::Recording);

        // Lower disk space below 500 MB -> DiskStatus::Stop, cleanly stops & completes take.
        free.store(STOP_BELOW_BYTES - 1, Ordering::SeqCst);
        let m4 = rec
            .tick_maintenance(t0 + Duration::from_secs(6))
            .unwrap()
            .unwrap();
        assert!(matches!(m4.disk_status, Some(DiskStatus::Stop { .. })));
        assert_eq!(m4.auto_stopped.unwrap().frames, 4_800);
        assert_eq!(rec.state(), TransportState::Stopped);
        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.state, TakeState::Complete);

        // Starting when already under 500 MB is refused cleanly.
        let blocked_dir = tmp.path().join("blocked");
        let err = rec
            .start(
                Caller::User,
                blocked_dir.clone(),
                "Blocked".into(),
                SAMPLE_RATE,
                default_devices(),
                split_tracks(),
                0.0,
                None,
                t0 + Duration::from_secs(7),
            )
            .unwrap_err();
        assert!(err.0.contains("500 MB"), "{err}");
        assert!(!blocked_dir.join(nv_record::JOURNAL_FILE).exists());
    }

    #[test]
    fn transmitter_dropout_writes_markers_silence_and_auto_pauses() {
        // 1. Auto-pause off: writes TxDropped/TxBack markers and silence on dropped track.
        let tmp = TmpDir::new("tx-silence");
        let take_dir = tmp.path().join("take");
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            auto_pause: AutoPauseConfig {
                tx_dropout: false,
                silence_secs: None,
                script_end: false,
            },
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(ManualClock::new(start_civil()), cfg);
        rec.start(
            Caller::User,
            take_dir.clone(),
            "TX Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();

        let audio = sine_stereo(4_800, 1000.0, -12.0);
        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();

        let drop_out = rec.transmitter_dropout("d", "TX2", true, Some(1)).unwrap();
        assert_eq!(drop_out.marker.frame, 4_800);
        assert_eq!(drop_out.marker.kind, MarkerKind::TxDropped);
        assert_eq!(drop_out.marker.label, "TX2 dropped");
        assert!(drop_out.auto_paused.is_none());

        // Write 4,800 frames while TX2 is dropped: TX2 WAV receives digital silence.
        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();

        let back_out = rec.transmitter_dropout("d", "TX2", false, Some(1)).unwrap();
        assert_eq!(back_out.marker.frame, 9_600);
        assert_eq!(back_out.marker.kind, MarkerKind::TxBack);
        assert_eq!(back_out.marker.label, "TX2 back");

        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();
        rec.stop(Caller::User).unwrap();

        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.markers.len(), 2);
        assert_eq!(j.markers[0].kind, MarkerKind::TxDropped);
        assert_eq!(j.markers[0].frame, 4_800);
        assert_eq!(j.markers[1].kind, MarkerKind::TxBack);
        assert_eq!(j.markers[1].frame, 9_600);

        let tx2_samples: Vec<i32> = hound::WavReader::open(take_dir.join("02 TX2.wav"))
            .unwrap()
            .samples::<i32>()
            .map(|s| s.unwrap())
            .collect();
        assert_eq!(tx2_samples.len(), 14_400);
        assert!(tx2_samples[..4_800].iter().any(|&s| s != 0));
        assert!(tx2_samples[4_800..9_600].iter().all(|&s| s == 0));
        assert!(tx2_samples[9_600..].iter().any(|&s| s != 0));

        // 2. Auto-pause on: transmitter dropout pauses immediately and records TxDropped marker.
        let take_ap = tmp.path().join("take-ap");
        let cfg_ap = RecorderConfig {
            free_space: free_space_ok(),
            auto_pause: AutoPauseConfig {
                tx_dropout: true,
                silence_secs: None,
                script_end: false,
            },
            ..RecorderConfig::default()
        };
        let mut rec_ap = Recorder::new(ManualClock::new(start_civil()), cfg_ap);
        rec_ap
            .start(
                Caller::User,
                take_ap.clone(),
                "TX AP".into(),
                SAMPLE_RATE,
                default_devices(),
                split_tracks(),
                0.0,
                None,
                Instant::now(),
            )
            .unwrap();
        rec_ap
            .write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();
        let ap_out = rec_ap
            .transmitter_dropout("d", "TX1", true, Some(0))
            .unwrap();
        assert!(ap_out.auto_paused.is_some());
        assert_eq!(rec_ap.state(), TransportState::Paused);
        rec_ap.stop(Caller::User).unwrap();
        let j_ap = Journal::read(&take_ap).unwrap();
        assert!(
            j_ap.markers
                .iter()
                .any(|m| m.kind == MarkerKind::TxDropped && m.label == "TX1 dropped")
        );
    }

    /// A merged receiver's voice is in the mix once, and goes on from the other channel when the
    /// first one's transmitter drops out. The rest is the other modes and the faders.
    #[test]
    fn the_mix_follows_the_channel_use_the_drop_outs_and_the_faders() {
        let tmp = TmpDir::new("one-voice");
        let take_dir = tmp.path().join("take");
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            auto_pause: AutoPauseConfig {
                tx_dropout: false,
                silence_secs: None,
                script_end: false,
            },
            ..RecorderConfig::default()
        };
        let fader = Arc::clone(&cfg.mix_fader);
        let mut rec = Recorder::new(ManualClock::new(start_civil()), cfg);
        let devices = default_devices();
        let mix = Arc::clone(&devices[0].mix);
        mix.set_channel_use(ChannelUse::OneVoice);
        rec.start(
            Caller::User,
            take_dir.clone(),
            "One voice".into(),
            SAMPLE_RATE,
            devices,
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();
        let audio = vec![0.1f32; 2 * 4_800];
        let write = |rec: &mut Recorder<ManualClock>| {
            rec.write_device_frames(4_800, &[&audio], &[&audio])
                .unwrap();
        };
        write(&mut rec);
        rec.transmitter_dropout("d", "TX1", true, Some(0)).unwrap();
        write(&mut rec);
        rec.transmitter_dropout("d", "TX1", false, Some(0)).unwrap();
        mix.set_channel_use(ChannelUse::Separate);
        write(&mut rec);
        // Two equal channels of one microphone are as loud as one.
        mix.set_channel_use(ChannelUse::Linked);
        write(&mut rec);
        // The second voice out, the first one 6 dB down; then the whole mix 6 dB down too.
        mix.set_channel_use(ChannelUse::Separate);
        mix.set_strip(1, 0.0, 0.0, true);
        mix.set_strip(0, -6.0206, 0.0, false);
        write(&mut rec);
        fader.set(-6.0206);
        write(&mut rec);
        rec.stop(Caller::User).unwrap();

        let mixed: Vec<f32> = hound::WavReader::open(take_dir.join("Mix.wav"))
            .unwrap()
            .samples::<f32>()
            .step_by(2)
            .map(Result::unwrap)
            .collect();
        let side = 0.1 * std::f32::consts::FRAC_1_SQRT_2;
        let want = [1.0, 1.0, 2.0, 1.0, 0.5, 0.25];
        for (block, voices) in want.into_iter().enumerate() {
            let at = 4_800 * block + 4_700;
            let got = mixed[at] / side;
            assert!((got - voices).abs() < 0.01, "{got} voices at {at}");
        }
    }

    /// F6: two voices panned hard left and right, measured where the mix is made, differ from
    /// the old estimate (the loudest channel's own loudness plus the faders).
    fn two_voice_take(tag: &str, left_db: f64, right_db: f64, pan: f32) -> Vec<MixReading> {
        let tmp = TmpDir::new(tag);
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(ManualClock::new(start_civil()), cfg);
        let devices = default_devices();
        devices[0].mix.set_strip(0, 0.0, -pan, false);
        devices[0].mix.set_strip(1, 0.0, pan, false);
        rec.start(
            Caller::User,
            tmp.path().join("take"),
            "Two voices".into(),
            SAMPLE_RATE,
            devices,
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();
        let (a, b) = (10f64.powf(left_db / 20.0), 10f64.powf(right_db / 20.0));
        let mut readings = Vec::new();
        // 4 s, so the 3 s short-term loudness is full.
        for block in 0..40 {
            let audio: Vec<f32> = (0..4_800)
                .flat_map(|i| {
                    let t = (block * 4_800 + i) as f64 / f64::from(SAMPLE_RATE);
                    [
                        (a * (TAU * 1000.0 * t).sin()) as f32,
                        (b * (TAU * 1000.0 * t).sin()) as f32,
                    ]
                })
                .collect();
            rec.write_device_frames(4_800, &[&audio], &[&audio])
                .unwrap();
            readings.extend(rec.take_mix_reading());
        }
        rec.stop(Caller::User).unwrap();
        readings
    }

    #[test]
    fn the_mix_meter_measures_the_panned_sum_not_the_loudest_channel() {
        let readings = two_voice_take("mix-meter-pan", -20.0, -26.0, 1.0);
        // One reading per 1/10 s of audio.
        assert_eq!(readings.len(), 40);
        let r = readings.last().unwrap();
        // The old estimate: the loudest channel's own (dual mono) loudness, -20 LUFS for a
        // 1 kHz sine at -20 dBFS. Measured, each voice is on one speaker only: -23 and -29
        // LUFS, together about -22 LUFS.
        let mut channel_meter = nv_dsp::Meter::new(1, SAMPLE_RATE).unwrap();
        let loud: Vec<f32> = (0..48_000)
            .map(|i| (0.1 * (TAU * 1000.0 * i as f64 / 48_000.0).sin()) as f32)
            .collect();
        channel_meter.process(&loud);
        let estimate = channel_meter.read()[0].momentary_lufs;
        assert!((estimate + 20.0).abs() < 0.3, "{estimate}");
        assert!((r.lufs_m + 22.0).abs() < 0.4, "{r:?}");
        assert!((r.lufs_s + 22.0).abs() < 0.4, "{r:?}");
        assert!((r.lufs_i + 22.0).abs() < 0.4, "{r:?}");
        assert!(
            estimate - r.lufs_m > 1.5,
            "measured {r:?}, estimate {estimate}"
        );
        // Peak and RMS are the louder side's: hard left at unity.
        assert!((r.peak_db + 20.0).abs() < 0.2, "{r:?}");
        assert!((r.rms_db + 23.0).abs() < 0.2, "{r:?}");
        assert_eq!(r.limiter_db, 0.0, "{r:?}");

        // Both in the middle: the sides add up, 3 dB under each voice per side (constant
        // power), the loud one +6 dB with the same tone on both channels.
        let mid = two_voice_take("mix-meter-mid", -20.0, -20.0, 0.0);
        let r = mid.last().unwrap();
        assert!((r.peak_db - (-20.0 + 6.0206 - 3.0103)).abs() < 0.2, "{r:?}");
    }

    #[test]
    fn the_mix_meter_reports_the_mix_limiters_gain_reduction_when_the_mix_is_too_loud() {
        // Two voices at -3 dBFS in the middle sum to 0 dBFS per side, over the -1 dB ceiling.
        let readings = two_voice_take("mix-meter-gr", -3.0, -3.0, 0.0);
        let r = readings.last().unwrap();
        assert!(r.limiter_db < -0.5, "{r:?}");
        assert!(r.peak_db <= -0.9, "{r:?}");
        // A quiet mix leaves it alone.
        let quiet = two_voice_take("mix-meter-quiet", -20.0, -20.0, 0.0);
        assert!(quiet.iter().all(|r| r.limiter_db == 0.0), "{quiet:?}");
    }

    #[test]
    fn agent_cannot_start_or_resume_and_continue_take_appends() {
        let tmp = TmpDir::new("agent-continue");
        let take_dir = tmp.path().join("take");
        let clock = ManualClock::new(start_civil());
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(clock.clone(), cfg);

        let err = rec
            .start(
                Caller::Agent,
                take_dir.clone(),
                "Agent Denied".into(),
                SAMPLE_RATE,
                default_devices(),
                split_tracks(),
                0.0,
                None,
                Instant::now(),
            )
            .unwrap_err();
        assert!(err.0.contains("confirmation"), "{err}");

        rec.start(
            Caller::User,
            take_dir.clone(),
            "Continue Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();
        let audio = sine_stereo(4_800, 1000.0, -18.0);
        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();

        // Agent CAN pause.
        rec.pause(Caller::Agent).unwrap();
        assert_eq!(rec.state(), TransportState::Paused);

        // Agent CANNOT resume.
        let err = rec
            .resume(Caller::Agent, ResumeOptions::here())
            .unwrap_err();
        assert!(err.0.contains("confirmation"), "{err}");

        rec.resume(Caller::User, ResumeOptions::here()).unwrap();
        rec.stop(Caller::Agent).unwrap();

        // Continue the stopped take later.
        clock.advance_secs(120);
        rec.continue_take(
            Caller::User,
            &take_dir,
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            None,
            false,
            Instant::now(),
        )
        .unwrap();
        rec.write_device_frames(4_800, &[&audio], &[&audio])
            .unwrap();
        let stopped = rec.stop(Caller::User).unwrap();
        assert_eq!(stopped.frames, 9_600);
        let j = Journal::read(&take_dir).unwrap();
        assert_eq!(j.pauses.len(), 2);
        assert_eq!(j.pauses[0].reason, "agent");
        assert_eq!(j.pauses[1].reason, "continued");

        // Peaks were preserved and extended across the continue boundary (9,600 frames total,
        // matching rebuild_from_wav).
        let mix_live = Pyramid::read(&peaks_path(&take_dir, "Mix.wav")).unwrap();
        let mix_rebuilt = rebuild_from_wav(&take_dir.join("Mix.wav"), None, &mut |_, _| true)
            .unwrap()
            .unwrap();
        assert_eq!(mix_live.frames, 9_600);
        assert_eq!(mix_live, mix_rebuilt);
    }

    #[test]
    fn resume_pick_up_creates_retake_handle_cuts_splice_marker_and_preroll() {
        let tmp = TmpDir::new("pickup-rec");
        let take_dir = tmp.path().join("take");
        let clock = ManualClock::new(start_civil());
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };
        let mut rec = Recorder::new(clock.clone(), cfg);
        rec.start(
            Caller::User,
            take_dir.clone(),
            "Pick up Test".into(),
            SAMPLE_RATE,
            default_devices(),
            split_tracks(),
            0.0,
            None,
            Instant::now(),
        )
        .unwrap();

        let audio = sine_stereo(48_000, 1000.0, -18.0); // 1.0 s
        rec.write_device_frames(48_000, &[&audio], &[&audio])
            .unwrap();
        rec.pause(Caller::User).unwrap();
        clock.advance_secs(2);

        // Pick up from 0.5 s (frame 24_000) with 0.25 s (12_000 frame) pre-roll.
        let (snap, resumed) = rec.resume_pick_up(Caller::User, 24_000, 0.25).unwrap();
        assert_eq!(snap.state, TransportState::Recording);
        assert_eq!(resumed.at, 48_000);
        assert_eq!(
            resumed.preroll,
            Some(PreRoll {
                from: 12_000,
                frames: 12_000
            })
        );

        // Write 24_000 frames (0.5 s): first 12_000 frames settle as handle cut [48_000..60_000).
        rec.write_device_frames(24_000, &[&audio[..24_000 * 2]], &[&audio[..24_000 * 2]])
            .unwrap();
        let stopped = rec.stop(Caller::User).unwrap();
        assert_eq!(stopped.frames, 72_000);

        let j = Journal::read(&take_dir).unwrap();
        assert!(
            j.markers
                .iter()
                .any(|m| m.frame == 48_000 && m.kind == MarkerKind::User && m.label == "Pick up")
        );
        let edits = nv_record::EditList::open(&take_dir, SAMPLE_RATE).unwrap();
        assert_eq!(edits.cuts().len(), 2);
        assert_eq!(
            (
                edits.cuts()[0].from,
                edits.cuts()[0].to,
                edits.cuts()[0].why.as_str()
            ),
            (24_000, 48_000, "retake")
        );
        assert_eq!(
            (
                edits.cuts()[1].from,
                edits.cuts()[1].to,
                edits.cuts()[1].why.as_str()
            ),
            (48_000, 60_000, "handle")
        );
    }

    #[test]
    fn engine_recorder_surfaces_overflow_drops_and_stops_immediately_when_tap_abandons() {
        let tmp = TmpDir::new("overflow-abandon");
        let take_dir = tmp.path().join("take");
        let clock = ManualClock::new(start_civil());
        let cfg = RecorderConfig {
            free_space: free_space_ok(),
            ..RecorderConfig::default()
        };

        let (rep_tx, rep_rx) = std::sync::mpsc::channel();
        let mut er = EngineRecorder::new();
        let mut taps = er
            .start_with_clock(
                clock,
                Caller::User,
                take_dir.clone(),
                "Overflow Test".into(),
                SAMPLE_RATE,
                default_devices(),
                vec![RecordingTrackSpec::raw_mono("Mic", "01 Mic.wav", "d", 0)],
                0.0,
                None,
                cfg,
                move |r| rep_tx.send(r.clone()).is_ok(),
            )
            .unwrap();
        let (_, mut tap) = taps.pop().unwrap();

        // Push more than RECORDING_RING_FRAMES in one call so rtrb overflows without blocking.
        let oversized = vec![0.1f32; (RECORDING_RING_FRAMES + 2048) * 2];
        tap.push_raw(&oversized);
        assert_eq!(tap.dropped_frames(), (RECORDING_RING_FRAMES + 2048) as u64);
        assert_eq!(er.dropped_frames(), (RECORDING_RING_FRAMES + 2048) as u64);

        // Push a small valid chunk so the take records some frames, then drop the tap.
        let ok_audio = sine_stereo(4_800, 1000.0, -20.0);
        tap.push_raw(&ok_audio);
        let t_drop = Instant::now();
        drop(tap);

        // The writer thread should drain the valid chunk and stop at once
        // (it writes ten seconds of silence for the lost chunk first).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stopped = false;
        while Instant::now() < deadline {
            if let Ok(Report::RecordingState {
                state: RecordingTransportState::Stopped,
                frames,
                ..
            }) = rep_rx.recv_timeout(Duration::from_millis(20))
            {
                assert_eq!(frames, (RECORDING_RING_FRAMES + 2048 + 4_800) as u64);
                stopped = true;
                break;
            }
        }
        assert!(
            stopped,
            "expected immediate stop after tap abandonment (elapsed {:?})",
            t_drop.elapsed()
        );
        // The writer says it stopped just before its thread ends.
        while er.is_active() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!er.is_active());
    }

    /// Frames in each block the tests below push.
    const BLOCK: usize = 480;

    /// A sample that says when it was said: a new value for each block, never silence.
    fn stamp(frame: u64) -> f32 {
        (1 + frame / BLOCK as u64 % 1_000) as f32 / 4_000.0
    }

    /// Two microphones recorded to a track each and the mix, on a disk that can be made to hang.
    struct SlowDisk {
        dir: PathBuf,
        recorder: EngineRecorder,
        taps: Vec<RecorderTap>,
        hangs: Arc<AtomicBool>,
        reports: mpsc::Receiver<Report>,
        /// Frames said so far.
        said: u64,
        _tmp: TmpDir,
    }

    impl SlowDisk {
        fn start(tag: &str) -> SlowDisk {
            let tmp = TmpDir::new(tag);
            let dir = tmp.path().join("take");
            let cfg = RecorderConfig {
                free_space: free_space_ok(),
                ..RecorderConfig::default()
            };
            let hangs = Arc::new(AtomicBool::new(false));
            let hung = Arc::clone(&hangs);
            let (tx, reports) = mpsc::channel();
            let mut recorder = EngineRecorder::new();
            let taps = recorder.start_with_clock(
                ManualClock::new(start_civil()),
                Caller::User,
                dir.clone(),
                "Slow disk".into(),
                SAMPLE_RATE,
                ["a", "b"]
                    .map(|device| DeviceAudioInput {
                        device: device.into(),
                        rate: SAMPLE_RATE,
                        channels: 1,
                        mix: Arc::default(),
                    })
                    .into(),
                vec![
                    RecordingTrackSpec::raw_mono("A", "01 A.wav", "a", 0),
                    RecordingTrackSpec::raw_mono("B", "02 B.wav", "b", 0),
                    // No device: the mix of all of them.
                    RecordingTrackSpec::mix("Mix", "Mix.wav", ""),
                ],
                0.0,
                None,
                cfg,
                move |r| {
                    while hung.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    tx.send(r.clone()).is_ok()
                },
            );
            let taps = taps.unwrap();
            assert_eq!((taps[0].0.as_str(), taps[1].0.as_str()), ("a", "b"));
            SlowDisk {
                dir,
                recorder,
                taps: taps.into_iter().map(|(_, tap)| tap).collect(),
                hangs,
                reports,
                said: 0,
                _tmp: tmp,
            }
        }

        /// The disk hangs from now on: the writer thread is held in its next report.
        fn hang(&mut self) {
            std::thread::sleep(Duration::from_millis(500)); // it has written all so far
            self.hangs.store(true, Ordering::Release);
            // Ten readings of the mix a second: the next one holds the writer.
            self.say(0.5);
            std::thread::sleep(Duration::from_millis(50));
        }

        fn work_again(&self) {
            self.hangs.store(false, Ordering::Release);
        }

        /// Both people talk for `secs`, faster than time goes.
        fn say(&mut self, secs: f64) {
            let end = self.said + (secs * f64::from(SAMPLE_RATE)) as u64;
            while self.said < end {
                let block = vec![stamp(self.said); BLOCK];
                for tap in &mut self.taps {
                    tap.push_raw(&block);
                    tap.push_processed(&block);
                }
                self.said += BLOCK as u64;
            }
        }

        /// Stops and returns the markers and the lost frames told about.
        fn stop(&mut self) -> (Vec<nv_record::Marker>, Vec<(u64, u64)>) {
            let stopped = self.recorder.stop(Caller::User).unwrap();
            assert_eq!(stopped.frames, self.said, "the take is as long as it took");
            let told = self.reports.try_iter().filter_map(|r| match r {
                Report::RecordingSoundLost {
                    frames,
                    total_frames,
                } => Some((frames, total_frames)),
                _ => None,
            });
            let told = told.collect();
            (Journal::read(&self.dir).unwrap().markers, told)
        }

        /// The silent frames of each track, after checking that every other frame is the one that
        /// was said then.
        fn silent(&self) -> [u64; 3] {
            /// The mix limiter looks 1.5 ms ahead, so the mix is that much late.
            const LOOKAHEAD: usize = 72;
            // Two voices in the middle, on each side.
            let mixed = 2.0 * std::f32::consts::FRAC_1_SQRT_2;
            [
                ("01 A.wav", 1, 1.0, 0),
                ("02 B.wav", 1, 1.0, 0),
                ("Mix.wav", 2, mixed, LOOKAHEAD),
            ]
            .map(|(file, channels, gain, late)| {
                let mut wav = hound::WavReader::open(self.dir.join(file)).unwrap();
                let full = match wav.spec().sample_format {
                    hound::SampleFormat::Float => 1.0,
                    hound::SampleFormat::Int => (1i64 << (wav.spec().bits_per_sample - 1)) as f32,
                };
                let samples: Vec<f32> = if full == 1.0 {
                    wav.samples::<f32>().map(Result::unwrap).collect()
                } else {
                    let ints = wav.samples::<i32>().map(Result::unwrap);
                    ints.map(|s| s as f32 / full).collect()
                };
                let mut silent = 0;
                let said = samples.iter().step_by(channels).skip(late);
                for (frame, &got) in said.enumerate() {
                    let want = stamp(frame as u64) * gain;
                    if got == 0.0 {
                        silent += 1;
                    } else {
                        // In the mix one microphone can be missing while the other is there.
                        let half = channels == 2 && (got - want / 2.0).abs() < 1e-4;
                        assert!(
                            half || (got - want).abs() < 1e-4,
                            "{file}: {got} at {frame}, not {want}"
                        );
                    }
                }
                silent
            })
        }
    }

    #[test]
    fn a_disk_that_hangs_for_eight_seconds_loses_nothing() {
        let mut disk = SlowDisk::start("slow-8");
        disk.say(1.0);
        disk.hang();
        disk.say(8.0);
        disk.work_again();
        std::thread::sleep(Duration::from_millis(1500));
        disk.say(1.0);
        let (markers, told) = disk.stop();
        assert_eq!(disk.silent(), [0, 0, 0]);
        assert!(markers.is_empty(), "{markers:?}");
        assert!(told.is_empty(), "{told:?}");
        assert_eq!(disk.recorder.dropped_frames(), 0);
    }

    #[test]
    fn sound_that_does_not_fit_becomes_silence_in_its_place_and_is_told() {
        let mut disk = SlowDisk::start("slow-14");
        disk.say(1.0);
        disk.hang();
        disk.say(14.0);
        disk.work_again();
        // Time for the writer to empty the rings, then ordinary talk.
        std::thread::sleep(Duration::from_millis(1500));
        disk.say(3.0);
        let (markers, told) = disk.stop();

        // About four and a half of the fourteen and a half seconds did not fit, on every track.
        let rate = u64::from(SAMPLE_RATE);
        for silent in disk.silent() {
            assert!((4 * rate..6 * rate).contains(&silent), "{silent}");
        }
        assert_eq!(markers.len(), 1, "{markers:?}");
        let hole = &markers[0];
        assert_eq!(hole.kind, MarkerKind::Dropout);
        assert!((10 * rate..13 * rate).contains(&hole.frame), "{hole:?}");
        assert!(hole.label.starts_with("Sound lost ("), "{hole:?}");
        let [(frames, total)] = told[..] else {
            panic!("{told:?}");
        };
        assert_eq!(frames, total);
        assert!((4 * rate..6 * rate).contains(&frames), "{frames}");
    }

    #[test]
    fn sound_lost_right_before_stop_is_still_counted() {
        let mut disk = SlowDisk::start("slow-stop");
        disk.say(1.0);
        disk.hang();
        disk.say(14.0);
        let hangs = Arc::clone(&disk.hangs);
        let soon = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            hangs.store(false, Ordering::Release);
        });
        let (markers, told) = disk.stop();
        soon.join().unwrap();
        disk.silent();
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(told.len(), 1, "{told:?}");
    }

    #[test]
    fn sound_the_capture_lost_moves_nothing_after_it() {
        let mut disk = SlowDisk::start("slow-capture");
        disk.say(1.0);
        // The second microphone's stream lost half a second before the pump read it.
        let lost = u64::from(SAMPLE_RATE) / 2;
        let from = disk.said;
        while disk.said < from + lost {
            let block = vec![stamp(disk.said); BLOCK];
            disk.taps[0].push_raw(&block);
            disk.taps[0].push_processed(&block);
            disk.said += BLOCK as u64;
        }
        disk.taps[1].push_lost(lost);
        disk.say(2.0);
        let (markers, told) = disk.stop();
        assert_eq!(disk.silent(), [0, lost, 0]);
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(markers[0].frame, from);
        assert_eq!(markers[0].label, "Sound lost (0.5 s)");
        assert_eq!(told, [(lost, lost)]);
    }
}
