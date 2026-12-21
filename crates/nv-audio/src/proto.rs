//! The engine protocol: what `norse-voiced` and `norse-voice-engine` say to each other over the
//! engine's standard input and output (see the crate documentation for why pipes).
//!
//! One JSON object per line, written and read with `nv_ipc::send` and `nv_ipc::recv_limited`.
//! The service writes [`Command`]s; the engine writes [`Report`]s. Closing the engine's standard
//! input tells it to stop.

use crate::backend::Node;
use crate::loopback::{LoopbackConfig, LoopbackResult};
use crate::monitor::{
    DEFAULT_MONITOR_LEVEL_DB, DEFAULT_MONITOR_QUANTUM, LatencyBreakdown, MonitorMode, OutputInfo,
};
use nv_ipc::MeterPoint;
use nv_record::disk::DiskStatus;
use nv_record::{AutoPauseConfig, AutoPauseNote, Caller, MarkerKind, SampleFormat, TransportState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn default_user() -> Caller {
    Caller::User
}

fn default_true() -> bool {
    true
}

fn default_monitor_level_db() -> f32 {
    DEFAULT_MONITOR_LEVEL_DB
}

fn default_monitor_quantum() -> u32 {
    DEFAULT_MONITOR_QUANTUM
}

fn default_cut_fade_ms() -> f64 {
    10.0
}

fn default_playback_speed() -> f32 {
    1.0
}

fn default_sb_fade_in_ms() -> u64 {
    5
}

fn default_sb_fade_out_ms() -> u64 {
    150
}

/// The engine protocol's version. The service and the engine are installed together; a
/// different version in [`Report::Ready`] means a broken installation, and the service stops the
/// engine.
pub const PROTOCOL: u32 = 1;

/// The longest line either side reads. A meter report with eight channels is well under 2 KiB.
pub const MAX_LINE: usize = 64 * 1024;

/// Whose audio to open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    /// A USB device: the node whose PipeWire device has this vendor and product and sits on this
    /// sysfs port (`"3-2"`).
    Usb {
        /// USB vendor id.
        vendor: u16,
        /// USB product id.
        product: u16,
        /// The sysfs port name.
        port: String,
    },
    /// Any PipeWire audio source, addressed by its `node.name` and optionally `object.serial`.
    Node {
        /// PipeWire `node.name`.
        name: String,
        /// Optional PipeWire `object.serial` to disambiguate nodes with the same `node.name`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        serial: Option<u64>,
    },
    /// A simulated device. Only the fake backend has audio for it.
    Synthetic,
}

/// One source node returned by `norse-voice-engine --probe`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeNode {
    /// PipeWire object id.
    pub id: u32,
    /// PipeWire `node.name`.
    pub name: String,
    /// PipeWire `object.serial`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u64>,
    /// Human-readable description (`node.description`, `node.nick`, or `name`).
    #[serde(default)]
    pub description: String,
    /// Input channels on this source, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// Node properties.
    #[serde(default)]
    pub props: BTreeMap<String, String>,
    /// Properties of the node's device, when it has one.
    #[serde(default)]
    pub device_props: BTreeMap<String, String>,
}

impl From<&Node> for ProbeNode {
    fn from(n: &Node) -> Self {
        ProbeNode {
            id: n.id,
            name: n.name.clone(),
            serial: n.serial(),
            description: n.description().to_owned(),
            channels: n.channel_count(),
            props: n.props.clone(),
            device_props: n.device_props.clone(),
        }
    }
}

impl ProbeNode {
    /// Converts back to a [`Node`] so the service can run optional USB overlay matching.
    pub fn to_node(&self) -> Node {
        Node {
            id: self.id,
            name: self.name.clone(),
            channels: self.channels,
            props: self.props.clone(),
            device_props: self.device_props.clone(),
        }
    }
}

/// Output of `norse-voice-engine --probe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    /// `"pipewire"` or `"fake"`.
    pub backend: String,
    /// PipeWire version, when known.
    #[serde(default)]
    pub version: Option<String>,
    /// Discovered audio source nodes.
    #[serde(default)]
    pub nodes: Vec<ProbeNode>,
}

/// How the channels of a capture device belong together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelUse {
    /// One voice and one strip per channel (a wireless receiver in Split mode).
    #[default]
    Separate,
    /// The same voice on every channel (a wireless receiver in Merged mode): the first channel's
    /// chain is heard on all of them, and the mix holds the voice once.
    OneVoice,
    /// One microphone or interface with one strip: every channel goes through the strip, and the
    /// mix holds their average, so two equal channels are as loud as one.
    Linked,
}

/// Which A/B slot of a channel strip to target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AbSlot {
    /// Slot A.
    A,
    /// Slot B.
    B,
}

impl From<AbSlot> for nv_dsp::Slot {
    fn from(slot: AbSlot) -> Self {
        match slot {
            AbSlot::A => nv_dsp::Slot::A,
            AbSlot::B => nv_dsp::Slot::B,
        }
    }
}

impl From<nv_dsp::Slot> for AbSlot {
    fn from(slot: nv_dsp::Slot) -> Self {
        match slot {
            nv_dsp::Slot::A => AbSlot::A,
            nv_dsp::Slot::B => AbSlot::B,
        }
    }
}

/// A voice preset to apply to a channel: either built-in or full [`nv_dsp::VoicePreset`] data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PresetTarget {
    /// A built-in [`nv_dsp::Preset`] (`"off"`, `"radio"`, `"podcast-host"`, ...).
    Builtin {
        /// The built-in preset.
        preset: nv_dsp::Preset,
    },
    /// A user or custom [`nv_dsp::VoicePreset`].
    Voice {
        /// Full preset payload.
        preset: Box<nv_dsp::VoicePreset>,
    },
}

/// Which audio stream from a device feeds a recorded track.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackKind {
    /// Raw (pre-DSP) capture channels (`0`-based indices on `device`).
    Raw { channels: Vec<u16> },
    /// Post-DSP processed channels (`0`-based indices on `device`).
    Processed { channels: Vec<u16> },
    /// Stereo mix bus across the device's (or all recording devices') processed channels
    /// plus non-`cue_only` soundboard audio, limited at `-1 dBFS` (D17.6, D17.33).
    Mix,
    /// Dedicated stereo 32-bit float soundboard track (`Soundboard.wav`, D17.33), capturing
    /// non-`cue_only` soundboard audio (silence when no non-cue pad is playing).
    Soundboard,
}

/// Specification of one track to record into a take folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingTrackSpec {
    /// Display name in `take.toml` (for example `"PodMic USB"`, `"TX1"`, `"Mix"`).
    pub name: String,
    /// WAV file name inside the take folder (for example `"01 PodMic USB.wav"` or `"Mix.wav"`).
    pub file_name: String,
    /// Open device id supplying the audio (empty string for `TrackKind::Mix` mixes all recording devices).
    pub device: String,
    /// Raw, processed, or mix channel mapping.
    pub kind: TrackKind,
    /// Sample format (`pcm24` default for raw/processed, `float32` default for mix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_format: Option<SampleFormat>,
}

