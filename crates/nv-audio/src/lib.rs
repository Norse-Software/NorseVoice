//! Norse Voice: the audio engine, `norse-voice-engine` (D17, research 04 section 2).
//!
//! The engine is an ordinary PipeWire client in its own process. `norse-voiced` starts it when a
//! client asks for meters and stops it when no client needs it any more, so nothing of it exists
//! while nothing is metered. A crash in the engine (a panic in a PipeWire callback aborts the
//! process) costs only the audio: the service sees it, tells the clients and counts it against
//! the RustGuard breaker of `audio.engine`; the devices' HID control goes on.
//!
//! # Never touches more than it reads
//!
//! The engine only captures. It never asks for exclusive access, never writes ALSA settings,
//! never forces the graph's quantum or rate (it only asks for a latency, which PipeWire may
//! ignore), and never moves to another device when its own goes away (`node.dont-reconnect`). It
//! opens a device's node only when the node's PipeWire device matches the USB device the service
//! names (vendor, product and sysfs port); it never falls back to the default microphone.
//!
//! # The engine protocol
//!
//! The service and the engine talk over the engine's **standard input and output**, one JSON
//! object per line ([`proto`], with the same line codec as `nv-ipc`). Standard error is the
//! engine's log and goes wherever the service's goes (the journal). Why pipes and not a socket:
//!
//! * Nothing to secure or clean up: there is no socket file, so no other process can talk to
//!   the engine (it has no public interface, D3), and no file is left behind after a crash.
//! * The lifetime is the pipe's. The service closing the engine's standard input is the order to
//!   stop; the engine's standard output reaching its end is how the service learns that the
//!   engine stopped or crashed. If the service itself dies, the engine sees the end of its input
//!   and stops too, so it is never left running on its own.
//! * No unsafe code and no file-descriptor passing: `std::process` sets the pipes up.
//!
//! The service sends [`proto::Command`]s; the engine answers with [`proto::Report`]s, starting
//! with [`proto::Report::Ready`].
//!
//! # Backends
//!
//! The engine is written against [`AudioBackend`]. [`fake::FakeBackend`] makes synthetic signals
//! on a fixed clock and needs no PipeWire; every test uses it. [`PwBackend`] (feature
//! `pipewire`, on by default) is the real one. Each capture runs a per-channel [`nv_dsp::AbChain`]
//! (with click-free A/B switching) and [`nv_dsp::Meter`] at [`SAMPLE_RATE`] (48 kHz).

pub mod backend;
pub mod dsp;
pub mod engine;
pub mod fake;
pub mod gain;
pub mod loopback;
mod meter;
mod mix_bus;
mod mix_meter;
pub mod monitor;
pub mod playback;
pub mod proto;
#[cfg(feature = "pipewire")]
mod pw;
pub mod recorder;
pub mod soundboard;
pub mod voice_mix;

pub use backend::{
    AudioBackend, AudioError, BackendInfo, Capture, Format, MonitorSink, Node, VirtualSource,
};
pub use dsp::{AudioProcessor, ChannelProcessor, DspOutbox, DspUpdate};
pub use loopback::{
    DEFAULT_CHIRP_DURATION_MS, DEFAULT_CHIRP_F0_HZ, DEFAULT_CHIRP_F1_HZ, DEFAULT_CHIRP_LEVEL_DB,
    DEFAULT_MAX_LATENCY_MS, EngineLoopback, LoopbackConfig, LoopbackDone, LoopbackResult,
    LoopbackTap, MIN_CORRELATION_CONFIDENCE, MIN_PEAK_SNR_DB, analyze_loopback, generate_log_chirp,
    measure_loopback,
};
pub use mix_meter::MixReading;
pub use monitor::{
    BluetoothProfile, DEFAULT_MONITOR_LEVEL_DB, DEFAULT_MONITOR_QUANTUM, FEEDBACK_HIGH_HOLD_MS,
    FEEDBACK_HIGH_LEVEL_DB, FEEDBACK_HOWL_HOLD_MS, FEEDBACK_HOWL_LEVEL_DB, FeedbackGuard,
    LOWER_DELAY_QUANTUM, LatencyBreakdown, MAX_MONITOR_LEVEL_DB, MIN_MONITOR_LEVEL_DB,
    MONITOR_RING_FRAMES, MonitorBridge, MonitorConfig, MonitorControl, MonitorMode, OutputInfo,
    SOFT_START_MS, SOFT_STOP_MS, SoftStartRamp, lower_delay_fallback_warning, no_realtime_warning,
    pull_from_ring, quantum_warning,
};
pub use playback::{
    DEFAULT_CUT_FADE_MS, DEFAULT_ROOM_TONE_FADE_MS, EditedAudioSource, EnginePlayback,
    PlaybackConfig, ROOM_TONE_FILE, TakeWavReader,
};
#[cfg(feature = "pipewire")]
pub use pw::PwBackend;
pub use recorder::{
    ContinuedTaps, DeviceAudioInput, EngineRecorder, FLUSH_INTERVAL, FreeSpaceProvider,
    MaintenanceOutcome, MixLimiterControl, RECORDING_RING_FRAMES, Recorder, RecorderConfig,
    RecorderTap, RecordingSnapshot, SYNC_INTERVAL, TxDropoutOutcome,
};
pub use soundboard::{
    DEFAULT_FADE_IN_MS as SOUNDBOARD_DEFAULT_FADE_IN_MS,
    DEFAULT_FADE_OUT_MS as SOUNDBOARD_DEFAULT_FADE_OUT_MS, EngineSoundboard, InlinePadId,
    MAX_VOICES as SOUNDBOARD_MAX_VOICES, MixActivity, PRELOAD_LIMIT_FRAMES, PRELOAD_LIMIT_SECS,
    RecordingSoundboard, RetiredVoice, STREAM_HEAD_FRAMES, STREAM_HEAD_SECS, STREAM_RING_FRAMES,
    SoundboardControl, SoundboardMixer, VoiceSource,
};
pub use voice_mix::{
    EngineVoiceMix, VOICE_MIX_DESCRIPTION, VOICE_MIX_NODE, VoiceMixSnapshot, VoiceMixTap,
};

use std::path::PathBuf;

/// The engine's audio processing sample rate in Hz (48 kHz, required by `nv_dsp` noise
/// suppression; PipeWire resamples when a device runs at another rate).
pub const SAMPLE_RATE: u32 = 48_000;

/// The engine's binary name.
pub const ENGINE_BINARY: &str = "norse-voice-engine";

/// The PipeWire socket a client of this session would connect to, the way libpipewire looks for
/// it: `$PIPEWIRE_REMOTE` (a name or a path), in `$PIPEWIRE_RUNTIME_DIR`, else
/// `$XDG_RUNTIME_DIR`; the default name is `pipewire-0`. `None` when neither folder is set.
pub fn pipewire_socket() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let name = var("PIPEWIRE_REMOTE").unwrap_or_else(|| "pipewire-0".into());
    let name = PathBuf::from(name);
    if name.is_absolute() {
        return Some(name);
    }
    let dir = var("PIPEWIRE_RUNTIME_DIR").or_else(|| var("XDG_RUNTIME_DIR"))?;
    Some(PathBuf::from(dir).join(name))
}

/// True when a PipeWire socket for this session exists (a socket, not another kind of file).
/// Looks at the file only; connects to nothing.
pub fn pipewire_present() -> bool {
    use std::os::unix::fs::FileTypeExt;
    pipewire_socket()
        .and_then(|p| std::fs::metadata(p).ok())
        .is_some_and(|m| m.file_type().is_socket())
}