impl RecordingTrackSpec {
    /// A mono 24-bit raw track from `channel` on `device`.
    pub fn raw_mono(
        name: impl Into<String>,
        file_name: impl Into<String>,
        device: impl Into<String>,
        channel: u16,
    ) -> Self {
        Self {
            name: name.into(),
            file_name: file_name.into(),
            device: device.into(),
            kind: TrackKind::Raw {
                channels: vec![channel],
            },
            sample_format: Some(SampleFormat::Pcm24),
        }
    }

    /// A 24-bit raw track from `channels` on `device`.
    pub fn raw(
        name: impl Into<String>,
        file_name: impl Into<String>,
        device: impl Into<String>,
        channels: Vec<u16>,
    ) -> Self {
        Self {
            name: name.into(),
            file_name: file_name.into(),
            device: device.into(),
            kind: TrackKind::Raw { channels },
            sample_format: Some(SampleFormat::Pcm24),
        }
    }

    /// A post-DSP track from `channels` on `device`.
    pub fn processed(
        name: impl Into<String>,
        file_name: impl Into<String>,
        device: impl Into<String>,
        channels: Vec<u16>,
    ) -> Self {
        Self {
            name: name.into(),
            file_name: file_name.into(),
            device: device.into(),
            kind: TrackKind::Processed { channels },
            sample_format: Some(SampleFormat::Pcm24),
        }
    }

    /// A stereo 32-bit float mix track (`device = ""` mixes all active recording devices).
    pub fn mix(
        name: impl Into<String>,
        file_name: impl Into<String>,
        device: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            file_name: file_name.into(),
            device: device.into(),
            kind: TrackKind::Mix,
            sample_format: Some(SampleFormat::Float32),
        }
    }

    /// A dedicated stereo 32-bit float soundboard track (`Soundboard.wav`, D17.33).
    pub fn soundboard(name: impl Into<String>, file_name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            file_name: file_name.into(),
            device: String::new(),
            kind: TrackKind::Soundboard,
            sample_format: Some(SampleFormat::Float32),
        }
    }

    /// Effective sample format for this track.
    pub fn effective_sample_format(&self) -> SampleFormat {
        self.sample_format.unwrap_or(match self.kind {
            TrackKind::Raw { .. } | TrackKind::Processed { .. } => SampleFormat::Pcm24,
            TrackKind::Mix | TrackKind::Soundboard => SampleFormat::Float32,
        })
    }

    /// Number of WAV channels this track writes.
    pub fn channel_count(&self) -> u16 {
        match &self.kind {
            TrackKind::Raw { channels } | TrackKind::Processed { channels } => {
                channels.len() as u16
            }
            TrackKind::Mix | TrackKind::Soundboard => 2,
        }
    }
}

/// Wire representation of [`nv_record::AutoPauseConfig`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingAutoPause {
    /// Pause when a wireless transmitter drops out.
    pub tx_dropout: bool,
    /// Pause after this many seconds of silence (10 to 300), or `None` when disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_secs: Option<u32>,
    /// Pause when the teleprompter reaches the end of the script.
    pub script_end: bool,
}

impl From<AutoPauseConfig> for RecordingAutoPause {
    fn from(c: AutoPauseConfig) -> Self {
        Self {
            tx_dropout: c.tx_dropout,
            silence_secs: c.silence_secs,
            script_end: c.script_end,
        }
    }
}

impl From<RecordingAutoPause> for AutoPauseConfig {
    fn from(c: RecordingAutoPause) -> Self {
        Self {
            tx_dropout: c.tx_dropout,
            silence_secs: c.silence_secs,
            script_end: c.script_end,
        }
    }
}

/// Wire representation of [`nv_record::AutoPauseNote`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingAutoPauseNote {
    /// Journal reason (`"transmitter_dropout"`, `"silence"`, `"script_end"`, `"before_sleep"`).
    pub reason: String,
    /// Plain English explanation for the person.
    pub message: String,
}

impl From<AutoPauseNote> for RecordingAutoPauseNote {
    fn from(n: AutoPauseNote) -> Self {
        Self {
            reason: n.reason.to_owned(),
            message: n.message,
        }
    }
}

/// Wire representation of [`nv_record::TransportState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordingTransportState {
    Idle,
    Recording,
    Paused,
    Stopped,
}

impl From<TransportState> for RecordingTransportState {
    fn from(s: TransportState) -> Self {
        match s {
            TransportState::Idle => Self::Idle,
            TransportState::Recording => Self::Recording,
            TransportState::Paused => Self::Paused,
            TransportState::Stopped => Self::Stopped,
        }
    }
}

/// Disk-space status checked every 2 s during recording (D17.13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordingDiskStatus {
    /// Plenty of space left.
    Ok,
    /// Under 30 minutes of recording space left.
    Low,
    /// Under 500 MB free: recording was cleanly stopped.
    Stop,
}

impl From<DiskStatus> for RecordingDiskStatus {
    fn from(s: DiskStatus) -> Self {
        match s {
            DiskStatus::Ok { .. } => Self::Ok,
            DiskStatus::Low { .. } => Self::Low,
            DiskStatus::Stop { .. } => Self::Stop,
        }
    }
}

/// From the service to the engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Command {
    /// Start capturing and metering one device. Opening one that is open already changes
    /// nothing.
    Open {
        /// The service's device id (echoed in the reports).
        device: String,
        /// Whose audio.
        target: Target,
    },
    /// Stop capturing one device. Answered with [`Report::Closed`].
    Close {
        /// Device id.
        device: String,
    },
    /// Sets one live DSP parameter on a channel (clamped by `nv_dsp`).
    SetParam {
        /// Device id.
        device: String,
        /// Zero-based channel index (`0` = `in.1`, `1` = `in.2`, ...).
        channel: u16,
        /// Parameter id from `nv_dsp::all_params()` (for example `"voice-eq.presence"`).
        param: String,
        /// New value in the parameter's physical unit.
        value: f32,
        /// A/B slot to update (`None` updates the currently selected slot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<AbSlot>,
    },
    /// Replaces a channel's full strip settings (`nv_dsp::ChainSettings`) on an A/B slot.
    SetChain {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Full strip settings.
        settings: nv_dsp::ChainSettings,
        /// A/B slot to update (`None` updates the currently selected slot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<AbSlot>,
    },
    /// Applies a built-in or user [`nv_dsp::VoicePreset`] to a channel.
    ApplyPreset {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Preset to apply.
        preset: PresetTarget,
        /// A/B slot to update (`None` updates the currently selected slot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<AbSlot>,
    },
    /// Enables or disables bypass on a channel (preserving A/B slot settings).
    SetBypass {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// `true` passes audio unmodified without running the DSP chain.
        bypass: bool,
    },
    /// Switches a channel click-free between A and B slots (`nv_dsp::AbChain::select`).
    SelectSlot {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Target slot (`"a"` or `"b"`).
        slot: AbSlot,
    },
    /// Copies one A/B slot's settings onto the other (`nv_dsp::AbChain::copy`).
    CopySlot {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Source slot.
        from: AbSlot,
        /// Destination slot.
        to: AbSlot,
    },
    /// Selects or clears a "Listen to what is removed" stage for monitoring (never recorded).
    SetListen {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Stage to listen to (`"pop-guard"` or `"de-esser"`), or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<nv_dsp::ListenStage>,
    },
    /// Enables or disables Compare (audition unprocessed latency-aligned input) on a channel
    /// (monitoring only; never recorded).
    SetCompare {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// True to hear unprocessed audio; false for processed.
        on: bool,
    },
    /// What the channels of a device carry, and so how many mixer strips shape it.
    SetChannelUse {
        /// Device id.
        device: String,
        /// How its channels belong together.
        channels: ChannelUse,
    },
    /// Where one mixer strip puts its sound in the recorded mix. A muted strip is left out of the
    /// mix only: its own track is always recorded.
    SetStripMix {
        /// Device id.
        device: String,
        /// Zero-based channel index of the strip.
        channel: u16,
        /// Fader gain in dB.
        gain_db: f32,
        /// −1.0 (left) to 1.0 (right).
        pan: f32,
        /// True when the strip is muted, or another one is soloed.
        mute: bool,
    },
    /// The fader of the whole recorded mix, before its limiter.
    SetMixFader {
        /// Gain in dB.
        gain_db: f32,
    },
    /// Updates the mix-bus limiter: the one on the recorded mix (`Mix.wav`) and the safety
    /// limiter on what is heard.
    SetMixLimiter {
        /// Mix limiter parameters (`ceiling_db`, `release_ms`).
        params: nv_dsp::LimiterParams,
        /// Whether the limiter on `Mix.wav` acts ("Limit at …" in the mixer). Off leaves its
        /// look-ahead delay, so the mix stays aligned with the other tracks. The safety limiter
        /// on what is heard always stays on.
        #[serde(default = "default_true")]
        enabled: bool,
    },
    /// Enables, configures, or disables live monitoring for a device.
    SetMonitor {
        /// Device id.
        device: String,
        /// Whether monitoring should be active.
        enabled: bool,
        /// Routing mode (`"direct"` or `"processed-low-latency"`).
        #[serde(default)]
        mode: MonitorMode,
        /// Monitor output level in dB (`-60.0..=6.0`, default `-20.0`).
        #[serde(default = "default_monitor_level_db")]
        level_db: f32,
        /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
        #[serde(default)]
        headphones_confirmed: bool,
        /// Optional PipeWire sink `node.name` (`None` uses the default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
        /// Request "Lower delay" (`128` frames quantum instead of `256`). Only honored when
        /// real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is active.
        #[serde(default)]
        lower_delay: bool,
    },
    /// Clears a tripped feedback guard so monitoring may be re-enabled.
    ResetMonitorFeedback {
        /// Device id.
        device: String,
    },
    /// Switches the "Norse Voice Mix" source on or off (D17.54). While on, the engine publishes
    /// the `Audio/Source` node `norse_voice.mix` and mixes every open device into it (as
    /// `Mix.wav` would) plus the soundboard. Answered with [`Report::VoiceMix`].
    SetVoiceMix {
        /// The switch.
        on: bool,
    },
    /// Sets the voice effect (D17.56) of one channel: after the A/B chain and before the fader
    /// and pan, in the recorded path (processed track, mix, "Norse Voice Mix") and in
    /// "Processed, low delay" listening. Never the raw track. Works on every device, also a
    /// PodMic USB.
    SetVoiceFx {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// What the effect does (`effect = "off"` turns it off).
        settings: nv_dsp::VoiceFxSettings,
        /// What the engine does at once if the effect fails while on.
        #[serde(default)]
        on_fault: nv_ipc::VoiceFxOnFault,
        /// The channel stays silent (an earlier fault muted it and nobody chose again yet).
        #[serde(default)]
        mute: bool,
    },
    /// Enables or disables downsampled 16 kHz mono PCM streaming for live Follow voice.
    SetFollowAudio {
        /// True while recording in Follow voice mode.
        enabled: bool,
    },
    /// Starts a new take in `dir` with the specified tracks (`nv_record::Transport::start`).
    StartRecording {
        /// Take directory (created if missing; must not already contain `take.toml`).
        dir: PathBuf,
        /// Human-readable take name (written into `take.toml` and BWF `bext`).
        name: String,
        /// Tracks to record.
        tracks: Vec<RecordingTrackSpec>,
        /// Optional count-in seconds (recorded as a restorable `handle` cut).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
        /// Auto-pause configuration.
        #[serde(default)]
        auto_pause: RecordingAutoPause,
        /// Optional RF64 byte threshold (`None` = `nv_record::DEFAULT_RF64_LIMIT`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rf64_limit: Option<u64>,
        /// Who started recording (`you` or `assistant`; assistant is rejected).
        #[serde(default = "default_user")]
        by: Caller,
    },
    /// Reopens a stopped take in `dir` to append more audio ("Continue this take").
    ContinueRecording {
        /// Existing stopped take directory.
        dir: PathBuf,
        /// Tracks matching the take's existing track list.
        tracks: Vec<RecordingTrackSpec>,
        /// Auto-pause configuration.
        #[serde(default)]
        auto_pause: RecordingAutoPause,
        /// Optional RF64 threshold in bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rf64_limit: Option<u64>,
        /// Allow continuing a take that was already edited after stopping.
        #[serde(default)]
        allow_edited: bool,
        /// Who continued recording (`you` or `assistant`; assistant is rejected).
        #[serde(default = "default_user")]
        by: Caller,
    },
    /// Pauses the active recording (writes nothing to WAV/peaks while paused; meters continue).
    PauseRecording {
        /// Who initiated the pause (`you` or `assistant`).
        #[serde(default = "default_user")]
        by: Caller,
    },
    /// Resumes a paused recording.
    ResumeRecording {
        /// Who initiated the resume (`you` or `assistant`; assistant is rejected).
        #[serde(default = "default_user")]
        by: Caller,
        /// Optional raw frame to pick up from (`why = "retake"` cut).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick_up_from: Option<u64>,
        /// Pre-roll duration in seconds (`0.0..=10.0`).
        #[serde(default)]
        preroll_secs: f32,
    },
    /// Stops the active recording or pause and finalizes WAVs, peaks, and journal.
    StopRecording {
        /// Who initiated the stop (`you` or `assistant`).
        #[serde(default = "default_user")]
        by: Caller,
    },
    /// Adds a user marker at the current write position (while recording or paused).
    RecordMarker {
        /// Marker label.
        label: String,
    },
    /// Records a wireless transmitter dropout or reconnect marker (D16), writing silence on the
    /// affected track or triggering auto-pause when configured.
    TransmitterDropout {
        /// Device id owning the transmitter.
        device: String,
        /// Transmitter name (for example `"TX1"` or `"TX2"`).
        tx: String,
        /// `true` when dropped out, `false` when reconnected.
        #[serde(default = "default_true")]
        dropped: bool,
        /// Optional 0-based track index in `tracks` to write as silence while dropped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track: Option<usize>,
    },
    /// Updates the auto-pause configuration on an active recording.
    SetAutoPause {
        /// New configuration.
        config: RecordingAutoPause,
    },
    /// Reopens a stopped take in `dir` to append more audio ("Continue this take"), optionally
    /// playing a short pre-roll of the tail of the previous recording into the monitor output.
    ContinueRecordingWithPreroll {
        /// Existing stopped take directory.
        dir: PathBuf,
        /// Tracks matching the take's existing track list.
        tracks: Vec<RecordingTrackSpec>,
        /// Auto-pause configuration.
        #[serde(default)]
        auto_pause: RecordingAutoPause,
        /// Optional RF64 threshold in bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rf64_limit: Option<u64>,
        /// Allow continuing a take that was already edited after stopping.
        #[serde(default)]
        allow_edited: bool,
        /// Pre-roll duration in seconds (`0.0..=10.0`) played from the tail of the take.
        #[serde(default)]
        preroll_secs: f32,
        /// Who continued recording (`you` or `assistant`; assistant is rejected).
        #[serde(default = "default_user")]
        by: Caller,
    },
    /// Plays edited-time audio from a take directory (`edits.toml` / `TrackPlan`) to the monitor
    /// output so the user can audition around a cut (`[from_edited, to_edited)`).
    PlayEdited {
        /// Take directory containing `take.toml`, track WAVs, and optional `edits.toml`.
        dir: PathBuf,
        /// Optional track names to play/sum (empty = `"Mix"` if present, else all tracks).
        #[serde(default)]
        tracks: Vec<String>,
        /// Start position in edited frames (`0` = start of edited take).
        #[serde(default)]
        from_edited: u64,
        /// Optional exclusive end position in edited frames (`None` = end of edited take).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_edited: Option<u64>,
        /// Output level in dB (`-60.0..=6.0`, default `0.0`).
        #[serde(default)]
        level_db: f32,
        /// Soft crossfade duration across cut boundaries in milliseconds (default `10.0`).
        #[serde(default = "default_cut_fade_ms")]
        cut_fade_ms: f64,
        /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
        #[serde(default)]
        headphones_confirmed: bool,
        /// Optional PipeWire sink `node.name` (`None` uses the default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
        /// Playback speed multiplier (`-4.0..=4.0`, default `1.0`).
        #[serde(default = "default_playback_speed")]
        speed: f32,
        /// When true, all tracks are muted (plays digital silence while advancing playhead).
        #[serde(default)]
        muted: bool,
        /// Play in raw recording time (ignoring cuts, e.g. auditioning rejected line retakes).
        #[serde(default)]
        raw: bool,
    },
    /// Plays a 40 ms crossfaded varispeed scrubbing slice at `frame_edited`.
    ScrubEdited {
        /// Take directory containing `take.toml`, track WAVs, and optional `edits.toml`.
        dir: PathBuf,
        /// Optional track names to play/sum (empty = `"Mix"` if present, else all tracks).
        #[serde(default)]
        tracks: Vec<String>,
        /// Target position in edited frames.
        #[serde(default)]
        frame_edited: u64,
        /// Scrub speed multiplier (`-4.0..=4.0`).
        speed: f32,
        /// Output level in dB (`-60.0..=6.0`, default `0.0`).
        #[serde(default)]
        level_db: f32,
        /// Soft crossfade duration across cut boundaries in milliseconds (default `10.0`).
        #[serde(default = "default_cut_fade_ms")]
        cut_fade_ms: f64,
        /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
        #[serde(default)]
        headphones_confirmed: bool,
        /// Optional PipeWire sink `node.name` (`None` uses the default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
        /// When true, all tracks are muted (plays digital silence).
        #[serde(default)]
        muted: bool,
    },
    /// Pauses active edited-time playback.
    PausePlayback,
    /// Resumes paused edited-time playback.
    ResumePlayback,
    /// Stops active edited-time playback and closes the playback output stream.
    StopPlayback,
    /// Starts an acoustic loopback round-trip latency measurement (L3).
    MeasureLoopback {
        /// Optional open capture device id to tap into (`None` opens `config.target` standalone).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// Loopback measurement parameters (`target`, `sink`, `headphones_confirmed`, `quantum`, chirp).
        #[serde(default)]
        config: LoopbackConfig,
    },
    /// Cancels an active acoustic loopback latency measurement.
    CancelLoopback,
    /// Opens the soundboard playback stream (playback-only, zero mic capture) for low-latency triggers.
    SoundboardOpen {
        /// Optional PipeWire sink `node.name` (`None` uses the default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
    },
    /// Closes the standalone soundboard playback stream when the soundboard surface closes.
    SoundboardClose,
    /// Preloads / prepares a soundboard bank of pads (short clips in RAM, > 30 s head + streaming).
    SoundboardLoadBank {
        /// Bank identifier.
        bank_id: String,
        /// Pads to load into the engine.
        pads: Vec<PadAudioSpec>,
    },
    /// Adds (or replaces) one pad in the loaded set without touching the others: a short sound
    /// the person previews before it is stored ("Generate a sound…", D17.44). The next
    /// [`Command::SoundboardLoadBank`] drops it again.
    SoundboardPutPad {
        /// The pad to add.
        pad: PadAudioSpec,
    },
    /// Triggers a loaded soundboard pad.
    SoundboardPlay {
        /// Pad id from the loaded bank.
        pad_id: String,
        /// Optional override for `cue_only` (`Some(true)` routes only to local `Monitor`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue_only: Option<bool>,
        /// Optional per-trigger gain offset in dB (added to the pad's configured gain).
        #[serde(default)]
        gain_db: f32,
        /// Optional play-mode override (`None` uses the pad's configured mode).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<SoundboardPlayMode>,
    },
    /// Releases a `Hold`-mode soundboard pad, fading it out smoothly.
    SoundboardRelease {
        /// Pad id to release.
        pad_id: String,
        /// Optional fade-out override in ms (`None` uses the pad's configured `fade_out_ms`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_ms: Option<u64>,
    },
    /// Stops one active soundboard pad with a smooth fade-out.
    SoundboardStop {
        /// Pad id to stop.
        pad_id: String,
        /// Optional fade-out override in ms (`None` uses the pad's configured `fade_out_ms`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_ms: Option<u64>,
    },
    /// Stops all active soundboard pads with a smooth fade-out.
    SoundboardStopAll {
        /// Optional fade-out override in ms (`None` uses `150` ms).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_ms: Option<u64>,
    },
    /// Updates the soundboard master bus level, mute state, and ducking attenuation.
    SoundboardSetMix {
        /// Master gain in dB (`-60.0..=12.0`).
        #[serde(default)]
        gain_db: f32,
        /// Mute the soundboard bus.
        #[serde(default)]
        mute: bool,
        /// Ducking attenuation in dB (e.g. `-12.0` when active, `0.0` when off).
        #[serde(default)]
        duck_db: f32,
    },
}

/// Soundboard pad trigger/playback mode (`D17.33`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardPlayMode {
    /// Starts from the trimmed beginning on every trigger (retrigger crossfades/seeks to 0).
    #[default]
    OneShot,
    /// First trigger starts playback; second trigger fades out and stops.
    Toggle,
    /// Plays while held; fades out on [`Command::SoundboardRelease`] or stop.
    Hold,
    /// Loops continuously until toggled off or stopped.
    Loop,
}

/// Audio specification for one soundboard pad sent in [`Command::SoundboardLoadBank`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PadAudioSpec {
    /// Unique pad identifier (`"intro"`, `"beep"`, ...).
    pub pad_id: String,
    /// Label written into `MarkerKind::Soundboard` in `take.toml` (e.g. `"Default: Applause"`).
    pub label: String,
    /// Path to the audio clip file (WAV/RF64 or any `symphonia`-supported format).
    pub path: PathBuf,
    /// Playback mode (`one-shot`, `toggle`, `hold`, `loop`).
    #[serde(default)]
    pub mode: SoundboardPlayMode,
    /// Trim start offset in milliseconds.
    #[serde(default)]
    pub trim_start_ms: u64,
    /// Optional trim end offset in milliseconds (`None` = end of clip).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_end_ms: Option<u64>,
    /// Fade-in duration in milliseconds (default `5`).
    #[serde(default = "default_sb_fade_in_ms")]
    pub fade_in_ms: u64,
    /// Stop/steal fade-out duration in milliseconds (default `150`).
    #[serde(default = "default_sb_fade_out_ms")]
    pub fade_out_ms: u64,
    /// Combined pad gain in dB (normalization + manual trim).
    #[serde(default)]
    pub gain_db: f32,
    /// If `true`, plays only to local `Monitor`, never to `Mix.wav` or `Soundboard.wav`.
    #[serde(default)]
    pub cue_only: bool,
    /// If `true` (the default), it also goes into the "Norse Voice Mix" source while that is on
    /// (D17.33: a switch per pad). A `cue_only` pad never does.
    #[serde(default = "default_true")]
    pub voice_mix: bool,
}

/// Playback progress for one currently active soundboard voice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePadReport {
    /// Pad id.
    pub pad_id: String,
    /// Current playhead position in milliseconds within the trimmed clip.
    pub position_ms: u64,
    /// Total trimmed clip duration in milliseconds (`None` if unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// True if this voice is playing in `cue_only` mode (Monitor only).
    pub cue_only: bool,
    /// True while fading out to stop.
    pub fading_out: bool,
}

/// Playback transport state emitted in [`Report::PlaybackState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlaybackStatus {
    /// Audio is actively playing to the monitor output.
    Playing,
    /// Playback is paused at the current edited frame.
    Paused,
    /// Playback is stopped and the playback worker/stream is closed.
    Stopped,
}

/// From the engine to the service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "kebab-case")]
pub enum Report {
    /// The engine runs and its backend answered. Always the first line.
    Ready {
        /// [`PROTOCOL`].
        protocol: u32,
        /// `"pipewire"` or `"fake"`.
        backend: String,
        /// The PipeWire version, when there is one.
        version: Option<String>,
    },
    /// A device's capture is open (its format may follow later).
    Opened {
        /// Device id.
        device: String,
        /// The node read from, when there is one.
        node: Option<String>,
    },
    /// A device's capture format is known (or changed).
    Format {
        /// Device id.
        device: String,
        /// Frames per second (the graph's rate: PipeWire resamples when the device differs).
        rate: u32,
        /// Channels.
        channels: u16,
    },
    /// One meter reading, at most `nv_ipc::MAX_METER_RATE` per second per device.
    Meter {
        /// Device id.
        device: String,
        /// Seconds of audio since the capture opened.
        t: f64,
        /// One point per channel (`in.1`, `in.2`, ...).
        points: Vec<MeterPoint>,
        /// Per-channel dynamic stage gain reduction readings.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reduction: Vec<nv_dsp::GainReduction>,
        /// Mix safety limiter gain reduction in dB (`<= 0.0`).
        #[serde(default)]
        mix_limiter_db: f32,
        /// Measured DSP processing CPU usage percentage (`0.0..=100.0`), when active.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cpu_pct: Option<f32>,
    },
    /// A device's capture ended: it was closed, could not be opened, or its audio went away.
    Closed {
        /// Device id.
        device: String,
        /// `None` when the service asked; otherwise why, in plain English.
        error: Option<String>,
    },
    /// The engine cannot run (no PipeWire, for example) and exits after this line.
    Failed {
        /// Why, in plain English.
        message: String,
    },
    /// Recording transport state transitioned (started, paused, resumed, stopped, auto-paused).
    RecordingState {
        /// Current transport state.
        state: RecordingTransportState,
        /// Take directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<PathBuf>,
        /// Current write position in frames.
        frames: u64,
        /// Sample rate in Hz.
        rate: u32,
        /// Auto-pause details when paused automatically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_pause: Option<RecordingAutoPauseNote>,
    },
    /// Periodic sync and disk-space status emitted every 2 s while actively recording (D17.13).
    RecordingProgress {
        /// Synced frame count.
        frames: u64,
        /// Sample rate in Hz.
        rate: u32,
        /// Free bytes remaining on the recordings filesystem.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_free_bytes: Option<u64>,
        /// Estimated recording seconds remaining.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_left_secs: Option<u64>,
        /// Disk threshold assessment (`ok`, `low`, `stop`).
        disk_status: RecordingDiskStatus,
    },
    /// A marker was recorded into the active take.
    RecordingMarker {
        /// Frame position of the marker.
        frame: u64,
        /// Marker kind (`user`, `tx_dropped`, `tx_back`, `dropout`, `pause`).
        kind: MarkerKind,
        /// Marker label.
        label: String,
    },
    /// Sound was lost while recording, because the disk or the computer could not keep up. The take
    /// holds silence there, marked with [`MarkerKind::Dropout`]. Sent once for each hole, before
    /// the pause or stop that ends it.
    RecordingSoundLost {
        /// Silent frames in this hole.
        frames: u64,
        /// All frames lost since the recording was started or continued.
        total_frames: u64,
    },
    /// A recording command or writer I/O failed.
    RecordingError {
        /// Plain-English explanation.
        message: String,
    },
    /// The recorded mix (`Mix.wav`) as the writer thread writes it: after pan, the soundboard,
    /// the mix fader and the mix limiter. About ten a second, only while a take with a Mix track
    /// is recording (nothing while paused or at rest).
    MixMeter {
        /// Highest sample peak of either side since the last reading, dBFS.
        peak_db: f32,
        /// RMS over the last 300 ms of the louder side, dBFS.
        rms_db: f32,
        /// Momentary loudness (400 ms), LUFS.
        lufs_m: f32,
        /// Short-term loudness (3 s), LUFS.
        lufs_s: f32,
        /// Integrated loudness of the take's mix so far (gated), LUFS.
        lufs_i: f32,
        /// Deepest gain reduction of the mix limiter since the last reading, dB (`<= 0`).
        limiter_db: f32,
    },
    /// Peak pyramid files grew on disk during an active recording (throttled at ~1 Hz).
    RecordingPeaksGrew {
        /// Total recorded frames flushed to disk.
        frames: u64,
    },
    /// Live monitoring state, output warnings (Bluetooth/speaker), or feedback-guard trip.
    MonitorStatus {
        /// Device id.
        device: String,
        /// Whether monitoring is currently active.
        enabled: bool,
        /// Active routing mode.
        mode: MonitorMode,
        /// Configured monitor level in dB.
        level_db: f32,
        /// Whether the user confirmed wearing headphones.
        headphones_confirmed: bool,
        /// True when the feedback guard tripped and muted monitoring.
        feedback_tripped: bool,
        /// Estimated total monitoring latency in milliseconds, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latency_ms: Option<f32>,
        /// Inspected output sink classification and properties.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<OutputInfo>,
        /// Plain-English warnings (Bluetooth latency/echo, open speakers, or feedback trip).
        #[serde(default)]
        warnings: Vec<String>,
        /// Plain-English reason monitoring was blocked from starting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_reason: Option<String>,
        /// Requested buffer quantum in frames (`256` default, or `128` for "Lower delay").
        #[serde(default = "default_monitor_quantum")]
        requested_quantum: u32,
        /// Actual buffer quantum in frames observed from the audio backend, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actual_quantum: Option<u32>,
        /// True when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is active.
        #[serde(default)]
        realtime_priority: bool,
        /// True when "Lower delay" (`128` frames) is available (requires real-time priority).
        #[serde(default)]
        lower_delay_available: bool,
        /// Component-wise monitoring latency breakdown, when monitoring is active.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latency_breakdown: Option<LatencyBreakdown>,
    },
    /// Edited-time audition or pre-roll playback state transition.
    PlaybackState {
        /// Current playback state.
        state: PlaybackStatus,
        /// Take directory being played, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<PathBuf>,
        /// Current position in edited frames (or pre-roll frame).
        frame: u64,
        /// Total frames in the active playback window.
        total_frames: u64,
        /// Sample rate in Hz.
        rate: u32,
        /// Start frame of the active playback range, when bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range_from: Option<u64>,
        /// Exclusive end frame of the active playback range, when bounded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range_to: Option<u64>,
        /// True when playing in raw recording time (ignoring cuts).
        #[serde(default)]
        raw: bool,
        /// Plain-English error or reason playback was blocked/stopped, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Plain-English output warnings (e.g. Bluetooth latency/echo).
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// Outcome (or error / cancellation) of an acoustic loopback latency measurement (L3).
    LoopbackResult {
        /// Measured round-trip latency and SNR metrics on success.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<LoopbackResult>,
        /// Plain-English error or cancellation reason on failure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Active soundboard playback state (emitted at <= 30 Hz only while voices are active; 0 reports at idle).
    SoundboardState {
        /// Loaded bank id, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// Currently playing or fading voices.
        #[serde(default)]
        active: Vec<ActivePadReport>,
    },
    /// A soundboard pad voice finished playback naturally (one-shot reached end).
    SoundboardPadEnded {
        /// Loaded bank id, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// Pad id that finished.
        pad_id: String,
    },
    /// Soundboard load or playback error (never crashes the engine or stops recording).
    SoundboardError {
        /// Pad id that failed, if applicable (`None` for bank/sink-level errors).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pad_id: Option<String>,
        /// Plain-English error message.
        message: String,
    },
    /// Downsampled 16 kHz mono PCM chunk emitted while [`Command::SetFollowAudio`] is enabled.
    FollowAudio {
        /// Open capture device id.
        device: String,
        /// 16 kHz mono signed 16-bit PCM samples.
        samples_i16: Vec<i16>,
    },
    /// The "Norse Voice Mix" source now: after [`Command::SetVoiceMix`], and when a device joins
    /// or leaves it.
    VoiceMix {
        /// True while the node is published.
        on: bool,
        /// The node's `node.name`, while it exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        /// The service's ids of the devices in the mix.
        #[serde(default)]
        devices: Vec<String>,
        /// Why it could not start, or why it stopped, in plain English.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Times a device input ran dry (silence was given) since it was switched on.
        #[serde(default)]
        underruns: u64,
        /// Frames thrown away to keep up (an input too far ahead, or a full ring).
        #[serde(default)]
        dropped: u64,
    },
    /// A channel's voice effect failed (NaN or infinity in or out of it). The engine has already
    /// switched it off and, with [`nv_ipc::VoiceFxOnFault::Mute`], silenced the channel.
    VoiceFxFault {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// Plain-English reason.
        reason: String,
        /// The channel is silent now.
        muted: bool,
    },
    /// What a channel's voice effect adds now, in frames: sent when it changes (switched on,
    /// or fully faded out). The raw track never has it.
    VoiceFxState {
        /// Device id.
        device: String,
        /// Zero-based channel index.
        channel: u16,
        /// How much later the processed track, the mix and "Norse Voice Mix" are than the raw
        /// track because of the effect.
        latency_frames: u32,
        /// What the effect adds to "Processed, low delay" listening.
        monitor_latency_frames: u32,
        /// The capture's frames per second.
        rate: u32,
    },
    /// The engine's safety net turned a processing stage off on one channel because it failed
    /// (NaN or infinity in or out). The engine has already bypassed it; the service shows it as
    /// off in the mixer (one undoable step) and warns.
    StageFault {
        /// Open capture device id.
        device: String,
        /// The engine's 0-based channel on `device`.
        channel: u16,
        /// The stage that failed.
        stage: nv_dsp::StageId,
        /// Plain-English reason.
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_have_stable_names() {
        let c = Command::Open {
            device: "usb-3-2".into(),
            target: Target::Usb {
                vendor: 0x19f7,
                product: 0x006a,
                port: "3-2".into(),
            },
        };
        let text = serde_json::to_string(&c).unwrap();
        assert_eq!(
            text,
            r#"{"op":"open","device":"usb-3-2","target":{"kind":"usb","vendor":6647,"product":106,"port":"3-2"}}"#
        );
        let r: Report =
            serde_json::from_str(r#"{"msg":"closed","device":"d","error":null}"#).unwrap();
        assert_eq!(
            r,
            Report::Closed {
                device: "d".into(),
                error: None
            }
        );
    }

    #[test]
    fn voice_fx_lines_have_stable_names_and_defaults() {
        let c: Command = serde_json::from_str(
            r#"{"op":"set-voice-fx","device":"d","channel":1,"settings":{"effect":"walkie-talkie","bypass":false,"params":{}}}"#,
        )
        .unwrap();
        let Command::SetVoiceFx {
            channel,
            settings,
            on_fault,
            mute,
            ..
        } = &c
        else {
            panic!("{c:?}");
        };
        assert_eq!(*channel, 1);
        assert_eq!(settings.effect, nv_dsp::VoiceEffect::WalkieTalkie);
        assert_eq!(*on_fault, nv_ipc::VoiceFxOnFault::Mute, "mute by default");
        assert!(!mute);
        let back: Command = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
        for r in [
            Report::VoiceFxFault {
                device: "d".into(),
                channel: 0,
                reason: "x".into(),
                muted: true,
            },
            Report::VoiceFxState {
                device: "d".into(),
                channel: 0,
                latency_frames: 1200,
                monitor_latency_frames: 1200,
                rate: 48_000,
            },
        ] {
            let text = serde_json::to_string(&r).unwrap();
            assert!(
                text.starts_with(r#"{"msg":"voice-fx-fault""#)
                    || text.starts_with(r#"{"msg":"voice-fx-state""#),
                "{text}"
            );
            assert_eq!(serde_json::from_str::<Report>(&text).unwrap(), r);
        }
    }

    #[test]
    fn target_node_and_probe_round_trip() {
        let open_no_serial = Command::Open {
            device: "pw:usb-mic".into(),
            target: Target::Node {
                name: "usb-mic".into(),
                serial: None,
            },
        };
        let wire = serde_json::to_string(&open_no_serial).unwrap();
        assert_eq!(
            wire,
            r#"{"op":"open","device":"pw:usb-mic","target":{"kind":"node","name":"usb-mic"}}"#
        );
        assert_eq!(
            serde_json::from_str::<Command>(&wire).unwrap(),
            open_no_serial
        );

        let open_with_serial = Target::Node {
            name: "usb-mic".into(),
            serial: Some(42),
        };
        let wire = serde_json::to_string(&open_with_serial).unwrap();
        assert_eq!(wire, r#"{"kind":"node","name":"usb-mic","serial":42}"#);
        assert_eq!(
            serde_json::from_str::<Target>(&wire).unwrap(),
            open_with_serial
        );

        let probe = Probe {
            backend: "pipewire".into(),
            version: Some("1.0.0".into()),
            nodes: vec![ProbeNode {
                id: 7,
                name: "alsa_input.mic".into(),
                serial: Some(42),
                description: "USB Mic".into(),
                channels: Some(2),
                props: BTreeMap::from([("media.class".into(), "Audio/Source".into())]),
                device_props: BTreeMap::new(),
            }],
        };
        let wire = serde_json::to_string(&probe).unwrap();
        assert_eq!(serde_json::from_str::<Probe>(&wire).unwrap(), probe);
    }

    #[test]
    fn dsp_commands_round_trip() {
        let cmds = [
            Command::SetParam {
                device: "d".into(),
                channel: 0,
                param: "voice-eq.presence".into(),
                value: 2.5,
                slot: Some(AbSlot::B),
            },
            Command::SetChain {
                device: "d".into(),
                channel: 1,
                settings: nv_dsp::Preset::Radio.settings(),
                slot: None,
            },
            Command::ApplyPreset {
                device: "d".into(),
                channel: 0,
                preset: PresetTarget::Builtin {
                    preset: nv_dsp::Preset::PodcastHost,
                },
                slot: Some(AbSlot::A),
            },
            Command::ApplyPreset {
                device: "d".into(),
                channel: 0,
                preset: PresetTarget::Voice {
                    preset: Box::new(nv_dsp::Preset::YoutubeNarration.to_voice_preset()),
                },
                slot: None,
            },
            Command::SetBypass {
                device: "d".into(),
                channel: 0,
                bypass: true,
            },
            Command::SelectSlot {
                device: "d".into(),
                channel: 0,
                slot: AbSlot::B,
            },
            Command::CopySlot {
                device: "d".into(),
                channel: 0,
                from: AbSlot::A,
                to: AbSlot::B,
            },
        ];
        for cmd in cmds {
            let wire = serde_json::to_string(&cmd).unwrap();
            let decoded: Command = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, cmd);
        }
    }

    #[test]
    fn recording_commands_and_reports_round_trip() {
        let cmds = [
            Command::StartRecording {
                dir: PathBuf::from("take-1"),
                name: "Episode 12".into(),
                tracks: vec![
                    RecordingTrackSpec::raw_mono("TX1", "01 TX1.wav", "usb-3-2", 0),
                    RecordingTrackSpec::mix("Mix", "Mix.wav", ""),
                ],
                count_in_secs: Some(2.0),
                auto_pause: RecordingAutoPause {
                    tx_dropout: true,
                    silence_secs: Some(30),
                    script_end: false,
                },
                rf64_limit: Some(1_000_000),
                by: Caller::User,
            },
            Command::ContinueRecording {
                dir: PathBuf::from("take-1"),
                tracks: vec![RecordingTrackSpec::raw_mono(
                    "PodMic",
                    "01 PodMic.wav",
                    "usb-3-1",
                    0,
                )],
                auto_pause: RecordingAutoPause::default(),
                rf64_limit: None,
                allow_edited: false,
                by: Caller::User,
            },
            Command::PauseRecording { by: Caller::Agent },
            Command::ResumeRecording {
                by: Caller::User,
                pick_up_from: Some(48_000),
                preroll_secs: 2.5,
            },
            Command::StopRecording { by: Caller::User },
            Command::RecordMarker {
                label: "Intro".into(),
            },
            Command::TransmitterDropout {
                device: "usb-3-2".into(),
                tx: "TX2".into(),
                dropped: true,
                track: Some(1),
            },
            Command::SetAutoPause {
                config: RecordingAutoPause {
                    tx_dropout: false,
                    silence_secs: None,
                    script_end: true,
                },
            },
        ];
        for cmd in cmds {
            let wire = serde_json::to_string(&cmd).unwrap();
            let decoded: Command = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, cmd);
        }

        let reports = [
            Report::RecordingState {
                state: RecordingTransportState::Paused,
                dir: Some(PathBuf::from("take-1")),
                frames: 96_000,
                rate: 48_000,
                auto_pause: Some(RecordingAutoPauseNote {
                    reason: "transmitter_dropout".into(),
                    message: "TX2 dropped out at 00:00:02. Press P to resume.".into(),
                }),
            },
            Report::RecordingProgress {
                frames: 192_000,
                rate: 48_000,
                disk_free_bytes: Some(10_000_000_000),
                disk_left_secs: Some(1500),
                disk_status: RecordingDiskStatus::Low,
            },
            Report::RecordingMarker {
                frame: 48_000,
                kind: MarkerKind::TxDropped,
                label: "TX2 dropped".into(),
            },
            Report::RecordingSoundLost {
                frames: 48_000,
                total_frames: 96_000,
            },
            Report::RecordingError {
                message: "disk almost full".into(),
            },
        ];
        for rep in reports {
            let wire = serde_json::to_string(&rep).unwrap();
            let decoded: Report = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, rep);
        }
    }

    #[test]
    fn monitor_and_listen_commands_and_reports_round_trip() {
        let cmds = [
            Command::SetListen {
                device: "d".into(),
                channel: 0,
                stage: Some(nv_dsp::ListenStage::DeEsser),
            },
            Command::SetListen {
                device: "d".into(),
                channel: 1,
                stage: None,
            },
            Command::SetMonitor {
                device: "d".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -18.0,
                headphones_confirmed: true,
                sink: Some("alsa_output.test".into()),
                lower_delay: true,
            },
            Command::ResetMonitorFeedback { device: "d".into() },
        ];
        for cmd in cmds {
            let wire = serde_json::to_string(&cmd).unwrap();
            let decoded: Command = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, cmd);
        }

        let rep = Report::MonitorStatus {
            device: "d".into(),
            enabled: false,
            mode: MonitorMode::Direct,
            level_db: -20.0,
            headphones_confirmed: false,
            feedback_tripped: true,
            latency_ms: Some(5.33),
            output: Some(OutputInfo::default()),
            warnings: vec![OutputInfo::bluetooth_a2dp_warning().into()],
            blocked_reason: Some(OutputInfo::speaker_warning().into()),
            requested_quantum: 256,
            actual_quantum: Some(1024),
            realtime_priority: false,
            lower_delay_available: false,
            latency_breakdown: Some(LatencyBreakdown {
                requested_quantum: 256,
                actual_quantum: Some(1024),
                sample_rate: 48_000,
                output_ms: 21.33,
                dsp_ms: 0.0,
                bluetooth_ms: None,
                total_ms: 21.33,
            }),
        };
        let wire = serde_json::to_string(&rep).unwrap();
        let decoded: Report = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, rep);
    }

    #[test]
    fn playback_and_continue_preroll_commands_and_reports_round_trip() {
        let cmds = [
            Command::ContinueRecordingWithPreroll {
                dir: PathBuf::from("take-1"),
                tracks: vec![RecordingTrackSpec::raw_mono(
                    "PodMic",
                    "01 PodMic.wav",
                    "usb-3-1",
                    0,
                )],
                auto_pause: RecordingAutoPause::default(),
                rf64_limit: None,
                allow_edited: true,
                preroll_secs: 1.5,
                by: Caller::User,
            },
            Command::PlayEdited {
                dir: PathBuf::from("take-1"),
                tracks: vec!["Mix".into()],
                from_edited: 48_000,
                to_edited: Some(240_000),
                level_db: -6.0,
                cut_fade_ms: 10.0,
                headphones_confirmed: true,
                sink: Some("alsa_output.test".into()),
                speed: 2.0,
                muted: false,
                raw: false,
            },
            Command::ScrubEdited {
                dir: PathBuf::from("take-1"),
                tracks: vec!["TX1".into()],
                frame_edited: 24_000,
                speed: -1.5,
                level_db: 0.0,
                cut_fade_ms: 10.0,
                headphones_confirmed: true,
                sink: None,
                muted: false,
            },
            Command::SetCompare {
                device: "d".into(),
                channel: 0,
                on: true,
            },
            Command::SetChannelUse {
                device: "d".into(),
                channels: ChannelUse::OneVoice,
            },
            Command::SetStripMix {
                device: "d".into(),
                channel: 1,
                gain_db: -6.0,
                pan: 0.5,
                mute: true,
            },
            Command::SetMixFader { gain_db: -3.0 },
            Command::SetMixLimiter {
                params: nv_dsp::LimiterParams::default(),
                enabled: false,
            },
            Command::PausePlayback,
            Command::ResumePlayback,
            Command::StopPlayback,
        ];
        for cmd in cmds {
            let wire = serde_json::to_string(&cmd).unwrap();
            let decoded: Command = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, cmd);
        }

        let rep = Report::PlaybackState {
            state: PlaybackStatus::Playing,
            dir: Some(PathBuf::from("take-1")),
            frame: 48_000,
            total_frames: 240_000,
            rate: 48_000,
            range_from: Some(48_000),
            range_to: Some(240_000),
            raw: false,
            error: None,
            warnings: vec![],
        };
        let wire = serde_json::to_string(&rep).unwrap();
        let decoded: Report = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, rep);
    }

    #[test]
    fn loopback_and_soundboard_commands_and_reports_round_trip() {
        let cmds = [
            Command::MeasureLoopback {
                device: Some("d".into()),
                config: LoopbackConfig {
                    target: Target::Synthetic,
                    headphones_confirmed: true,
                    quantum: 128,
                    ..LoopbackConfig::default()
                },
            },
            Command::CancelLoopback,
            Command::SoundboardOpen {
                sink: Some("alsa_output.test".into()),
            },
            Command::SoundboardClose,
            Command::SoundboardLoadBank {
                bank_id: "default".into(),
                pads: vec![PadAudioSpec {
                    pad_id: "applause".into(),
                    label: "Default: Applause".into(),
                    path: PathBuf::from("clips/applause.wav"),
                    mode: SoundboardPlayMode::OneShot,
                    trim_start_ms: 10,
                    trim_end_ms: Some(2500),
                    fade_in_ms: 5,
                    fade_out_ms: 150,
                    gain_db: -2.0,
                    cue_only: false,
                    voice_mix: true,
                }],
            },
            Command::SoundboardPlay {
                pad_id: "applause".into(),
                cue_only: Some(true),
                gain_db: -3.0,
                mode: Some(SoundboardPlayMode::Toggle),
            },
            Command::SoundboardRelease {
                pad_id: "applause".into(),
                fade_ms: Some(150),
            },
            Command::SoundboardStop {
                pad_id: "applause".into(),
                fade_ms: None,
            },
            Command::SoundboardStopAll { fade_ms: Some(100) },
            Command::SoundboardSetMix {
                gain_db: -1.5,
                mute: false,
                duck_db: -12.0,
            },
            Command::SetFollowAudio { enabled: true },
            Command::SetVoiceMix { on: true },
        ];
        for cmd in cmds {
            let wire = serde_json::to_string(&cmd).unwrap();
            let decoded: Command = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, cmd);
        }

        let sb_track = RecordingTrackSpec::soundboard("Soundboard", "Soundboard.wav");
        assert_eq!(sb_track.channel_count(), 2);
        assert_eq!(sb_track.effective_sample_format(), SampleFormat::Float32);

        let reports = [
            Report::LoopbackResult {
                result: Some(LoopbackResult {
                    latency_samples: 937.0,
                    latency_ms: 19.5208,
                    sample_rate: 48_000,
                    snr_db: -10.1,
                    peak_snr_db: 24.0,
                    confidence: 0.42,
                    actual_quantum: Some(256),
                    warnings: vec![],
                }),
                error: None,
            },
            Report::SoundboardState {
                bank_id: Some("default".into()),
                active: vec![ActivePadReport {
                    pad_id: "applause".into(),
                    position_ms: 250,
                    duration_ms: Some(2490),
                    cue_only: true,
                    fading_out: false,
                }],
            },
            Report::SoundboardError {
                pad_id: Some("bad".into()),
                message: "corrupt file".into(),
            },
            Report::FollowAudio {
                device: "synthetic".into(),
                samples_i16: vec![0, 1200, -1200],
            },
            Report::MixMeter {
                peak_db: -3.5,
                rms_db: -18.0,
                lufs_m: -17.0,
                lufs_s: -18.5,
                lufs_i: -19.0,
                limiter_db: -2.25,
            },
            Report::StageFault {
                device: "synthetic".into(),
                channel: 1,
                stage: nv_dsp::StageId::DeEsser,
                reason: "its output was not a number (NaN or infinity)".into(),
            },
            Report::VoiceMix {
                on: true,
                node: Some("norse_voice.mix".into()),
                devices: vec!["usb-3-2".into()],
                error: None,
                underruns: 2,
                dropped: 0,
            },
        ];
        for rep in reports {
            let wire = serde_json::to_string(&rep).unwrap();
            let decoded: Report = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, rep);
        }
    }
}
