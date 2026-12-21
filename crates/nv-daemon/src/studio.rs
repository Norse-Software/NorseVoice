//! Recording Studio state and IPC v4 handlers in `norse-voiced` (D17).
//!
//! Owns the studio transport (`nv_record::Transport`), pending in-app confirmations
//! (D17.10, D17.17, D17.29), non-destructive edit list delegation (`nv_record::EditList`),
//! channel-strip mixer parameters & undo history (`nv_dsp`), user voice presets
//! (`nv_profile::VoicePresetStore`), and background export jobs (`nv_export`).
//!
//! # Zero cost at idle
//!
//! No polling timers or background worker threads exist when idle. Export worker threads are
//! spawned per job and terminate immediately upon completion or cancellation.

use crate::audio::AudioTelemetry;
use crate::autopause::{
    LogindTarget, SleepInhibitor, auto_pause_note, is_single_wireless_tx, tx_info_from_param,
    wireless_tx_track_index,
};
use crate::peak_store::{PeakStore, PeaksReady, Rebuild};
use crate::service::{ClientRole, Service, lock};
use norse_rustguard::Source;
use nv_audio::proto::ChannelUse;
use nv_audio::proto::{
    Command as EngineCommand, RecordingDiskStatus, RecordingTrackSpec, RecordingTransportState,
    Report as EngineReport,
};
use nv_clean::{
    AudioBuf, BreathConfig, CancelToken as CleanCancelToken, CleanAudioInput, CleanJob,
    CleanJobOutcome, CleanOutcomeData, CleanProgress, ClickConfig, DEFAULT_CAPTURE_SECONDS,
    DEFAULT_CROSSFADE_MS, MatchVoiceConfig, PlatformTarget, PopConfig, ROOM_TONE_FILE,
    RoomToneInput, SilenceConfig, TightenPausesConfig, spawn_clean_job_with_interval,
};
use nv_dsp::{
    Chain, ChainSettings, LoudnessTarget, MixSettings, Preset, StageId, all_params, param_info,
};
use nv_export::{
    AssemblyOptions, Capabilities, ConflictPolicy, ExportError, ExportOutcome, ExportScope,
    ExportSettings, Format, LoudnessTarget as ExportLoudnessTarget, PcmDepth,
    Stage as ExportCrateStage, TakeExportOptions, TrackSelection, assemble_part_plan,
    check_dir_writable, export_take_to_dir, plan_take_export_paths,
};
use nv_guard::StudioCapability;
use nv_ipc::worker::{FollowWindow, FollowWord};
use nv_ipc::{
    AutoPauseConfig, AutoPauseNote, Event, ExportConflictPolicy, ExportFileOutcome,
    ExportFormatSpec, ExportFrameRange, ExportJobState, ExportJobStatus, ExportLoudnessReport,
    ExportPresetSummary, ExportStage, ExportTrackSelection, ExportWhat, FollowState, LineTake,
    LineTakesGroup, MixerChannelMeters, MixerChannelState, MixerGainReduction, MixerParam,
    MixerParamValue, MixerScale, MixerSlot, MixerStage, MixerState, MixerUnit, PauseOrigin,
    PendingAction, PendingConfirmation, PendingState, PrompterMode, PrompterState, Request,
    Response, ResumeMode, StudioAnalysisKind, StudioAnalysisResult, StudioCaller, StudioCut,
    StudioEditApplied, StudioEditOp, StudioEditState, StudioEditStep, StudioFinding, StudioGain,
    StudioLoudnessStats, StudioLoudnessTarget, StudioMarker, StudioMarkerKind, StudioNewMarker,
    StudioPart, StudioPause, StudioRoomToneInfo, StudioScript, StudioScriptLine,
    StudioScriptSection, StudioScriptSegment, StudioSilenceEntry, StudioSilenceFill,
    StudioSoundboardHit, StudioStatus, StudioTakeDetail, StudioTakeState, StudioTakeSummary,
    StudioTargetCheck, StudioTargetCheckItem, StudioTrackInfo, StudioTrackShift,
    StudioTransportState, TransmitterState, VoicePresetSummary, WaveformBin,
};
use nv_profile::same_name;
use nv_profile::voice_presets::{
    VoicePresetEntry, VoicePresetError, VoicePresetStore, default_voice_presets_dir,
};
use nv_record::edits::{Op as RecordOp, SilenceFill};
use nv_record::naming::{
    DEFAULT_FILE_TEMPLATE, DEFAULT_FOLDER_TEMPLATE, create_take_dir, default_record_dir,
    render_files, render_folder, sanitize_component,
};
use nv_record::peaks::{BASE_FRAMES, PeakWriter, Pyramid, peaks_path};
use nv_record::{
    AutoPauseEvent, Caller as RecordCaller, CivilTime, Clock, ContinueOptions, DEFAULT_RF64_LIMIT,
    EditList, Format as WavFormat, Journal, LocalClock, Marker, MarkerKind, PauseBy, ResumeOptions,
    SampleFormat, TakeOptions, TakeState, TrackSpec, Transport, TransportState, disk, inspect_take,
    list_takes, recover_take,
};
use nv_script::{
    DEFAULT_WPM, Emphasis, FollowState as ScriptFollowState, LineId, LineMarker, LineMarkerKind,
    LineSegment, MAX_WPM, MIN_WPM, ParseOptions, PauseKind, Prompter, PrompterConfig,
    PrompterEvent, PrompterMode as ScriptPrompterMode, PrompterWaitState, RecognizedWindow,
    RecognizedWord, Script, ScriptFormat, ScriptItem, ScriptSidecar, SpeechEnvelopeSample,
    TakeStore, has_script_sidecar,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

mod retake;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod hit_removal;
mod line_gaps;
mod voice_fx;
pub(crate) mod voice_fx_apply;
pub(crate) use voice_fx::VoiceFxRuntime;

const MAX_WAVEFORM_POINTS: usize = 2000;
const MAX_MIXER_HISTORY: usize = 200;
const PENDING_EXPIRY_SECS: u64 = 60;
const MAX_PENDING_CONFIRMATIONS: usize = 32;
const MAX_AGENT_EDIT_BATCH: usize = 200;
const MAX_SCRIPT_BYTES: u64 = 4 * 1024 * 1024;
const EXPORT_CANCEL_WAIT: Duration = Duration::from_secs(5);
const ANALYSIS_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const ANALYSIS_CANCEL_WAIT: Duration = Duration::from_secs(5);
const ROOM_TONE_META_FILE: &str = "room-tone.toml";
const ENGINE_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const FOLLOW_RING_SAMPLES: usize = 48_000;
const FOLLOW_SAMPLE_INTERVAL_MS: u64 = 500;
const PROMPTER_WORD_BROADCAST_INTERVAL: Duration = Duration::from_millis(250);

/// Configuration paths for the Recording Studio.
#[derive(Clone, Debug, Default)]
pub struct StudioConfig {
    /// Directory where recorded take folders live (`$XDG_MUSIC_DIR/Norse Voice`).
    pub recordings_dir: Option<PathBuf>,
    /// Directory where user voice presets are stored (`$XDG_CONFIG_HOME/norse-voice/voice-presets`).
    pub voice_presets_dir: Option<PathBuf>,
    /// File persisting user-approved export folders (`$XDG_STATE_HOME/norse-voice/export-dirs.toml`).
    pub export_dirs_path: Option<PathBuf>,
    /// Target D-Bus for `org.freedesktop.login1` sleep inhibition (`Disabled` in unit tests).
    pub logind: LogindTarget,
}

impl StudioConfig {
    /// Resolves studio directories from the XDG environment variables.
    pub fn from_env() -> Self {
        let state_base = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
            });
        Self {
            recordings_dir: default_record_dir(),
            voice_presets_dir: default_voice_presets_dir(),
            export_dirs_path: state_base.map(|b| b.join("norse-voice").join("export-dirs.toml")),
            logind: LogindTarget::from_env(),
        }
    }
}

/// Snapshot of a connected device used by the Recording Studio.
#[derive(Clone, Debug)]
pub(crate) struct StudioDeviceInfo {
    pub id: String,
    pub model: String,
    pub name: String,
    pub transmitters: Vec<TransmitterState>,
    /// How its channels belong together.
    pub channel_use: ChannelUse,
}

/// Thread-safe clock wrapper for `nv_record::Transport`.
#[derive(Clone)]
pub struct StudioClock(Arc<dyn Clock + Send + Sync>);

impl StudioClock {
    pub fn local() -> Self {
        Self(Arc::new(LocalClock))
    }

    pub fn new(clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self(clock)
    }
}

impl Default for StudioClock {
    fn default() -> Self {
        Self::local()
    }
}

impl Clock for StudioClock {
    fn now(&self) -> CivilTime {
        self.0.now()
    }
}

#[derive(Clone)]
struct PendingEntry {
    confirmation: PendingConfirmation,
    created: Instant,
    ttl: Duration,
}

#[derive(Clone, Debug)]
struct ApprovedToken {
    action: PendingAction,
    created: Instant,
}

#[derive(Clone, Debug, PartialEq)]
struct ChannelStrip {
    channel: String,
    label: String,
    slot: MixerSlot,
    slot_a: ChainSettings,
    slot_b: ChainSettings,
    preset_a: Option<String>,
    preset_b: Option<String>,
    preset_edited_a: bool,
    preset_edited_b: bool,
    fader_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    software_processing_allowed: bool,
    compare: bool,
    listen_stage: Option<MixerStage>,
}

impl ChannelStrip {
    fn new(channel: String, label: String, software_processing_allowed: bool) -> Self {
        Self {
            channel,
            label,
            slot: MixerSlot::A,
            slot_a: ChainSettings::bypass_all(),
            slot_b: ChainSettings::bypass_all(),
            preset_a: None,
            preset_b: None,
            preset_edited_a: false,
            preset_edited_b: false,
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            software_processing_allowed,
            compare: false,
            listen_stage: None,
        }
    }

    fn active_chain(&self) -> &ChainSettings {
        match self.slot {
            MixerSlot::A => &self.slot_a,
            MixerSlot::B => &self.slot_b,
        }
    }

    fn active_chain_mut(&mut self) -> &mut ChainSettings {
        match self.slot {
            MixerSlot::A => &mut self.slot_a,
            MixerSlot::B => &mut self.slot_b,
        }
    }

    fn active_preset(&self) -> Option<&str> {
        match self.slot {
            MixerSlot::A => self.preset_a.as_deref(),
            MixerSlot::B => self.preset_b.as_deref(),
        }
    }

    fn active_preset_edited(&self) -> bool {
        match self.slot {
            MixerSlot::A => self.preset_edited_a,
            MixerSlot::B => self.preset_edited_b,
        }
    }

    fn set_active_preset(&mut self, preset: Option<String>, edited: bool) {
        match self.slot {
            MixerSlot::A => {
                self.preset_a = preset;
                self.preset_edited_a = edited;
            }
            MixerSlot::B => {
                self.preset_b = preset;
                self.preset_edited_b = edited;
            }
        }
    }

    fn mark_preset_edited(&mut self) {
        match self.slot {
            MixerSlot::A if self.preset_a.is_some() => self.preset_edited_a = true,
            MixerSlot::B if self.preset_b.is_some() => self.preset_edited_b = true,
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MixerSnapshot {
    channels: Vec<ChannelStrip>,
    mix: MixSettings,
    mix_fader_db: f32,
    /// The voice effect of each strip (D17.56), by strip id: part of undo.
    voice_fx: std::collections::BTreeMap<String, voice_fx::StripVoiceFx>,
}

#[derive(Clone, Debug)]
struct MixerStep {
    id: u64,
    by: StudioCaller,
    before: MixerSnapshot,
    after: MixerSnapshot,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct KnownPwSource {
    device: Option<String>,
    description: String,
}

fn looks_like_podmic_usb(text: &str) -> bool {
    let normalized: String = text
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    normalized.contains("podmic usb")
}

fn is_podmic_pw_source(
    node_name: &str,
    devices: &[StudioDeviceInfo],
    known_pw_sources: &HashMap<String, KnownPwSource>,
) -> bool {
    if looks_like_podmic_usb(node_name) {
        return true;
    }
    if let Some(known) = known_pw_sources.get(node_name) {
        if looks_like_podmic_usb(&known.description) {
            return true;
        }
        if let Some(dev_id) = known.device.as_deref()
            && devices
                .iter()
                .any(|d| d.id == dev_id && d.model == "podmic-usb")
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug)]
struct MixerModel {
    channels: Vec<ChannelStrip>,
    mix: MixSettings,
    mix_fader_db: f32,
    allow_agent_during_recording: bool,
    history: Vec<MixerStep>,
    cursor: usize,
    next_step_id: u64,
    known_pw_sources: HashMap<String, KnownPwSource>,
    /// Wireless receivers, and whether they are in Merged mode. Not part of undo.
    receivers: Vec<(String, bool)>,
    /// The voice effect of each strip (D17.56), by strip id. Part of undo.
    voice_fx: std::collections::BTreeMap<String, voice_fx::StripVoiceFx>,
}

impl Default for MixerModel {
    fn default() -> Self {
        Self {
            channels: Vec::new(),
            mix: MixSettings::default(),
            mix_fader_db: 0.0,
            allow_agent_during_recording: false,
            history: Vec::new(),
            cursor: 0,
            next_step_id: 1,
            known_pw_sources: HashMap::new(),
            receivers: Vec::new(),
            voice_fx: std::collections::BTreeMap::new(),
        }
    }
}

impl MixerModel {
    fn snapshot(&self) -> MixerSnapshot {
        MixerSnapshot {
            channels: self.channels.clone(),
            mix: self.mix,
            mix_fader_db: self.mix_fader_db,
            voice_fx: self.voice_fx.clone(),
        }
    }

    fn restore(&mut self, snap: MixerSnapshot) {
        self.channels = snap.channels;
        self.mix = snap.mix;
        self.mix_fader_db = snap.mix_fader_db;
        self.voice_fx = snap.voice_fx;
    }

    fn record_step(
        &mut self,
        by: StudioCaller,
        _label: String,
        before: MixerSnapshot,
    ) -> Option<u64> {
        let after = self.snapshot();
        if before == after {
            return None;
        }
        let id = self.next_step_id;
        self.next_step_id += 1;
        self.history.truncate(self.cursor);
        self.history.push(MixerStep {
            id,
            by,
            before,
            after,
        });
        if self.history.len() > MAX_MIXER_HISTORY {
            let drop_n = self.history.len() - MAX_MIXER_HISTORY;
            self.history.drain(..drop_n);
        }
        self.cursor = self.history.len();
        Some(id)
    }

    fn sync_devices(&mut self, devices: &[StudioDeviceInfo], selected_sources: &[String]) {
        let receivers = devices.iter().filter(|d| d.model == "wireless-micro");
        self.receivers = receivers
            .map(|d| (d.id.clone(), d.channel_use == ChannelUse::OneVoice))
            .collect();
        for dev in devices {
            let allow_sw = dev.model != "podmic-usb";
            if let Some(ch) = self.channels.iter_mut().find(|c| c.channel == dev.id) {
                ch.label = dev.name.clone();
                ch.software_processing_allowed = allow_sw;
            } else {
                self.channels.push(ChannelStrip::new(
                    dev.id.clone(),
                    dev.name.clone(),
                    allow_sw,
                ));
            }
            if dev.model == "wireless-micro" && dev.channel_use == ChannelUse::Separate {
                self.add_transmitter_strips(&dev.id);
            }
        }
        for ch in &mut self.channels {
            if let Some(name) = nv_ipc::pipewire_source_name(&ch.channel) {
                ch.software_processing_allowed =
                    !is_podmic_pw_source(name, devices, &self.known_pw_sources);
            }
        }
        for src in selected_sources {
            if let Some(name) = nv_ipc::pipewire_source_name(src)
                && !self.channels.iter().any(|c| c.channel == *src)
            {
                let allow_sw = !is_podmic_pw_source(name, devices, &self.known_pw_sources);
                self.channels
                    .push(ChannelStrip::new(src.clone(), name.to_owned(), allow_sw));
            }
        }
    }

    /// The two strips of a receiver in Split. They start as the merged strip was, so a switch
    /// never takes anybody's voice preset away.
    fn add_transmitter_strips(&mut self, device: &str) {
        let Some(at) = self.channels.iter().position(|c| c.channel == device) else {
            return;
        };
        let merged = self.channels[at].clone();
        for (i, (key, name)) in [("tx1", "TX1"), ("tx2", "TX2")].into_iter().enumerate() {
            let channel = format!("{device}/{key}");
            if !self.channels.iter().any(|c| c.channel == channel) {
                let strip = ChannelStrip {
                    channel,
                    label: name.to_owned(),
                    ..merged.clone()
                };
                self.channels.insert(at + 1 + i, strip);
            }
        }
    }

    /// Whether the strip `channel` shapes sound now: a receiver has one in Merged and two in Split.
    fn is_shown(&self, channel: &str) -> bool {
        let (device, _) = engine_device_and_channel(channel);
        let receiver = self.receivers.iter().find(|(id, _)| id == device);
        match receiver {
            Some((_, merged)) => *merged == (channel == device),
            // An unplugged receiver keeps the strip of its last use out of the way.
            None => channel == device,
        }
    }

    /// The strips that shape sound now.
    fn shown(&self) -> impl Iterator<Item = &ChannelStrip> {
        self.channels.iter().filter(|c| self.is_shown(&c.channel))
    }

    fn ensure_channel(
        &mut self,
        id: &str,
        devices: &[StudioDeviceInfo],
    ) -> Result<&mut ChannelStrip, String> {
        let (device, _) = engine_device_and_channel(id);
        if !self.is_shown(id) && devices.iter().any(|d| d.id == device) {
            return Err(if id == device {
                format!(
                    "The receiver is in Split, so each transmitter has its own channel: use \
                     \"{device}/tx1\" or \"{device}/tx2\"."
                )
            } else {
                format!(
                    "The receiver is in Merged, so both transmitters share one channel: use \
                     {device:?}."
                )
            });
        }
        let pw_allow_sw = nv_ipc::pipewire_source_name(id)
            .map(|name| !is_podmic_pw_source(name, devices, &self.known_pw_sources));
        if let Some(idx) = self.channels.iter().position(|c| c.channel == id) {
            if let Some(allow_sw) = pw_allow_sw {
                self.channels[idx].software_processing_allowed = allow_sw;
            }
            return Ok(&mut self.channels[idx]);
        }
        if let Some(dev) = devices.iter().find(|d| d.id == id) {
            let allow_sw = dev.model != "podmic-usb";
            self.channels.push(ChannelStrip::new(
                dev.id.clone(),
                dev.name.clone(),
                allow_sw,
            ));
            let last = self.channels.len() - 1;
            return Ok(&mut self.channels[last]);
        }
        if let Some(name) = nv_ipc::pipewire_source_name(id) {
            let allow_sw = pw_allow_sw.unwrap_or(true);
            self.channels
                .push(ChannelStrip::new(id.to_owned(), name.to_owned(), allow_sw));
            let last = self.channels.len() - 1;
            return Ok(&mut self.channels[last]);
        }
        Err(format!(
            "No mixer channel called {id:?}. Connect a device or use a \"pw:<node.name>\" source."
        ))
    }

    fn to_ipc(&self, cpu_pct: Option<f32>) -> MixerState {
        let channels = self
            .shown()
            .map(|ch| {
                let active = ch.active_chain();
                let latency_ms = if ch.software_processing_allowed {
                    Chain::new(nv_audio::SAMPLE_RATE, active).latency_ms()
                } else {
                    0.0
                };
                let params = all_params()
                    .filter(|p| p.stage != StageId::MixLimiter)
                    .map(|p| {
                        let val = active.get(p.id).unwrap_or(p.default);
                        to_mixer_param(p, val, ch.software_processing_allowed)
                    })
                    .collect();
                MixerChannelState {
                    channel: ch.channel.clone(),
                    label: ch.label.clone(),
                    slot: ch.slot,
                    preset: ch.active_preset().map(str::to_owned),
                    preset_edited: ch.active_preset_edited(),
                    fader_db: ch.fader_db,
                    pan: ch.pan,
                    mute: ch.mute,
                    solo: ch.solo,
                    software_processing_allowed: ch.software_processing_allowed,
                    latency_ms,
                    one_voice: self.receivers.contains(&(ch.channel.clone(), true)),
                    compare: ch.compare,
                    listen_stage: ch.listen_stage,
                    params,
                }
            })
            .collect();
        let mix_params = all_params()
            .filter(|p| p.stage == StageId::MixLimiter)
            .map(|p| {
                let val = self.mix.get(p.id).unwrap_or(p.default);
                to_mixer_param(p, val, true)
            })
            .collect();
        MixerState {
            channels,
            mix_params,
            mix_fader_db: self.mix_fader_db,
            allow_agent_during_recording: self.allow_agent_during_recording,
            can_undo: self.cursor > 0,
            can_redo: self.cursor < self.history.len(),
            cpu_pct,
        }
    }
}

/// The most an assistant may move a channel's pan in one call (a quarter of the way from hard
/// left to hard right), like the 6 dB step for faders.
const AGENT_PAN_STEP: f32 = 0.5;

struct ExportJob {
    status: ExportJobStatus,
    cancel: nv_export::CancelToken,
    handle: Option<JoinHandle<()>>,
    /// Who started it: the assistant may only cancel its own jobs (F18).
    by: StudioCaller,
}

struct AnalysisJob {
    job_id: String,
    take: String,
    fraction: f32,
    finished: bool,
    cancel: CleanCancelToken,
    handle: Option<JoinHandle<()>>,
    /// How it ended, kept for `StudioAnalyseStatus` (F14).
    outcome: Option<AnalysisOutcome>,
    /// Who started it: the assistant may only cancel its own jobs (F18).
    by: StudioCaller,
}

/// How a background analysis job ended.
enum AnalysisOutcome {
    Done(Box<StudioAnalysisResult>),
    Failed(String),
    Cancelled,
}

/// Finished analysis jobs kept for `StudioAnalyseStatus`; older ones are forgotten.
const KEPT_FINISHED_ANALYSES: usize = 16;

impl AnalysisJob {
    fn to_ipc(&self) -> nv_ipc::StudioAnalysisJobStatus {
        use nv_ipc::StudioAnalysisJobState as S;
        let (state, result, error) = match &self.outcome {
            Some(AnalysisOutcome::Done(r)) => (S::Done, Some((**r).clone()), None),
            Some(AnalysisOutcome::Failed(e)) => (S::Failed, None, Some(e.clone())),
            Some(AnalysisOutcome::Cancelled) => (S::Cancelled, None, None),
            // Finished without an outcome: the worker went away with the service.
            None if self.finished => (S::Cancelled, None, None),
            None => (S::Running, None, None),
        };
        nv_ipc::StudioAnalysisJobStatus {
            job_id: self.job_id.clone(),
            take: self.take.clone(),
            state,
            fraction: self.fraction,
            result,
            error,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RoomToneMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from_frame: Option<u64>,
    level_db: f32,
}

#[derive(Serialize, Deserialize, Default)]
struct ExportDirsFile {
    #[serde(default)]
    dirs: Vec<PathBuf>,
}

struct EngineRecordingState {
    state: TransportState,
    dir: PathBuf,
    take_id: String,
    take_name: String,
    rate: u32,
    frames: u64,
    sources: Vec<String>,
    paused_by: Option<PauseOrigin>,
    pause_started: Option<CivilTime>,
    pause_count: usize,
    auto_pause: Option<AutoPauseNote>,
    disk_free_bytes: Option<u64>,
    disk_left_secs: Option<u64>,
    pending_pause_by: Option<PauseOrigin>,
    pending_auto_pause: Option<AutoPauseNote>,
    pending_marker_by: Option<StudioCaller>,
    pending_marker_kind: Option<StudioMarkerKind>,
    marker_seq: usize,
    has_soundboard: bool,
    /// The engine generation this recording runs in (`None` when unknown). A crash of another
    /// (older) engine never ends this recording (see [`Service::on_studio_engine_exit`]).
    engine_generation: Option<u64>,
}

#[derive(Default)]
struct EngineWaitState {
    seq: u64,
    waiting_kind: Option<EngineWaitKind>,
    reply: Option<EngineWaitReply>,
    /// The engine generation running when the wait began (`None`: none was running yet).
    engine_generation: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EngineWaitKind {
    State,
    Marker,
}

enum EngineWaitReply {
    State(RecordingTransportState),
    Marker(StudioMarker),
    Error(String),
}

struct StudioState {
    config: StudioConfig,
    clock: StudioClock,
    transport: Transport<StudioClock>,
    peak_writers: Vec<PeakWriter>,
    selected_sources: Vec<String>,
    last_take_id: Option<String>,
    last_take_name: Option<String>,
    last_take_dir: Option<PathBuf>,
    last_rate: u32,
    last_frames: u64,
    last_pause_count: usize,
    /// Frames of sound the open or last take lost ([`EngineReport::RecordingSoundLost`]).
    sound_lost_frames: u64,
    last_stopped_by: Option<PauseOrigin>,
    count_in_until: Option<Instant>,
    count_in_thread: Option<JoinHandle<()>>,
    count_in_timer_active: bool,
    active_track_bps: u64,
    auto_pause_user_set: bool,
    engine_rec: Option<EngineRecordingState>,
    engine_last_stopped: bool,
    pending: Vec<PendingEntry>,
    in_flight_pending: HashSet<String>,
    expired_pending_ids: VecDeque<String>,
    approved_tokens: HashMap<String, ApprovedToken>,
    next_pending_id: u64,
    pending_ttl: Duration,
    pending_thread: Option<JoinHandle<()>>,
    pending_timer_active: bool,
    shutting_down: bool,
    mixer: MixerModel,
    known_export_dirs: Vec<PathBuf>,
    export_jobs: HashMap<String, ExportJob>,
    next_export_id: u64,
    active_export_workers: Arc<AtomicUsize>,
    export_cv: Arc<(Mutex<()>, Condvar)>,
    script_sidecar: Option<ScriptSidecar>,
    script_source_path: Option<PathBuf>,
    prompter: Option<Prompter>,
    prompter_mode: ScriptPrompterMode,
    prompter_wpm: u16,
    prompter_visible: bool,
    prompter_follow_on_cpu: bool,
    follow_session_active: bool,
    follow_pcm_ring: VecDeque<i16>,
    follow_downsample_phase: f64,
    follow_window_seq: u64,
    follow_last_window_clock_ms: Option<u64>,
    last_prompter_broadcast_at: Option<Instant>,
    prompter_missing_only: bool,
    /// The chapter being read again ("Retake chapter"), while that recording runs.
    chapter_retake: Option<retake::ChapterRetake>,
    prompter_timer_thread: Option<JoinHandle<()>>,
    prompter_timer_active: bool,
    prompter_last_tick: Option<Instant>,
    line_take_counters: HashMap<LineId, u32>,
    active_line_start: Option<(LineId, u64)>,
    paused_line_pending: bool,
    active_clean_cancels: HashMap<u64, CleanCancelToken>,
    analysis_jobs: HashMap<String, AnalysisJob>,
    active_analysis_workers: Arc<AtomicUsize>,
    analysis_cv: Arc<(Mutex<()>, Condvar)>,
    next_clean_job_id: u64,
    last_peaks_grew_take: Option<String>,
    last_peaks_grew_frames: u64,
    last_peaks_grew_at: Option<Instant>,
    deleted_voice_presets: VecDeque<(String, nv_dsp::VoicePreset)>,
    trashed_takes: VecDeque<TrashedTakeRecord>,
    last_trashed_take: Option<nv_ipc::TrashedTakeSummary>,
    /// Waveform overviews in memory and their background rebuilds (ytelse F1, F5).
    peak_store: PeakStore,
    /// Notes for the person (a sidecar that could not be saved, F37), sent as
    /// [`Event::StudioNote`] once the state lock is let go.
    notes: Vec<String>,
    /// Soundboard pads played during the open recording, written to `take.toml` as
    /// `[[soundboard_hit]]` when it stops (soundboard.md F2 step 1, F7).
    sb_hits: Vec<OpenSoundboardHit>,
    /// Voice effects on during the open recording, written to `take.toml` as `[[voice_fx]]`
    /// when it stops (D17.56).
    fx_spans: Vec<voice_fx::OpenVoiceFxSpan>,
}

/// A pad played during the open recording, until the take stops.
#[derive(Clone, Debug)]
struct OpenSoundboardHit {
    /// The take it was played in.
    dir: PathBuf,
    hit: nv_record::SoundboardHit,
    /// Still waiting for the engine's marker, which gives the exact start frame.
    awaiting_marker: bool,
    /// How long the clip plays when nothing stops it (`None`: loops or toggles until stopped).
    duration_frames: Option<u64>,
}

#[derive(Clone, Debug)]
struct TrashedTakeRecord {
    trashed: nv_record::TrashedTake,
}

enum TrashExec {
    Trashed {
        trash_path: PathBuf,
        trash_entry: String,
    },
    Permanent,
    Unavailable(String),
}

impl StudioState {
    fn new(config: StudioConfig) -> Self {
        let clock = StudioClock::local();
        let transport = Transport::new(clock.clone(), nv_record::AutoPauseConfig::default());
        let known_export_dirs = config
            .export_dirs_path
            .as_deref()
            .map(load_export_dirs)
            .unwrap_or_default();
        Self {
            config,
            clock,
            transport,
            peak_writers: Vec::new(),
            selected_sources: Vec::new(),
            last_take_id: None,
            last_take_name: None,
            last_take_dir: None,
            last_rate: 0,
            last_frames: 0,
            last_pause_count: 0,
            sound_lost_frames: 0,
            last_stopped_by: None,
            count_in_until: None,
            count_in_thread: None,
            count_in_timer_active: false,
            active_track_bps: 0,
            auto_pause_user_set: false,
            engine_rec: None,
            engine_last_stopped: false,
            pending: Vec::new(),
            in_flight_pending: HashSet::new(),
            expired_pending_ids: VecDeque::new(),
            approved_tokens: HashMap::new(),
            next_pending_id: 1,
            pending_ttl: Duration::from_secs(PENDING_EXPIRY_SECS),
            pending_thread: None,
            pending_timer_active: false,
            shutting_down: false,
            mixer: MixerModel::default(),
            known_export_dirs,
            export_jobs: HashMap::new(),
            next_export_id: 1,
            active_export_workers: Arc::new(AtomicUsize::new(0)),
            export_cv: Arc::new((Mutex::new(()), Condvar::new())),
            script_sidecar: None,
            script_source_path: None,
            prompter: None,
            prompter_mode: ScriptPrompterMode::Manual,
            prompter_wpm: DEFAULT_WPM,
            prompter_visible: false,
            prompter_follow_on_cpu: false,
            follow_session_active: false,
            follow_pcm_ring: VecDeque::new(),
            follow_downsample_phase: 0.0,
            follow_window_seq: 0,
            follow_last_window_clock_ms: None,
            last_prompter_broadcast_at: None,
            prompter_missing_only: false,
            chapter_retake: None,
            prompter_timer_thread: None,
            prompter_timer_active: false,
            prompter_last_tick: None,
            line_take_counters: HashMap::new(),
            active_line_start: None,
            paused_line_pending: false,
            active_clean_cancels: HashMap::new(),
            analysis_jobs: HashMap::new(),
            active_analysis_workers: Arc::new(AtomicUsize::new(0)),
            analysis_cv: Arc::new((Mutex::new(()), Condvar::new())),
            next_clean_job_id: 1,
            last_peaks_grew_take: None,
            last_peaks_grew_frames: 0,
            last_peaks_grew_at: None,
            deleted_voice_presets: VecDeque::new(),
            trashed_takes: VecDeque::new(),
            last_trashed_take: None,
            peak_store: PeakStore::default(),
            notes: Vec::new(),
            sb_hits: Vec::new(),
            fx_spans: Vec::new(),
        }
    }

    fn reset_peaks_grew(&mut self, take: Option<String>, frames: u64) {
        self.last_peaks_grew_take = take;
        self.last_peaks_grew_frames = frames;
        self.last_peaks_grew_at = None;
    }

    fn take_peaks_grew_event(&mut self, take: &str, frames: u64, now: Instant) -> Option<Event> {
        if take.is_empty() {
            return None;
        }
        if self.last_peaks_grew_take.as_deref() != Some(take) {
            self.last_peaks_grew_take = Some(take.to_owned());
            self.last_peaks_grew_frames = 0;
            self.last_peaks_grew_at = None;
        }
        if frames <= self.last_peaks_grew_frames {
            return None;
        }
        let due = self
            .last_peaks_grew_at
            .is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(1));
        if !due {
            return None;
        }
        self.last_peaks_grew_frames = frames;
        self.last_peaks_grew_at = Some(now);
        Some(Event::StudioPeaksGrew {
            take: take.to_owned(),
            frames,
        })
    }

    fn active_transport_state(&self) -> TransportState {
        if let Some(er) = &self.engine_rec {
            er.state
        } else if self.engine_last_stopped {
            TransportState::Stopped
        } else {
            self.transport.state()
        }
    }

    fn active_take_dir(&self) -> Option<&Path> {
        self.engine_rec
            .as_ref()
            .map(|e| e.dir.as_path())
            .or(self.last_take_dir.as_deref())
            .or_else(|| self.transport.dir())
    }

    fn active_position(&self) -> u64 {
        self.engine_rec
            .as_ref()
            .map_or_else(|| self.transport.position(), |e| e.frames)
    }

    fn is_recording_or_paused(&self) -> bool {
        matches!(
            self.active_transport_state(),
            TransportState::Recording | TransportState::Paused
        )
    }

    fn is_recording_soundboard(&self) -> bool {
        if !self.is_recording_or_paused() {
            return false;
        }
        if let Some(er) = &self.engine_rec {
            return er.has_soundboard;
        }
        self.transport.journal().is_some_and(|j| {
            j.tracks
                .iter()
                .any(|t| t.name == "Soundboard" || t.file == nv_record::SOUNDBOARD_TRACK_FILE)
        })
    }

    fn voice_preset_store(&self) -> Option<VoicePresetStore> {
        self.config
            .voice_presets_dir
            .as_ref()
            .map(VoicePresetStore::new)
    }

    fn recordings_dir(&self) -> Result<&Path, String> {
        self.config.recordings_dir.as_deref().ok_or_else(|| {
            "No recordings folder is configured (set XDG_MUSIC_DIR or HOME).".to_owned()
        })
    }

    fn resolve_take_dir(&self, take_id: &str) -> Result<PathBuf, String> {
        if !is_safe_take_id(take_id) {
            return Err(format!("Invalid take id {take_id:?}."));
        }
        let root = self.recordings_dir()?;
        let dir = root.join(take_id);
        if !dir.is_dir() {
            return Err(format!(
                "No take called {take_id:?} was found in {}.",
                root.display()
            ));
        }
        Ok(dir)
    }

    fn prune_expired_pending(&mut self) -> Vec<PendingConfirmation> {
        let now = Instant::now();
        let ttl = self.pending_ttl;
        self.approved_tokens
            .retain(|_, tok| now.duration_since(tok.created) < ttl);
        let mut expired = Vec::new();
        let mut expired_ids = Vec::new();
        self.pending.retain(|entry| {
            if now.duration_since(entry.created) >= entry.ttl {
                let mut resolved = entry.confirmation.clone();
                resolved.state = PendingState::Expired;
                expired_ids.push(resolved.id.clone());
                expired.push(resolved);
                false
            } else {
                true
            }
        });
        for id in expired_ids {
            if self.expired_pending_ids.len() >= 64 {
                self.expired_pending_ids.pop_front();
            }
            self.expired_pending_ids.push_back(id);
        }
        expired
    }

    fn count_in_state(&self) -> (bool, Option<f32>) {
        let Some(until) = self.count_in_until else {
            return (false, None);
        };
        let now = Instant::now();
        if now < until {
            (true, Some((until - now).as_secs_f32()))
        } else {
            (false, None)
        }
    }

    fn authorize_caller_action(
        &mut self,
        by: StudioCaller,
        confirm_token: Option<&str>,
        expected: &PendingAction,
        action_name: &str,
    ) -> Result<(), String> {
        let now = Instant::now();
        let ttl = self.pending_ttl;
        self.approved_tokens
            .retain(|_, tok| now.duration_since(tok.created) < ttl);
        if by == StudioCaller::User {
            return Ok(());
        }
        let Some(tok) = confirm_token.filter(|t| !t.is_empty()) else {
            return Err(format!(
                "The assistant cannot {action_name} without in-app confirmation. Use the \
                 request-* variant to ask the user first."
            ));
        };
        let Some(entry) = self.approved_tokens.remove(tok) else {
            return Err(format!(
                "The assistant cannot {action_name} without a valid, unused in-app confirmation \
                 token. Use the request-* variant to ask the user first."
            ));
        };
        let age = now.duration_since(entry.created);
        if age >= ttl {
            return Err(format!(
                "Confirmation token for {action_name} has expired; ask the user to confirm again."
            ));
        }
        if entry.action != *expected {
            return Err(format!(
                "Confirmation token does not match the requested {action_name} parameters."
            ));
        }
        Ok(())
    }

    fn active_pending(&self) -> Vec<PendingConfirmation> {
        self.pending
            .iter()
            .map(|e| e.confirmation.clone())
            .collect()
    }

    fn join_finished_exports(&mut self) {
        for job in self.export_jobs.values_mut() {
            if matches!(
                job.status.state,
                ExportJobState::Done | ExportJobState::Cancelled | ExportJobState::Failed
            ) && let Some(h) = job.handle.take()
            {
                let _ = h.join();
            }
        }
    }

    fn join_finished_analyses(&mut self) {
        for job in self.analysis_jobs.values_mut() {
            if job.finished
                && let Some(h) = job.handle.take()
            {
                let _ = h.join();
            }
        }
        // Keep the newest finished jobs (and every running one) for `StudioAnalyseStatus`.
        let mut finished: Vec<(u64, String)> = self
            .analysis_jobs
            .values()
            .filter(|j| j.finished && j.handle.is_none())
            .map(|j| (analysis_job_number(&j.job_id), j.job_id.clone()))
            .collect();
        if finished.len() > KEPT_FINISHED_ANALYSES {
            finished.sort();
            let drop = finished.len() - KEPT_FINISHED_ANALYSES;
            for (_, id) in finished.into_iter().take(drop) {
                self.analysis_jobs.remove(&id);
            }
        }
    }

    fn next_line_take_no(&mut self, line_id: &LineId) -> u32 {
        let from_store = self
            .script_sidecar
            .as_ref()
            .and_then(|s| s.take_store.get(line_id))
            .map_or(0, |g| g.takes.len() as u32);
        let entry = self
            .line_take_counters
            .entry(line_id.clone())
            .or_insert(from_store);
        *entry = (*entry).max(from_store) + 1;
        *entry
    }

    fn init_script_for_new_take(&mut self, dir: &Path, in_process: bool) -> Option<String> {
        let sidecar = self.script_sidecar.as_mut()?;
        sidecar.take_store = TakeStore::new();
        let _ = sidecar.save_to_take_dir(dir);
        self.line_take_counters.clear();
        self.active_line_start = None;
        self.paused_line_pending = false;
        let line = if let Some(prompter) = self.prompter.as_mut() {
            prompter.set_recording_paused(false);
            prompter.current_line().cloned()
        } else {
            None
        };
        let line = line?;
        self.line_take_counters.insert(line.id.clone(), 1);
        self.active_line_start = Some((line.id.clone(), 0));
        let marker = LineMarker::for_script_line(0, LineMarkerKind::LineStart, &line, 1);
        let label = marker.to_record_marker().label;
        if in_process {
            let _ = self.transport.add_marker(&label);
            None
        } else {
            Some(label)
        }
    }

    fn resume_script_on_continue(
        &mut self,
        dir: &Path,
        pos: u64,
        in_process: bool,
    ) -> Option<String> {
        if self.script_sidecar.is_none()
            && has_script_sidecar(dir)
            && let Ok(journal) = Journal::read(dir)
            && let Ok(sidecar) =
                ScriptSidecar::load_from_take_dir_with_journal(dir, &journal, Some(pos))
        {
            let cfg = PrompterConfig::default()
                .with_mode(self.prompter_mode)
                .with_fixed_wpm(self.prompter_wpm)
                .with_pause_at_end_of_script(self.transport.config().script_end);
            let prompter = Prompter::new(sidecar.script.clone(), cfg);
            self.line_take_counters.clear();
            for (id, group) in sidecar.take_store.iter() {
                self.line_take_counters
                    .insert(id.clone(), group.takes.len() as u32);
            }
            self.script_sidecar = Some(sidecar);
            self.prompter = Some(prompter);
            self.script_source_path = None;
        }
        let line = if let Some(prompter) = self.prompter.as_mut() {
            prompter.set_recording_paused(false);
            prompter.current_line().cloned()
        } else {
            None
        };
        if let Some(sidecar) = self.script_sidecar.as_ref() {
            let saved = sidecar.save_takes_to_take_dir(dir);
            note_line_takes_saved(&mut self.notes, saved);
        }
        self.paused_line_pending = false;
        let line = line?;
        self.script_sidecar.as_ref()?;
        let take_no = self.next_line_take_no(&line.id);
        self.active_line_start = Some((line.id.clone(), pos));
        let marker = LineMarker::for_script_line(pos, LineMarkerKind::LineStart, &line, take_no);
        let label = marker.to_record_marker().label;
        if in_process {
            let _ = self.transport.add_marker(&label);
            None
        } else {
            Some(label)
        }
    }

    fn finalize_script_on_stop(&mut self, dir: &Path, total_frames: u64) {
        self.write_soundboard_hits(dir, total_frames);
        self.write_voice_fx_uses(dir, total_frames);
        if let Some(prompter) = self.prompter.as_mut() {
            prompter.set_recording_paused(false);
        }
        let now_iso = self.clock.now().to_iso();
        self.paused_line_pending = false;
        let active = self.active_line_start.take();
        if let Some(sidecar) = self.script_sidecar.as_mut() {
            if let Some((line_id, from_frame)) = active
                && total_frames > from_frame
            {
                if let Some(line) = sidecar.script.line_by_id(&line_id).cloned() {
                    sidecar.take_store.record_take_for_line(
                        &line,
                        from_frame,
                        total_frames,
                        Some(now_iso),
                    );
                } else {
                    sidecar.take_store.record_take(
                        line_id,
                        from_frame,
                        total_frames,
                        Some(now_iso),
                    );
                }
            }
            let saved = sidecar.save_takes_to_take_dir(dir);
            note_line_takes_saved(&mut self.notes, saved);
        }
    }

    /// Writes the pads played in the take that just stopped to its `take.toml`
    /// (`[[soundboard_hit]]`). A hit with no end yet ends after its clip, or with the take.
    fn write_soundboard_hits(&mut self, dir: &Path, total_frames: u64) {
        let open = std::mem::take(&mut self.sb_hits);
        let hits: Vec<nv_record::SoundboardHit> = open
            .into_iter()
            .filter(|h| h.dir == dir)
            .map(|h| {
                let mut hit = h.hit;
                let end = hit
                    .end_frame
                    .or_else(|| h.duration_frames.map(|d| hit.frame.saturating_add(d)))
                    .unwrap_or(total_frames);
                hit.end_frame = Some(end.min(total_frames.max(hit.frame)).max(hit.frame));
                hit
            })
            .collect();
        if let Err(e) = nv_record::add_soundboard_hits(dir, &hits) {
            self.notes.push(format!(
                "The list of soundboard sounds played in this take could not be saved ({e}). \
                 The recording and its markers are safe."
            ));
        }
    }

    /// Cuts what was read again, as one step the person can undo: the takes of each line that
    /// another was chosen over.
    fn cut_unused_takes_on_stop(&mut self, dir: &Path) {
        let Some(sidecar) = self.script_sidecar.as_ref() else {
            return;
        };
        let now = self.clock.now();
        if let Err(e) = cut_unused_takes(dir, sidecar, now) {
            eprintln!("norse-voiced: the unused takes were not cut: {e}");
        }
    }

    fn prompter_state(&self) -> PrompterState {
        let mode = to_ipc_prompter_mode(self.prompter_mode);
        let follow_on_cpu = mode == PrompterMode::FollowVoice && self.prompter_follow_on_cpu;
        let Some(prompter) = &self.prompter else {
            return PrompterState {
                loaded: false,
                mode,
                wpm: self.prompter_wpm,
                learned_wpm: None,
                line_index: 0,
                line_id: None,
                word_index: 0,
                current_take_no: 0,
                waiting_for_manual_pause: false,
                voice_active: false,
                follow_state: FollowState::VoiceOnly,
                follow_on_cpu,
                visible: self.prompter_visible,
                missing_only: false,
                retake_chapter: None,
            };
        };
        let snap = prompter.snapshot();
        let mode = to_ipc_prompter_mode(snap.mode);
        let follow_on_cpu = mode == PrompterMode::FollowVoice && self.prompter_follow_on_cpu;
        let line_id_str = snap.line_id.as_ref().map(|id| id.0.clone());
        let current_take_no = snap
            .line_id
            .as_ref()
            .map(|id| {
                self.line_take_counters.get(id).copied().unwrap_or_else(|| {
                    self.script_sidecar
                        .as_ref()
                        .and_then(|s| s.take_store.get(id))
                        .map_or(1, |g| (g.takes.len() as u32).max(1))
                })
            })
            .unwrap_or(0);
        let learned_wpm = if mode == PrompterMode::FollowVoice {
            Some(snap.current_wpm)
        } else {
            None
        };
        PrompterState {
            loaded: true,
            mode,
            wpm: prompter.config().fixed_wpm,
            learned_wpm,
            line_index: snap
                .line_index
                .unwrap_or_else(|| prompter.script().lines.len()),
            line_id: line_id_str,
            word_index: snap.word_index,
            current_take_no,
            waiting_for_manual_pause: matches!(
                snap.wait_state,
                PrompterWaitState::ManualPauseMarker { .. }
            ),
            voice_active: snap.voice_active,
            follow_state: to_ipc_follow_state(prompter.follow_state()),
            follow_on_cpu,
            visible: self.prompter_visible,
            missing_only: self.prompter_missing_only,
            retake_chapter: self.chapter_retake.as_ref().map(|r| r.chapter),
        }
    }

    fn studio_script_snapshot(&self) -> Option<StudioScript> {
        let sidecar = self.script_sidecar.as_ref()?;
        let wpm = self
            .prompter
            .as_ref()
            .map_or(self.prompter_wpm, Prompter::current_wpm);
        Some(build_studio_script(
            sidecar,
            self.script_source_path.as_deref(),
            wpm,
        ))
    }

    fn status_snapshot(&self, devices: &[StudioDeviceInfo]) -> StudioStatus {
        let sources = if self.selected_sources.is_empty() {
            devices.iter().map(|d| d.id.clone()).collect()
        } else {
            self.selected_sources.clone()
        };
        let transmitters = devices
            .iter()
            .flat_map(|d| d.transmitters.iter().cloned())
            .collect();

        if let Some(er) = &self.engine_rec {
            let now = self.clock.now();
            let position_secs = if er.rate > 0 {
                er.frames as f64 / f64::from(er.rate)
            } else {
                0.0
            };
            let paused_secs = if er.state == TransportState::Paused {
                er.pause_started
                    .map(|s| (now.to_unix_secs() - s.to_unix_secs()).max(0) as u64)
            } else {
                None
            };
            let (disk_free_bytes, disk_left_secs) = match (er.disk_free_bytes, er.disk_left_secs) {
                (Some(f), Some(l)) => (Some(f), Some(l)),
                _ => self.disk_info(),
            };
            let (counting_in, count_in_left_secs) = if er.state == TransportState::Recording {
                self.count_in_state()
            } else {
                (false, None)
            };
            let state = if counting_in {
                StudioTransportState::CountIn
            } else {
                map_transport_state(er.state)
            };
            return StudioStatus {
                state,
                take_id: Some(er.take_id.clone()),
                take_name: Some(er.take_name.clone()),
                take_dir: Some(er.dir.clone()),
                rate: er.rate,
                position_frames: er.frames,
                position_secs,
                paused_secs,
                paused_by: if er.state == TransportState::Paused {
                    er.paused_by
                } else {
                    None
                },
                stopped_by: None,
                count_in_left_secs,
                auto_pause: er.auto_pause.clone(),
                pause_count: er.pause_count,
                disk_free_bytes,
                disk_left_secs,
                sound_lost_secs: self.sound_lost_secs(),
                sources,
                transmitters,
                lufs_m: None,
                lufs_s: None,
                lufs_i: None,
                auto_pause_config: map_auto_pause_to_ipc(self.transport.config()),
                allow_agent_mixer_during_recording: self.mixer.allow_agent_during_recording,
                pending: self.active_pending(),
                last_trashed_take: self.last_trashed_take.clone(),
            };
        }

        if self.engine_last_stopped {
            let position_secs = if self.last_rate > 0 {
                self.last_frames as f64 / f64::from(self.last_rate)
            } else {
                0.0
            };
            let (disk_free_bytes, disk_left_secs) = self.disk_info();
            return StudioStatus {
                state: StudioTransportState::Stopped,
                take_id: self.last_take_id.clone(),
                take_name: self.last_take_name.clone(),
                take_dir: self.last_take_dir.clone(),
                rate: self.last_rate,
                position_frames: self.last_frames,
                position_secs,
                paused_secs: None,
                paused_by: None,
                stopped_by: self.last_stopped_by,
                count_in_left_secs: None,
                auto_pause: None,
                pause_count: self.last_pause_count,
                disk_free_bytes,
                disk_left_secs,
                sound_lost_secs: self.sound_lost_secs(),
                sources,
                transmitters,
                lufs_m: None,
                lufs_s: None,
                lufs_i: None,
                auto_pause_config: map_auto_pause_to_ipc(self.transport.config()),
                allow_agent_mixer_during_recording: self.mixer.allow_agent_during_recording,
                pending: self.active_pending(),
                last_trashed_take: self.last_trashed_take.clone(),
            };
        }

        let t_status = self.transport.status();
        let journal = self.transport.journal();
        let take_dir = self.transport.dir().map(Path::to_path_buf);
        let take_id = take_dir
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| self.last_take_id.clone());
        let take_name = journal
            .map(|j| j.name.clone())
            .or_else(|| self.last_take_name.clone());
        let rate = journal.map_or(self.last_rate, |j| j.rate);
        let (position_frames, pause_count) = if t_status.state == TransportState::Stopped {
            (self.last_frames, self.last_pause_count)
        } else {
            (t_status.position, t_status.pause_count)
        };
        let position_secs = if rate > 0 {
            position_frames as f64 / f64::from(rate)
        } else {
            0.0
        };
        let paused_by = if t_status.state == TransportState::Paused {
            journal
                .and_then(|j| j.pauses.last())
                .map(|p| map_pause_by(p.by))
        } else {
            None
        };
        let (counting_in, count_in_left_secs) = if t_status.state == TransportState::Recording {
            self.count_in_state()
        } else {
            (false, None)
        };
        let state = if counting_in {
            StudioTransportState::CountIn
        } else {
            map_transport_state(t_status.state)
        };
        let stopped_by = if t_status.state == TransportState::Stopped {
            self.last_stopped_by
        } else {
            None
        };
        let (disk_free_bytes, disk_left_secs) = self.disk_info();
        StudioStatus {
            state,
            take_id,
            take_name,
            take_dir,
            rate,
            position_frames,
            position_secs,
            paused_secs: t_status.paused_secs,
            paused_by,
            stopped_by,
            count_in_left_secs,
            auto_pause: t_status.auto_pause.map(|n| AutoPauseNote {
                reason: n.reason.to_owned(),
                message: n.message,
            }),
            pause_count,
            disk_free_bytes,
            disk_left_secs,
            sound_lost_secs: self.sound_lost_secs(),
            sources,
            transmitters,
            lufs_m: None,
            lufs_s: None,
            lufs_i: None,
            auto_pause_config: map_auto_pause_to_ipc(self.transport.config()),
            allow_agent_mixer_during_recording: self.mixer.allow_agent_during_recording,
            pending: self.active_pending(),
            last_trashed_take: self.last_trashed_take.clone(),
        }
    }

    fn sound_lost_secs(&self) -> Option<f64> {
        let rate = f64::from(self.last_rate.max(1));
        (self.sound_lost_frames > 0).then(|| self.sound_lost_frames as f64 / rate)
    }

    fn disk_info(&self) -> (Option<u64>, Option<u64>) {
        let probe_path = self
            .active_take_dir()
            .or(self.config.recordings_dir.as_deref())
            .and_then(existing_ancestor);
        let Some(path) = probe_path else {
            return (None, None);
        };
        let Ok(free) = disk::free_space(path) else {
            return (None, None);
        };
        let bps = if self.active_track_bps > 0 {
            self.active_track_bps
        } else {
            // Default estimate: 48 kHz * (24-bit mono + 32-bit float stereo) = 528_000 B/s
            528_000
        };
        (Some(free), Some(disk::seconds_left(free, bps)))
    }
}

/// Recording Studio subsystem held by [`Service`].
pub struct Studio {
    state: Mutex<StudioState>,
    /// Voice effect settings, faults and what the engine was told (D17.56). A leaf lock: never
    /// held while another lock is taken.
    voice_fx: Mutex<VoiceFxRuntime>,
    /// Held from working out what the engine should run until it is told, so two changes at once
    /// reach it (and `config.toml`) in the order they were made. Taken before every other lock.
    voice_fx_order: Mutex<()>,
    sleep_inhibitor: Mutex<Option<SleepInhibitor>>,
    engine_wait: (Mutex<EngineWaitState>, Condvar),
    pending_cv: Condvar,
    count_in_cv: Condvar,
    prompter_cv: Condvar,
}

impl Studio {
    pub(crate) fn new(config: StudioConfig) -> Self {
        Self {
            state: Mutex::new(StudioState::new(config)),
            voice_fx: Mutex::new(VoiceFxRuntime::default()),
            voice_fx_order: Mutex::new(()),
            sleep_inhibitor: Mutex::new(None),
            engine_wait: (Mutex::new(EngineWaitState::default()), Condvar::new()),
            pending_cv: Condvar::new(),
            count_in_cv: Condvar::new(),
            prompter_cv: Condvar::new(),
        }
    }

    pub(crate) fn shutdown(&self) {
        // Stops the waveform rebuilds (and waits for them) before anything else.
        let peaks = lock(&self.state).peak_store.clone();
        peaks.shutdown();
        let (pending_t, count_in_t, prompter_t, analysis_handles, analysis_cv, active_analyses) = {
            let mut st = lock(&self.state);
            st.shutting_down = true;
            st.count_in_until = None;
            self.pending_cv.notify_all();
            self.count_in_cv.notify_all();
            self.prompter_cv.notify_all();
            for cancel in st.active_clean_cancels.values() {
                cancel.cancel();
            }
            for job in st.analysis_jobs.values() {
                job.cancel.cancel();
            }
            let analysis_handles: Vec<JoinHandle<()>> = st
                .analysis_jobs
                .values_mut()
                .filter_map(|j| j.handle.take())
                .collect();
            (
                st.pending_thread.take(),
                st.count_in_thread.take(),
                st.prompter_timer_thread.take(),
                analysis_handles,
                Arc::clone(&st.analysis_cv),
                Arc::clone(&st.active_analysis_workers),
            )
        };
        if let Some(h) = pending_t {
            let _ = h.join();
        }
        if let Some(h) = count_in_t {
            let _ = h.join();
        }
        if let Some(h) = prompter_t {
            let _ = h.join();
        }
        // The last `Arc<Service>` may be held by an analysis thread itself, so this can run on
        // that thread: never join the current thread (that panics on Linux); it ends right after.
        let me = std::thread::current().id();
        let mut own = 0;
        for h in analysis_handles {
            if h.thread().id() == me {
                own = 1;
            } else {
                let _ = h.join();
            }
        }
        if active_analyses.load(Ordering::SeqCst) > own {
            let mut g = lock(&analysis_cv.0);
            let deadline = Instant::now() + ANALYSIS_CANCEL_WAIT;
            while active_analyses.load(Ordering::SeqCst) > own {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, _) = analysis_cv
                    .1
                    .wait_timeout(g, rem)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                g = next;
            }
        }
    }
}

impl Drop for Studio {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Ensures the active export worker count is decremented and condvar notified even on panic.
struct ExportWorkerGuard {
    active: Arc<AtomicUsize>,
    cv: Arc<(Mutex<()>, Condvar)>,
}

impl Drop for ExportWorkerGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        let _g = lock(&self.cv.0);
        self.cv.1.notify_all();
    }
}

impl Service {
    /// Updates Recording Studio directories (used by tests and configuration).
    pub fn configure_studio(&self, config: StudioConfig) {
        let mut st = lock(&self.studio().state);
        st.known_export_dirs = config
            .export_dirs_path
            .as_deref()
            .map(load_export_dirs)
            .unwrap_or_default();
        st.config = config;
    }

    /// Replaces the studio clock (for deterministic tests with `ManualClock`).
    pub fn set_studio_clock(&self, clock: Arc<dyn Clock + Send + Sync>) {
        let mut st = lock(&self.studio().state);
        let wrapped = StudioClock::new(clock);
        let cfg = st.transport.config();
        st.clock = wrapped.clone();
        st.transport = Transport::new(wrapped, cfg);
    }

    /// Configures the pending confirmation expiration timeout (defaults to 60 s).
    pub fn set_studio_pending_ttl(&self, ttl: Duration) {
        lock(&self.studio().state).pending_ttl = ttl;
        self.sync_pending_timer();
    }

    /// Resolves `take` to its directory for playback, refusing only while actively recording
    /// (allowed when paused or stopped). When any track selects `"enhanced"` in `versions.toml`
    /// or an active `"Preview 10 s"` audition is running on `take`, stages a non-destructive
    /// playback directory under `<recordings>/.nv-processing/playback/<take>` with blended audio.
    pub(crate) fn studio_resolve_take_for_playback(&self, take: &str) -> Result<PathBuf, String> {
        let take_dir = {
            let st = lock(&self.studio().state);
            if st.active_transport_state() == TransportState::Recording {
                return Err("Cannot play take while recording is active.".to_owned());
            }
            st.resolve_take_dir(take)?
        };
        let preview = self.preview_audition_for(take);
        if preview.is_none() && self.processing_on_playback_starting(take) {
            return Ok(take_dir);
        }
        stage_playback_take_dir(take, &take_dir, preview.as_ref())
    }

    /// Resolves which tracks to play for `dir` while respecting the mixer's solo & mute state.
    /// Returns `(tracks, all_muted)`: an empty `tracks` with `all_muted == false` uses the
    /// default `"Mix"`/all-tracks selection; `all_muted == true` plays digital silence.
    pub(crate) fn studio_playback_tracks_for_mixer(&self, dir: &Path) -> (Vec<String>, bool) {
        let mixer = {
            let st = lock(&self.studio().state);
            st.mixer.to_ipc(None)
        };
        let any_solo = mixer.channels.iter().any(|c| c.solo);
        let any_mute = mixer.channels.iter().any(|c| c.mute);
        if !any_solo && !any_mute {
            return (Vec::new(), false);
        }
        let Ok(journal) = Journal::read(dir) else {
            return (Vec::new(), false);
        };
        let non_mix: Vec<&str> = journal
            .tracks
            .iter()
            .filter(|t| !t.name.eq_ignore_ascii_case("mix"))
            .map(|t| t.name.as_str())
            .collect();
        if non_mix.is_empty() {
            let any_audible = mixer
                .channels
                .iter()
                .any(|c| !c.mute && (!any_solo || c.solo));
            return (Vec::new(), !mixer.channels.is_empty() && !any_audible);
        }
        let mut selected = Vec::new();
        for track_name in non_mix {
            let matched = mixer.channels.iter().find(|c| {
                c.channel == track_name
                    || c.label.eq_ignore_ascii_case(track_name)
                    || nv_ipc::pipewire_source_name(&c.channel)
                        .is_some_and(|n| n.eq_ignore_ascii_case(track_name))
                    || c.channel
                        .rsplit('/')
                        .next()
                        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(track_name))
                    || (c.one_voice && ["TX1", "TX2"].contains(&track_name))
            });
            let audible = match matched {
                Some(c) => !c.mute && (!any_solo || c.solo),
                None => !any_solo,
            };
            if audible {
                selected.push(track_name.to_owned());
            }
        }
        if selected.is_empty() {
            (Vec::new(), true)
        } else {
            (selected, false)
        }
    }

    /// Appends interleaved `f32` audio samples to track `track` of the currently open recording
    /// and updates its `.nvpk` peak pyramid.
    pub fn studio_write_frames(&self, track: usize, samples: &[f32]) -> Result<(), String> {
        let ev = {
            let mut st = lock(&self.studio().state);
            st.transport
                .write(track, samples)
                .map_err(|e| e.to_string())?;
            if track == 0 && st.follow_session_active && st.prompter.is_some() {
                let channels = st
                    .transport
                    .journal()
                    .and_then(|j| j.tracks.first())
                    .map_or(1, |t| usize::from(t.channels.max(1)));
                let rate = st.last_rate.max(48_000);
                let mut phase = st.follow_downsample_phase;
                let mut ring = std::mem::take(&mut st.follow_pcm_ring);
                push_follow_f32_to_ring(&mut ring, &mut phase, samples, channels, rate);
                st.follow_pcm_ring = ring;
                st.follow_downsample_phase = phase;
            }
            if let Some(pw) = st.peak_writers.get_mut(track) {
                pw.push(samples);
            }
            if st.transport.state() == TransportState::Recording {
                let pos = st.transport.position();
                let take_id = st
                    .transport
                    .dir()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .or_else(|| st.last_take_id.clone())
                    .unwrap_or_default();
                let ev = st.take_peaks_grew_event(&take_id, pos, Instant::now());
                if ev.is_some() {
                    let _ = st.transport.flush();
                    for pw in &mut st.peak_writers {
                        let _ = pw.flush();
                    }
                }
                ev
            } else {
                None
            }
        };
        if let Some(ev) = ev {
            self.broadcast(&ev);
        }
        Ok(())
    }

    /// Flushes and syncs the open recording's WAV headers and peak files.
    pub fn studio_sync(&self) -> Result<(), String> {
        let ev = {
            let mut st = lock(&self.studio().state);
            st.transport.sync().map_err(|e| e.to_string())?;
            for pw in &mut st.peak_writers {
                pw.flush().map_err(|e| e.to_string())?;
            }
            if st.transport.state() == TransportState::Recording {
                let pos = st.transport.position();
                let take_id = st
                    .transport
                    .dir()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .or_else(|| st.last_take_id.clone())
                    .unwrap_or_default();
                st.take_peaks_grew_event(&take_id, pos, Instant::now())
            } else {
                None
            }
        };
        if let Some(ev) = ev {
            self.broadcast(&ev);
        }
        Ok(())
    }

    /// Number of currently running background export worker threads (0 when idle).
    pub fn studio_active_export_workers(&self) -> usize {
        let mut st = lock(&self.studio().state);
        st.join_finished_exports();
        st.active_export_workers.load(Ordering::SeqCst)
    }

    /// Number of currently running background Clean up / analysis worker threads (0 when idle).
    pub fn studio_active_analysis_workers(&self) -> usize {
        let mut st = lock(&self.studio().state);
        st.join_finished_analyses();
        st.active_analysis_workers.load(Ordering::SeqCst)
    }

    /// Waits for all active export jobs to finish and joins their worker threads.
    pub fn studio_wait_exports(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut st = lock(&self.studio().state);
            st.export_jobs
                .values_mut()
                .filter_map(|j| j.handle.take())
                .collect()
        };
        for h in handles {
            let _ = h.join();
        }
    }

    /// Stops any active recording cleanly and cancels/joins any running export jobs at shutdown.
    pub fn stop_studio(&self) {
        let engine_active = {
            let st = lock(&self.studio().state);
            st.engine_rec.is_some()
        };
        if engine_active {
            let _ = self.execute_stop_recording(StudioCaller::User);
        } else {
            self.sync_sleep_inhibitor(false);
        }

        let (handles, analysis_handles, pending_t, count_in_t, prompter_t, stopped_take_dir) = {
            let studio = self.studio();
            let mut st = lock(&studio.state);
            st.shutting_down = true;
            st.count_in_until = None;
            studio.pending_cv.notify_all();
            studio.count_in_cv.notify_all();
            studio.prompter_cv.notify_all();
            let pending_t = st.pending_thread.take();
            let count_in_t = st.count_in_thread.take();
            let prompter_t = st.prompter_timer_thread.take();
            for job in st.export_jobs.values() {
                job.cancel.cancel();
            }
            for cancel in st.active_clean_cancels.values() {
                cancel.cancel();
            }
            for job in st.analysis_jobs.values() {
                job.cancel.cancel();
            }
            let handles: Vec<JoinHandle<()>> = st
                .export_jobs
                .values_mut()
                .filter_map(|j| j.handle.take())
                .collect();
            let analysis_handles: Vec<JoinHandle<()>> = st
                .analysis_jobs
                .values_mut()
                .filter_map(|j| j.handle.take())
                .collect();
            let stopped_dir = if matches!(
                st.transport.state(),
                TransportState::Recording | TransportState::Paused
            ) {
                let pws = std::mem::take(&mut st.peak_writers);
                for pw in pws {
                    let _ = pw.finish();
                }
                st.last_stopped_by = Some(PauseOrigin::You);
                st.transport.stop(RecordCaller::User).ok().map(|s| s.dir)
            } else {
                None
            };
            (
                handles,
                analysis_handles,
                pending_t,
                count_in_t,
                prompter_t,
                stopped_dir,
            )
        };
        if let Some(h) = pending_t {
            let _ = h.join();
        }
        if let Some(h) = count_in_t {
            let _ = h.join();
        }
        if let Some(h) = prompter_t {
            let _ = h.join();
        }
        for h in handles {
            let _ = h.join();
        }
        for h in analysis_handles {
            let _ = h.join();
        }
        if let Some(dir) = stopped_take_dir
            && let Ok(summary) = inspect_take(&dir)
            && let Ok(j) = Journal::read(&dir)
        {
            self.broadcast(&Event::StudioTakeChanged {
                take: Box::new(to_take_summary(&summary, j.stopped.as_deref())),
            });
        }
        let rec_dir = lock(&self.studio().state).config.recordings_dir.clone();
        if let Some(root) = rec_dir {
            let _ = fs::remove_dir_all(root.join(nv_ipc::worker::SCRATCH_DIR).join("playback"));
            let _ = fs::remove_dir_all(
                root.join(nv_ipc::worker::SCRATCH_DIR)
                    .join(nv_ipc::worker::LISTEN_DIR),
            );
        }
    }

    /// Records PipeWire source metadata from `Request::AudioSources` so `pw:<node>` channels
    /// linked to a PodMic USB enforce D17.6 software-processing lockout.
    pub(crate) fn record_probed_audio_sources(&self, sources: &[nv_ipc::AudioSource]) {
        let devices = self.studio_devices();
        let mut st = lock(&self.studio().state);
        for src in sources {
            st.mixer.known_pw_sources.insert(
                src.name.clone(),
                KnownPwSource {
                    device: src.device.clone(),
                    description: src.description.clone(),
                },
            );
        }
        let selected = st.selected_sources.clone();
        st.mixer.sync_devices(&devices, &selected);
    }

    /// Records PipeWire node names opened by the running audio engine for connected devices.
    pub(crate) fn record_open_audio_nodes(&self, nodes: &[nv_ipc::AudioNode]) {
        let mut st = lock(&self.studio().state);
        for node in nodes {
            if nv_ipc::pipewire_source_name(&node.device).is_none()
                && let Some(ref name) = node.node
            {
                st.mixer
                    .known_pw_sources
                    .entry(name.clone())
                    .and_modify(|k| k.device = Some(node.device.clone()))
                    .or_insert_with(|| KnownPwSource {
                        device: Some(node.device.clone()),
                        description: String::new(),
                    });
            }
        }
    }

    pub(crate) fn is_recording_soundboard(&self) -> bool {
        lock(&self.studio().state).is_recording_soundboard()
    }

    /// Dispatches one IPC v4 Studio request with the connection's normalized client role.
    pub(crate) fn handle_studio_for_client(&self, req: Request, role: ClientRole) -> Response {
        let pending_client = match role {
            ClientRole::Cli => "cli",
            ClientRole::App | ClientRole::Mcp => "mcp",
        };
        let resp = match req {
            Request::StudioStatus => self.studio_status(),
            Request::StudioStart {
                name,
                sources,
                count_in_secs,
                by,
                confirm_token,
            } => self.studio_start(name, sources, count_in_secs, by, confirm_token),
            Request::StudioRequestStart {
                name,
                sources,
                count_in_secs,
            } => self.studio_request_start(name, sources, count_in_secs, pending_client),
            Request::StudioPause { by, reason } => self.studio_pause(by, reason),
            Request::StudioResume {
                mode,
                pick_up_from,
                preroll_secs,
                by,
                confirm_token,
            } => self.studio_resume(mode, pick_up_from, preroll_secs, by, confirm_token),
            Request::StudioRequestResume {
                mode,
                pick_up_from,
                preroll_secs,
            } => self.studio_request_resume(mode, pick_up_from, preroll_secs, pending_client),
            Request::StudioStop { by } => self.studio_stop(by),
            Request::StudioContinueTake {
                take,
                allow_edited,
                by,
                confirm_token,
            } => self.studio_continue_take(take, allow_edited, by, confirm_token),
            Request::StudioRequestContinueTake { take, allow_edited } => {
                self.studio_request_continue_take(take, allow_edited, pending_client)
            }
            Request::StudioRetakeChapter {
                take,
                chapter,
                count_in_secs,
                by,
                confirm_token,
            } => self.studio_retake_chapter(take, chapter, count_in_secs, by, confirm_token),
            Request::StudioRequestRetakeChapter {
                take,
                chapter,
                count_in_secs,
            } => self.studio_request_retake_chapter(take, chapter, count_in_secs, pending_client),
            Request::StudioListChapters { take } => self.studio_list_chapters(&take),
            Request::StudioChooseChapterReading {
                take,
                chapter,
                reading,
                by,
                expect_version,
            } => self.studio_choose_chapter_reading(&take, chapter, reading, by, expect_version),
            Request::StudioRecordMarker { label, kind, by } => {
                self.studio_record_marker(label, kind, by)
            }
            Request::StudioSetAutoPause { config } => self.studio_set_auto_pause(config),
            Request::StudioListTakes => self.studio_list_takes(),
            Request::StudioGetTake { take } => self.studio_get_take(&take),
            Request::StudioRecoverTake { take } => self.studio_recover_take(&take),
            Request::StudioRenameTake { take, name } => self.studio_rename_take(&take, &name),
            Request::StudioListSoundboardHits { take } => self.studio_list_soundboard_hits(&take),
            Request::StudioSoundboardHitsEdit {
                take,
                remove,
                restore,
                undo,
                wait,
                by,
            } => match (undo, remove.is_empty() && restore.is_empty()) {
                (true, true) => {
                    self.studio_soundboard_hits_edit(&take, hit_removal::Change::Undo, wait, by)
                }
                (true, false) => {
                    err("Undo goes back one step on its own; leave out remove and restore.")
                }
                (false, _) => self.studio_soundboard_hits_edit(
                    &take,
                    hit_removal::Change::Set { remove, restore },
                    wait,
                    by,
                ),
            },
            Request::StudioTrashTake { take, permanent } => {
                self.studio_trash_take(&take, permanent)
            }
            Request::StudioRestoreTake { take, trash_entry } => {
                self.studio_restore_take(&take, trash_entry.as_deref())
            }
            Request::StudioGetWaveform {
                take,
                track,
                from_frame,
                to_frame,
                points,
            } => self.studio_get_waveform(&take, &track, from_frame, to_frame, points),
            Request::StudioAddTakeMarker {
                take,
                at_frame,
                label,
                kind,
                by,
            } => self.studio_add_take_marker(&take, at_frame, label, kind, by),
            Request::StudioAddTakeMarkers {
                take,
                markers,
                label,
                by,
            } => self.studio_add_take_markers(&take, markers, label, by),
            Request::StudioRemoveTakeMarker { take, id, by } => {
                self.studio_remove_take_marker(&take, &id, by)
            }
            Request::StudioPendingList => self.studio_pending_list(),
            Request::StudioConfirmPending { id, confirm_token } => {
                self.studio_confirm_pending(&id, confirm_token)
            }
            Request::StudioRejectPending { id, reason } => self.studio_reject_pending(&id, reason),
            Request::StudioEditApply {
                take,
                ops,
                by,
                label,
                expect_version,
            } => self.studio_edit_apply(&take, ops, by, &label, expect_version),
            Request::StudioEditUndo {
                take,
                by,
                expect_version,
            } => self.studio_edit_undo(&take, by, expect_version),
            Request::StudioEditRedo {
                take,
                expect_version,
            } => self.studio_edit_redo(&take, expect_version),
            Request::StudioEditHistory { take } => self.studio_edit_history(&take),
            Request::StudioEditRevertAgentSince {
                take,
                since_step,
                expect_version,
            } => self.studio_edit_revert_agent_since(&take, since_step, expect_version),
            Request::StudioMixerGet => self.studio_mixer_get(),
            Request::StudioMixerMeters { seconds } => self.studio_mixer_meters(seconds),
            Request::StudioMixerSet {
                channel,
                param,
                value,
                by,
            } => self.studio_mixer_set(&channel, &param, value, by),
            Request::StudioMixerSetMany {
                channel,
                params,
                label,
                by,
            } => self.studio_mixer_set_many(&channel, params, label, by),
            Request::StudioMixerSetStage {
                channel,
                stage,
                enabled,
                by,
            } => self.studio_mixer_set_stage(&channel, stage, enabled, by),
            Request::StudioMixerSetControl {
                channel,
                fader_db,
                pan,
                mute,
                solo,
                by,
            } => self.studio_mixer_set_control(&channel, fader_db, pan, mute, solo, by),
            Request::StudioMixerSelectAb { channel, slot, by } => {
                self.studio_mixer_select_ab(&channel, slot, by)
            }
            Request::StudioMixerCopyAb { channel, from, by } => {
                self.studio_mixer_copy_ab(&channel, from, by)
            }
            Request::StudioMixerCompare { channel, on } => self.studio_mixer_compare(&channel, on),
            Request::StudioMixerListen { channel, stage } => {
                self.studio_mixer_listen(&channel, stage)
            }
            Request::StudioMixerUndo { by } => self.studio_mixer_undo(by),
            Request::StudioMixerRedo => self.studio_mixer_redo(),
            Request::StudioSetAgentMixerInRecording { allow } => {
                self.studio_set_agent_mixer_in_recording(allow)
            }
            Request::StudioVoicePresets => self.studio_voice_presets(),
            Request::StudioApplyVoicePreset {
                channel,
                preset,
                by,
            } => self.studio_apply_voice_preset(&channel, &preset, by),
            Request::StudioSaveVoicePreset {
                channel,
                name,
                create_only,
                by,
                values,
            } => self.studio_save_voice_preset(&channel, &name, create_only, by, values),
            Request::StudioRenameVoicePreset { id, name } => {
                self.studio_rename_voice_preset(&id, &name)
            }
            Request::StudioDeleteVoicePreset { id } => self.studio_delete_voice_preset(&id),
            Request::StudioRestoreVoicePreset { id } => self.studio_restore_voice_preset(&id),
            Request::StudioExportPresets => self.studio_export_presets(),
            Request::StudioExportStart {
                take,
                preset,
                format,
                what,
                target_dir,
                edited,
                by,
                base_name,
                conflict,
                tracks,
                range,
                split_at_pauses,
                loudness_override,
                chapter_timestamps,
                enhanced,
            } => self.studio_export_start(
                take,
                preset,
                format,
                what,
                target_dir,
                edited,
                by,
                base_name,
                conflict,
                tracks,
                range,
                split_at_pauses,
                loudness_override,
                chapter_timestamps,
                enhanced,
                role == ClientRole::App,
            ),
            Request::StudioExportStatus { job_id } => self.studio_export_status(&job_id),
            Request::StudioExportCancel { job_id } => {
                self.studio_export_cancel(&job_id, role == ClientRole::Mcp)
            }
            Request::StudioExportKnownDirs => self.studio_export_known_dirs(),
            Request::StudioExportAllowDir { dir } => self.studio_export_allow_dir(dir),
            Request::StudioLoadScript {
                text,
                path,
                one_line_per_row,
                by,
            } => self.studio_load_script(text, path, one_line_per_row, by),
            Request::StudioGetScript => self.studio_get_script(),
            Request::StudioPrompterStatus => self.studio_prompter_status(),
            Request::StudioPrompterSet {
                mode,
                wpm,
                line,
                visible,
                missing_only,
                take,
                by,
            } => self.studio_prompter_set(mode, wpm, line, visible, missing_only, take, by),
            Request::StudioNextLine { by } => self.studio_next_line(by),
            Request::StudioPrevLine { by } => self.studio_prev_line(by),
            Request::StudioRetakeLine { by } => self.studio_retake_line(by),
            Request::StudioListLineTakes { take } => self.studio_list_line_takes(&take),
            Request::StudioSelectLineTake {
                take,
                line,
                take_no,
                by,
                expect_version,
            } => self.studio_select_line_take(&take, &line, take_no, by, expect_version),
            Request::StudioAnalyse {
                take,
                kind,
                by,
                expect_version,
            } => self.studio_analyse(&take, kind, by, expect_version),
            Request::StudioAnalyseStart { take, kind, by } => {
                self.studio_analyse_start(&take, kind, by)
            }
            Request::StudioAnalyseCancel { job_id } => {
                self.studio_analyse_cancel(&job_id, role == ClientRole::Mcp)
            }
            Request::StudioAnalyseStatus { job_id } => self.studio_analyse_status(&job_id),
            _ => err("Unexpected non-studio request."),
        };
        self.flush_studio_notes();
        resp
    }

    /// Sends the notes kept while the studio state was locked ([`Event::StudioNote`], F37).
    pub(crate) fn flush_studio_notes(&self) {
        let notes = std::mem::take(&mut lock(&self.studio().state).notes);
        for message in notes {
            self.guard().warn("studio.note", &message);
            self.broadcast(&Event::StudioNote { message });
        }
    }

    // ----- Transport & Pending Confirmations -----------------------------------------------------

    fn studio_status(&self) -> Response {
        let devices = self.studio_devices();
        let (status, expired, pending_list) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            let pending_list = st.active_pending();
            let status = st.status_snapshot(&devices);
            (status, expired, pending_list)
        };
        if !expired.is_empty() {
            self.sync_pending_timer();
        }
        self.emit_expired_pending(expired, &pending_list);
        Response::StudioStatus { status }
    }

    fn studio_start(
        &self,
        name: Option<String>,
        sources: Vec<String>,
        count_in_secs: Option<f32>,
        by: StudioCaller,
        confirm_token: Option<String>,
    ) -> Response {
        if let Some(c) = count_in_secs
            && (!c.is_finite() || !(0.0..=10.0).contains(&c))
        {
            return err("Count-in must be between 0 and 10 seconds.");
        }
        let expected = PendingAction::StartRecording {
            name: name.clone(),
            sources: sources.clone(),
            count_in_secs,
        };
        let auth = lock(&self.studio().state).authorize_caller_action(
            by,
            confirm_token.as_deref(),
            &expected,
            "start recording",
        );
        if let Err(msg) = auth {
            self.sentinel().record_confirmed(false, Source::App);
            return err(msg);
        }
        match self.execute_start_recording(name, sources, count_in_secs) {
            Ok((status, take_summary)) => {
                self.broadcast(&Event::StudioTakeAdded {
                    take: Box::new(take_summary),
                });
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_request_start(
        &self,
        name: Option<String>,
        sources: Vec<String>,
        count_in_secs: Option<f32>,
        client: &str,
    ) -> Response {
        if let Some(c) = count_in_secs
            && (!c.is_finite() || !(0.0..=10.0).contains(&c))
        {
            return err("Count-in must be between 0 and 10 seconds.");
        }
        let devices = self.studio_devices();
        let (pending, all_pending, expired) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if st.pending.len() >= MAX_PENDING_CONFIRMATIONS {
                let remaining = st.active_pending();
                drop(st);
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Too many pending confirmation requests ({MAX_PENDING_CONFIRMATIONS} active); \
                     confirm or reject existing requests in the app first."
                ));
            }
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                drop(st);
                self.emit_expired_pending(expired, &[]);
                return err("Cannot request start: a recording is already active or paused.");
            }
            let resolved_sources = if sources.is_empty() {
                if !st.selected_sources.is_empty() {
                    st.selected_sources.clone()
                } else {
                    devices.iter().map(|d| d.id.clone()).collect()
                }
            } else {
                sources
            };
            if resolved_sources.is_empty() {
                drop(st);
                self.emit_expired_pending(expired, &[]);
                return err("No audio source is selected or connected.");
            }
            for src in &resolved_sources {
                if let Err(msg) = self.validate_studio_source(src, &devices) {
                    let remaining = st.active_pending();
                    drop(st);
                    self.emit_expired_pending(expired, &remaining);
                    return err(msg);
                }
            }
            let label = name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("New take");
            let summary = format!("The assistant asks to start recording \"{label}\".");
            let entry = Self::push_pending(
                &mut st,
                PendingAction::StartRecording {
                    name,
                    sources: resolved_sources,
                    count_in_secs,
                },
                StudioCaller::Agent,
                client,
                summary,
            );
            (entry, st.active_pending(), expired)
        };
        self.sync_pending_timer();
        self.emit_expired_pending(expired, &all_pending);
        self.broadcast(&Event::StudioPendingChanged {
            pending: all_pending,
        });
        Response::StudioPending { pending }
    }

    fn studio_pause(&self, by: StudioCaller, _reason: Option<String>) -> Response {
        match self.execute_pause_recording(by) {
            Ok(status) => {
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_resume(
        &self,
        mode: ResumeMode,
        pick_up_from: Option<u64>,
        preroll_secs: f32,
        by: StudioCaller,
        confirm_token: Option<String>,
    ) -> Response {
        if !(0.0..=10.0).contains(&preroll_secs) {
            return err("Pre-roll must be between 0 and 10 seconds.");
        }
        let expected = PendingAction::ResumeRecording {
            mode,
            pick_up_from,
            preroll_secs,
        };
        let auth = lock(&self.studio().state).authorize_caller_action(
            by,
            confirm_token.as_deref(),
            &expected,
            "resume recording",
        );
        if let Err(msg) = auth {
            self.sentinel().record_confirmed(false, Source::App);
            return err(msg);
        }
        match self.execute_resume_recording(mode, pick_up_from, preroll_secs) {
            Ok(status) => {
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_request_resume(
        &self,
        mode: ResumeMode,
        pick_up_from: Option<u64>,
        preroll_secs: f32,
        client: &str,
    ) -> Response {
        if !(0.0..=10.0).contains(&preroll_secs) {
            return err("Pre-roll must be between 0 and 10 seconds.");
        }
        if mode == ResumeMode::PickUp && pick_up_from.is_none() {
            return err("Pick-up resume requires a pick_up_from frame position.");
        }
        let (pending, all_pending, expired) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if st.pending.len() >= MAX_PENDING_CONFIRMATIONS {
                let remaining = st.active_pending();
                drop(st);
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Too many pending confirmation requests ({MAX_PENDING_CONFIRMATIONS} active); \
                     confirm or reject existing requests in the app first."
                ));
            }
            if st.active_transport_state() != TransportState::Paused {
                drop(st);
                self.emit_expired_pending(expired, &[]);
                return err("Cannot request resume: no recording is paused.");
            }
            let pos = st.active_position();
            if let Some(from) = pick_up_from
                && from > pos
            {
                return err("Cannot pick up from a position past the pause frame.");
            }
            let summary = match mode {
                ResumeMode::Here => "The assistant asks to resume recording.".to_owned(),
                ResumeMode::PickUp => {
                    "The assistant asks to pick up recording from an earlier point.".to_owned()
                }
            };
            let entry = Self::push_pending(
                &mut st,
                PendingAction::ResumeRecording {
                    mode,
                    pick_up_from,
                    preroll_secs,
                },
                StudioCaller::Agent,
                client,
                summary,
            );
            (entry, st.active_pending(), expired)
        };
        self.sync_pending_timer();
        self.emit_expired_pending(expired, &all_pending);
        self.broadcast(&Event::StudioPendingChanged {
            pending: all_pending,
        });
        Response::StudioPending { pending }
    }

    fn studio_stop(&self, by: StudioCaller) -> Response {
        match self.execute_stop_recording(by) {
            Ok((status, take_summary)) => {
                if let Some(take) = take_summary {
                    self.broadcast(&Event::StudioTakeChanged {
                        take: Box::new(take),
                    });
                }
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_continue_take(
        &self,
        take: String,
        allow_edited: bool,
        by: StudioCaller,
        confirm_token: Option<String>,
    ) -> Response {
        let expected = PendingAction::ContinueTake {
            take: take.clone(),
            allow_edited,
        };
        let auth = lock(&self.studio().state).authorize_caller_action(
            by,
            confirm_token.as_deref(),
            &expected,
            "continue this take",
        );
        if let Err(msg) = auth {
            self.sentinel().record_confirmed(false, Source::App);
            return err(msg);
        }
        match self.execute_continue_take(&take, allow_edited) {
            Ok((status, take_summary)) => {
                if let Some(summary) = take_summary {
                    self.broadcast(&Event::StudioTakeChanged {
                        take: Box::new(summary),
                    });
                }
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Response::StudioTransport { status }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_request_continue_take(
        &self,
        take: String,
        allow_edited: bool,
        client: &str,
    ) -> Response {
        let (pending, all_pending, expired) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if st.pending.len() >= MAX_PENDING_CONFIRMATIONS {
                let remaining = st.active_pending();
                drop(st);
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Too many pending confirmation requests ({MAX_PENDING_CONFIRMATIONS} active); \
                     confirm or reject existing requests in the app first."
                ));
            }
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                drop(st);
                self.emit_expired_pending(expired, &[]);
                return err("Cannot continue a take while another recording is open.");
            }
            let dir = match st.resolve_take_dir(&take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            };
            let journal = match Journal::read(&dir) {
                Ok(j) => j,
                Err(e) => return err(format!("Could not read take {take:?}: {e}")),
            };
            if !matches!(journal.state, TakeState::Complete | TakeState::Recovered) {
                return err("Only a stopped or recovered take can be continued.");
            }
            let summary = format!(
                "The assistant asks to continue recording on \"{}\".",
                journal.name
            );
            let entry = Self::push_pending(
                &mut st,
                PendingAction::ContinueTake { take, allow_edited },
                StudioCaller::Agent,
                client,
                summary,
            );
            (entry, st.active_pending(), expired)
        };
        self.sync_pending_timer();
        self.emit_expired_pending(expired, &all_pending);
        self.broadcast(&Event::StudioPendingChanged {
            pending: all_pending,
        });
        Response::StudioPending { pending }
    }

    fn studio_pending_list(&self) -> Response {
        let (active, expired) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            (st.active_pending(), expired)
        };
        if !expired.is_empty() {
            self.sync_pending_timer();
        }
        self.emit_expired_pending(expired, &active);
        Response::StudioPendingList { pending: active }
    }

    fn studio_confirm_pending(&self, id: &str, _confirm_token: Option<String>) -> Response {
        struct PendingFlightGuard<'a> {
            svc: &'a Service,
            id: String,
        }
        impl Drop for PendingFlightGuard<'_> {
            fn drop(&mut self) {
                lock(&self.svc.studio().state)
                    .in_flight_pending
                    .remove(&self.id);
            }
        }

        let (action, expired, remaining_on_lookup) = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if expired.iter().any(|p| p.id == id) || st.expired_pending_ids.iter().any(|x| x == id)
            {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!("Confirmation request {id:?} has expired."));
            }
            if st.in_flight_pending.contains(id) {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Confirmation request {id:?} is already being processed."
                ));
            }
            let Some(pos) = st.pending.iter().position(|p| p.confirmation.id == id) else {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!("No pending confirmation with id {id:?} was found."));
            };
            st.in_flight_pending.insert(id.to_owned());
            (
                st.pending[pos].confirmation.action.clone(),
                expired,
                st.active_pending(),
            )
        };
        let _flight_guard = PendingFlightGuard {
            svc: self,
            id: id.to_owned(),
        };
        self.emit_expired_pending(expired, &remaining_on_lookup);

        struct ConfirmedExec {
            status: Option<Box<StudioStatus>>,
            added_take: Option<Box<StudioTakeSummary>>,
            changed_take: Option<Box<StudioTakeSummary>>,
            removed_take: Option<String>,
        }
        let exec: Result<ConfirmedExec, String> = match &action {
            PendingAction::StartRecording {
                name,
                sources,
                count_in_secs,
            } => self
                .execute_start_recording(name.clone(), sources.clone(), *count_in_secs)
                .map(|(status, sum)| ConfirmedExec {
                    status: Some(Box::new(status)),
                    added_take: Some(Box::new(sum)),
                    changed_take: None,
                    removed_take: None,
                }),
            PendingAction::ResumeRecording {
                mode,
                pick_up_from,
                preroll_secs,
            } => self
                .execute_resume_recording(*mode, *pick_up_from, *preroll_secs)
                .map(|status| ConfirmedExec {
                    status: Some(Box::new(status)),
                    added_take: None,
                    changed_take: None,
                    removed_take: None,
                }),
            PendingAction::ContinueTake { take, allow_edited } => self
                .execute_continue_take(take, *allow_edited)
                .map(|(status, sum)| ConfirmedExec {
                    status: Some(Box::new(status)),
                    added_take: None,
                    changed_take: sum.map(Box::new),
                    removed_take: None,
                }),
            PendingAction::RetakeChapter {
                take,
                chapter,
                count_in_secs,
            } => self
                .execute_retake_chapter(take, *chapter, *count_in_secs)
                .map(|(status, sum)| ConfirmedExec {
                    status: Some(Box::new(status)),
                    added_take: None,
                    changed_take: sum.map(Box::new),
                    removed_take: None,
                }),
            PendingAction::TrashTake { take } => match self.execute_trash_take(take, false) {
                Ok(TrashExec::Trashed { .. } | TrashExec::Permanent) => Ok(ConfirmedExec {
                    status: match self.studio_status() {
                        Response::StudioStatus { status } => Some(Box::new(status)),
                        _ => None,
                    },
                    added_take: None,
                    changed_take: None,
                    removed_take: Some(take.clone()),
                }),
                Ok(TrashExec::Unavailable(reason)) => Err(reason),
                Err(msg) => Err(msg),
            },
            PendingAction::OverwriteVoicePreset { .. } => Ok(ConfirmedExec {
                status: None,
                added_take: None,
                changed_take: None,
                removed_take: None,
            }),
        };

        let ConfirmedExec {
            status,
            added_take,
            changed_take,
            removed_take,
        } = match exec {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };

        let (resolved, remaining) = {
            let mut st = lock(&self.studio().state);
            let Some(pos) = st.pending.iter().position(|p| p.confirmation.id == id) else {
                return err(format!("No pending confirmation with id {id:?} was found."));
            };
            let mut entry = st.pending.remove(pos).confirmation;
            entry.state = PendingState::Confirmed;
            (entry, st.active_pending())
        };

        self.sync_pending_timer();
        self.broadcast(&Event::StudioPendingResolved {
            pending: Box::new(resolved.clone()),
        });
        self.broadcast(&Event::StudioPendingChanged { pending: remaining });
        if let Some(take) = added_take {
            self.broadcast(&Event::StudioTakeAdded { take });
        }
        if let Some(take) = changed_take {
            self.broadcast(&Event::StudioTakeChanged { take });
        }
        if let Some(take) = removed_take {
            self.broadcast(&Event::StudioTakeRemoved { take });
        }
        if let Some(ref st_status) = status {
            self.broadcast(&Event::StudioTransportChanged {
                status: st_status.clone(),
            });
        }
        Response::StudioPendingResolved {
            pending: resolved,
            status: status.map(|s| *s),
        }
    }

    fn studio_reject_pending(&self, id: &str, reason: Option<String>) -> Response {
        let outcome = {
            let mut st = lock(&self.studio().state);
            let expired = st.prune_expired_pending();
            if expired.iter().any(|p| p.id == id) || st.expired_pending_ids.iter().any(|x| x == id)
            {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!("Confirmation request {id:?} has expired."));
            }
            if st.in_flight_pending.contains(id) {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!(
                    "Confirmation request {id:?} is already being confirmed."
                ));
            }
            let Some(pos) = st.pending.iter().position(|p| p.confirmation.id == id) else {
                let remaining = st.active_pending();
                drop(st);
                self.sync_pending_timer();
                self.emit_expired_pending(expired, &remaining);
                return err(format!("No pending confirmation with id {id:?} was found."));
            };
            let mut resolved = st.pending.remove(pos).confirmation;
            resolved.state = PendingState::Rejected;
            if let Some(why) = reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                resolved.summary = format!("{} (Rejected: {why})", resolved.summary);
            }
            (expired, resolved, st.active_pending())
        };
        let (expired, resolved, remaining) = outcome;
        self.sync_pending_timer();
        self.emit_expired_pending(expired, &remaining);
        self.broadcast(&Event::StudioPendingResolved {
            pending: Box::new(resolved.clone()),
        });
        self.broadcast(&Event::StudioPendingChanged { pending: remaining });
        Response::StudioPendingResolved {
            pending: resolved,
            status: None,
        }
    }

    fn check_studio_record_guard(&self, disk_ok: bool) -> Result<(), String> {
        self.sentinel()
            .set_record_facts(disk_ok, true, true, Source::App);
        self.sentinel()
            .check_studio(StudioCapability::Record)
            .map_err(|e| e.to_string())
    }

    fn push_pending(
        st: &mut StudioState,
        action: PendingAction,
        requested_by: StudioCaller,
        client: &str,
        summary: String,
    ) -> PendingConfirmation {
        // The person's own CLI commands are theirs, not the assistant's (F31): they are stored
        // as asked by the person, and the summary says where they came from.
        let (requested_by, summary) = if client == "cli" {
            let s = summary.replacen("The assistant asks", "You asked from the command line", 1);
            (StudioCaller::User, s)
        } else {
            (requested_by, summary)
        };
        let id = format!("p-{}", st.next_pending_id);
        st.next_pending_id += 1;
        let ttl = st.pending_ttl;
        let confirmation = PendingConfirmation {
            id,
            action,
            requested_by,
            client: client.to_owned(),
            summary,
            created_at: st.clock.now().to_iso(),
            expires_in_secs: Some(ttl.as_secs().max(1)),
            state: PendingState::Pending,
        };
        st.pending.push(PendingEntry {
            confirmation: confirmation.clone(),
            created: Instant::now(),
            ttl,
        });
        confirmation
    }

    fn sync_pending_timer(&self) {
        let old_finished = {
            let studio = self.studio();
            let mut st = lock(&studio.state);
            studio.pending_cv.notify_all();
            if !st.shutting_down && !st.pending.is_empty() && !st.pending_timer_active {
                let old = st.pending_thread.take();
                st.pending_timer_active = true;
                let weak = self.me();
                match std::thread::Builder::new()
                    .name("nv-pending-ttl".into())
                    .spawn(move || run_pending_ttl_timer(weak))
                {
                    Ok(h) => st.pending_thread = Some(h),
                    Err(e) => {
                        st.pending_timer_active = false;
                        self.guard().warn(
                            "studio.pending-timer",
                            format!("Could not start pending expiration timer: {e}"),
                        );
                    }
                }
                old
            } else {
                None
            }
        };
        if let Some(old) = old_finished {
            let _ = old.join();
        }
    }

    pub(crate) fn sync_prompter_timer(&self) {
        self.sync_follow_pipeline();
        let old_finished = {
            let studio = self.studio();
            let mut st = lock(&studio.state);
            studio.prompter_cv.notify_all();
            if should_run_prompter_fixed_timer(&st) && !st.prompter_timer_active {
                let old = st.prompter_timer_thread.take();
                st.prompter_timer_active = true;
                if st.prompter_last_tick.is_none() {
                    st.prompter_last_tick = Some(Instant::now());
                }
                let weak = self.me();
                match std::thread::Builder::new()
                    .name("nv-prompter-fixed".into())
                    .spawn(move || run_prompter_fixed_timer(weak))
                {
                    Ok(h) => st.prompter_timer_thread = Some(h),
                    Err(e) => {
                        st.prompter_timer_active = false;
                        self.guard().warn(
                            "studio.prompter-timer",
                            format!("Could not start teleprompter fixed-speed timer: {e}"),
                        );
                    }
                }
                old
            } else {
                if !should_run_prompter_fixed_timer(&st) {
                    st.prompter_last_tick = None;
                }
                None
            }
        };
        if let Some(old) = old_finished {
            let _ = old.join();
        }
    }

    fn sync_follow_pipeline(&self) {
        let (shutting_down, loaded, mode, rec_active, prev_active, has_engine, prev_on_cpu) = {
            let st = lock(&self.studio().state);
            let rec_active =
                st.active_transport_state() == TransportState::Recording && !st.count_in_state().0;
            (
                st.shutting_down,
                st.prompter.is_some(),
                st.prompter_mode,
                rec_active,
                st.follow_session_active,
                st.engine_rec.is_some(),
                st.prompter_follow_on_cpu,
            )
        };
        let want_active =
            !shutting_down && loaded && mode == ScriptPrompterMode::FollowVoice && rec_active;
        let on_cpu = if want_active {
            self.set_follow_active(true, "auto")
        } else {
            let _ = self.set_follow_active(false, "auto");
            if mode == ScriptPrompterMode::FollowVoice {
                self.follow_would_run_on_cpu()
            } else {
                false
            }
        };
        let mut engine_toggle = None;
        {
            let mut st = lock(&self.studio().state);
            st.prompter_follow_on_cpu = on_cpu;
            if st.follow_session_active != want_active {
                st.follow_session_active = want_active;
                st.follow_pcm_ring.clear();
                st.follow_downsample_phase = 0.0;
                st.follow_last_window_clock_ms = None;
                if has_engine {
                    engine_toggle = Some(want_active);
                }
            }
        }
        if let Some(enabled) = engine_toggle {
            let _ = self.send_engine_command(&EngineCommand::SetFollowAudio { enabled });
        }
        let _ = (prev_active, prev_on_cpu);
    }

    fn sync_count_in_timer(&self) {
        let old_finished = {
            let studio = self.studio();
            let mut st = lock(&studio.state);
            studio.count_in_cv.notify_all();
            if !st.shutting_down && st.count_in_until.is_some() && !st.count_in_timer_active {
                let old = st.count_in_thread.take();
                st.count_in_timer_active = true;
                let weak = self.me();
                match std::thread::Builder::new()
                    .name("nv-count-in".into())
                    .spawn(move || run_count_in_timer(weak))
                {
                    Ok(h) => st.count_in_thread = Some(h),
                    Err(e) => {
                        st.count_in_timer_active = false;
                        self.guard().warn(
                            "studio.count-in-timer",
                            format!("Could not start count-in timer: {e}"),
                        );
                    }
                }
                old
            } else {
                None
            }
        };
        if let Some(old) = old_finished {
            let _ = old.join();
        }
    }

    fn emit_expired_pending(
        &self,
        expired: Vec<PendingConfirmation>,
        remaining: &[PendingConfirmation],
    ) {
        if expired.is_empty() {
            return;
        }
        for item in expired {
            self.broadcast(&Event::StudioPendingResolved {
                pending: Box::new(item),
            });
        }
        self.broadcast(&Event::StudioPendingChanged {
            pending: remaining.to_vec(),
        });
    }

    fn execute_start_recording(
        &self,
        name: Option<String>,
        sources: Vec<String>,
        count_in_secs: Option<f32>,
    ) -> Result<(StudioStatus, StudioTakeSummary), String> {
        struct ConfirmReset<'a>(&'a Service);
        impl Drop for ConfirmReset<'_> {
            fn drop(&mut self) {
                self.0.sentinel().record_confirmed(false, Source::App);
            }
        }
        let _confirm_reset = ConfirmReset(self);
        if let Some(c) = count_in_secs
            && (!c.is_finite() || !(0.0..=10.0).contains(&c))
        {
            return Err("Count-in must be between 0 and 10 seconds.".into());
        }
        let devices = self.studio_devices();
        let include_soundboard = self.is_soundboard_active_for_recording();
        let prep = {
            let mut st = lock(&self.studio().state);
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                return Err("Cannot start recording: a take is already open.".into());
            }
            let root = st.recordings_dir()?.to_path_buf();
            let resolved_sources = if sources.is_empty() {
                if !st.selected_sources.is_empty() {
                    st.selected_sources.clone()
                } else {
                    devices.iter().map(|d| d.id.clone()).collect()
                }
            } else {
                sources
            };
            if resolved_sources.is_empty() {
                return Err(
                    "No audio source is selected or connected. Connect a microphone or pass sources."
                        .into(),
                );
            }
            for src in &resolved_sources {
                self.validate_studio_source(src, &devices)?;
            }

            if !st.auto_pause_user_set {
                let mut cfg = st.transport.config();
                cfg.tx_dropout = is_single_wireless_tx(&resolved_sources, &devices);
                cfg.script_end = st.prompter.is_some();
                st.transport.set_config(cfg);
            }

            let rate = nv_audio::SAMPLE_RATE;
            let tracks = build_track_specs(&resolved_sources, &devices, include_soundboard)?;
            let wav_formats: Vec<WavFormat> = tracks
                .iter()
                .map(|t| WavFormat {
                    sample_format: t.sample_format,
                    channels: t.channels,
                    rate,
                })
                .collect();
            let bps = disk::bytes_per_second(&wav_formats);
            fs::create_dir_all(&root).map_err(|e| {
                format!("Could not create recordings folder {}: {e}", root.display())
            })?;
            let disk_ok = match disk::check(&root, bps, &disk::free_space) {
                Ok(d) if d.should_stop() => {
                    self.sentinel().record_disk(false, Source::Probe);
                    return Err(
                        "Less than 500 MB of free disk space remains. Free some space before recording."
                            .into(),
                    );
                }
                _ => true,
            };
            self.check_studio_record_guard(disk_ok)?;

            let start = st.clock.now();
            let take_name = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Take")
                .to_owned();
            let folder_name = render_folder(DEFAULT_FOLDER_TEMPLATE, &take_name, &start)
                .unwrap_or_else(|_| format!("{} {}", start.date(), sanitize_component(&take_name)));
            let dir = create_take_dir(&root, &folder_name)
                .map_err(|e| format!("Could not create take folder: {e}"))?;
            let count_in = count_in_secs.unwrap_or(0.0).clamp(0.0, 10.0);

            if !self.engine_configured_for(&resolved_sources) {
                let opts = TakeOptions::new(dir.clone(), &take_name, rate, start, tracks.clone());
                if let Err(e) = st.transport.start(RecordCaller::User, opts, count_in) {
                    let _ = fs::remove_dir_all(&dir);
                    return Err(e.to_string());
                }
                let mut pws = Vec::with_capacity(tracks.len());
                for t in &tracks {
                    let pk_path = peaks_path(&dir, &t.file_name);
                    if let Ok(pw) = PeakWriter::create(&pk_path, t.channels, rate) {
                        pws.push(pw);
                    }
                }
                st.peak_writers = pws;
                st.selected_sources = resolved_sources.clone();
                st.mixer.sync_devices(&devices, &resolved_sources);
                st.last_take_id = dir.file_name().map(|n| n.to_string_lossy().into_owned());
                st.last_take_name = Some(take_name);
                st.last_take_dir = Some(dir.clone());
                st.last_rate = rate;
                st.last_frames = 0;
                st.sound_lost_frames = 0;
                st.last_pause_count = 0;
                st.active_track_bps = bps;
                st.engine_last_stopped = false;
                st.last_stopped_by = None;
                let reset_id = st.last_take_id.clone();
                st.reset_peaks_grew(reset_id, 0);
                st.count_in_until =
                    (count_in > 0.0).then(|| Instant::now() + Duration::from_secs_f32(count_in));
                st.init_script_for_new_take(&dir, true);
                if st.count_in_until.is_none() {
                    st.prompter_last_tick = Some(Instant::now());
                }

                let summary = inspect_take(&dir)
                    .map(|s| to_take_summary(&s, None))
                    .map_err(|e| e.to_string())?;
                let status = st.status_snapshot(&devices);
                drop(st);
                self.sync_count_in_timer();
                self.sync_prompter_timer();
                self.sync_sleep_inhibitor(true);
                self.broadcast_soundboard_state();
                return Ok((status, summary));
            }

            let engine_tracks =
                build_engine_tracks(&resolved_sources, &devices, None, include_soundboard)?;
            let auto_pause = st.transport.config();
            let take_id = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            st.selected_sources = resolved_sources.clone();
            st.mixer.sync_devices(&devices, &resolved_sources);
            st.engine_last_stopped = false;
            st.last_stopped_by = None;
            st.count_in_until = None;
            (
                dir,
                take_id,
                take_name,
                rate,
                bps,
                resolved_sources,
                engine_tracks,
                count_in,
                auto_pause,
            )
        };

        let (
            dir,
            take_id,
            take_name,
            rate,
            bps,
            resolved_sources,
            engine_tracks,
            count_in,
            auto_pause,
        ) = prep;
        if let Err(msg) = self.acquire_recording_lease(&resolved_sources) {
            let _ = fs::remove_dir_all(&dir);
            return Err(msg);
        }
        let engine_generation = self.engine_generation();
        self.sync_mixer_to_engine(&resolved_sources);
        if include_soundboard {
            self.sync_soundboard_to_engine(None);
        }

        {
            let mut st = lock(&self.studio().state);
            st.engine_rec = Some(EngineRecordingState {
                state: TransportState::Recording,
                dir: dir.clone(),
                take_id: take_id.clone(),
                take_name: take_name.clone(),
                rate,
                frames: 0,
                sources: resolved_sources.clone(),
                paused_by: None,
                pause_started: None,
                pause_count: 0,
                auto_pause: None,
                disk_free_bytes: None,
                disk_left_secs: None,
                pending_pause_by: None,
                pending_auto_pause: None,
                pending_marker_by: None,
                pending_marker_kind: None,
                marker_seq: 0,
                has_soundboard: include_soundboard,
                engine_generation,
            });
            st.last_take_id = Some(take_id.clone());
            st.last_take_name = Some(take_name.clone());
            st.last_take_dir = Some(dir.clone());
            st.last_rate = rate;
            st.last_frames = 0;
            st.sound_lost_frames = 0;
            st.last_pause_count = 0;
            st.last_stopped_by = None;
            st.reset_peaks_grew(Some(take_id), 0);
            st.count_in_until =
                (count_in > 0.0).then(|| Instant::now() + Duration::from_secs_f32(count_in));
            st.active_track_bps = bps;
            st.open_voice_fx_spans(0);
        }

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::StartRecording {
            dir: dir.clone(),
            name: take_name,
            tracks: engine_tracks,
            count_in_secs: (count_in > 0.0).then_some(count_in),
            auto_pause: auto_pause.into(),
            rf64_limit: None,
            by: RecordCaller::User,
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            {
                let mut st = lock(&self.studio().state);
                st.engine_rec = None;
                st.count_in_until = None;
            }
            self.sync_count_in_timer();
            self.release_recording_lease();
            let _ = fs::remove_dir_all(&dir);
            return Err(msg);
        }

        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(RecordingTransportState::Recording)) => {
                self.sync_sleep_inhibitor(true);
                let init_label = lock(&self.studio().state).init_script_for_new_take(&dir, false);
                if let Some(label) = init_label {
                    let _ = self.emit_engine_line_marker(label);
                }
                self.sync_count_in_timer();
                {
                    let mut st = lock(&self.studio().state);
                    if st.count_in_until.is_none() {
                        st.prompter_last_tick = Some(Instant::now());
                    }
                }
                self.sync_prompter_timer();
                let devices = self.studio_devices();
                let status = lock(&self.studio().state).status_snapshot(&devices);
                let summary = inspect_take(&dir)
                    .map(|s| to_take_summary(&s, None))
                    .map_err(|e| e.to_string())?;
                self.broadcast_soundboard_state();
                Ok((status, summary))
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => {
                {
                    let mut st = lock(&self.studio().state);
                    st.engine_rec = None;
                    st.count_in_until = None;
                }
                self.sync_count_in_timer();
                self.release_recording_lease();
                let _ = fs::remove_dir_all(&dir);
                Err(msg)
            }
            Ok(_) => {
                {
                    let mut st = lock(&self.studio().state);
                    st.engine_rec = None;
                    st.count_in_until = None;
                }
                self.sync_count_in_timer();
                self.release_recording_lease();
                let _ = fs::remove_dir_all(&dir);
                Err("Unexpected response from audio engine while starting recording.".into())
            }
        }
    }

    fn execute_pause_recording(&self, by: StudioCaller) -> Result<StudioStatus, String> {
        let devices = self.studio_devices();
        let use_engine = {
            let mut st = lock(&self.studio().state);
            if let Some(er) = st.engine_rec.as_mut() {
                if er.state != TransportState::Recording {
                    return Err("Cannot pause: nothing is recording.".into());
                }
                er.pending_pause_by = Some(match by {
                    StudioCaller::User => PauseOrigin::You,
                    StudioCaller::Agent => PauseOrigin::Assistant,
                });
                er.pending_auto_pause = None;
                true
            } else {
                match st.transport.pause(to_record_caller(by)) {
                    Ok(()) => {
                        if let Some(p) = st.prompter.as_mut() {
                            p.set_recording_paused(true);
                        }
                        st.count_in_until = None;
                        for pw in &mut st.peak_writers {
                            let _ = pw.flush();
                        }
                        let status = st.status_snapshot(&devices);
                        drop(st);
                        self.sync_count_in_timer();
                        self.sync_prompter_timer();
                        self.sync_sleep_inhibitor(false);
                        return Ok(status);
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        debug_assert!(use_engine);

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::PauseRecording {
            by: to_record_caller(by),
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(RecordingTransportState::Paused)) => {
                self.sync_sleep_inhibitor(false);
                let devices = self.studio_devices();
                let status = {
                    let mut st = lock(&self.studio().state);
                    st.count_in_until = None;
                    if let Some(p) = st.prompter.as_mut() {
                        p.set_recording_paused(true);
                    }
                    st.status_snapshot(&devices)
                };
                self.sync_count_in_timer();
                self.sync_prompter_timer();
                Ok(status)
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => Err(msg),
            Ok(_) => Err("Unexpected response from audio engine while pausing.".into()),
        }
    }

    fn execute_resume_recording(
        &self,
        mode: ResumeMode,
        pick_up_from: Option<u64>,
        preroll_secs: f32,
    ) -> Result<StudioStatus, String> {
        struct ConfirmReset<'a>(&'a Service);
        impl Drop for ConfirmReset<'_> {
            fn drop(&mut self) {
                self.0.sentinel().record_confirmed(false, Source::App);
            }
        }
        let _confirm_reset = ConfirmReset(self);
        if !(0.0..=10.0).contains(&preroll_secs) {
            return Err("Pre-roll must be between 0 and 10 seconds.".into());
        }
        self.check_studio_record_guard(true)?;
        let pick_up = match mode {
            ResumeMode::Here => None,
            ResumeMode::PickUp => Some(
                pick_up_from
                    .ok_or_else(|| "Pick-up resume requires a pick_up_from frame.".to_owned())?,
            ),
        };
        let devices = self.studio_devices();
        let is_engine = {
            let mut st = lock(&self.studio().state);
            if let Some(er) = &st.engine_rec {
                if er.state != TransportState::Paused {
                    return Err("Cannot resume: no recording is paused.".into());
                }
                if let Some(from) = pick_up
                    && from > er.frames
                {
                    return Err("Cannot pick up from a position past the pause frame.".into());
                }
                true
            } else {
                let opts = match mode {
                    ResumeMode::Here => ResumeOptions::here().with_preroll(preroll_secs),
                    ResumeMode::PickUp => {
                        ResumeOptions::pick_up(pick_up.expect("checked")).with_preroll(preroll_secs)
                    }
                };
                st.transport
                    .resume(RecordCaller::User, opts)
                    .map_err(|e| e.to_string())?;
                if let Some(p) = st.prompter.as_mut() {
                    p.set_recording_paused(false);
                }
                let marker_to_broadcast = if st.paused_line_pending {
                    st.paused_line_pending = false;
                    let pos = st.active_position();
                    let take_id = st
                        .active_take_dir()
                        .and_then(|d| d.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Some(nl) = st.prompter.as_ref().and_then(|p| p.current_line()).cloned() {
                        Self::emit_resumed_line_start(
                            &mut st,
                            &nl,
                            pos,
                            false,
                            &take_id,
                            StudioCaller::User,
                        )
                        .0
                    } else {
                        None
                    }
                } else {
                    None
                };
                let status = st.status_snapshot(&devices);
                drop(st);
                if let Some((tid, marker)) = marker_to_broadcast {
                    self.broadcast(&Event::StudioMarkerAdded {
                        take: tid,
                        marker: Box::new(marker),
                    });
                }
                self.sync_prompter_timer();
                self.sync_sleep_inhibitor(true);
                return Ok(status);
            }
        };
        debug_assert!(is_engine);

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::ResumeRecording {
            by: RecordCaller::User,
            pick_up_from: pick_up,
            preroll_secs,
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(RecordingTransportState::Recording)) => {
                self.sync_sleep_inhibitor(true);
                let devices = self.studio_devices();
                let (engine_label, status) = {
                    let mut st = lock(&self.studio().state);
                    if let Some(p) = st.prompter.as_mut() {
                        p.set_recording_paused(false);
                    }
                    let engine_label = if st.paused_line_pending {
                        st.paused_line_pending = false;
                        let pos = pick_up.unwrap_or_else(|| st.active_position());
                        if let Some(nl) =
                            st.prompter.as_ref().and_then(|p| p.current_line()).cloned()
                        {
                            Self::emit_resumed_line_start(
                                &mut st,
                                &nl,
                                pos,
                                true,
                                "",
                                StudioCaller::User,
                            )
                            .1
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    st.prompter_last_tick = Some(Instant::now());
                    (engine_label, st.status_snapshot(&devices))
                };
                if let Some(label) = engine_label {
                    let _ = self.emit_engine_line_marker(label);
                }
                self.sync_prompter_timer();
                Ok(status)
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => Err(msg),
            Ok(_) => Err("Unexpected response from audio engine while resuming.".into()),
        }
    }

    fn execute_stop_recording(
        &self,
        by: StudioCaller,
    ) -> Result<(StudioStatus, Option<StudioTakeSummary>), String> {
        let devices = self.studio_devices();
        let engine_dir = {
            let mut st = lock(&self.studio().state);
            if let Some(er) = &st.engine_rec {
                if !matches!(er.state, TransportState::Recording | TransportState::Paused) {
                    return Err("Cannot stop: nothing is recording.".into());
                }
                Some(er.dir.clone())
            } else {
                let pws = std::mem::take(&mut st.peak_writers);
                let pause_count = st.transport.status().pause_count;
                let stopped = st.transport.stop(to_record_caller(by));
                match stopped {
                    Ok(s) => {
                        for pw in pws {
                            let _ = pw.finish();
                        }
                        st.last_frames = s.frames;
                        st.last_pause_count = pause_count;
                        st.last_stopped_by = Some(caller_to_pause_origin(by));
                        st.count_in_until = None;
                        st.engine_last_stopped = false;
                        st.finalize_script_on_stop(&s.dir, s.frames);
                        if !st.finish_chapter_retake(&s.dir, s.frames) {
                            st.cut_unused_takes_on_stop(&s.dir);
                        }
                        let summary = inspect_take(&s.dir).ok().and_then(|sum| {
                            Journal::read(&s.dir)
                                .ok()
                                .map(|j| to_take_summary(&sum, j.stopped.as_deref()))
                        });
                        let status = st.status_snapshot(&devices);
                        drop(st);
                        self.sync_count_in_timer();
                        self.sync_prompter_timer();
                        self.sync_sleep_inhibitor(false);
                        self.broadcast_soundboard_state();
                        return Ok((status, summary));
                    }
                    Err(e) => {
                        st.peak_writers = pws;
                        return Err(e.to_string());
                    }
                }
            }
        };
        let dir = engine_dir.expect("checked above");

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::StopRecording {
            by: to_record_caller(by),
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(RecordingTransportState::Stopped)) => {
                self.sync_sleep_inhibitor(false);
                self.release_recording_lease();
                let devices = self.studio_devices();
                let status = {
                    let mut st = lock(&self.studio().state);
                    let final_frames = if let Some(er) = st.engine_rec.take() {
                        st.last_frames = er.frames;
                        st.last_rate = er.rate;
                        st.last_pause_count = er.pause_count;
                        er.frames
                    } else {
                        st.last_frames
                    };
                    st.engine_last_stopped = true;
                    st.last_stopped_by = Some(caller_to_pause_origin(by));
                    st.count_in_until = None;
                    st.finalize_script_on_stop(&dir, final_frames);
                    if !st.finish_chapter_retake(&dir, final_frames) {
                        st.cut_unused_takes_on_stop(&dir);
                    }
                    st.status_snapshot(&devices)
                };
                self.sync_count_in_timer();
                self.sync_prompter_timer();
                self.broadcast_soundboard_state();
                let summary = inspect_take(&dir).ok().and_then(|sum| {
                    Journal::read(&dir)
                        .ok()
                        .map(|j| to_take_summary(&sum, j.stopped.as_deref()))
                });
                Ok((status, summary))
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => Err(msg),
            Ok(_) => Err("Unexpected response from audio engine while stopping.".into()),
        }
    }

    fn execute_continue_take(
        &self,
        take: &str,
        allow_edited: bool,
    ) -> Result<(StudioStatus, Option<StudioTakeSummary>), String> {
        struct ConfirmReset<'a>(&'a Service);
        impl Drop for ConfirmReset<'_> {
            fn drop(&mut self) {
                self.0.sentinel().record_confirmed(false, Source::App);
            }
        }
        let _confirm_reset = ConfirmReset(self);
        self.check_studio_record_guard(true)?;
        let devices = self.studio_devices();
        let sb_active = self.is_soundboard_active_for_recording();
        let prep = {
            let mut st = lock(&self.studio().state);
            if !matches!(
                st.active_transport_state(),
                TransportState::Idle | TransportState::Stopped
            ) {
                return Err("Cannot continue: a take is already open.".into());
            }
            let dir = st.resolve_take_dir(take)?;
            let resolved_sources = if !st.selected_sources.is_empty() {
                st.selected_sources.clone()
            } else {
                devices.iter().map(|d| d.id.clone()).collect()
            };
            if !self.engine_configured_for(&resolved_sources) {
                let opts = ContinueOptions {
                    rf64_limit: DEFAULT_RF64_LIMIT,
                    expect_tracks: None,
                    allow_edited,
                };
                st.transport
                    .continue_take(RecordCaller::User, &dir, &opts)
                    .map_err(|e| e.to_string())?;
                st.peak_store.forget_dir(&dir);
                let peaks_dir = dir.join("peaks");
                if peaks_dir.is_dir() {
                    let _ = fs::remove_dir_all(&peaks_dir);
                }
                st.peak_writers.clear();
                st.engine_last_stopped = false;
                st.last_stopped_by = None;
                st.count_in_until = None;
                if let Some((j_name, j_rate)) =
                    st.transport.journal().map(|j| (j.name.clone(), j.rate))
                {
                    st.last_take_id = Some(take.to_owned());
                    st.last_take_name = Some(j_name);
                    st.last_take_dir = Some(dir.clone());
                    st.last_rate = j_rate;
                    st.last_frames = 0;
                    st.sound_lost_frames = 0;
                    st.last_pause_count = st.transport.status().pause_count;
                }
                let start_pos = st.transport.position();
                st.resume_script_on_continue(&dir, start_pos, true);
                let summary = inspect_take(&dir).ok().and_then(|s| {
                    Journal::read(&dir)
                        .ok()
                        .map(|j| to_take_summary(&s, j.stopped.as_deref()))
                });
                let status = st.status_snapshot(&devices);
                drop(st);
                self.sync_prompter_timer();
                self.sync_sleep_inhibitor(true);
                self.broadcast_soundboard_state();
                return Ok((status, summary));
            }

            if resolved_sources.is_empty() {
                return Err(
                    "No audio source is selected or connected. Connect a microphone first.".into(),
                );
            }
            for src in &resolved_sources {
                self.validate_studio_source(src, &devices)?;
            }
            let journal =
                Journal::read(&dir).map_err(|e| format!("Could not read take {take:?}: {e}"))?;
            let had_soundboard = journal
                .tracks
                .iter()
                .any(|t| t.name == "Soundboard" || t.file == nv_record::SOUNDBOARD_TRACK_FILE);
            let engine_tracks =
                build_engine_tracks(&resolved_sources, &devices, Some(&journal), had_soundboard)?;
            if !st.auto_pause_user_set {
                let mut cfg = st.transport.config();
                cfg.tx_dropout = is_single_wireless_tx(&resolved_sources, &devices);
                cfg.script_end = st.prompter.is_some() || has_script_sidecar(&dir);
                st.transport.set_config(cfg);
            }
            let auto_pause = st.transport.config();
            (
                dir,
                journal.name,
                journal.rate,
                journal.pauses.len() + 1,
                journal.markers.len(),
                had_soundboard,
                resolved_sources,
                engine_tracks,
                auto_pause,
            )
        };

        let (
            dir,
            take_name,
            rate,
            pause_count,
            marker_seq,
            had_soundboard,
            resolved_sources,
            engine_tracks,
            auto_pause,
        ) = prep;
        self.acquire_recording_lease(&resolved_sources)?;
        let engine_generation = self.engine_generation();
        self.sync_mixer_to_engine(&resolved_sources);
        if sb_active {
            self.sync_soundboard_to_engine(None);
        }

        {
            let mut st = lock(&self.studio().state);
            st.selected_sources = resolved_sources.clone();
            st.mixer.sync_devices(&devices, &resolved_sources);
            st.engine_last_stopped = false;
            st.last_stopped_by = None;
            st.count_in_until = None;
            st.engine_rec = Some(EngineRecordingState {
                state: TransportState::Recording,
                dir: dir.clone(),
                take_id: take.to_owned(),
                take_name: take_name.clone(),
                rate,
                frames: 0,
                sources: resolved_sources.clone(),
                paused_by: None,
                pause_started: None,
                pause_count,
                auto_pause: None,
                disk_free_bytes: None,
                disk_left_secs: None,
                pending_pause_by: None,
                pending_auto_pause: None,
                pending_marker_by: None,
                pending_marker_kind: None,
                marker_seq,
                has_soundboard: had_soundboard,
                engine_generation,
            });
            // The engine keeps the overviews and reads only their tail again (ytelse F6). Now
            // that the take counts as recorded no rebuild starts for it; stop any running one.
            st.peak_store.forget_dir(&dir);
            st.last_take_id = Some(take.to_owned());
            st.last_take_name = Some(take_name);
            st.last_take_dir = Some(dir.clone());
            st.last_rate = rate;
            st.last_frames = 0;
            st.sound_lost_frames = 0;
            st.last_pause_count = pause_count;
            let resume_pos = Journal::read(&dir)
                .ok()
                .map_or(0, |j| nv_script::journal_total_frames(&j));
            st.reset_peaks_grew(Some(take.to_owned()), resume_pos);
            st.open_voice_fx_spans(resume_pos);
        }

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::ContinueRecording {
            dir: dir.clone(),
            tracks: engine_tracks,
            auto_pause: auto_pause.into(),
            rf64_limit: None,
            allow_edited,
            by: RecordCaller::User,
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            lock(&self.studio().state).engine_rec = None;
            self.release_recording_lease();
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(RecordingTransportState::Recording)) => {
                self.sync_sleep_inhibitor(true);
                let resume_pos = Journal::read(&dir)
                    .ok()
                    .map_or(0, |j| nv_script::journal_total_frames(&j));
                let init_label =
                    lock(&self.studio().state).resume_script_on_continue(&dir, resume_pos, false);
                if let Some(label) = init_label {
                    let _ = self.emit_engine_line_marker(label);
                }
                let devices = self.studio_devices();
                let status = lock(&self.studio().state).status_snapshot(&devices);
                self.sync_prompter_timer();
                self.broadcast_soundboard_state();
                let summary = inspect_take(&dir).ok().and_then(|s| {
                    Journal::read(&dir)
                        .ok()
                        .map(|j| to_take_summary(&s, j.stopped.as_deref()))
                });
                Ok((status, summary))
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => {
                lock(&self.studio().state).engine_rec = None;
                self.release_recording_lease();
                Err(msg)
            }
            Ok(_) => {
                lock(&self.studio().state).engine_rec = None;
                self.release_recording_lease();
                Err("Unexpected response from audio engine while continuing take.".into())
            }
        }
    }

    fn validate_studio_source(
        &self,
        src: &str,
        devices: &[StudioDeviceInfo],
    ) -> Result<(), String> {
        if let Some(name) = src.strip_prefix(nv_ipc::PW_SOURCE_PREFIX) {
            if name.is_empty() {
                return Err("PipeWire source id \"pw:\" is missing the node name.".into());
            }
            return Ok(());
        }
        if devices.iter().any(|d| d.id == src) {
            return Ok(());
        }
        Err(format!(
            "No connected source called {src:?}. Ask for devices or use \"pw:<node.name>\"."
        ))
    }

    fn studio_record_marker(
        &self,
        label: Option<String>,
        kind: StudioMarkerKind,
        by: StudioCaller,
    ) -> Response {
        let text = label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if kind == StudioMarkerKind::Mistake {
                    "Mistake".to_owned()
                } else {
                    String::new()
                }
            });

        let engine_take = {
            let mut st = lock(&self.studio().state);
            if let Some(er) = st.engine_rec.as_mut() {
                if !matches!(er.state, TransportState::Recording | TransportState::Paused) {
                    return err("Cannot add a marker: no take is open.");
                }
                er.pending_marker_by = Some(by);
                er.pending_marker_kind = Some(kind);
                Some(er.take_id.clone())
            } else {
                let take_id = st
                    .transport
                    .dir()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match st.transport.add_marker(&text) {
                    Ok(()) => {
                        let journal = st.transport.journal().expect("open take has journal");
                        let idx = journal.markers.len();
                        let pos = journal.markers.last().map_or(0, |m| m.frame);
                        let marker = StudioMarker {
                            id: format!("m{idx}"),
                            frame: pos,
                            kind,
                            label: text,
                            by: Some(by),
                        };
                        drop(st);
                        self.broadcast(&Event::StudioMarkerAdded {
                            take: take_id,
                            marker: Box::new(marker.clone()),
                        });
                        return Response::StudioMarkerAdded { marker };
                    }
                    Err(e) => return err(e.to_string()),
                }
            }
        };
        let take_id = engine_take.expect("checked above");

        let seq = self.begin_engine_wait(EngineWaitKind::Marker);
        let cmd = EngineCommand::RecordMarker { label: text };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            return err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::Marker(marker)) => {
                self.broadcast(&Event::StudioMarkerAdded {
                    take: take_id,
                    marker: Box::new(marker.clone()),
                });
                Response::StudioMarkerAdded { marker }
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => err(msg),
            Ok(_) => err("Unexpected response from audio engine while adding marker."),
        }
    }

    fn studio_set_auto_pause(&self, config: AutoPauseConfig) -> Response {
        let devices = self.studio_devices();
        let (sanitized, status, in_engine) = {
            let mut st = lock(&self.studio().state);
            let sanitized = nv_record::AutoPauseConfig {
                tx_dropout: config.tx_dropout,
                silence_secs: config.silence_secs.map(|s| s.clamp(10, 300)),
                script_end: config.script_end,
            };
            st.auto_pause_user_set = true;
            st.transport.set_config(sanitized);
            (
                sanitized,
                st.status_snapshot(&devices),
                st.engine_rec.is_some(),
            )
        };
        if in_engine {
            let _ = self.send_engine_command(&EngineCommand::SetAutoPause {
                config: sanitized.into(),
            });
        }
        self.broadcast(&Event::StudioTransportChanged {
            status: Box::new(status.clone()),
        });
        Response::StudioStatus { status }
    }

    // ----- Auto-pause Hooks & Sleep Inhibitor ----------------------------------------------------

    fn sync_sleep_inhibitor(&self, recording: bool) {
        if recording {
            let target = lock(&self.studio().state).config.logind.clone();
            let mut slot = lock(&self.studio().sleep_inhibitor);
            if slot.as_ref().is_some_and(SleepInhibitor::is_active) {
                return;
            }
            let weak = self.me();
            let on_sleep: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if let Some(svc) = weak.upgrade() {
                    let _ = svc.studio_on_before_sleep();
                }
            });
            let inh = SleepInhibitor::acquire(&target, on_sleep, &|key, msg| {
                self.guard().warn(key, msg);
            });
            if inh.is_active() {
                *slot = Some(inh);
            }
        } else {
            let active = lock(&self.studio().sleep_inhibitor).take();
            if let Some(mut inh) = active {
                inh.release();
            }
        }
    }

    /// Triggers an automatic pause before system sleep (`org.freedesktop.login1` `PrepareForSleep`),
    /// flushing WAV headers and `take.toml` before returning so the caller can drop the inhibitor.
    pub fn studio_on_before_sleep(&self) -> Result<Option<StudioStatus>, String> {
        let res = self.trigger_studio_auto_pause(AutoPauseEvent::BeforeSleep, true);
        let active = lock(&self.studio().sleep_inhibitor).take();
        if let Some(mut inh) = active {
            inh.release();
        }
        res
    }

    /// Triggers an automatic pause when the teleprompter reaches the end of the script
    /// (D17.29; honors `auto_pause.script_end`).
    pub fn studio_on_script_end(&self) -> Result<Option<StudioStatus>, String> {
        // A chapter retake stops by itself after the chapter's last line.
        if lock(&self.studio().state).chapter_retake.is_some() {
            return match self.studio_stop(StudioCaller::User) {
                Response::StudioTransport { status } => Ok(Some(status)),
                Response::Error { message } => Err(message),
                _ => Ok(None),
            };
        }
        let res = self.trigger_studio_auto_pause(AutoPauseEvent::ScriptEnd, false);
        if matches!(res, Ok(Some(_))) {
            self.sync_sleep_inhibitor(false);
        }
        res
    }

    fn trigger_studio_auto_pause(
        &self,
        event: AutoPauseEvent,
        always_when_recording: bool,
    ) -> Result<Option<StudioStatus>, String> {
        let devices = self.studio_devices();
        let engine_note = {
            let mut st = lock(&self.studio().state);
            if st.active_transport_state() != TransportState::Recording {
                return Ok(None);
            }
            let cfg = st.transport.config();
            let enabled = always_when_recording
                || match &event {
                    AutoPauseEvent::TransmitterDropout { .. } => cfg.tx_dropout,
                    AutoPauseEvent::Silence { silent_secs } => cfg
                        .silence_secs
                        .is_some_and(|l| *silent_secs >= l.clamp(10, 300)),
                    AutoPauseEvent::ScriptEnd => cfg.script_end,
                    AutoPauseEvent::BeforeSleep => true,
                };
            if !enabled {
                return Ok(None);
            }
            if let Some(er) = st.engine_rec.as_mut() {
                let note = auto_pause_note(&event, er.frames, er.rate);
                er.pending_pause_by = Some(PauseOrigin::Auto);
                er.pending_auto_pause = Some(note.clone());
                Some(note)
            } else {
                let note = st.transport.auto_pause(event).map_err(|e| e.to_string())?;
                if note.is_some() {
                    st.count_in_until = None;
                    if let Some(p) = st.prompter.as_mut() {
                        p.set_recording_paused(true);
                    }
                    let _ = st.transport.sync();
                    for pw in &mut st.peak_writers {
                        let _ = pw.flush();
                    }
                    let status = st.status_snapshot(&devices);
                    drop(st);
                    self.sync_count_in_timer();
                    self.sync_prompter_timer();
                    self.broadcast(&Event::StudioTransportChanged {
                        status: Box::new(status.clone()),
                    });
                    return Ok(Some(status));
                }
                return Ok(None);
            }
        };
        let _note = engine_note.expect("checked above");

        let seq = self.begin_engine_wait(EngineWaitKind::State);
        let cmd = EngineCommand::PauseRecording {
            by: RecordCaller::User,
        };
        if let Err(msg) = self.send_engine_command(&cmd) {
            self.clear_engine_wait(seq);
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::State(
                state @ (RecordingTransportState::Paused | RecordingTransportState::Stopped),
            )) => {
                let devices = self.studio_devices();
                let mut st = lock(&self.studio().state);
                st.count_in_until = None;
                if state == RecordingTransportState::Stopped {
                    st.last_stopped_by = Some(PauseOrigin::Auto);
                }
                if let Some(p) = st.prompter.as_mut() {
                    p.set_recording_paused(true);
                }
                let status = st.status_snapshot(&devices);
                drop(st);
                self.sync_count_in_timer();
                self.sync_prompter_timer();
                self.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status.clone()),
                });
                Ok(Some(status))
            }
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => Err(msg),
            Ok(_) => Err("Unexpected response from audio engine during auto-pause.".into()),
        }
    }

    /// Handles a D16 wireless transmitter transition (`dropped = true` on `ParamAbsent`,
    /// `dropped = false` on `ParamChanged`) while a recording is open.
    pub(crate) fn studio_on_tx_transition(&self, device_id: &str, param: &str, dropped: bool) {
        let Some((_, tx_label)) = tx_info_from_param(param) else {
            return;
        };
        let devices = self.studio_devices();
        enum Mode {
            Idle,
            Engine {
                track: Option<usize>,
            },
            InProcess {
                take_id: String,
                marker: StudioMarker,
                paused_status: Option<Box<StudioStatus>>,
            },
        }

        let mode = {
            let mut st = lock(&self.studio().state);
            if !st.is_recording_or_paused() {
                Mode::Idle
            } else if let Some(er) = &st.engine_rec {
                if !er.sources.iter().any(|s| s == device_id) {
                    Mode::Idle
                } else {
                    let track = wireless_tx_track_index(&er.sources, &devices, device_id, tx_label);
                    Mode::Engine { track }
                }
            } else {
                let sources = if st.selected_sources.is_empty() {
                    devices.iter().map(|d| d.id.clone()).collect()
                } else {
                    st.selected_sources.clone()
                };
                if !sources.iter().any(|s| s == device_id) {
                    Mode::Idle
                } else {
                    let take_id = st
                        .transport
                        .dir()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let label = if dropped {
                        format!("{tx_label} dropped")
                    } else {
                        format!("{tx_label} back")
                    };
                    let kind = if dropped {
                        StudioMarkerKind::TxDropped
                    } else {
                        StudioMarkerKind::TxBack
                    };
                    if st.transport.add_marker(&label).is_err() {
                        return;
                    }
                    let journal = st.transport.journal().expect("open take has journal");
                    let idx = journal.markers.len();
                    let frame = journal.markers.last().map_or(0, |m| m.frame);
                    let marker = StudioMarker {
                        id: format!("m{idx}"),
                        frame,
                        kind,
                        label,
                        by: None,
                    };
                    let paused_status = if dropped
                        && st
                            .transport
                            .auto_pause(AutoPauseEvent::TransmitterDropout {
                                tx: tx_label.to_owned(),
                            })
                            .ok()
                            .flatten()
                            .is_some()
                    {
                        for pw in &mut st.peak_writers {
                            let _ = pw.flush();
                        }
                        st.count_in_until = None;
                        Some(Box::new(st.status_snapshot(&devices)))
                    } else {
                        None
                    };
                    Mode::InProcess {
                        take_id,
                        marker,
                        paused_status,
                    }
                }
            }
        };

        match mode {
            Mode::Idle => {}
            Mode::Engine { track } => {
                let _ = self.send_engine_command(&EngineCommand::TransmitterDropout {
                    device: device_id.to_owned(),
                    tx: tx_label.to_owned(),
                    dropped,
                    track,
                });
            }
            Mode::InProcess {
                take_id,
                marker,
                paused_status,
            } => {
                self.broadcast(&Event::StudioMarkerAdded {
                    take: take_id,
                    marker: Box::new(marker),
                });
                if let Some(status) = paused_status {
                    self.sync_count_in_timer();
                    self.sync_sleep_inhibitor(false);
                    self.broadcast(&Event::StudioTransportChanged { status });
                }
            }
        }
    }

    // ----- Engine Report Bridge (`audio.rs` -> `studio.rs`) --------------------------------------

    fn begin_engine_wait(&self, kind: EngineWaitKind) -> u64 {
        // Read before taking the wait lock (the audio lock is never taken inside it).
        let engine_generation = self.engine_generation();
        let mut w = lock(&self.studio().engine_wait.0);
        w.seq += 1;
        w.waiting_kind = Some(kind);
        w.reply = None;
        w.engine_generation = engine_generation;
        w.seq
    }

    fn clear_engine_wait(&self, seq: u64) {
        let mut w = lock(&self.studio().engine_wait.0);
        if w.seq == seq {
            w.waiting_kind = None;
            w.reply = None;
        }
    }

    fn notify_engine_wait(&self, reply: EngineWaitReply) -> bool {
        let mut w = lock(&self.studio().engine_wait.0);
        let matches = matches!(
            (&w.waiting_kind, &reply),
            (Some(EngineWaitKind::State), EngineWaitReply::State(_))
                | (Some(EngineWaitKind::Marker), EngineWaitReply::Marker(_))
                | (Some(_), EngineWaitReply::Error(_))
        );
        if matches {
            w.reply = Some(reply);
            self.studio().engine_wait.1.notify_all();
            true
        } else {
            false
        }
    }

    fn await_engine_wait(&self, seq: u64, timeout: Duration) -> Result<EngineWaitReply, String> {
        let deadline = Instant::now() + timeout;
        let mut w = lock(&self.studio().engine_wait.0);
        loop {
            if w.seq != seq {
                return Err("Audio engine command was superseded.".into());
            }
            if let Some(reply) = w.reply.take() {
                w.waiting_kind = None;
                return Ok(reply);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                w.waiting_kind = None;
                return Err("Timed out waiting for the audio engine to answer.".into());
            }
            let (guard, timed_out) = self
                .studio()
                .engine_wait
                .1
                .wait_timeout(w, rem)
                .unwrap_or_else(|e| e.into_inner());
            w = guard;
            if timed_out.timed_out() && w.reply.is_none() {
                w.waiting_kind = None;
                return Err("Timed out waiting for the audio engine to answer.".into());
            }
        }
    }

    /// Processes a recording report emitted by `norse-voice-engine`.
    pub(crate) fn on_studio_recording_report(&self, report: EngineReport) {
        let devices = self.studio_devices();
        match report {
            EngineReport::RecordingState {
                state,
                dir,
                frames,
                rate,
                auto_pause,
            } => {
                enum PostAction {
                    None,
                    AsyncBroadcast {
                        status: Box<StudioStatus>,
                        stopped_take: Option<Box<StudioTakeSummary>>,
                        spontaneous_stop: bool,
                        release_inhibitor: bool,
                    },
                }

                let (post, sync_handled) = {
                    let mut st = lock(&self.studio().state);
                    let now = st.clock.now();
                    let next_state = match state {
                        RecordingTransportState::Idle => TransportState::Idle,
                        RecordingTransportState::Recording => TransportState::Recording,
                        RecordingTransportState::Paused => TransportState::Paused,
                        RecordingTransportState::Stopped => TransportState::Stopped,
                    };
                    if let Some(er) = st.engine_rec.as_mut() {
                        let prev_state = er.state;
                        er.state = next_state;
                        if let Some(d) = dir.clone() {
                            er.dir = d;
                        }
                        er.frames = frames;
                        if rate > 0 {
                            er.rate = rate;
                        }
                        match next_state {
                            TransportState::Recording => {
                                er.paused_by = None;
                                er.pause_started = None;
                                er.auto_pause = None;
                                er.pending_pause_by = None;
                                er.pending_auto_pause = None;
                            }
                            TransportState::Paused => {
                                if prev_state != TransportState::Paused {
                                    er.pause_started = Some(now);
                                    er.pause_count += 1;
                                }
                                if let Some(note) = auto_pause {
                                    er.paused_by = Some(PauseOrigin::Auto);
                                    er.auto_pause = Some(AutoPauseNote {
                                        reason: note.reason,
                                        message: note.message,
                                    });
                                } else if let Some(note) = er.pending_auto_pause.take() {
                                    er.paused_by = Some(PauseOrigin::Auto);
                                    er.auto_pause = Some(note);
                                } else {
                                    er.paused_by =
                                        er.pending_pause_by.take().or(Some(PauseOrigin::You));
                                    er.auto_pause = None;
                                }
                            }
                            TransportState::Stopped | TransportState::Idle => {}
                        }
                    }
                    if next_state == TransportState::Paused {
                        st.count_in_until = None;
                        self.studio().count_in_cv.notify_all();
                        if let Some(p) = st.prompter.as_mut() {
                            p.set_recording_paused(true);
                        }
                    } else if next_state == TransportState::Recording
                        && let Some(p) = st.prompter.as_mut()
                    {
                        p.set_recording_paused(false);
                    }

                    let sync_handled = self.notify_engine_wait(EngineWaitReply::State(state));
                    if sync_handled {
                        (PostAction::None, true)
                    } else if state == RecordingTransportState::Stopped {
                        let stopped_er = st.engine_rec.take();
                        let stopped_dir = stopped_er.as_ref().map(|e| e.dir.clone()).or(dir);
                        let final_frames = if let Some(er) = stopped_er {
                            st.last_frames = er.frames;
                            st.last_rate = er.rate;
                            st.last_pause_count = er.pause_count;
                            er.frames
                        } else {
                            st.last_frames = frames;
                            if rate > 0 {
                                st.last_rate = rate;
                            }
                            frames
                        };
                        st.engine_last_stopped = true;
                        st.last_stopped_by = Some(PauseOrigin::Auto);
                        st.count_in_until = None;
                        self.studio().count_in_cv.notify_all();
                        if let Some(ref d) = stopped_dir {
                            st.finalize_script_on_stop(d, final_frames);
                        }
                        let status = st.status_snapshot(&devices);
                        let stopped_take = stopped_dir.and_then(|d| {
                            inspect_take(&d).ok().and_then(|sum| {
                                Journal::read(&d)
                                    .ok()
                                    .map(|j| to_take_summary(&sum, j.stopped.as_deref()))
                            })
                        });
                        (
                            PostAction::AsyncBroadcast {
                                status: Box::new(status),
                                stopped_take: stopped_take.map(Box::new),
                                spontaneous_stop: true,
                                release_inhibitor: true,
                            },
                            false,
                        )
                    } else {
                        let release_inhibitor = state == RecordingTransportState::Paused;
                        let status = st.status_snapshot(&devices);
                        (
                            PostAction::AsyncBroadcast {
                                status: Box::new(status),
                                stopped_take: None,
                                spontaneous_stop: false,
                                release_inhibitor,
                            },
                            false,
                        )
                    }
                };

                let _ = sync_handled;
                if let PostAction::AsyncBroadcast {
                    status,
                    stopped_take,
                    spontaneous_stop,
                    release_inhibitor,
                } = post
                {
                    if release_inhibitor {
                        self.sync_sleep_inhibitor(false);
                    }
                    if spontaneous_stop {
                        self.release_recording_lease_async();
                        self.broadcast_soundboard_state();
                    }
                    if let Some(take) = stopped_take {
                        self.broadcast(&Event::StudioTakeChanged { take });
                    }
                    self.sync_prompter_timer();
                    self.broadcast(&Event::StudioTransportChanged { status });
                } else {
                    self.sync_prompter_timer();
                }
            }
            EngineReport::RecordingProgress {
                frames,
                rate,
                disk_free_bytes,
                disk_left_secs,
                disk_status,
            } => {
                let (status, peaks_ev) = {
                    let mut st = lock(&self.studio().state);
                    let mut take_id_for_peaks: Option<String> = None;
                    let mut active_recording = false;
                    let status = if let Some(er) = st.engine_rec.as_mut() {
                        er.frames = frames;
                        if rate > 0 {
                            er.rate = rate;
                        }
                        if disk_free_bytes.is_some() {
                            er.disk_free_bytes = disk_free_bytes;
                        }
                        if disk_left_secs.is_some() {
                            er.disk_left_secs = disk_left_secs;
                        }
                        if er.state == TransportState::Recording {
                            active_recording = true;
                            take_id_for_peaks = Some(er.take_id.clone());
                        }
                        Some(Box::new(st.status_snapshot(&devices)))
                    } else {
                        None
                    };
                    let peaks_ev = if active_recording {
                        take_id_for_peaks
                            .and_then(|id| st.take_peaks_grew_event(&id, frames, Instant::now()))
                    } else {
                        None
                    };
                    (status, peaks_ev)
                };
                if disk_status == RecordingDiskStatus::Low {
                    self.guard().warn(
                        "studio.disk-low",
                        "Less than 30 minutes of recording disk space remains.",
                    );
                }
                if let Some(ev) = peaks_ev {
                    self.broadcast(&ev);
                }
                if let Some(status) = status {
                    self.broadcast(&Event::StudioTransportChanged { status });
                }
            }
            EngineReport::RecordingPeaksGrew { frames } => {
                let peaks_ev = {
                    let mut st = lock(&self.studio().state);
                    let take_id = st.engine_rec.as_mut().and_then(|er| {
                        er.frames = er.frames.max(frames);
                        (er.state == TransportState::Recording).then(|| er.take_id.clone())
                    });
                    take_id.and_then(|id| st.take_peaks_grew_event(&id, frames, Instant::now()))
                };
                if let Some(ev) = peaks_ev {
                    self.broadcast(&ev);
                }
            }
            EngineReport::RecordingMarker { frame, kind, label } => {
                let (take_id, marker) = {
                    let mut st = lock(&self.studio().state);
                    let (take_id, marker_id, by, mapped_kind) = if let Some(er) =
                        st.engine_rec.as_mut()
                    {
                        er.marker_seq += 1;
                        if kind == MarkerKind::Dropout {
                            // The engine's own, about lost sound: a marker the person asked for
                            // may still be on its way.
                            let id = format!("m{}", er.marker_seq);
                            (er.take_id.clone(), id, None, StudioMarkerKind::Dropout)
                        } else if kind == MarkerKind::Soundboard {
                            let (take_id, id) = (er.take_id.clone(), format!("m{}", er.marker_seq));
                            // The engine's marker gives the exact start of the pad played
                            // last, and says who played it (F7).
                            let by = st.sb_hits.iter_mut().find(|h| h.awaiting_marker).map(|h| {
                                h.awaiting_marker = false;
                                h.hit.frame = frame;
                                from_record_caller(h.hit.by)
                            });
                            (take_id, id, by, StudioMarkerKind::Soundboard)
                        } else {
                            let by = er.pending_marker_by.take();
                            let req_kind = er.pending_marker_kind.take();
                            let mapped = match (req_kind, kind) {
                                (Some(StudioMarkerKind::Mistake), MarkerKind::User) => {
                                    StudioMarkerKind::Mistake
                                }
                                _ => from_record_marker_kind(kind),
                            };
                            (
                                er.take_id.clone(),
                                format!("m{}", er.marker_seq),
                                by,
                                mapped,
                            )
                        }
                    } else {
                        (
                            st.last_take_id.clone().unwrap_or_default(),
                            "m1".to_owned(),
                            None,
                            from_record_marker_kind(kind),
                        )
                    };
                    (
                        take_id,
                        StudioMarker {
                            id: marker_id,
                            frame,
                            kind: mapped_kind,
                            label,
                            by,
                        },
                    )
                };
                if matches!(kind, MarkerKind::Soundboard | MarkerKind::Dropout)
                    || !self.notify_engine_wait(EngineWaitReply::Marker(marker.clone()))
                {
                    self.broadcast(&Event::StudioMarkerAdded {
                        take: take_id,
                        marker: Box::new(marker),
                    });
                }
            }
            EngineReport::RecordingSoundLost {
                frames,
                total_frames,
            } => {
                let (status, rate) = {
                    let mut st = lock(&self.studio().state);
                    st.sound_lost_frames = total_frames;
                    (Box::new(st.status_snapshot(&devices)), st.last_rate.max(1))
                };
                let secs = frames as f64 / f64::from(rate);
                self.guard().warn(
                    "studio.sound-lost",
                    format!(
                        "The recording could not keep up and lost {secs:.1} s of sound. \
                         The take has silence there."
                    ),
                );
                self.broadcast(&Event::StudioTransportChanged { status });
            }
            EngineReport::RecordingError { message } => {
                self.guard().warn("studio.recording-error", &message);
                let _ = self.notify_engine_wait(EngineWaitReply::Error(message));
            }
            _ => {}
        }
        self.flush_studio_notes();
    }

    /// Notifies Studio when the `norse-voice-engine` of `generation` exits unexpectedly during a
    /// recording.
    ///
    /// The audio side calls this after it has let go of its lock, and it may already have started
    /// a new engine. A take started in that gap (in the new engine) must neither get the old
    /// engine's error nor lose its recording state, so only a wait and a recording that belong to
    /// `generation` (or to no known engine) hear about the crash.
    pub(crate) fn on_studio_engine_exit(&self, generation: u64, why: &str) {
        let ours = |g: Option<u64>| g.is_none_or(|g| g == generation);
        {
            let mut w = lock(&self.studio().engine_wait.0);
            if w.waiting_kind.is_some() && ours(w.engine_generation) {
                w.reply = Some(EngineWaitReply::Error(why.to_owned()));
                self.studio().engine_wait.1.notify_all();
            }
        }
        let devices = self.studio_devices();
        let status = {
            let mut st = lock(&self.studio().state);
            let take = st
                .engine_rec
                .as_ref()
                .is_some_and(|er| ours(er.engine_generation));
            if let Some(er) = take.then(|| st.engine_rec.take()).flatten() {
                st.last_frames = er.frames;
                st.last_rate = er.rate;
                st.last_pause_count = er.pause_count;
                st.engine_last_stopped = true;
                st.last_stopped_by = Some(PauseOrigin::Auto);
                st.count_in_until = None;
                self.studio().count_in_cv.notify_all();
                st.finalize_script_on_stop(&er.dir, er.frames);
                Some(st.status_snapshot(&devices))
            } else {
                None
            }
        };
        if status.is_some() || lock(&self.studio().state).engine_rec.is_none() {
            self.sync_sleep_inhibitor(false);
        }
        self.sync_prompter_timer();
        if let Some(status) = status {
            self.broadcast(&Event::StudioTransportChanged {
                status: Box::new(status),
            });
        }
    }

    /// Tells the engine how the channels of `device` belong together.
    fn send_channel_use(&self, device: &str) {
        let set = EngineCommand::SetChannelUse {
            device: device.to_owned(),
            channels: self.channel_use(device),
        };
        self.send_engine_command_if_open(device, &set);
    }

    /// The sources whose strips share a mix: the ones selected to record, or all when none are.
    fn mix_sources(&self) -> Vec<String> {
        let st = lock(&self.studio().state);
        if st.selected_sources.is_empty() {
            let strips = st.mixer.shown();
            let devices = strips.map(|c| engine_device_and_channel(&c.channel).0.to_owned());
            return devices.collect();
        }
        st.selected_sources.clone()
    }

    /// Sends the faders, pans, mutes and solos of `sources` to the recorded mix. A solo counts only
    /// when its strip belongs to one of them, so a forgotten one elsewhere never silences a take.
    fn send_mix_levels(&self, sources: &[String]) {
        if !self.engine_running() {
            return;
        }
        let (strips, gain_db) = {
            let st = lock(&self.studio().state);
            let here: Vec<&ChannelStrip> = st
                .mixer
                .shown()
                .filter(|ch| {
                    let (dev, _) = engine_device_and_channel(&ch.channel);
                    sources.iter().any(|s| s == dev)
                })
                .collect();
            let any_solo = here.iter().any(|ch| ch.solo);
            let strips: Vec<EngineCommand> = here
                .iter()
                .map(|ch| {
                    let (dev, channel) = engine_device_and_channel(&ch.channel);
                    EngineCommand::SetStripMix {
                        device: dev.to_owned(),
                        channel,
                        gain_db: ch.fader_db,
                        pan: ch.pan,
                        mute: ch.mute || (any_solo && !ch.solo),
                    }
                })
                .collect();
            (strips, st.mixer.mix_fader_db)
        };
        for set in &strips {
            if let EngineCommand::SetStripMix { device, .. } = set {
                self.send_engine_command_if_open(device, set);
            }
        }
        let _ = self.send_engine_command(&EngineCommand::SetMixFader { gain_db });
    }

    /// Tells the engine and the clients after a receiver went to Merged or Split (or may have):
    /// other strips shape it then.
    pub(crate) fn studio_routing_changed(&self, device: &str) {
        let has_routing = |d: &StudioDeviceInfo| d.id == device && d.model == "wireless-micro";
        if !self.studio_devices().iter().any(has_routing) {
            return;
        }
        self.channel_use(device);
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (state, mut sources) = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            (st.mixer.to_ipc(cpu_pct), sources)
        };
        if !sources.iter().any(|s| s == device) {
            sources = vec![device.to_owned()];
        }
        if self.engine_running() {
            self.sync_mixer_to_engine(&sources);
        }
        self.voice_fx_publish(None, None, true);
        self.broadcast(&Event::StudioMixerChanged {
            state: Box::new(state),
            by: None,
            step_id: None,
        });
    }

    /// Brings the strips of the Norse Voice Mix's devices (D17.54) into the engine: the mixer
    /// gets a strip for every connected device first, as for a recording.
    pub(crate) fn voice_mix_sync_mixer(&self, sources: &[String]) {
        if sources.is_empty() || !self.engine_running() {
            if self.engine_running() {
                let (_, limiter) = self.mixer_engine_commands(&[]);
                let _ = self.send_engine_command(&limiter);
                self.send_mix_levels(&self.mix_sources());
            }
            return;
        }
        let devices = self.studio_devices();
        {
            let mut st = lock(&self.studio().state);
            let selected = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &selected);
        }
        self.sync_mixer_to_engine(sources);
    }

    fn sync_mixer_to_engine(&self, sources: &[String]) {
        for source in sources {
            self.send_channel_use(source);
        }
        self.voice_fx_publish(None, None, false);
        for source in sources {
            self.voice_fx_resend(engine_device_and_channel(source).0);
        }
        self.send_mix_levels(&self.mix_sources());
        let (updates, mix_limiter) = self.mixer_engine_commands(sources);
        for (device, commands) in updates {
            for cmd in &commands {
                self.send_engine_command_if_open(&device, cmd);
            }
        }
        if self.engine_running() {
            let _ = self.send_engine_command(&mix_limiter);
        }
    }

    /// The strip commands (per engine device) and the mix limiter command that bring a freshly
    /// started engine up to the service's mixer for `sources`.
    fn mixer_engine_commands(
        &self,
        sources: &[String],
    ) -> (Vec<(String, Vec<EngineCommand>)>, EngineCommand) {
        let st = lock(&self.studio().state);
        let updates = st
            .mixer
            .shown()
            .filter(|ch| {
                if !ch.software_processing_allowed {
                    return false;
                }
                let (dev, _) = engine_device_and_channel(&ch.channel);
                sources.iter().any(|s| s == &ch.channel || s == dev)
            })
            .map(strip_engine_commands)
            .collect();
        (updates, mix_limiter_command(&st.mixer.mix.limiter))
    }

    // ----- Takes & Waveforms ---------------------------------------------------------------------

    fn studio_list_takes(&self) -> Response {
        let root = {
            let st = lock(&self.studio().state);
            st.config.recordings_dir.clone()
        };
        let Some(root) = root else {
            return Response::StudioTakes { takes: Vec::new() };
        };
        let takes = list_takes(&root)
            .into_iter()
            .map(|s| {
                let stopped = Journal::read(&s.path).ok().and_then(|j| j.stopped);
                to_take_summary(&s, stopped.as_deref())
            })
            .collect();
        Response::StudioTakes { takes }
    }

    fn studio_get_take(&self, take: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        match build_take_detail(&dir) {
            Ok(detail) => Response::StudioTake { take: detail },
            Err(msg) => err(msg),
        }
    }

    fn studio_recover_take(&self, take: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            if st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take)
                && st.is_recording_or_paused()
            {
                return err("Cannot recover a take that is currently open for recording.");
            }
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        let store = lock(&self.studio().state).peak_store.clone();
        store.forget_dir(&dir);
        if let Err(e) = recover_take(&dir, DEFAULT_RF64_LIMIT) {
            return err(format!("Could not recover take {take:?}: {e}"));
        }
        // The overviews the crash cut off were removed: the next look builds them again.
        store.forget_dir(&dir);
        match build_take_detail(&dir) {
            Ok(detail) => {
                self.broadcast(&Event::StudioTakeChanged {
                    take: Box::new(detail.summary.clone()),
                });
                Response::StudioTake { take: detail }
            }
            Err(msg) => err(msg),
        }
    }

    /// Gives a take a new display name in `take.toml`; the folder, files and edits stay.
    fn studio_rename_take(&self, take: &str, name: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            if st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take)
                && st.is_recording_or_paused()
            {
                return err("Stop the recording before renaming this take.");
            }
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        let journal = match Journal::rename(&dir, name) {
            Ok(j) => j,
            Err(e) => return err(format!("Could not rename take {take:?}: {e}.")),
        };
        let last = {
            let mut st = lock(&self.studio().state);
            let last = st.last_take_id.as_deref() == Some(take);
            if last {
                st.last_take_name = Some(journal.name.clone());
            }
            last
        };
        match build_take_detail(&dir) {
            Ok(detail) => {
                self.broadcast(&Event::StudioTakeChanged {
                    take: Box::new(detail.summary.clone()),
                });
                if last && let Response::StudioStatus { status } = self.studio_status() {
                    self.broadcast(&Event::StudioTransportChanged {
                        status: Box::new(status),
                    });
                }
                Response::StudioTake { take: detail }
            }
            Err(msg) => err(msg),
        }
    }

    /// The soundboard pads played while `take` was recorded.
    fn studio_list_soundboard_hits(&self, take: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        let journal = match Journal::read(&dir) {
            Ok(j) => j,
            Err(e) => return err(format!("Could not read take {take:?}: {e}")),
        };
        let hits = nv_record::read_soundboard_hits(&dir)
            .into_iter()
            .map(|h| StudioSoundboardHit {
                pad: h.pad,
                bank: h.bank,
                label: h.label,
                from_frame: h.frame,
                to_frame: h.end_frame,
                by: from_record_caller(h.by),
                removed: h.removed,
            })
            .collect();
        Response::StudioSoundboardHits {
            take: take.to_owned(),
            rate: journal.rate,
            hits,
            can_undo: hit_removal::can_undo(&dir),
        }
    }

    /// A pad that is heard in the recording (not "cue only") was played (soundboard.md F2 step
    /// 1, F7). Kept until the take stops, then written to `take.toml` as `[[soundboard_hit]]`.
    /// A one-shot ends after `duration_ms`; a loop or toggle when it is stopped or the take ends.
    pub(crate) fn studio_soundboard_hit(
        &self,
        bank: &str,
        pad: &str,
        label: &str,
        by: StudioCaller,
        duration_ms: Option<u64>,
        one_shot: bool,
    ) {
        let mut st = lock(&self.studio().state);
        if st.active_transport_state() != TransportState::Recording {
            return;
        }
        let Some(dir) = st.active_take_dir().map(Path::to_path_buf) else {
            return;
        };
        let pos = st.active_position();
        let rate = st
            .engine_rec
            .as_ref()
            .map(|e| e.rate)
            .or_else(|| st.transport.journal().map(|j| j.rate))
            .unwrap_or(nv_audio::SAMPLE_RATE);
        // Played again: the earlier sound of this pad ends here.
        for h in st
            .sb_hits
            .iter_mut()
            .filter(|h| h.hit.pad == pad && h.hit.end_frame.is_none())
        {
            h.hit.end_frame = Some(pos.max(h.hit.frame));
        }
        let awaiting_marker = st.engine_rec.is_some();
        st.sb_hits.push(OpenSoundboardHit {
            dir,
            hit: nv_record::SoundboardHit {
                pad: pad.to_owned(),
                bank: Some(bank.to_owned()),
                label: label.to_owned(),
                frame: pos,
                end_frame: None,
                by: to_record_caller(by),
                removed: false,
            },
            awaiting_marker,
            duration_frames: duration_ms
                .filter(|_| one_shot)
                .map(|ms| ms.saturating_mul(u64::from(rate)) / 1000),
        });
    }

    /// Pads were stopped (`pad`, or all of them with `None`): their open hits end here.
    pub(crate) fn studio_soundboard_hit_stopped(&self, pad: Option<&str>) {
        let mut st = lock(&self.studio().state);
        if st.sb_hits.is_empty() {
            return;
        }
        let pos = st.active_position();
        for h in st
            .sb_hits
            .iter_mut()
            .filter(|h| h.hit.end_frame.is_none() && pad.is_none_or(|p| p == h.hit.pad))
        {
            h.hit.end_frame = Some(pos.max(h.hit.frame));
        }
    }

    fn studio_trash_take(&self, take: &str, permanent: bool) -> Response {
        match self.execute_trash_take(take, permanent) {
            Ok(TrashExec::Trashed {
                trash_path,
                trash_entry,
            }) => {
                self.broadcast(&Event::StudioTakeRemoved {
                    take: take.to_owned(),
                });
                if let Response::StudioStatus { status } = self.studio_status() {
                    self.broadcast(&Event::StudioTransportChanged {
                        status: Box::new(status),
                    });
                }
                Response::StudioTakeRemoved {
                    take: take.to_owned(),
                    trash_path: Some(trash_path),
                    trash_entry: Some(trash_entry),
                    permanent: false,
                }
            }
            Ok(TrashExec::Permanent) => {
                self.broadcast(&Event::StudioTakeRemoved {
                    take: take.to_owned(),
                });
                if let Response::StudioStatus { status } = self.studio_status() {
                    self.broadcast(&Event::StudioTransportChanged {
                        status: Box::new(status),
                    });
                }
                Response::StudioTakeRemoved {
                    take: take.to_owned(),
                    trash_path: None,
                    trash_entry: None,
                    permanent: true,
                }
            }
            Ok(TrashExec::Unavailable(reason)) => Response::StudioTrashUnavailable {
                take: take.to_owned(),
                reason,
            },
            Err(msg) => err(msg),
        }
    }

    fn execute_trash_take(&self, take: &str, permanent: bool) -> Result<TrashExec, String> {
        let playback_active_dir = self.active_playback_dir();
        let mut st = lock(&self.studio().state);
        if st.is_recording_or_paused() || st.count_in_until.is_some() {
            return Err("Stop recording first before moving a take to Trash.".into());
        }
        if st.export_jobs.values().any(|j| {
            j.status.take == take
                && matches!(
                    j.status.state,
                    ExportJobState::Queued | ExportJobState::Running
                )
        }) {
            return Err(
                "An export is running for this take. Wait for it to finish or cancel it first."
                    .into(),
            );
        }
        if st
            .analysis_jobs
            .values()
            .any(|j| !j.finished && j.take == take)
        {
            return Err(
                "A clean-up job is running on this take. Wait for it to finish or cancel it first."
                    .into(),
            );
        }
        let dir = st.resolve_take_dir(take)?;
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("Refusing to trash a symlinked take directory.".into());
        }
        if let Some(ref pb_dir) = playback_active_dir
            && (pb_dir == &dir || pb_dir.file_name().and_then(|n| n.to_str()) == Some(take))
        {
            return Err("Stop playback first before moving this take to Trash.".into());
        }
        let take_name = nv_record::inspect_take(&dir)
            .map(|s| s.name)
            .unwrap_or_else(|_| take.to_owned());

        // Its waveform rebuilds stop (and write nothing more into it) before it moves.
        st.peak_store.forget_dir(&dir);
        let trash_env = self.studio_trash_env();
        let outcome = match nv_record::move_take_to_trash_with_env(&dir, &trash_env) {
            Ok(trashed) => {
                if permanent {
                    let _ = nv_record::restore_take_from_trash(&trashed);
                    return Err(
                        "Trash is available on this filesystem; move the take to Trash instead of deleting permanently."
                            .into(),
                    );
                }
                let summary = nv_ipc::TrashedTakeSummary {
                    id: take.to_owned(),
                    name: take_name,
                    trash_path: trashed.files_path.clone(),
                    trash_entry: trashed.entry_name.clone(),
                    deleted_at: trashed.deletion_date.clone(),
                };
                st.trashed_takes.push_back(TrashedTakeRecord {
                    trashed: trashed.clone(),
                });
                while st.trashed_takes.len() > 32 {
                    st.trashed_takes.pop_front();
                }
                st.last_trashed_take = Some(summary);
                TrashExec::Trashed {
                    trash_path: trashed.files_path,
                    trash_entry: trashed.entry_name,
                }
            }
            Err(nv_record::TrashError::Unavailable(reason)) => {
                if !permanent {
                    return Ok(TrashExec::Unavailable(reason));
                }
                nv_record::delete_take_permanently(&dir).map_err(|e| e.to_string())?;
                if st.last_trashed_take.as_ref().is_some_and(|t| t.id == take) {
                    st.last_trashed_take = None;
                }
                TrashExec::Permanent
            }
            Err(nv_record::TrashError::Failed(msg)) => return Err(msg),
        };

        if st.last_take_id.as_deref() == Some(take) {
            st.last_take_id = None;
            st.last_take_name = None;
            st.last_take_dir = None;
            st.engine_last_stopped = false;
        }
        Ok(outcome)
    }

    fn studio_trash_env(&self) -> nv_record::TrashEnv {
        let mut env = nv_record::TrashEnv::from_process();
        // A take on another disk than home goes to that disk's `.Trash-<uid>` (the freedesktop
        // rule), also when the home Trash cannot be used. `NV_TRASH_NO_MOUNT=1` turns that off
        // so tests never reach a real disk's Trash when their temp folder is on a mounted disk.
        env.check_mount_trash = std::env::var_os("NV_TRASH_NO_MOUNT").is_none_or(|v| v != "1");
        env
    }

    fn studio_restore_take(&self, take: &str, trash_entry: Option<&str>) -> Response {
        if take.is_empty() || take.starts_with('.') || take.contains('/') || take.contains('\\') {
            return err(format!("Invalid take id {take:?}."));
        }
        let detail = {
            let mut st = lock(&self.studio().state);
            let pos = st.trashed_takes.iter().rposition(|rec| {
                rec.trashed.take_id == take
                    && trash_entry.is_none_or(|entry| rec.trashed.entry_name == entry)
            });
            let record = if let Some(idx) = pos {
                Some((Some(idx), st.trashed_takes[idx].trashed.clone()))
            } else {
                // Fallback: look up directly in the home Trash directory (survives daemon restart).
                let recordings_dir = match st.recordings_dir() {
                    Ok(d) => d.to_path_buf(),
                    Err(e) => return err(e),
                };
                self.find_in_home_trash(&recordings_dir, take, trash_entry)
                    .map(|t| (None, t))
            };
            let Some((idx, trashed)) = record else {
                return err(format!("No trashed take {take:?} was found to restore."));
            };
            if let Err(e) = nv_record::restore_take_from_trash(&trashed) {
                return err(e.to_string());
            }
            if let Some(i) = idx {
                st.trashed_takes.remove(i);
            }
            if st
                .last_trashed_take
                .as_ref()
                .is_some_and(|t| t.trash_entry == trashed.entry_name)
            {
                st.last_trashed_take = st.trashed_takes.back().map(|rec| {
                    let name = nv_record::inspect_take(&rec.trashed.files_path)
                        .map(|s| s.name)
                        .unwrap_or_else(|_| rec.trashed.take_id.clone());
                    nv_ipc::TrashedTakeSummary {
                        id: rec.trashed.take_id.clone(),
                        name,
                        trash_path: rec.trashed.files_path.clone(),
                        trash_entry: rec.trashed.entry_name.clone(),
                        deleted_at: rec.trashed.deletion_date.clone(),
                    }
                });
            }
            match build_take_detail(&trashed.original_path) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        self.broadcast(&Event::StudioTakeAdded {
            take: Box::new(detail.summary.clone()),
        });
        if let Response::StudioStatus { status } = self.studio_status() {
            self.broadcast(&Event::StudioTransportChanged {
                status: Box::new(status),
            });
        }
        Response::StudioTake { take: detail }
    }

    fn find_in_home_trash(
        &self,
        recordings_dir: &Path,
        take: &str,
        trash_entry: Option<&str>,
    ) -> Option<nv_record::TrashedTake> {
        let env = nv_record::TrashEnv::from_process();
        let trash_root = env
            .xdg_data_home
            .map(|p| p.join("Trash"))
            .or_else(|| env.home_dir.map(|p| p.join(".local/share/Trash")))?;
        let entry_name = trash_entry.unwrap_or(take).to_owned();
        let info_path = trash_root
            .join("info")
            .join(format!("{entry_name}.trashinfo"));
        let files_path = trash_root.join("files").join(&entry_name);
        let text = fs::read_to_string(&info_path).ok()?;
        let (orig, deletion_date) = nv_record::parse_trashinfo(&text).ok()?;
        if orig.parent() != Some(recordings_dir)
            || orig.file_name().and_then(|n| n.to_str()) != Some(take)
        {
            return None;
        }
        Some(nv_record::TrashedTake {
            take_id: take.to_owned(),
            original_path: orig,
            trash_root,
            entry_name,
            files_path,
            info_path,
            deletion_date,
        })
    }

    fn studio_add_take_marker(
        &self,
        take: &str,
        at_frame: u64,
        label: Option<String>,
        kind: StudioMarkerKind,
        by: StudioCaller,
    ) -> Response {
        let res = {
            let st = lock(&self.studio().state);
            if st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take)
                && st.is_recording_or_paused()
            {
                return err("Use studio-record-marker while the take is actively recording.");
            }
            let dir = match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            };
            drop(st);
            let mut journal = match Journal::read(&dir) {
                Ok(j) => j,
                Err(e) => return err(format!("Could not read take {take:?}: {e}")),
            };
            let text = label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_owned();
            journal.markers.push(Marker {
                frame: at_frame,
                kind: to_record_marker_kind(kind),
                label: text.clone(),
            });
            if let Err(e) = journal.write(&dir) {
                return err(format!("Could not save marker to {take:?}: {e}"));
            }
            let marker = StudioMarker {
                id: format!("m{}", journal.markers.len()),
                frame: at_frame,
                kind,
                label: text,
                by: Some(by),
            };
            let summary = inspect_take(&dir)
                .ok()
                .map(|s| to_take_summary(&s, journal.stopped.as_deref()));
            (marker, summary)
        };
        let (marker, summary) = res;
        self.broadcast(&Event::StudioMarkerAdded {
            take: take.to_owned(),
            marker: Box::new(marker.clone()),
        });
        if let Some(take_sum) = summary {
            self.broadcast(&Event::StudioTakeChanged {
                take: Box::new(take_sum),
            });
        }
        Response::StudioMarkerAdded { marker }
    }

    fn studio_add_take_markers(
        &self,
        take: &str,
        markers: Vec<StudioNewMarker>,
        label: Option<String>,
        by: StudioCaller,
    ) -> Response {
        if markers.is_empty() {
            return err("No markers were provided.");
        }
        if by == StudioCaller::Agent && markers.len() > MAX_AGENT_EDIT_BATCH {
            return err(format!(
                "Too many markers in one batch ({}, maximum {MAX_AGENT_EDIT_BATCH} for the assistant).",
                markers.len()
            ));
        }
        let (dir, rate, total_frames, is_paused) = match self.editable_take_checked(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        if is_paused && let Some(bad) = markers.iter().find(|m| m.at_frame > total_frames) {
            return err(format!(
                "Cannot add marker at frame {} beyond recorded frames ({total_frames}) while paused.",
                bad.at_frame
            ));
        }
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let ops: Vec<RecordOp> = markers
            .into_iter()
            .map(|m| RecordOp::AddMarker {
                frame: m.at_frame,
                kind: to_record_marker_kind(m.kind),
                label: m.label.trim().to_owned(),
            })
            .collect();
        let step_label = label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(match by {
                StudioCaller::Agent => "Assistant",
                StudioCaller::User => "Add markers",
            })
            .to_owned();
        let now = lock(&self.studio().state).clock.now();
        let applied = match edits.apply(to_record_caller(by), &step_label, &ops, None, now) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        if let Some(step) = edits.history().iter().find(|s| s.id == applied.step) {
            for c in &step.changes {
                if let nv_record::Change::MarkerAdded(m) = c {
                    self.broadcast(&Event::StudioMarkerAdded {
                        take: take.to_owned(),
                        marker: Box::new(StudioMarker {
                            id: m.id.clone(),
                            frame: m.frame,
                            kind: from_record_marker_kind(m.kind),
                            label: m.label.clone(),
                            by: Some(from_record_caller(m.by)),
                        }),
                    });
                }
            }
        }
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    fn studio_remove_take_marker(&self, take: &str, id: &str, by: StudioCaller) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            if st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take)
                && st.is_recording_or_paused()
            {
                return err("Stop the recording before removing markers.");
            }
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        if id.starts_with("em") {
            let summary = match inspect_take(&dir) {
                Ok(s) => s,
                Err(e) => return err(format!("Could not read take {take:?}: {e}")),
            };
            let mut edits = match EditList::open(&dir, summary.rate) {
                Ok(e) => e,
                Err(e) => return err(format!("Could not open edit list: {e}")),
            };
            let now = lock(&self.studio().state).clock.now();
            let applied = match edits.apply(
                to_record_caller(by),
                "Remove marker",
                &[RecordOp::RemoveMarker { id: id.to_owned() }],
                None,
                now,
            ) {
                Ok(a) => a,
                Err(e) => return edit_error_response(e),
            };
            let _ = self.finish_edit_applied(take, &dir, &edits, summary.frames, applied);
            return match build_take_detail(&dir) {
                Ok(detail) => Response::StudioTake { take: detail },
                Err(msg) => err(msg),
            };
        }
        let mut journal = match Journal::read(&dir) {
            Ok(j) => j,
            Err(e) => return err(format!("Could not read take {take:?}: {e}")),
        };
        let Some(idx) = parse_marker_id(id) else {
            return err(format!("Invalid marker id {id:?}."));
        };
        if idx >= journal.markers.len() {
            return err(format!("No marker with id {id:?} was found in {take:?}."));
        }
        journal.markers.remove(idx);
        if let Err(e) = journal.write(&dir) {
            return err(format!("Could not save take {take:?}: {e}"));
        }
        match build_take_detail(&dir) {
            Ok(detail) => {
                self.broadcast(&Event::StudioTakeChanged {
                    take: Box::new(detail.summary.clone()),
                });
                Response::StudioTake { take: detail }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_get_waveform(
        &self,
        take: &str,
        track: &str,
        from_frame: u64,
        to_frame: u64,
        points: u32,
    ) -> Response {
        let (dir, store, live) = {
            let st = lock(&self.studio().state);
            let dir = match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            };
            // While this take is recorded its peak writer makes the overview: never rebuild it.
            let live = st.is_recording_or_paused() && st.active_take_dir() == Some(dir.as_path());
            (dir, st.peak_store.clone(), live)
        };
        let file = match store.track_file(&dir, track) {
            Ok(Some(f)) => f,
            Ok(None) => return err(format!("Take {take:?} has no track named {track:?}.")),
            Err(e) => return err(format!("Could not read take {take:?}: {e}")),
        };
        let wav_path = dir.join(&file);
        if !wav_path.is_file() {
            return err(format!(
                "Track audio file {} is missing.",
                wav_path.display()
            ));
        }
        let max_points = (points as usize).clamp(1, MAX_WAVEFORM_POINTS);
        let pk_path = peaks_path(&dir, &file);
        let source = WaveSource {
            store: &store,
            dir: &dir,
            wav: &wav_path,
            peaks: &pk_path,
            live,
        };
        let weak = self.me();
        let take_id = take.to_owned();
        let ready: PeaksReady = Box::new(move |frames| {
            if let Some(svc) = weak.upgrade() {
                svc.broadcast(&Event::StudioPeaksGrew {
                    take: take_id,
                    frames,
                });
            }
        });
        let (clamped_from, clamped_to, bins) =
            match read_waveform_bins(&source, from_frame, to_frame, max_points, ready) {
                Ok(v) => v,
                Err(msg) => return err(msg),
            };
        Response::StudioWaveform {
            take: take.to_owned(),
            track: track.to_owned(),
            from_frame: clamped_from,
            to_frame: clamped_to,
            bins,
        }
    }

    // ----- Non-destructive Edit List -------------------------------------------------------------

    fn studio_edit_apply(
        &self,
        take: &str,
        ops: Vec<StudioEditOp>,
        by: StudioCaller,
        label: &str,
        expect_version: Option<u64>,
    ) -> Response {
        if ops.is_empty() {
            return err("No edit operations were provided.");
        }
        if by == StudioCaller::Agent && ops.len() > MAX_AGENT_EDIT_BATCH {
            return err(format!(
                "Too many edit operations in one batch ({}, maximum {MAX_AGENT_EDIT_BATCH} for the assistant).",
                ops.len()
            ));
        }
        let (dir, rate, total_frames, is_paused) = match self.editable_take_checked(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        if is_paused {
            for op in &ops {
                let out_of_bounds = match op {
                    StudioEditOp::Cut { from, to, .. }
                    | StudioEditOp::RestoreRange { from, to }
                    | StudioEditOp::Silence { from, to, .. } => {
                        *from > total_frames || *to > total_frames
                    }
                    StudioEditOp::Split { at, .. }
                    | StudioEditOp::RemovePart { at }
                    | StudioEditOp::RenamePart { at, .. } => *at > total_frames,
                    StudioEditOp::Restore { .. }
                    | StudioEditOp::RemoveSilence { .. }
                    | StudioEditOp::Shift { .. } => false,
                };
                if out_of_bounds {
                    return err(format!(
                        "Cannot edit beyond currently recorded frames ({total_frames}) while paused."
                    ));
                }
            }
        }
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let mut has_part_at_zero = edits.state().parts.iter().any(|p| p.at == 0);
        let mut mapped_ops = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                StudioEditOp::Cut { from, to, why } => {
                    mapped_ops.push(RecordOp::Cut { from, to, why });
                }
                StudioEditOp::Restore { id } => mapped_ops.push(RecordOp::Restore { id }),
                StudioEditOp::RestoreRange { from, to } => {
                    mapped_ops.push(RecordOp::RestoreRange { from, to });
                }
                StudioEditOp::Split { at, name } => {
                    if at == 0 {
                        has_part_at_zero = true;
                    }
                    mapped_ops.push(RecordOp::Split { at, name });
                }
                StudioEditOp::RemovePart { at } => {
                    if at == 0 {
                        has_part_at_zero = false;
                    }
                    mapped_ops.push(RecordOp::RemovePart { at });
                }
                StudioEditOp::RenamePart { at, name } => {
                    if at == 0 && !has_part_at_zero {
                        mapped_ops.push(RecordOp::Split { at: 0, name });
                        has_part_at_zero = true;
                    } else {
                        // A chapter's retake keeps playing in its chapter when it is renamed.
                        let plays_at = edits
                            .state()
                            .parts
                            .iter()
                            .find(|p| p.at == at)
                            .and_then(|p| p.plays_at);
                        mapped_ops.push(RecordOp::RemovePart { at });
                        mapped_ops.push(match plays_at {
                            Some(plays_at) => RecordOp::SplitRetake { at, name, plays_at },
                            None => RecordOp::Split { at, name },
                        });
                    }
                }
                StudioEditOp::Silence {
                    track,
                    from,
                    to,
                    fill,
                } => mapped_ops.push(RecordOp::Silence {
                    track,
                    from,
                    to,
                    fill: to_record_silence_fill(fill),
                }),
                StudioEditOp::RemoveSilence { id } => {
                    mapped_ops.push(RecordOp::RemoveSilence { id });
                }
                StudioEditOp::Shift { track, samples } => {
                    mapped_ops.push(RecordOp::Nudge { track, samples });
                }
            }
        }
        let now = lock(&self.studio().state).clock.now();
        let applied = match edits.apply(
            to_record_caller(by),
            label,
            &mapped_ops,
            expect_version,
            now,
        ) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    fn studio_edit_undo(
        &self,
        take: &str,
        by: Option<StudioCaller>,
        expect_version: Option<u64>,
    ) -> Response {
        let (dir, rate, total_frames) = match self.editable_take(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        if let Some(expected) = expect_version
            && edits.version() != expected
        {
            return err("The edits changed since you read them. Read them again.");
        }
        if by == Some(StudioCaller::Agent) {
            match edits.undo_hint() {
                Some((RecordCaller::Agent, _)) => {}
                Some((RecordCaller::User, _)) => {
                    return err(
                        "Cannot undo: the latest edit step was made by the person, not the assistant.",
                    );
                }
                None => return err("Nothing to undo."),
            }
        }
        let applied = match edits.undo(expect_version) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    fn studio_edit_redo(&self, take: &str, expect_version: Option<u64>) -> Response {
        let (dir, rate, total_frames) = match self.editable_take(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let applied = match edits.redo(expect_version) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    fn studio_edit_history(&self, take: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        let summary = match inspect_take(&dir) {
            Ok(s) => s,
            Err(e) => return err(format!("Could not inspect take {take:?}: {e}")),
        };
        let edits = match EditList::open(&dir, summary.rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let steps = edits.history().iter().map(to_edit_step).collect();
        Response::StudioEditHistory {
            take: take.to_owned(),
            version: edits.version(),
            cursor: edits.cursor(),
            steps,
            state: to_edit_state(&edits, summary.frames),
        }
    }

    fn studio_edit_revert_agent_since(
        &self,
        take: &str,
        since_step: u64,
        expect_version: Option<u64>,
    ) -> Response {
        let (dir, rate, total_frames) = match self.editable_take(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        let now = lock(&self.studio().state).clock.now();
        let applied = match edits.revert_agent_since(since_step, expect_version, now) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    fn editable_take(&self, take: &str) -> Result<(PathBuf, u32, u64), String> {
        let (dir, rate, frames, _) = self.editable_take_checked(take)?;
        Ok((dir, rate, frames))
    }

    fn editable_take_checked(&self, take: &str) -> Result<(PathBuf, u32, u64, bool), String> {
        let st = lock(&self.studio().state);
        let is_active = st
            .active_take_dir()
            .and_then(|d| d.file_name())
            .and_then(|n| n.to_str())
            == Some(take);
        let t_state = st.active_transport_state();
        let is_count_in = is_active && st.count_in_state().0;
        if is_active && (t_state == TransportState::Recording || is_count_in) {
            return Err("Stop the recording before editing this take.".into());
        }
        let is_paused = is_active && t_state == TransportState::Paused;
        let active_pos = if is_paused { st.active_position() } else { 0 };
        let dir = st.resolve_take_dir(take)?;
        drop(st);
        let summary =
            inspect_take(&dir).map_err(|e| format!("Could not read take {take:?}: {e}"))?;
        let recorded_frames = if is_paused {
            summary.frames.max(active_pos)
        } else {
            summary.frames
        };
        Ok((dir, summary.rate, recorded_frames, is_paused))
    }

    fn finish_edit_response(
        &self,
        take: &str,
        dir: &Path,
        edits: &EditList,
        total_frames: u64,
        applied: nv_record::edits::Applied,
    ) -> Response {
        Response::StudioEditApplied {
            take: take.to_owned(),
            applied: self.finish_edit_applied(take, dir, edits, total_frames, applied),
        }
    }

    fn finish_edit_applied(
        &self,
        take: &str,
        dir: &Path,
        edits: &EditList,
        total_frames: u64,
        applied: nv_record::edits::Applied,
    ) -> StudioEditApplied {
        let edited_frames = edits.edited_len(total_frames);
        let step_summary = edits
            .history()
            .iter()
            .find(|s| s.id == applied.step)
            .map(to_edit_step)
            .unwrap_or_else(|| StudioEditStep {
                id: applied.step,
                by: from_record_caller(applied.by),
                label: applied.label.clone(),
                tool: None,
                time: String::new(),
                change_count: 0,
                reverted: false,
            });
        self.broadcast(&Event::StudioTakeEdited {
            take: take.to_owned(),
            version: applied.version,
            step: Box::new(step_summary),
            edited_frames,
        });
        if let Ok(sum) = inspect_take(dir)
            && let Ok(j) = Journal::read(dir)
        {
            self.broadcast(&Event::StudioTakeChanged {
                take: Box::new(to_take_summary(&sum, j.stopped.as_deref())),
            });
        }
        StudioEditApplied {
            version: applied.version,
            step: applied.step,
            by: from_record_caller(applied.by),
            label: applied.label,
            edited_frames,
        }
    }

    // ----- Mixer & Voice Presets -----------------------------------------------------------------

    fn studio_mixer_get(&self) -> Response {
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let state = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            st.mixer.to_ipc(cpu_pct)
        };
        Response::StudioMixerState { state }
    }

    pub(crate) fn build_studio_mixer_meters(
        &self,
        telemetry: &AudioTelemetry,
    ) -> Vec<MixerChannelMeters> {
        let devices = self.studio_devices();
        let state = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            st.mixer.to_ipc(telemetry.cpu_pct)
        };
        let mut mix_peak = nv_ipc::METER_FLOOR_DB;
        let mut mix_rms_power = 0.0f64;
        let mut mix_lufs_m: Option<f32> = None;
        let mut mix_lufs_s: Option<f32> = None;
        let any_solo = state.channels.iter().any(|c| c.solo);
        // A transmitter's strip shows its own channel, any other strip all of its device's.
        let own = |channel: &str, at: u16, pts: &[nv_ipc::MeterPoint]| match pts
            .get(usize::from(at))
        {
            Some(p) if channel.contains("/tx") => summarize_meter_points(std::slice::from_ref(p)),
            _ => summarize_meter_points(pts),
        };

        let mut channels: Vec<MixerChannelMeters> = state
            .channels
            .into_iter()
            .map(|ch| {
                let (dev_id, ch_idx) = engine_device_and_channel(&ch.channel);
                let pts_opt = telemetry
                    .meters
                    .get(&ch.channel)
                    .or_else(|| telemetry.meters.get(dev_id));
                let (peak_db, rms_db, lufs_m, lufs_s) = pts_opt
                    .map(|pts| own(&ch.channel, ch_idx, pts))
                    .unwrap_or((nv_ipc::METER_FLOOR_DB, nv_ipc::METER_FLOOR_DB, None, None));
                let audible = !ch.mute && (!any_solo || ch.solo);
                if audible && peak_db > nv_ipc::METER_FLOOR_DB {
                    let fader = ch.fader_db;
                    let eff_peak = (peak_db + fader).max(nv_ipc::METER_FLOOR_DB);
                    let eff_rms = (rms_db + fader).max(nv_ipc::METER_FLOOR_DB);
                    mix_peak = mix_peak.max(eff_peak);
                    if eff_rms > nv_ipc::METER_FLOOR_DB {
                        mix_rms_power += 10f64.powf(f64::from(eff_rms) / 10.0);
                    }
                    if let Some(m) = lufs_m {
                        let em = (m + fader).max(nv_ipc::METER_FLOOR_DB);
                        mix_lufs_m = Some(mix_lufs_m.map_or(em, |prev| prev.max(em)));
                    }
                    if let Some(s) = lufs_s {
                        let es = (s + fader).max(nv_ipc::METER_FLOOR_DB);
                        mix_lufs_s = Some(mix_lufs_s.map_or(es, |prev| prev.max(es)));
                    }
                }
                let reduction = if ch.software_processing_allowed {
                    telemetry
                        .reductions
                        .get(&ch.channel)
                        .or_else(|| telemetry.reductions.get(dev_id))
                        .and_then(|v| v.get(usize::from(ch_idx)).or_else(|| v.first()).copied())
                        .map(|gr| MixerGainReduction {
                            pop_guard_db: gr.pop_guard_db,
                            gate_db: gr.gate_db,
                            compressor_db: gr.compressor_db,
                            de_esser_db: gr.de_esser_db,
                            mix_limiter_db: 0.0,
                        })
                        .unwrap_or_default()
                } else {
                    MixerGainReduction::default()
                };
                MixerChannelMeters {
                    channel: ch.channel,
                    peak_db,
                    rms_db,
                    lufs_m,
                    lufs_s,
                    lufs_i: None,
                    noise_floor_db: None,
                    voice_activity_pct: None,
                    reduction,
                }
            })
            .collect();

        let mix_fader = state.mix_fader_db;
        let mix_rms = if mix_rms_power > 0.0 {
            (10.0 * mix_rms_power.log10() as f32 + mix_fader).max(nv_ipc::METER_FLOOR_DB)
        } else {
            nv_ipc::METER_FLOOR_DB
        };
        let mix_peak_final = if mix_peak > nv_ipc::METER_FLOOR_DB {
            (mix_peak + mix_fader).max(nv_ipc::METER_FLOOR_DB)
        } else {
            nv_ipc::METER_FLOOR_DB
        };
        // F6: while a take with a Mix track records, the engine measures what it writes to
        // Mix.wav (pan, soundboard, fader and the mix limiter included). Only that reading has
        // `lufs_i`, which is how clients tell measured from estimated.
        if let Some(r) = telemetry.mix {
            channels.push(MixerChannelMeters {
                channel: "mix".into(),
                peak_db: r.peak_db.max(nv_ipc::METER_FLOOR_DB),
                rms_db: r.rms_db.max(nv_ipc::METER_FLOOR_DB),
                lufs_m: Some(r.lufs_m.max(nv_ipc::METER_FLOOR_DB)),
                lufs_s: Some(r.lufs_s.max(nv_ipc::METER_FLOOR_DB)),
                lufs_i: Some(r.lufs_i.max(nv_ipc::METER_FLOOR_DB)),
                noise_floor_db: None,
                voice_activity_pct: None,
                reduction: MixerGainReduction {
                    mix_limiter_db: r.limiter_db.min(0.0),
                    ..MixerGainReduction::default()
                },
            });
            return channels;
        }
        // Otherwise (not recording, paused, no Mix track, no engine) an estimate: the loudest
        // audible channel and the faders, without pan, the limiter or the soundboard; its
        // limiter is the one on what is heard.
        channels.push(MixerChannelMeters {
            channel: "mix".into(),
            peak_db: mix_peak_final,
            rms_db: mix_rms,
            lufs_m: mix_lufs_m.map(|v| (v + mix_fader).max(nv_ipc::METER_FLOOR_DB)),
            lufs_s: mix_lufs_s.map(|v| (v + mix_fader).max(nv_ipc::METER_FLOOR_DB)),
            lufs_i: None,
            noise_floor_db: None,
            voice_activity_pct: None,
            reduction: MixerGainReduction {
                mix_limiter_db: telemetry.mix_limiter_db,
                ..MixerGainReduction::default()
            },
        });
        channels
    }

    fn studio_mixer_meters(&self, seconds: Option<u32>) -> Response {
        let telemetry = self.latest_audio_telemetry();
        let latest = self.build_studio_mixer_meters(&telemetry);
        let channels = match seconds {
            Some(s) => self.mixer_meters_over(s.clamp(1, 30), latest),
            None => latest,
        };
        Response::StudioMixerMeters { channels }
    }

    fn check_agent_mixer_allowed(st: &StudioState, by: StudioCaller) -> Result<(), String> {
        if by == StudioCaller::Agent
            && !st.mixer.allow_agent_during_recording
            && st.is_recording_or_paused()
        {
            return Err(
                "Assistant mixer changes during recording are disabled. Enable \"Allow assistant \
                 mixer adjustments during recording\" in Recording Studio first."
                    .into(),
            );
        }
        Ok(())
    }

    fn studio_mixer_set(
        &self,
        channel: &str,
        param: &str,
        value: f32,
        by: StudioCaller,
    ) -> Response {
        if !value.is_finite() {
            return err("Mixer parameter value must be a finite number.");
        }
        let Some(info) = param_info(param) else {
            return err(format!("Unknown mixer parameter {param:?}."));
        };
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        type EngineParamTarget = (String, u16, f32, Option<nv_audio::proto::AbSlot>);
        type MixerSetOutcome = Result<
            (
                f32,
                Option<u64>,
                MixerState,
                Option<nv_dsp::StageSetting<nv_dsp::LimiterParams>>,
                Option<EngineParamTarget>,
            ),
            String,
        >;
        let res: MixerSetOutcome = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();
            if channel == "mix" {
                if info.stage != StageId::MixLimiter {
                    return err(format!(
                        "Parameter {param:?} belongs to channel strips, not the mix bus."
                    ));
                }
                if by == StudioCaller::Agent {
                    let current = st.mixer.mix.get(param).unwrap_or(info.default);
                    if let Err(msg) = check_agent_mixer_step(info, current, value) {
                        return err(msg);
                    }
                }
                let stored = match st.mixer.mix.set(param, value) {
                    Ok(v) => v,
                    Err(e) => return err(e.to_string()),
                };
                let step_id =
                    st.mixer
                        .record_step(by, format!("Set mix {param} to {stored}"), before);
                Ok((
                    stored,
                    step_id,
                    st.mixer.to_ipc(cpu_pct),
                    Some(st.mixer.mix.limiter),
                    None,
                ))
            } else {
                if info.stage == StageId::MixLimiter {
                    return err(
                        "Mix limiter parameters apply to channel \"mix\", not an input strip.",
                    );
                }
                let ch = match st.mixer.ensure_channel(channel, &devices) {
                    Ok(c) => c,
                    Err(msg) => return err(msg),
                };
                if !ch.software_processing_allowed {
                    return err(
                        "Software strip processing is disabled on PodMic USB (D17.6); only the \
                         mix limiter is active."
                            .to_owned(),
                    );
                }
                if by == StudioCaller::Agent {
                    let current = ch.active_chain().get(param).unwrap_or(info.default);
                    if let Err(msg) = check_agent_mixer_step(info, current, value) {
                        return err(msg);
                    }
                }
                let stored = match ch.active_chain_mut().set(param, value) {
                    Ok(v) => v,
                    Err(e) => return err(e.to_string()),
                };
                ch.mark_preset_edited();
                let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
                let dev = dev_ref.to_owned();
                let ab = match ch.slot {
                    MixerSlot::A => nv_audio::proto::AbSlot::A,
                    MixerSlot::B => nv_audio::proto::AbSlot::B,
                };
                let eng = (dev.to_owned(), ch_idx, stored, Some(ab));
                let step_id =
                    st.mixer
                        .record_step(by, format!("Set {channel} {param} to {stored}"), before);
                Ok((stored, step_id, st.mixer.to_ipc(cpu_pct), None, Some(eng)))
            }
        };
        match res {
            Ok((stored, step_id, state, mix_params, eng_param)) => {
                if let Some(limiter) = mix_params
                    && self.engine_running()
                {
                    let _ = self.send_engine_command(&mix_limiter_command(&limiter));
                }
                if let Some((dev, ch_idx, val, slot)) = eng_param {
                    self.send_engine_command_if_open(
                        &dev,
                        &EngineCommand::SetParam {
                            device: dev.clone(),
                            channel: ch_idx,
                            param: info.id.to_owned(),
                            value: val,
                            slot,
                        },
                    );
                }
                if step_id.is_some() {
                    self.broadcast(&Event::StudioMixerParamChanged {
                        channel: channel.to_owned(),
                        param: param.to_owned(),
                        value: stored,
                        by: Some(by),
                        step_id,
                    });
                    self.broadcast(&Event::StudioMixerChanged {
                        state: Box::new(state),
                        by: Some(by),
                        step_id,
                    });
                }
                Response::StudioMixerParamSet {
                    channel: channel.to_owned(),
                    param: param.to_owned(),
                    value: stored,
                    step_id,
                }
            }
            Err(msg) => err(msg),
        }
    }

    fn studio_mixer_set_many(
        &self,
        channel: &str,
        params: Vec<MixerParamValue>,
        label: Option<String>,
        by: StudioCaller,
    ) -> Response {
        if params.is_empty() {
            return err("No mixer parameters were provided.");
        }
        type MixerBatchApply = (Vec<(String, f32)>, Option<u64>, MixerState);
        let devices = self.studio_devices();
        let res: Result<MixerBatchApply, String> = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();

            if channel == "mix" {
                let mut initial_vals: HashMap<String, f32> = HashMap::new();
                for p in &params {
                    if !p.value.is_finite() {
                        return err(format!(
                            "Mixer parameter {:?} must be a finite number.",
                            p.id
                        ));
                    }
                    let Some(info) = param_info(&p.id) else {
                        return err(format!("Unknown mixer parameter {:?}.", p.id));
                    };
                    if info.stage != StageId::MixLimiter {
                        return err(format!(
                            "Parameter {:?} belongs to channel strips, not the mix bus.",
                            p.id
                        ));
                    }
                    if p.value < info.min - 1e-4 || p.value > info.max + 1e-4 {
                        return err(format!(
                            "{} ({}) value {} is out of bounds [{}, {}].",
                            info.label, info.id, p.value, info.min, info.max
                        ));
                    }
                    let init = *initial_vals
                        .entry(p.id.clone())
                        .or_insert_with(|| st.mixer.mix.get(&p.id).unwrap_or(info.default));
                    if by == StudioCaller::Agent
                        && let Err(msg) = check_agent_mixer_step(info, init, p.value)
                    {
                        return err(msg);
                    }
                }
                let mut changed_params = Vec::new();
                for p in &params {
                    let prev = st.mixer.mix.get(&p.id);
                    let stored = match st.mixer.mix.set(&p.id, p.value) {
                        Ok(v) => v,
                        Err(e) => return err(e.to_string()),
                    };
                    if prev != Some(stored) {
                        changed_params.push((p.id.clone(), stored));
                    }
                }
                let step_label = label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(match by {
                        StudioCaller::Agent => "Assistant",
                        StudioCaller::User => "Set mix parameters",
                    })
                    .to_owned();
                let step_id = st.mixer.record_step(by, step_label, before);
                Ok((
                    changed_params,
                    step_id,
                    st.mixer.to_ipc(self.latest_audio_cpu_pct()),
                ))
            } else {
                let before_ensure = before;
                let (software_allowed, initial_chain) = {
                    let ch = match st.mixer.ensure_channel(channel, &devices) {
                        Ok(c) => c,
                        Err(msg) => return err(msg),
                    };
                    (ch.software_processing_allowed, *ch.active_chain())
                };
                if !software_allowed {
                    st.mixer.restore(before_ensure);
                    return err(
                        "Software strip processing is disabled on PodMic USB (D17.6); only the \
                         mix limiter is active."
                            .to_owned(),
                    );
                }
                let mut initial_vals: HashMap<String, f32> = HashMap::new();
                for p in &params {
                    if !p.value.is_finite() {
                        st.mixer.restore(before_ensure);
                        return err(format!(
                            "Mixer parameter {:?} must be a finite number.",
                            p.id
                        ));
                    }
                    let Some(info) = param_info(&p.id) else {
                        st.mixer.restore(before_ensure);
                        return err(format!("Unknown mixer parameter {:?}.", p.id));
                    };
                    if info.stage == StageId::MixLimiter {
                        st.mixer.restore(before_ensure);
                        return err(
                            "Mix limiter parameters apply to channel \"mix\", not an input strip.",
                        );
                    }
                    if p.value < info.min - 1e-4 || p.value > info.max + 1e-4 {
                        st.mixer.restore(before_ensure);
                        return err(format!(
                            "{} ({}) value {} is out of bounds [{}, {}].",
                            info.label, info.id, p.value, info.min, info.max
                        ));
                    }
                    let init = *initial_vals
                        .entry(p.id.clone())
                        .or_insert_with(|| initial_chain.get(&p.id).unwrap_or(info.default));
                    if by == StudioCaller::Agent
                        && let Err(msg) = check_agent_mixer_step(info, init, p.value)
                    {
                        st.mixer.restore(before_ensure);
                        return err(msg);
                    }
                }
                let before = st.mixer.snapshot();
                let ch = st
                    .mixer
                    .ensure_channel(channel, &devices)
                    .expect("validated above");
                let mut changed_params = Vec::new();
                for p in &params {
                    let prev = ch.active_chain().get(&p.id);
                    let stored = match ch.active_chain_mut().set(&p.id, p.value) {
                        Ok(v) => v,
                        Err(e) => {
                            st.mixer.restore(before);
                            return err(e.to_string());
                        }
                    };
                    if prev != Some(stored) {
                        changed_params.push((p.id.clone(), stored));
                    }
                }
                if !changed_params.is_empty() {
                    ch.mark_preset_edited();
                }
                let step_label = label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(match by {
                        StudioCaller::Agent => "Assistant",
                        StudioCaller::User => "Set channel parameters",
                    })
                    .to_owned();
                let step_id = st.mixer.record_step(by, step_label, before);
                Ok((
                    changed_params,
                    step_id,
                    st.mixer.to_ipc(self.latest_audio_cpu_pct()),
                ))
            }
        };

        match res {
            Ok((changed_params, step_id, state)) => {
                if step_id.is_some() {
                    for (param, value) in changed_params {
                        self.broadcast(&Event::StudioMixerParamChanged {
                            channel: channel.to_owned(),
                            param,
                            value,
                            by: Some(by),
                            step_id,
                        });
                    }
                    self.broadcast(&Event::StudioMixerChanged {
                        state: Box::new(state.clone()),
                        by: Some(by),
                        step_id,
                    });
                }
                Response::StudioMixerState { state }
            }
            Err(msg) => err(msg),
        }
    }

    /// The audio engine's safety net turned a stage off because it failed (F5: NaN, a panic, a
    /// stage that blew up). The engine has already bypassed it; this makes the service, the app
    /// and MCP say so too: the stage shows as off in the mixer, as one undoable step (so "Undo"
    /// turns it on again to retry), and a warning says what happened.
    ///
    /// `channel` is the engine's 0-based channel on `device` (`/tx1` is 0, `/tx2` is 1).
    /// Returns the mixer step, or `None` when no strip has that stage on (nothing to change).
    // Called from the `Report::StageFault` arm in audio.rs (sent by the fault check in the
    // engine's pump, nv-audio engine.rs).
    pub(crate) fn on_engine_stage_fault(
        &self,
        device: &str,
        channel: u16,
        stage: StageId,
        reason: &str,
    ) -> Option<u64> {
        if !stage.can_disable() || stage == StageId::MixLimiter {
            self.guard().warn(
                "audio.stage-fault",
                format!(
                    "{} failed on {device} (channel {}): {reason}",
                    stage.label(),
                    channel + 1
                ),
            );
            return None;
        }
        let cpu_pct = self.latest_audio_cpu_pct();
        let (strip, strip_label, step_id, state) = {
            let mut st = lock(&self.studio().state);
            let strip = st
                .mixer
                .shown()
                .find(|c| engine_device_and_channel(&c.channel) == (device, channel))
                .or_else(|| st.mixer.shown().find(|c| c.channel == device))
                .map(|c| c.channel.clone())?;
            let before = st.mixer.snapshot();
            let ch = st.mixer.channels.iter_mut().find(|c| c.channel == strip)?;
            if !ch.active_chain().is_enabled(stage) {
                return None;
            }
            ch.active_chain_mut().set_enabled(stage, false);
            let label = ch.label.clone();
            let step_id = st.mixer.record_step(
                StudioCaller::User,
                format!("{} turned off: it failed", stage.label()),
                before,
            );
            (strip, label, step_id, st.mixer.to_ipc(cpu_pct))
        };
        self.guard().warn(
            "audio.stage-fault",
            format!(
                "{} on {strip_label} was turned off because it failed in the audio engine \
                 ({reason}). The rest of the chain keeps working. Turn it on again (or Undo) to \
                 try again.",
                stage.label()
            ),
        );
        if step_id.is_some() {
            self.broadcast(&Event::StudioMixerParamChanged {
                channel: strip,
                param: format!("{}.enabled", stage.name()),
                value: 0.0,
                by: None,
                step_id,
            });
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state),
                by: None,
                step_id,
            });
        }
        step_id
    }

    fn studio_mixer_set_stage(
        &self,
        channel: &str,
        stage: MixerStage,
        enabled: bool,
        by: StudioCaller,
    ) -> Response {
        let stage_id = from_ipc_stage(stage);
        if stage_id == StageId::Trim && !enabled {
            return err("Trim cannot be disabled; set trim.gain to 0 dB instead.");
        }
        let param = if stage_id == StageId::Trim {
            "trim.gain".to_owned()
        } else {
            format!("{}.enabled", stage_id.name())
        };
        let value = if stage_id == StageId::Trim {
            0.0
        } else if enabled {
            1.0
        } else {
            0.0
        };
        self.studio_mixer_set(channel, &param, value, by)
    }

    fn studio_mixer_set_control(
        &self,
        channel: &str,
        fader_db: Option<f32>,
        pan: Option<f32>,
        mute: Option<bool>,
        solo: Option<bool>,
        by: StudioCaller,
    ) -> Response {
        if let Some(f) = fader_db
            && !f.is_finite()
        {
            return err("Fader gain must be a finite number.");
        }
        if let Some(p) = pan
            && !p.is_finite()
        {
            return err("Pan must be a finite number.");
        }
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (step_id, state) = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();
            if channel == "mix" {
                if pan.is_some() || mute.is_some() || solo.is_some() {
                    return err("Master channel \"mix\" only supports fader_db.");
                }
                if let Some(f) = fader_db {
                    let clamped = f.clamp(-60.0, 12.0);
                    if by == StudioCaller::Agent
                        && (clamped - st.mixer.mix_fader_db).abs() > 6.0 + 1e-3
                    {
                        return err(format!(
                            "Master fader was not changed: an assistant may move it at most 6 dB \
                             per call (from {} dB to {} dB).",
                            st.mixer.mix_fader_db, clamped
                        ));
                    }
                    st.mixer.mix_fader_db = clamped;
                }
            } else {
                let ch = match st.mixer.ensure_channel(channel, &devices) {
                    Ok(c) => c,
                    Err(msg) => return err(msg),
                };
                // Checked before anything changes, so a refused pan leaves the fader alone too.
                if let Some(p) = pan {
                    let clamped = p.clamp(-1.0, 1.0);
                    if by == StudioCaller::Agent && (clamped - ch.pan).abs() > AGENT_PAN_STEP + 1e-3
                    {
                        return err(format!(
                            "Pan on {channel} was not changed: an assistant may move it at most \
                             {AGENT_PAN_STEP} per call (from {} to {clamped}).",
                            ch.pan
                        ));
                    }
                }
                if let Some(f) = fader_db {
                    let clamped = f.clamp(-60.0, 12.0);
                    if by == StudioCaller::Agent && (clamped - ch.fader_db).abs() > 6.0 + 1e-3 {
                        return err(format!(
                            "Channel fader on {channel} was not changed: an assistant may move \
                             it at most 6 dB per call (from {} dB to {clamped} dB).",
                            ch.fader_db
                        ));
                    }
                    ch.fader_db = clamped;
                }
                if let Some(p) = pan {
                    ch.pan = p.clamp(-1.0, 1.0);
                }
                if let Some(m) = mute {
                    ch.mute = m;
                }
                if let Some(s) = solo {
                    ch.solo = s;
                }
            }
            let step = st
                .mixer
                .record_step(by, format!("Adjust {channel} controls"), before);
            (step, st.mixer.to_ipc(cpu_pct))
        };
        if step_id.is_some() {
            self.send_mix_levels(&self.mix_sources());
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(by),
                step_id,
            });
        }
        Response::StudioMixerState { state }
    }

    fn studio_mixer_select_ab(&self, channel: &str, slot: MixerSlot, by: StudioCaller) -> Response {
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (step_id, state, eng) = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            ch.slot = slot;
            let eng = if ch.software_processing_allowed {
                let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
                Some((
                    dev_ref.to_owned(),
                    ch_idx,
                    engine_ab(slot),
                    *ch.active_chain(),
                ))
            } else {
                None
            };
            let step =
                st.mixer
                    .record_step(by, format!("Switch {channel} to slot {slot:?}"), before);
            (step, st.mixer.to_ipc(cpu_pct), eng)
        };
        if let Some((dev, ch_idx, ab, settings)) = eng {
            // The slot switched to gets the service's settings first: the engine may have
            // restarted since it last heard of them (F2).
            self.send_engine_command_if_open(
                &dev,
                &EngineCommand::SetChain {
                    device: dev.clone(),
                    channel: ch_idx,
                    settings,
                    slot: Some(ab),
                },
            );
            self.send_engine_command_if_open(
                &dev,
                &EngineCommand::SelectSlot {
                    device: dev.clone(),
                    channel: ch_idx,
                    slot: ab,
                },
            );
        }
        if step_id.is_some() {
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state),
                by: Some(by),
                step_id,
            });
        }
        Response::StudioMixerAbChanged {
            channel: channel.to_owned(),
            slot,
        }
    }

    fn studio_mixer_copy_ab(&self, channel: &str, from: MixerSlot, by: StudioCaller) -> Response {
        if channel == "mix" {
            return err("A/B slots apply to channel strips, not \"mix\".");
        }
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let to = match from {
            MixerSlot::A => MixerSlot::B,
            MixerSlot::B => MixerSlot::A,
        };
        let (step_id, state, eng) = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            if !ch.software_processing_allowed {
                return err(
                    "Software strip processing is disabled on PodMic USB (D17.6); A/B copy is \
                     unavailable."
                        .to_owned(),
                );
            }
            match (from, to) {
                (MixerSlot::A, MixerSlot::B) => {
                    ch.slot_b = ch.slot_a;
                    ch.preset_b = ch.preset_a.clone();
                    ch.preset_edited_b = ch.preset_edited_a;
                }
                (MixerSlot::B, MixerSlot::A) => {
                    ch.slot_a = ch.slot_b;
                    ch.preset_a = ch.preset_b.clone();
                    ch.preset_edited_a = ch.preset_edited_b;
                }
                _ => {}
            }
            let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
            let dev = dev_ref.to_owned();
            let ab_from = match from {
                MixerSlot::A => nv_audio::proto::AbSlot::A,
                MixerSlot::B => nv_audio::proto::AbSlot::B,
            };
            let ab_to = match to {
                MixerSlot::A => nv_audio::proto::AbSlot::A,
                MixerSlot::B => nv_audio::proto::AbSlot::B,
            };
            let step_id = st.mixer.record_step(
                by,
                format!("Copy {channel} slot {from:?} to {to:?}"),
                before,
            );
            (
                step_id,
                st.mixer.to_ipc(cpu_pct),
                (dev, ch_idx, ab_from, ab_to),
            )
        };
        if step_id.is_some() {
            let (dev, ch_idx, ab_from, ab_to) = eng;
            self.send_engine_command_if_open(
                &dev,
                &EngineCommand::CopySlot {
                    device: dev.clone(),
                    channel: ch_idx,
                    from: ab_from,
                    to: ab_to,
                },
            );
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(by),
                step_id,
            });
        }
        Response::StudioMixerState { state }
    }

    fn studio_mixer_compare(&self, channel: &str, on: bool) -> Response {
        if channel == "mix" {
            return err("Compare applies to channel strips, not \"mix\".");
        }
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (changed, state, eng) = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            if !ch.software_processing_allowed && on {
                return err(
                    "Software strip processing is disabled on PodMic USB (D17.6); Compare is \
                     unavailable."
                        .to_owned(),
                );
            }
            let changed = ch.compare != on;
            ch.compare = on;
            let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
            let dev = dev_ref.to_owned();
            let eng = (dev.to_owned(), ch_idx);
            (changed, st.mixer.to_ipc(cpu_pct), eng)
        };
        let (dev, ch_idx) = eng;
        self.send_engine_command_if_open(
            &dev,
            &EngineCommand::SetCompare {
                device: dev.clone(),
                channel: ch_idx,
                on,
            },
        );
        if changed {
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(StudioCaller::User),
                step_id: None,
            });
        }
        Response::StudioMixerState { state }
    }

    fn studio_mixer_listen(&self, channel: &str, stage: Option<MixerStage>) -> Response {
        if channel == "mix" {
            return err("Listen applies to channel strips, not \"mix\".");
        }
        let dsp_stage = match stage {
            Some(s) => match to_dsp_listen_stage(s) {
                Some(ls) => Some(ls),
                None => {
                    return err(
                        "Listen is only available for Pop guard, Noise reduction, and De-esser.",
                    );
                }
            },
            None => None,
        };
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (changed, state, eng) = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            if !ch.software_processing_allowed && stage.is_some() {
                return err(
                    "Software strip processing is disabled on PodMic USB (D17.6); Listen is \
                     unavailable."
                        .to_owned(),
                );
            }
            let changed = ch.listen_stage != stage;
            ch.listen_stage = stage;
            let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
            let dev = dev_ref.to_owned();
            let eng = (dev.to_owned(), ch_idx);
            (changed, st.mixer.to_ipc(cpu_pct), eng)
        };
        let (dev, ch_idx) = eng;
        self.send_engine_command_if_open(
            &dev,
            &EngineCommand::SetListen {
                device: dev.clone(),
                channel: ch_idx,
                stage: dsp_stage,
            },
        );
        if changed {
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(StudioCaller::User),
                step_id: None,
            });
        }
        Response::StudioMixerState { state }
    }

    fn studio_mixer_undo(&self, by: Option<StudioCaller>) -> Response {
        let fx_limits = self.voice_fx_restore_limits(by.unwrap_or(StudioCaller::User));
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (step_id, caller, state, sources_to_sync) = {
            let mut st = lock(&self.studio().state);
            if by == Some(StudioCaller::Agent)
                && let Err(msg) = Self::check_agent_mixer_allowed(&st, StudioCaller::Agent)
            {
                return err(msg);
            }
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            if st.mixer.cursor == 0 {
                return err("Nothing to undo in the mixer.");
            }
            let top = &st.mixer.history[st.mixer.cursor - 1];
            if by == Some(StudioCaller::Agent) && top.by != StudioCaller::Agent {
                return err(
                    "Cannot undo: the latest mixer change was made by the person, not the assistant.",
                );
            }
            let step_id = top.id;
            let mut snap = top.before.clone();
            if let Err(msg) = fx_limits.apply(&st.mixer.voice_fx, &mut snap.voice_fx) {
                return err(msg);
            }
            st.mixer.cursor -= 1;
            st.mixer.restore(snap);
            let all_ch: Vec<String> = st
                .mixer
                .channels
                .iter()
                .map(|c| c.channel.clone())
                .collect();
            (
                Some(step_id),
                by.unwrap_or(StudioCaller::User),
                st.mixer.to_ipc(cpu_pct),
                all_ch,
            )
        };
        self.voice_fx_after_restore(Some(caller), step_id);
        if self.engine_running() {
            self.sync_mixer_to_engine(&sources_to_sync);
        }
        self.broadcast(&Event::StudioMixerChanged {
            state: Box::new(state.clone()),
            by: Some(caller),
            step_id,
        });
        Response::StudioMixerState { state }
    }

    fn studio_mixer_redo(&self) -> Response {
        let fx_limits = self.voice_fx_restore_limits(StudioCaller::User);
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (step_id, caller, state, sources_to_sync) = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            if st.mixer.cursor >= st.mixer.history.len() {
                return err("Nothing to redo in the mixer.");
            }
            let step = &st.mixer.history[st.mixer.cursor];
            let step_id = step.id;
            let caller = step.by;
            let mut snap = step.after.clone();
            if let Err(msg) = fx_limits.apply(&st.mixer.voice_fx, &mut snap.voice_fx) {
                return err(msg);
            }
            st.mixer.cursor += 1;
            st.mixer.restore(snap);
            let all_ch: Vec<String> = st
                .mixer
                .channels
                .iter()
                .map(|c| c.channel.clone())
                .collect();
            (Some(step_id), caller, st.mixer.to_ipc(cpu_pct), all_ch)
        };
        self.voice_fx_after_restore(Some(caller), step_id);
        if self.engine_running() {
            self.sync_mixer_to_engine(&sources_to_sync);
        }
        self.broadcast(&Event::StudioMixerChanged {
            state: Box::new(state.clone()),
            by: Some(caller),
            step_id,
        });
        Response::StudioMixerState { state }
    }

    fn studio_set_agent_mixer_in_recording(&self, allow: bool) -> Response {
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (state, status) = {
            let mut st = lock(&self.studio().state);
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            st.mixer.allow_agent_during_recording = allow;
            (st.mixer.to_ipc(cpu_pct), st.status_snapshot(&devices))
        };
        self.broadcast(&Event::StudioMixerChanged {
            state: Box::new(state.clone()),
            by: Some(StudioCaller::User),
            step_id: None,
        });
        self.broadcast(&Event::StudioTransportChanged {
            status: Box::new(status),
        });
        Response::StudioMixerState { state }
    }

    fn studio_voice_presets(&self) -> Response {
        let store = lock(&self.studio().state).voice_preset_store();
        let presets = match store {
            Some(s) => s.list_all().iter().map(to_voice_preset_summary).collect(),
            None => Preset::ALL
                .into_iter()
                .map(|p| {
                    let vp = p.to_voice_preset();
                    voice_preset_to_summary(&vp, true)
                })
                .collect(),
        };
        Response::StudioVoicePresets { presets }
    }

    fn studio_apply_voice_preset(
        &self,
        channel: &str,
        preset_id_or_name: &str,
        by: StudioCaller,
    ) -> Response {
        let devices = self.studio_devices();
        let cpu_pct = self.latest_audio_cpu_pct();
        let (step_id, state, eng, mix_params) = {
            let mut st = lock(&self.studio().state);
            if let Err(msg) = Self::check_agent_mixer_allowed(&st, by) {
                return err(msg);
            }
            let store = st.voice_preset_store();
            let found = match store {
                Some(s) => s.find(preset_id_or_name),
                None => Preset::ALL
                    .into_iter()
                    .find(|p| p.id() == preset_id_or_name || same_name(p.name(), preset_id_or_name))
                    .map(|p| VoicePresetEntry {
                        origin: nv_profile::PresetOrigin::BuiltIn(p),
                        preset: p.to_voice_preset(),
                        path: None,
                    }),
            };
            let Some(entry) = found else {
                return err(format!(
                    "No voice preset called {preset_id_or_name:?} was found."
                ));
            };
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);
            let before = st.mixer.snapshot();
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            if !ch.software_processing_allowed {
                return err(
                    "Software strip processing is disabled on PodMic USB (D17.6); voice presets \
                     cannot be applied to it."
                        .to_owned(),
                );
            }
            // D6/D17.18 (F12): a saved preset holds any values, so an assistant applying one is
            // held to the same step limit as `mixer_set`. Built-in presets are fixed, safe values.
            if by == StudioCaller::Agent
                && !matches!(entry.origin, nv_profile::PresetOrigin::BuiltIn(_))
            {
                let ceiling = entry.preset.target.peak_ceiling_db();
                let current = *ch.active_chain();
                if let Err(msg) = check_agent_preset_steps(
                    &current,
                    &entry.preset.chain,
                    st.mixer.mix.limiter.params.ceiling_db,
                    ceiling,
                ) {
                    return err(format!(
                        "The saved voice preset \"{}\" was not applied: {msg} Apply it in the \
                         app, or move the values in steps with mixer_set.",
                        entry.preset.name
                    ));
                }
            }
            let ch = match st.mixer.ensure_channel(channel, &devices) {
                Ok(c) => c,
                Err(msg) => return err(msg),
            };
            *ch.active_chain_mut() = entry.preset.chain;
            ch.set_active_preset(Some(entry.preset.id.clone()), false);
            let (dev_ref, ch_idx) = engine_device_and_channel(&ch.channel);
            let dev = dev_ref.to_owned();
            let ab = match ch.slot {
                MixerSlot::A => nv_audio::proto::AbSlot::A,
                MixerSlot::B => nv_audio::proto::AbSlot::B,
            };
            let eng = (dev.to_owned(), ch_idx, entry.preset.chain, ab);
            st.mixer.mix.limiter.params.ceiling_db = entry.preset.target.peak_ceiling_db();
            let mix_params = st.mixer.mix.limiter;
            let step = st.mixer.record_step(
                by,
                format!("Apply preset \"{}\" to {channel}", entry.preset.name),
                before,
            );
            (step, st.mixer.to_ipc(cpu_pct), eng, mix_params)
        };
        if step_id.is_some() {
            let (dev, ch_idx, settings, ab) = eng;
            self.send_engine_command_if_open(
                &dev,
                &EngineCommand::SetChain {
                    device: dev.clone(),
                    channel: ch_idx,
                    settings,
                    slot: Some(ab),
                },
            );
            if self.engine_running() {
                let _ = self.send_engine_command(&mix_limiter_command(&mix_params));
            }
            self.broadcast(&Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(by),
                step_id,
            });
        }
        Response::StudioMixerState { state }
    }

    fn studio_save_voice_preset(
        &self,
        channel: &str,
        name: &str,
        create_only: bool,
        by: StudioCaller,
        values: Option<Vec<MixerParamValue>>,
    ) -> Response {
        let devices = self.studio_devices();
        let saved = {
            let mut st = lock(&self.studio().state);
            let Some(store) = st.voice_preset_store() else {
                return err(
                    "No voice presets folder was found: set XDG_CONFIG_HOME or HOME and restart \
                     the service.",
                );
            };
            let sources = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &sources);

            let (chain, target, bind_channel) = if let Some(explicit_values) = values {
                let mut chain = ChainSettings::bypass_all();
                for pv in explicit_values {
                    if !pv.value.is_finite() {
                        return err(format!(
                            "Voice preset parameter {:?} must be a finite number.",
                            pv.id
                        ));
                    }
                    let Some(info) = param_info(&pv.id) else {
                        return err(format!("Unknown mixer parameter {:?}.", pv.id));
                    };
                    if info.stage == StageId::MixLimiter {
                        return err(format!(
                            "Mix limiter parameter {:?} cannot be saved in a voice preset.",
                            pv.id
                        ));
                    }
                    if let Err(e) = chain.set(&pv.id, pv.value) {
                        return err(e.to_string());
                    }
                }
                let trimmed_ch = channel.trim();
                let bind = if trimmed_ch.is_empty() {
                    false
                } else {
                    if trimmed_ch == "mix" {
                        return err("Voice presets apply to channel strips, not \"mix\".");
                    }
                    let _ = match st.mixer.ensure_channel(trimmed_ch, &devices) {
                        Ok(c) => c,
                        Err(msg) => return err(msg),
                    };
                    true
                };
                (chain, LoudnessTarget::FollowExport, bind)
            } else {
                let ch = match st.mixer.ensure_channel(channel, &devices) {
                    Ok(c) => c,
                    Err(msg) => return err(msg),
                };
                let chain = *ch.active_chain();
                let target = ch
                    .active_preset()
                    .and_then(|id| store.find(id))
                    .map_or(LoudnessTarget::FollowExport, |e| e.target());
                (chain, target, true)
            };

            let clean_name = name.trim();
            if clean_name.is_empty() {
                return err("A voice preset needs a name.");
            }
            // Refuse silent overwrite whenever create_only is set OR called by an agent (D6, D17).
            let refuse_overwrite = create_only || by == StudioCaller::Agent;
            let entry = if refuse_overwrite {
                if store.exists(clean_name) {
                    return err(format!(
                        "A voice preset named {clean_name:?} already exists; silent \
                         overwrite is refused. Choose a different name."
                    ));
                }
                match store.create(clean_name, "", target, chain) {
                    Ok(e) => e,
                    Err(VoicePresetError::AlreadyExists(_)) => {
                        return err(format!(
                            "A voice preset named {clean_name:?} already exists; silent \
                             overwrite is refused. Choose a different name."
                        ));
                    }
                    Err(e) => return err(e.to_string()),
                }
            } else if let Some(existing) = store.find(clean_name) {
                if existing.is_built_in() {
                    return err(
                        VoicePresetError::BuiltInImmutable(existing.name().to_owned()).to_string(),
                    );
                }
                let mut updated = existing.preset;
                updated.name = clean_name.to_owned();
                updated.target = target;
                updated.chain = chain;
                match store.save(updated) {
                    Ok(e) => e,
                    Err(e) => return err(e.to_string()),
                }
            } else {
                match store.create(clean_name, "", target, chain) {
                    Ok(e) => e,
                    Err(e) => return err(e.to_string()),
                }
            };
            if bind_channel && let Ok(ch) = st.mixer.ensure_channel(channel.trim(), &devices) {
                ch.set_active_preset(Some(entry.preset.id.clone()), false);
            }
            to_voice_preset_summary(&entry)
        };
        self.broadcast(&Event::StudioVoicePresetsChanged);
        Response::StudioVoicePresetSaved { preset: saved }
    }

    fn studio_rename_voice_preset(&self, id: &str, name: &str) -> Response {
        let saved = {
            let mut st = lock(&self.studio().state);
            let Some(store) = st.voice_preset_store() else {
                return err("No voice presets folder is configured.");
            };
            let old_id = store.find(id).map(|e| e.preset.id.clone());
            let entry = match store.rename(id, name) {
                Ok(e) => e,
                Err(e) => return err(e.to_string()),
            };
            if let Some(old_id) = old_id {
                for ch in &mut st.mixer.channels {
                    if ch.preset_a.as_deref() == Some(&old_id) {
                        ch.preset_a = Some(entry.preset.id.clone());
                    }
                    if ch.preset_b.as_deref() == Some(&old_id) {
                        ch.preset_b = Some(entry.preset.id.clone());
                    }
                }
            }
            to_voice_preset_summary(&entry)
        };
        self.broadcast(&Event::StudioVoicePresetsChanged);
        Response::StudioVoicePresetSaved { preset: saved }
    }

    fn studio_delete_voice_preset(&self, id: &str) -> Response {
        let deleted_id = {
            let mut st = lock(&self.studio().state);
            let Some(store) = st.voice_preset_store() else {
                return err("No voice presets folder is configured.");
            };
            let trashed = match store.delete(id) {
                Ok(t) => t,
                Err(e) => return err(e.to_string()),
            };
            for ch in &mut st.mixer.channels {
                if ch.preset_a.as_deref() == Some(&trashed.preset.id) {
                    ch.preset_a = None;
                    ch.preset_edited_a = false;
                }
                if ch.preset_b.as_deref() == Some(&trashed.preset.id) {
                    ch.preset_b = None;
                    ch.preset_edited_b = false;
                }
            }
            st.deleted_voice_presets
                .push_back((trashed.trash_id.clone(), trashed.preset.clone()));
            while st.deleted_voice_presets.len() > 32 {
                st.deleted_voice_presets.pop_front();
            }
            trashed.preset.id
        };
        self.broadcast(&Event::StudioVoicePresetsChanged);
        Response::StudioVoicePresetDeleted { id: deleted_id }
    }

    fn studio_restore_voice_preset(&self, id: &str) -> Response {
        let presets = {
            let mut st = lock(&self.studio().state);
            let Some(store) = st.voice_preset_store() else {
                return err("No voice presets folder is configured.");
            };
            let trash_hit = store
                .list_trash()
                .into_iter()
                .find(|t| t.preset.id == id || t.trash_id == id || same_name(&t.preset.name, id));
            if let Some(trashed) = trash_hit {
                if let Err(e) = store.restore(&trashed.trash_id) {
                    return err(e.to_string());
                }
                st.deleted_voice_presets
                    .retain(|(tid, p)| tid != &trashed.trash_id && p.id != trashed.preset.id);
            } else if let Some(pos) = st
                .deleted_voice_presets
                .iter()
                .rposition(|(tid, p)| p.id == id || tid == id || same_name(&p.name, id))
            {
                let (_, preset) = st.deleted_voice_presets.remove(pos).expect("valid index");
                if let Err(e) = store.save_new(preset) {
                    return err(e.to_string());
                }
            } else {
                return err(format!(
                    "No recently deleted voice preset called {id:?} was found."
                ));
            }
            store
                .list_all()
                .iter()
                .map(to_voice_preset_summary)
                .collect()
        };
        self.broadcast(&Event::StudioVoicePresetsChanged);
        Response::StudioVoicePresets { presets }
    }

    // ----- Export Presets & Background Jobs ------------------------------------------------------

    fn studio_export_presets(&self) -> Response {
        let caps = Capabilities::detect();
        let presets = nv_export::all_presets()
            .into_iter()
            .map(|p| ExportPresetSummary {
                id: p.id.to_owned(),
                name: p.name.to_owned(),
                format: p.settings.format.label().to_owned(),
                extension: p.settings.format.extension().to_owned(),
                lossy: p.settings.format.is_lossy(),
                needs_ffmpeg: p.needs_ffmpeg(),
                available: !p.needs_ffmpeg() || caps.aac(),
                per_track: p.per_track,
                target_lufs_stereo: p.settings.loudness.map(|l| l.lufs_stereo),
                target_lufs_mono: p.settings.loudness.map(|l| l.lufs_mono),
                ceiling_dbtp: p.settings.loudness.map(|l| l.ceiling_dbtp),
                settings_summary: p
                    .details()
                    .into_iter()
                    .map(|s| (s.label.to_owned(), s.value))
                    .collect(),
            })
            .collect();
        Response::StudioExportPresets { presets }
    }

    fn studio_export_known_dirs(&self) -> Response {
        let dirs = lock(&self.studio().state).known_export_dirs.clone();
        Response::StudioExportDirs { dirs }
    }

    fn studio_export_allow_dir(&self, dir: PathBuf) -> Response {
        if !dir.is_absolute() {
            return err("Export directory must be an absolute path.");
        }
        if dir.components().any(|c| matches!(c, Component::ParentDir)) {
            return err("Export directory must not contain '..' path traversal.");
        }
        let Ok(canonical) = fs::canonicalize(&dir) else {
            return err(format!(
                "Export directory {} does not exist or cannot be resolved.",
                dir.display()
            ));
        };
        if !canonical.is_dir() {
            return err(format!(
                "Export directory {} does not exist or is not a folder.",
                canonical.display()
            ));
        }
        let dirs = {
            let mut st = lock(&self.studio().state);
            if !st.known_export_dirs.iter().any(|d| d == &canonical) {
                st.known_export_dirs.push(canonical);
            }
            if let Some(path) = st.config.export_dirs_path.as_deref()
                && let Err(e) = save_export_dirs(path, &st.known_export_dirs)
            {
                return err(format!("Could not save known export directories: {e}"));
            }
            st.known_export_dirs.clone()
        };
        Response::StudioExportDirs { dirs }
    }

    #[allow(clippy::too_many_arguments)]
    fn studio_export_start(
        &self,
        take: String,
        preset: Option<String>,
        format: Option<ExportFormatSpec>,
        what: ExportWhat,
        target_dir: Option<PathBuf>,
        edited: bool,
        by: StudioCaller,
        base_name: Option<String>,
        conflict: Option<ExportConflictPolicy>,
        tracks: Option<ExportTrackSelection>,
        range: Option<ExportFrameRange>,
        split_at_pauses: bool,
        loudness_override: Option<StudioLoudnessTarget>,
        chapter_timestamps: bool,
        enhanced: bool,
        from_app: bool,
    ) -> Response {
        if by == StudioCaller::Agent && conflict == Some(ExportConflictPolicy::Replace) {
            return err("The assistant cannot replace existing export files; use keep-both.");
        }
        let clean_base_name = match base_name {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return err("Export base_name must not be empty.");
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let mut settings = match &preset {
            Some(id) => match nv_export::preset_by_id(id) {
                Some(p) => p.settings,
                None => return err(format!("Unknown export preset {id:?}.")),
            },
            None => ExportSettings {
                format: Format::Wav(PcmDepth::Int24),
                sample_rate: Some(nv_audio::SAMPLE_RATE),
                channels: nv_export::ChannelMode::AsSource,
                loudness: None,
            },
        };
        if let Some(spec) = format {
            match convert_export_format(spec) {
                Ok(f) => settings.format = f,
                Err(msg) => return err(msg),
            }
        }
        if let Some(target) = loudness_override
            && let Err(msg) = apply_loudness_override(&mut settings, target)
        {
            return err(msg);
        }
        let caps = Capabilities::detect();
        if settings.format.needs_ffmpeg() && caps.ffmpeg.is_none() {
            return err("AAC export needs FFmpeg, which is not installed.");
        }

        let mut opts = TakeExportOptions::new(settings);
        opts.apply_edits = edited;
        opts.conflict = match conflict.unwrap_or_default() {
            ExportConflictPolicy::KeepBoth => ConflictPolicy::Unique,
            ExportConflictPolicy::Replace => ConflictPolicy::Overwrite,
        };
        opts.scope = match what {
            ExportWhat::Mix | ExportWhat::Tracks => ExportScope::WholeTake,
            ExportWhat::Parts => ExportScope::PerPart,
            ExportWhat::Lines => ExportScope::Ranges,
        };
        opts.tracks = match tracks {
            Some(ExportTrackSelection::Mix) => TrackSelection::Mix,
            Some(ExportTrackSelection::Sum(names)) => TrackSelection::Sum(names),
            Some(ExportTrackSelection::Track(name)) => TrackSelection::Track(name),
            Some(ExportTrackSelection::PerTrack(names)) => TrackSelection::PerTrack(names),
            None => match what {
                ExportWhat::Tracks => TrackSelection::PerTrack(Vec::new()),
                ExportWhat::Mix | ExportWhat::Parts | ExportWhat::Lines => TrackSelection::Mix,
            },
        };
        opts.base_name = clean_base_name;
        opts.range = range.map(|r| (r.from_frame, r.to_frame));
        opts.split_at_pauses = split_at_pauses;
        opts.write_chapter_timestamps = chapter_timestamps;

        let (take_dir, out_dir, job_id, cancel, active_workers, export_cv, initial_status) = {
            let mut st = lock(&self.studio().state);
            st.join_finished_exports();
            if st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take.as_str())
                && st.is_recording_or_paused()
            {
                return err("Stop the recording before exporting this take.");
            }
            let take_dir = match st.resolve_take_dir(&take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            };
            if let Err(e) = inspect_take(&take_dir) {
                return err(format!("Could not inspect take {take:?}: {e}"));
            }
            // Decision 7: Original is raw, Edited is the edits without Enhance, Enhanced is the
            // edits with the Enhance version. Enhanced is only offered when there is one.
            if enhanced && !edited {
                return err(
                    "Enhanced is the edited take with Enhance; it cannot be combined with \
                     Original. Export Original, or Enhanced with the edits.",
                );
            }
            if enhanced && !take_has_enhanced_version(&take_dir) {
                return err(
                    "This take has no Enhance version yet. Run Enhance on it first, or export \
                     Edited or Original.",
                );
            }
            match load_take_script(&take_dir) {
                Ok(Some(sidecar)) => {
                    opts.default_parts = sidecar.section_starts();
                    if what == ExportWhat::Lines {
                        opts.ranges = line_ranges(&sidecar);
                    }
                }
                Ok(None) => {}
                Err(msg) if what == ExportWhat::Lines => return err(msg),
                Err(_) => {}
            }
            if what == ExportWhat::Lines && opts.ranges.is_empty() {
                return err(
                    "This take has no recorded script lines. Record it with a script in the \
                     teleprompter, or export the mix or the chapters.",
                );
            }
            let canon_take_dir = match fs::canonicalize(&take_dir) {
                Ok(d) => d,
                Err(e) => {
                    return err(format!(
                        "Could not resolve take directory {}: {e}",
                        take_dir.display()
                    ));
                }
            };
            let default_export_dir = canon_take_dir.join("Export");
            let out_dir = match target_dir {
                Some(d) => {
                    if !d.is_absolute() {
                        return err("Target export folder must be an absolute path.");
                    }
                    let norm_out = match normalize_export_path(&d) {
                        Ok(p) => p,
                        Err(msg) => return err(msg),
                    };
                    let norm_default = match normalize_export_path(&take_dir.join("Export")) {
                        Ok(p) => p,
                        Err(msg) => return err(msg),
                    };
                    let is_default_export =
                        norm_default == default_export_dir && norm_out == norm_default;
                    if by == StudioCaller::Agent && !is_default_export {
                        let allowed = st.known_export_dirs.iter().any(|known| {
                            fs::canonicalize(known)
                                .ok()
                                .filter(|k| k.is_dir())
                                .is_some_and(|k| export_dir_within(&norm_out, &k))
                        });
                        if !allowed {
                            return err(
                                "The assistant can only export to the take's Export/ folder, or \
                                 to a folder the person chose in the app (or a folder inside it \
                                 that is not hidden)."
                                    .to_owned(),
                            );
                        }
                    }
                    norm_out
                }
                None => {
                    let norm_default = match normalize_export_path(&take_dir.join("Export")) {
                        Ok(p) => p,
                        Err(msg) => return err(msg),
                    };
                    if by == StudioCaller::Agent && norm_default != default_export_dir {
                        return err(
                            "The take's Export/ folder points outside the take directory."
                                .to_owned(),
                        );
                    }
                    norm_default
                }
            };

            if out_dir == default_export_dir
                && !out_dir.exists()
                && let Err(e) = fs::create_dir_all(&out_dir)
            {
                return err(format!(
                    "Could not create export folder {}: {e}",
                    out_dir.display()
                ));
            }
            if let Err(e) = check_dir_writable(&out_dir) {
                self.sentinel()
                    .set_export_facts(true, false, caps.aac(), Source::App);
                return err(e.to_string());
            }
            self.sentinel()
                .set_export_facts(true, true, caps.aac(), Source::App);
            if let Err(e) = self
                .sentinel()
                .check_studio_export(settings.format.needs_ffmpeg())
            {
                return err(e.to_string());
            }

            let files_planned: Vec<PathBuf> =
                match plan_take_export_paths(&take_dir, &out_dir, &opts) {
                    Ok(planned) => planned.into_iter().map(|p| p.path).collect(),
                    Err(e) => return err(e.to_string()),
                };

            // Only a folder the person chose in the app becomes one the assistant may use; a
            // folder typed into the CLI does not (F19).
            if by == StudioCaller::User
                && from_app
                && out_dir != default_export_dir
                && !st.known_export_dirs.iter().any(|k| k == &out_dir)
            {
                st.known_export_dirs.push(out_dir.clone());
                if let Some(path) = st.config.export_dirs_path.as_deref() {
                    let _ = save_export_dirs(path, &st.known_export_dirs);
                }
            }

            let job_id = format!("exp-{}", st.next_export_id);
            st.next_export_id += 1;
            let cancel = nv_export::CancelToken::new();
            let status = ExportJobStatus {
                job_id: job_id.clone(),
                take: take.clone(),
                preset: preset.clone(),
                format,
                what,
                target_dir: out_dir.clone(),
                edited,
                state: ExportJobState::Running,
                stage: Some(ExportStage::Preparing),
                fraction: 0.0,
                files_planned,
                files: Vec::new(),
                chapter_timestamps_file: None,
                error: None,
            };
            st.export_jobs.insert(
                job_id.clone(),
                ExportJob {
                    status: status.clone(),
                    cancel: cancel.clone(),
                    handle: None,
                    by,
                },
            );
            (
                take_dir,
                out_dir,
                job_id,
                cancel,
                Arc::clone(&st.active_export_workers),
                Arc::clone(&st.export_cv),
                status,
            )
        };

        let weak_svc = self.me();
        let job_id_thread = job_id.clone();
        active_workers.fetch_add(1, Ordering::SeqCst);
        let active_for_thread = Arc::clone(&active_workers);
        let cv_for_thread = Arc::clone(&export_cv);
        let spawn_res = std::thread::Builder::new()
            .name(format!("nv-export-{job_id}"))
            .spawn(move || {
                let _worker_guard = ExportWorkerGuard {
                    active: active_for_thread,
                    cv: cv_for_thread,
                };
                let weak_prog = weak_svc.clone();
                let jid_prog = job_id_thread.clone();
                let mut ctl = nv_export::Control::new(
                    cancel,
                    Some(Box::new(move |prog| {
                        let Some(svc) = weak_prog.upgrade() else {
                            return;
                        };
                        let stage = map_export_stage(prog.stage);
                        {
                            let mut st = lock(&svc.studio().state);
                            if let Some(job) = st.export_jobs.get_mut(&jid_prog) {
                                job.status.stage = Some(stage);
                                job.status.fraction = prog.fraction;
                            }
                        }
                        svc.broadcast(&Event::StudioExportProgress {
                            job_id: jid_prog.clone(),
                            stage,
                            fraction: prog.fraction,
                        });
                    })),
                );

                // "Original" is the raw recording: no edits and no Enhance (decision 7, F35).
                // "Edited" is the edits on the raw tracks; only "Enhanced" reads the Enhance
                // version of each track that has one.
                // Soundboard hits taken out of the mix, and a voice effect applied afterwards and
                // chosen, are part of Edited and Enhanced (a track with an Enhance version uses
                // that in Enhanced).
                let staged_export = if enhanced {
                    prepare_export_take_dir(&take_dir, &job_id_thread).map_err(|e| {
                        ExportError::InvalidInput(format!(
                            "Could not prepare selected track versions for export: {e}"
                        ))
                    })
                } else if edited {
                    prepare_hits_export_take_dir(&take_dir, &job_id_thread).map_err(|e| {
                        ExportError::InvalidInput(format!(
                            "Could not prepare the chosen versions for export: {e}"
                        ))
                    })
                } else {
                    Ok(None)
                };
                let result = match staged_export {
                    Ok(stage) => {
                        let source_dir = stage.as_ref().map_or(take_dir.as_path(), |s| s.dir());
                        export_take_to_dir(source_dir, &out_dir, &opts, &caps, &mut ctl).map(
                            |out| {
                                let files = out
                                    .items
                                    .into_iter()
                                    .map(|item| {
                                        let part_name = if item.part_name.is_empty() {
                                            None
                                        } else {
                                            Some(item.part_name)
                                        };
                                        to_export_file_outcome(part_name, item.outcome)
                                    })
                                    .collect::<Vec<_>>();
                                (files, out.chapter_timestamps_file)
                            },
                        )
                    }
                    Err(e) => Err(e),
                };

                if let Some(svc) = weak_svc.upgrade() {
                    let final_status = {
                        let mut st = lock(&svc.studio().state);
                        if let Some(job) = st.export_jobs.get_mut(&job_id_thread) {
                            match result {
                                Ok((files, chapter_timestamps_file)) => {
                                    job.status.state = ExportJobState::Done;
                                    job.status.stage = Some(ExportStage::Finishing);
                                    job.status.fraction = 1.0;
                                    job.status.files = files;
                                    job.status.chapter_timestamps_file = chapter_timestamps_file;
                                    job.status.error = None;
                                }
                                Err(ExportError::Cancelled) => {
                                    job.status.state = ExportJobState::Cancelled;
                                    job.status.stage = None;
                                }
                                Err(e) => {
                                    job.status.state = ExportJobState::Failed;
                                    job.status.stage = None;
                                    job.status.error = Some(e.to_string());
                                }
                            }
                            Some(job.status.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(status) = final_status {
                        svc.broadcast(&Event::StudioExportDone {
                            job: Box::new(status),
                        });
                    }
                }
            });

        match spawn_res {
            Ok(handle) => {
                let mut st = lock(&self.studio().state);
                if let Some(job) = st.export_jobs.get_mut(&job_id) {
                    job.handle = Some(handle);
                }
                Response::StudioExportJob {
                    job: initial_status,
                }
            }
            Err(e) => {
                active_workers.fetch_sub(1, Ordering::SeqCst);
                let mut st = lock(&self.studio().state);
                st.export_jobs.remove(&job_id);
                err(format!("Could not start export worker thread: {e}"))
            }
        }
    }

    fn studio_export_status(&self, job_id: &str) -> Response {
        let mut st = lock(&self.studio().state);
        st.join_finished_exports();
        match st.export_jobs.get(job_id) {
            Some(job) => Response::StudioExportJob {
                job: job.status.clone(),
            },
            None => err(format!("No export job with id {job_id:?} was found.")),
        }
    }

    /// Cancels an export. The assistant (`from_assistant`) may only cancel exports it started
    /// itself, never the person's (F18).
    fn studio_export_cancel(&self, job_id: &str, from_assistant: bool) -> Response {
        let (handle, cv, current) = {
            let mut st = lock(&self.studio().state);
            let cv = Arc::clone(&st.export_cv);
            let Some(job) = st.export_jobs.get_mut(job_id) else {
                return err(format!("No export job with id {job_id:?} was found."));
            };
            if from_assistant && job.by != StudioCaller::Agent {
                return err(
                    "Refused: the person started this export, so only they can cancel it in the \
                     app. Nothing was changed.",
                );
            }
            job.cancel.cancel();
            (job.handle.take(), cv, job.status.clone())
        };
        if let Some(h) = handle {
            let _ = h.join();
        } else if matches!(
            current.state,
            ExportJobState::Queued | ExportJobState::Running
        ) {
            let guard = lock(&cv.0);
            let _ = cv.1.wait_timeout(guard, EXPORT_CANCEL_WAIT);
        }
        let mut st = lock(&self.studio().state);
        st.join_finished_exports();
        match st.export_jobs.get(job_id) {
            Some(job) => Response::StudioExportJob {
                job: job.status.clone(),
            },
            None => err(format!("No export job with id {job_id:?} was found.")),
        }
    }

    // ----- Script, Teleprompter & Line Takes -----------------------------------------------------

    fn emit_engine_line_marker(&self, label: String) -> Result<StudioMarker, String> {
        {
            let mut st = lock(&self.studio().state);
            let Some(er) = st.engine_rec.as_mut() else {
                return Err("Audio engine recording is not active.".into());
            };
            er.pending_marker_by = Some(StudioCaller::User);
            er.pending_marker_kind = Some(StudioMarkerKind::User);
        }
        let seq = self.begin_engine_wait(EngineWaitKind::Marker);
        if let Err(msg) = self.send_engine_command(&EngineCommand::RecordMarker { label }) {
            self.clear_engine_wait(seq);
            return Err(msg);
        }
        match self.await_engine_wait(seq, ENGINE_COMMAND_TIMEOUT) {
            Ok(EngineWaitReply::Marker(marker)) => Ok(marker),
            Ok(EngineWaitReply::Error(msg)) | Err(msg) => Err(msg),
            Ok(_) => Err("Unexpected response from audio engine while adding line marker.".into()),
        }
    }

    fn studio_load_script(
        &self,
        text: Option<String>,
        path: Option<PathBuf>,
        one_line_per_row: bool,
        by: StudioCaller,
    ) -> Response {
        self.sentinel().set_script_facts(true, true, Source::App);
        if let Err(e) = self.sentinel().check_studio(StudioCapability::Script) {
            return err(e.to_string());
        }
        let (raw_text, canonical_path, format, title, source_name) = match (text, path) {
            (Some(_), Some(_)) => {
                return err("Provide either script text or a file path, not both.");
            }
            (None, None) => return err("Provide either script text or a file path."),
            (Some(t), None) => {
                if t.len() as u64 > MAX_SCRIPT_BYTES {
                    return err("Script text is too large (maximum 4 MiB).");
                }
                (t, None, ScriptFormat::PlainText, None, None)
            }
            (None, Some(p)) => {
                let canonical = match validate_script_path(&p, by) {
                    Ok(c) => c,
                    Err(msg) => return err(msg),
                };
                match fs::metadata(&canonical) {
                    Ok(m) if m.len() > MAX_SCRIPT_BYTES => {
                        return err("Script file is too large (maximum 4 MiB).");
                    }
                    Ok(_) => {}
                    Err(e) => {
                        return err(format!(
                            "Could not inspect script file {}: {e}",
                            canonical.display()
                        ));
                    }
                }
                let raw = match fs::read_to_string(&canonical) {
                    Ok(s) => s,
                    Err(e) => {
                        return err(format!(
                            "Could not read script file {}: {e}",
                            canonical.display()
                        ));
                    }
                };
                let format = ScriptFormat::from_path(&canonical);
                let source_name = canonical
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let stem_title = canonical
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (raw, Some(canonical), format, stem_title, source_name)
            }
        };

        if raw_text.trim().is_empty() {
            return err("Script text is empty.");
        }
        let options = ParseOptions {
            format,
            one_line_per_row,
            ..ParseOptions::default()
        };
        let mut sidecar = ScriptSidecar::from_text_with_title(raw_text, options, title);
        sidecar.source_name = source_name;
        if sidecar.script.is_empty() {
            return err("Script contains no spoken lines.");
        }

        let follow_on_cpu = self.follow_would_run_on_cpu();
        let (studio_script, prompter_state) = {
            let mut st = lock(&self.studio().state);
            st.prompter_follow_on_cpu = follow_on_cpu;
            if st.is_recording_or_paused() {
                return err("Stop the recording before loading a script.");
            }
            if !st.auto_pause_user_set {
                let mut cfg = st.transport.config();
                cfg.script_end = true;
                st.transport.set_config(cfg);
            }
            let cfg = PrompterConfig::default()
                .with_mode(st.prompter_mode)
                .with_fixed_wpm(st.prompter_wpm)
                .with_pause_at_end_of_script(st.transport.config().script_end);
            let prompter = Prompter::new(sidecar.script.clone(), cfg);
            st.script_sidecar = Some(sidecar);
            st.script_source_path = canonical_path;
            st.prompter = Some(prompter);
            st.prompter_missing_only = false;
            st.line_take_counters.clear();
            st.active_line_start = None;
            (
                st.studio_script_snapshot().expect("script just loaded"),
                st.prompter_state(),
            )
        };

        self.broadcast(&Event::StudioScriptLoaded {
            script: Box::new(studio_script.clone()),
        });
        self.broadcast(&Event::StudioPrompterChanged {
            state: Box::new(prompter_state.clone()),
        });
        Response::StudioScript {
            script: Some(studio_script),
            prompter: prompter_state,
        }
    }

    fn studio_get_script(&self) -> Response {
        let st = lock(&self.studio().state);
        Response::StudioScript {
            script: st.studio_script_snapshot(),
            prompter: st.prompter_state(),
        }
    }

    fn studio_prompter_status(&self) -> Response {
        let follow_on_cpu = self.follow_would_run_on_cpu();
        let mut st = lock(&self.studio().state);
        if st.prompter_mode == ScriptPrompterMode::FollowVoice {
            st.prompter_follow_on_cpu = follow_on_cpu;
        }
        Response::StudioPrompter {
            state: st.prompter_state(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn studio_prompter_set(
        &self,
        mode: Option<PrompterMode>,
        wpm: Option<u16>,
        line: Option<usize>,
        visible: Option<bool>,
        missing_only: Option<bool>,
        take: Option<String>,
        by: StudioCaller,
    ) -> Response {
        let follow_on_cpu = self.follow_would_run_on_cpu();
        let mut marker_to_broadcast: Option<(String, StudioMarker)> = None;
        let (changed, state) = {
            let mut st = lock(&self.studio().state);
            st.prompter_follow_on_cpu = follow_on_cpu;
            let t_state = st.active_transport_state();
            if t_state == TransportState::Recording
                && (mode.is_some() || line.is_some() || missing_only.is_some())
            {
                return err(
                    "Stop or pause the recording before changing teleprompter mode, missing-lines queue, or line position.",
                );
            }
            if (line.is_some() || missing_only.is_some()) && st.prompter.is_none() {
                return err("No script is loaded.");
            }
            if t_state == TransportState::Recording
                && st.prompter_mode == ScriptPrompterMode::FixedSpeed
                && !st.count_in_state().0
                && let Some(last) = st.prompter_last_tick.replace(Instant::now())
            {
                let dt_ms = last.elapsed().as_millis() as u64;
                if dt_ms > 0
                    && let Some(p) = st.prompter.as_mut()
                {
                    let _ = p.tick(dt_ms);
                }
            }
            let before = st.prompter_state();
            if let Some(m) = mode {
                let sm = from_ipc_prompter_mode(m);
                st.prompter_mode = sm;
                if let Some(p) = st.prompter.as_mut() {
                    p.set_mode(sm);
                }
            }
            if let Some(w) = wpm {
                let clamped = w.clamp(MIN_WPM, MAX_WPM);
                st.prompter_wpm = clamped;
                if let Some(p) = st.prompter.as_mut() {
                    p.set_fixed_wpm(clamped);
                }
            }
            if let Some(only_missing) = missing_only {
                let script_snapshot = match st.prompter.as_ref() {
                    Some(p) => p.script().clone(),
                    None => return err("No script is loaded."),
                };
                if only_missing {
                    let take_sidecar = if let Some(ref take_id) = take {
                        let dir = match st.resolve_take_dir(take_id) {
                            Ok(d) => d,
                            Err(msg) => return err(msg),
                        };
                        if !has_script_sidecar(&dir) {
                            return err(format!("Take {take_id:?} has no script sidecar."));
                        }
                        let journal = match Journal::read(&dir) {
                            Ok(j) => j,
                            Err(e) => return err(format!("Could not read take {take_id:?}: {e}")),
                        };
                        let frames = inspect_take(&dir).ok().map(|s| s.frames);
                        let sc = match ScriptSidecar::load_from_take_dir_with_journal(
                            &dir, &journal, frames,
                        ) {
                            Ok(s) => s,
                            Err(e) => return err(format!("Could not load script sidecar: {e}")),
                        };
                        Some(sc)
                    } else if let Some(dir) = st.active_take_dir().map(Path::to_path_buf)
                        && has_script_sidecar(&dir)
                        && st.script_sidecar.as_ref().is_none_or(|s| {
                            s.take_store.iter().next().is_none()
                                && st.active_transport_state() != TransportState::Paused
                        })
                    {
                        Journal::read(&dir).ok().and_then(|j| {
                            let frames = inspect_take(&dir).ok().map(|s| s.frames);
                            ScriptSidecar::load_from_take_dir_with_journal(&dir, &j, frames).ok()
                        })
                    } else {
                        None
                    };
                    let missing = if let Some(ref sc) = take_sidecar {
                        sc.take_store.missing_lines(&script_snapshot)
                    } else if let Some(ref sc) = st.script_sidecar {
                        sc.take_store.missing_lines(&script_snapshot)
                    } else {
                        nv_script::MissingLinesQueue::default()
                    };
                    let indices = missing.line_indices();
                    if indices.is_empty() {
                        return err("Every script line already has a usable take.");
                    }
                    if let Some(p) = st.prompter.as_mut() {
                        p.set_line_queue(indices, line.is_none());
                    }
                    st.prompter_missing_only = true;
                    if t_state == TransportState::Paused && line.is_none() {
                        st.paused_line_pending = true;
                    }
                } else {
                    let all: Vec<usize> = (0..script_snapshot.lines.len()).collect();
                    if let Some(p) = st.prompter.as_mut() {
                        p.set_line_queue(all, line.is_none());
                    }
                    st.prompter_missing_only = false;
                }
            }
            if let Some(idx) = line {
                let is_paused = t_state == TransportState::Paused;
                let pos = st.active_position();
                let now_iso = st.clock.now().to_iso();
                let is_engine = st.engine_rec.is_some();
                let take_dir = st.active_take_dir().map(Path::to_path_buf);
                let take_id = take_dir
                    .as_deref()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let (prev_line, jump_res, new_line) = {
                    let Some(p) = st.prompter.as_mut() else {
                        return err("No script is loaded.");
                    };
                    let prev = p.current_line().cloned();
                    let res = p.jump_to_line(idx);
                    let next = p.current_line().cloned();
                    (prev, res, next)
                };
                if let Err(e) = jump_res {
                    return err(format!("Could not jump to line {}: {e}", idx + 1));
                }
                if is_paused && let Some(nl) = new_line {
                    marker_to_broadcast = Self::record_line_jump(
                        &mut st,
                        prev_line.as_ref(),
                        &nl,
                        pos,
                        &now_iso,
                        is_engine,
                        take_dir.as_deref(),
                        &take_id,
                        by,
                        false,
                    )
                    .0;
                }
            }
            if let Some(v) = visible {
                st.prompter_visible = v;
            }
            let after = st.prompter_state();
            (before != after, after)
        };
        if let Some((take_id, marker)) = marker_to_broadcast {
            self.broadcast(&Event::StudioMarkerAdded {
                take: take_id,
                marker: Box::new(marker),
            });
        }
        self.sync_prompter_timer();
        if changed {
            self.broadcast(&Event::StudioPrompterChanged {
                state: Box::new(state.clone()),
            });
        }
        Response::StudioPrompter { state }
    }

    fn emit_resumed_line_start(
        st: &mut StudioState,
        new_line: &nv_script::ScriptLine,
        pos: u64,
        is_engine: bool,
        take_id: &str,
        by: StudioCaller,
    ) -> (Option<(String, StudioMarker)>, Option<String>) {
        let take_no = st.next_line_take_no(&new_line.id);
        st.active_line_start = Some((new_line.id.clone(), pos));
        st.paused_line_pending = false;
        let lm = LineMarker::for_script_line(pos, LineMarkerKind::LineStart, new_line, take_no);
        let raw = lm.to_record_marker();
        if is_engine {
            return (None, Some(raw.label));
        }
        let mut marker_added = None;
        if st.transport.add_marker(&raw.label).is_ok() {
            let idx = st.transport.journal().map_or(1, |j| j.markers.len());
            let frame = st
                .transport
                .journal()
                .and_then(|j| j.markers.last())
                .map_or(pos, |m| m.frame);
            marker_added = Some((
                take_id.to_owned(),
                StudioMarker {
                    id: format!("m{idx}"),
                    frame,
                    kind: StudioMarkerKind::User,
                    label: raw.label,
                    by: Some(by),
                },
            ));
        }
        (marker_added, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_line_jump(
        st: &mut StudioState,
        prev_line: Option<&nv_script::ScriptLine>,
        new_line: &nv_script::ScriptLine,
        pos: u64,
        now_iso: &str,
        is_engine: bool,
        take_dir: Option<&Path>,
        take_id: &str,
        by: StudioCaller,
        emit_now: bool,
    ) -> (Option<(String, StudioMarker)>, Option<String>) {
        let prev_active = st.active_line_start.take();
        if let Some((prev_id, from_frame)) = prev_active {
            if prev_id == new_line.id && pos == from_frame {
                st.active_line_start = Some((new_line.id.clone(), from_frame));
                return (None, None);
            }
            if pos > from_frame
                && let Some(sidecar) = st.script_sidecar.as_mut()
            {
                if let Some(line) = prev_line.filter(|l| l.id == prev_id) {
                    sidecar.take_store.record_take_for_line(
                        line,
                        from_frame,
                        pos,
                        Some(now_iso.to_owned()),
                    );
                } else {
                    sidecar.take_store.record_take(
                        prev_id,
                        from_frame,
                        pos,
                        Some(now_iso.to_owned()),
                    );
                }
            }
        }
        let out = if emit_now {
            Self::emit_resumed_line_start(st, new_line, pos, is_engine, take_id, by)
        } else {
            st.active_line_start = None;
            st.paused_line_pending = true;
            (None, None)
        };
        if let Some(dir) = take_dir
            && let Some(sidecar) = st.script_sidecar.as_ref()
        {
            let saved = sidecar.save_takes_to_take_dir(dir);
            note_line_takes_saved(&mut st.notes, saved);
        }
        out
    }

    fn studio_next_line(&self, by: StudioCaller) -> Response {
        let action = {
            let mut st = lock(&self.studio().state);
            if st.prompter.is_none() {
                return err("No script is loaded.");
            }
            let (prev_line, events, next_line_opt) = {
                let p = st.prompter.as_mut().expect("checked");
                let prev = p.current_line().cloned();
                let evs = p.next_line();
                let next = p.current_line().cloned();
                (prev, evs, next)
            };
            st.prompter_last_tick = Some(Instant::now());
            Self::process_prompter_events(
                &mut st,
                prev_line.as_ref(),
                next_line_opt.as_ref(),
                &events,
                by,
            )
        };
        let state = self.finish_prompter_transition(action, true);
        Response::StudioPrompter { state }
    }

    fn studio_prev_line(&self, by: StudioCaller) -> Response {
        let (marker_to_broadcast, engine_marker_label, state) = {
            let mut st = lock(&self.studio().state);
            if st.prompter.is_none() {
                return err("No script is loaded.");
            }
            let is_rec = st.is_recording_or_paused();
            let emit_now = st.active_transport_state() == TransportState::Recording;
            let is_engine = st.engine_rec.is_some();
            let pos = st.active_position();
            let now_iso = st.clock.now().to_iso();
            let take_dir = st.active_take_dir().map(Path::to_path_buf);
            let take_id = take_dir
                .as_deref()
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();

            let (prev_line, moved_to, new_line) = {
                let p = st.prompter.as_mut().expect("checked");
                let prev = p.current_line().cloned();
                let moved = p.prev_line();
                let next = p.current_line().cloned();
                (prev, moved, next)
            };
            st.prompter_last_tick = Some(Instant::now());

            let (marker_to_broadcast, engine_marker_label) = if is_rec
                && let Some(_to_id) = moved_to
                && let Some(nl) = new_line.as_ref()
                && prev_line.as_ref().map(|l| &l.id) != Some(&nl.id)
            {
                Self::record_line_jump(
                    &mut st,
                    prev_line.as_ref(),
                    nl,
                    pos,
                    &now_iso,
                    is_engine,
                    take_dir.as_deref(),
                    &take_id,
                    by,
                    emit_now,
                )
            } else {
                (None, None)
            };
            (
                marker_to_broadcast,
                engine_marker_label,
                st.prompter_state(),
            )
        };
        if let Some(label) = engine_marker_label {
            let _ = self.emit_engine_line_marker(label);
        }
        if let Some((take_id, marker)) = marker_to_broadcast {
            self.broadcast(&Event::StudioMarkerAdded {
                take: take_id,
                marker: Box::new(marker),
            });
        }
        self.sync_prompter_timer();
        self.broadcast(&Event::StudioPrompterChanged {
            state: Box::new(state.clone()),
        });
        Response::StudioPrompter { state }
    }

    fn process_prompter_events(
        st: &mut StudioState,
        prev_line: Option<&nv_script::ScriptLine>,
        next_line_opt: Option<&nv_script::ScriptLine>,
        events: &[PrompterEvent],
        by: StudioCaller,
    ) -> PrompterTransitionAction {
        let is_rec = st.is_recording_or_paused();
        let was_recording = st.active_transport_state() == TransportState::Recording;
        let is_engine = st.engine_rec.is_some();
        let pos = st.active_position();
        let now_iso = st.clock.now().to_iso();
        let take_dir = st.active_take_dir().map(Path::to_path_buf);
        let take_id = take_dir
            .as_deref()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let end_auto_pause = events.iter().any(|e| {
            matches!(
                e,
                PrompterEvent::EndOfScript {
                    should_auto_pause: true
                }
            )
        });
        let line_advanced_to = events.iter().find_map(|e| match e {
            PrompterEvent::LineAdvanced { to, .. } => Some(to.clone()),
            _ => None,
        });
        let end_of_script = events
            .iter()
            .any(|e| matches!(e, PrompterEvent::EndOfScript { .. }));

        let mut marker_added = None;
        let mut engine_marker_label = None;

        if is_rec {
            if !is_engine {
                if (line_advanced_to.is_some() || end_of_script)
                    && let Some((prev_id, from_frame)) = st.active_line_start.take()
                    && let Some(sidecar) = st.script_sidecar.as_mut()
                {
                    if let Some(line) = prev_line.filter(|l| l.id == prev_id) {
                        sidecar.take_store.record_take_for_line(
                            line,
                            from_frame,
                            pos,
                            Some(now_iso.clone()),
                        );
                    } else {
                        sidecar.take_store.record_take(
                            prev_id,
                            from_frame,
                            pos,
                            Some(now_iso.clone()),
                        );
                    }
                }
                if let Some(to_id) = line_advanced_to
                    && let Some(next_line) = next_line_opt.filter(|l| l.id == to_id)
                {
                    let take_no = st.next_line_take_no(&to_id);
                    st.active_line_start = Some((to_id.clone(), pos));
                    let lm = LineMarker::for_script_line(
                        pos,
                        LineMarkerKind::LineStart,
                        next_line,
                        take_no,
                    );
                    let raw = lm.to_record_marker();
                    if st.transport.add_marker(&raw.label).is_ok() {
                        let idx = st.transport.journal().map_or(1, |j| j.markers.len());
                        let frame = st
                            .transport
                            .journal()
                            .and_then(|j| j.markers.last())
                            .map_or(pos, |m| m.frame);
                        marker_added = Some((
                            take_id,
                            StudioMarker {
                                id: format!("m{idx}"),
                                frame,
                                kind: StudioMarkerKind::User,
                                label: raw.label,
                                by: Some(by),
                            },
                        ));
                    }
                } else if end_of_script {
                    st.active_line_start = None;
                }
                if (marker_added.is_some() || end_of_script)
                    && let Some(dir) = take_dir.as_deref()
                    && let Some(sidecar) = st.script_sidecar.as_ref()
                {
                    let saved = sidecar.save_takes_to_take_dir(dir);
                    note_line_takes_saved(&mut st.notes, saved);
                }
            } else if let Some(to_id) = line_advanced_to
                && let Some(next_line) = next_line_opt.filter(|l| l.id == to_id)
            {
                let take_no = st.next_line_take_no(&to_id);
                let lm =
                    LineMarker::for_script_line(pos, LineMarkerKind::LineStart, next_line, take_no);
                engine_marker_label = Some((lm.to_record_marker().label, to_id, pos));
            } else if end_of_script
                && let Some((prev_id, from_frame)) = st.active_line_start.take()
                && let Some(sidecar) = st.script_sidecar.as_mut()
            {
                if let Some(line) = prev_line.filter(|l| l.id == prev_id) {
                    sidecar
                        .take_store
                        .record_take_for_line(line, from_frame, pos, Some(now_iso));
                } else {
                    sidecar
                        .take_store
                        .record_take(prev_id, from_frame, pos, Some(now_iso));
                }
                if let Some(dir) = take_dir.as_deref() {
                    let saved = sidecar.save_takes_to_take_dir(dir);
                    note_line_takes_saved(&mut st.notes, saved);
                }
            }
        }

        PrompterTransitionAction {
            state: st.prompter_state(),
            marker_added,
            engine_marker_label,
            should_auto_pause: end_auto_pause && was_recording,
        }
    }

    fn finish_prompter_transition(
        &self,
        action: PrompterTransitionAction,
        broadcast_prompter: bool,
    ) -> PrompterState {
        let mut final_state = action.state;
        if let Some((take_id, marker)) = action.marker_added {
            self.broadcast(&Event::StudioMarkerAdded {
                take: take_id,
                marker: Box::new(marker),
            });
        }
        if let Some((label, to_id, fallback_pos)) = action.engine_marker_label {
            match self.emit_engine_line_marker(label) {
                Ok(marker) => {
                    let mut st = lock(&self.studio().state);
                    let now_iso = st.clock.now().to_iso();
                    let take_dir = st.active_take_dir().map(Path::to_path_buf);
                    let take_id = take_dir
                        .as_deref()
                        .and_then(|d| d.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Some((prev_id, from_frame)) = st.active_line_start.take()
                        && let Some(sidecar) = st.script_sidecar.as_mut()
                    {
                        if let Some(line) = sidecar.script.line_by_id(&prev_id).cloned() {
                            sidecar.take_store.record_take_for_line(
                                &line,
                                from_frame,
                                marker.frame,
                                Some(now_iso),
                            );
                        } else {
                            sidecar.take_store.record_take(
                                prev_id,
                                from_frame,
                                marker.frame,
                                Some(now_iso),
                            );
                        }
                        if let Some(dir) = take_dir.as_deref() {
                            let saved = sidecar.save_takes_to_take_dir(dir);
                            note_line_takes_saved(&mut st.notes, saved);
                        }
                    }
                    st.active_line_start = Some((to_id, marker.frame));
                    final_state = st.prompter_state();
                    drop(st);
                    self.broadcast(&Event::StudioMarkerAdded {
                        take: take_id,
                        marker: Box::new(marker),
                    });
                }
                Err(_) => {
                    let mut st = lock(&self.studio().state);
                    st.active_line_start = Some((to_id, fallback_pos));
                    final_state = st.prompter_state();
                }
            }
        }
        self.sync_prompter_timer();
        if broadcast_prompter {
            self.broadcast(&Event::StudioPrompterChanged {
                state: Box::new(final_state.clone()),
            });
        }
        if action.should_auto_pause {
            let _ = self.studio_on_script_end();
        }
        final_state
    }

    pub(crate) fn on_follow_audio(&self, samples_i16: &[i16]) {
        if samples_i16.is_empty() {
            return;
        }
        let mut st = lock(&self.studio().state);
        if !st.follow_session_active {
            return;
        }
        push_i16_ring(&mut st.follow_pcm_ring, samples_i16);
    }

    pub(crate) fn on_follow_words(
        &self,
        _job: u64,
        _seq: u64,
        start_s: f64,
        end_s: f64,
        words: Vec<FollowWord>,
    ) {
        let win = RecognizedWindow {
            start_s,
            end_s,
            words: words
                .into_iter()
                .map(|w| RecognizedWord {
                    text: w.text,
                    start_s: w.start_s,
                    end_s: w.end_s,
                    p: 1.0,
                })
                .collect(),
        };
        let transition = {
            let mut st = lock(&self.studio().state);
            let active_rec =
                st.active_transport_state() == TransportState::Recording && !st.count_in_state().0;
            if st.prompter.is_none()
                || !st.follow_session_active
                || !active_rec
                || st.prompter_mode != ScriptPrompterMode::FollowVoice
            {
                return;
            }
            let before = st.prompter_state();
            let (prev_line, events, next_line_opt) = {
                let p = st.prompter.as_mut().expect("checked");
                let prev = p.current_line().cloned();
                let evs = p.feed_words(&win);
                let next = p.current_line().cloned();
                (prev, evs, next)
            };
            let after = st.prompter_state();
            let has_line_ev = events.iter().any(|e| {
                matches!(
                    e,
                    PrompterEvent::LineAdvanced { .. }
                        | PrompterEvent::EndOfScript { .. }
                        | PrompterEvent::PausedAtMarker { .. }
                )
            });
            let urgent = has_line_ev
                || before.line_index != after.line_index
                || before.follow_state != after.follow_state
                || before.waiting_for_manual_pause != after.waiting_for_manual_pause
                || before.voice_active != after.voice_active
                || before.current_take_no != after.current_take_no;
            let should_broadcast =
                allow_prompter_broadcast(&mut st, urgent, before != after, Instant::now());
            if !should_broadcast && !has_line_ev {
                return;
            }
            let action = if has_line_ev {
                Self::process_prompter_events(
                    &mut st,
                    prev_line.as_ref(),
                    next_line_opt.as_ref(),
                    &events,
                    StudioCaller::User,
                )
            } else {
                PrompterTransitionAction {
                    state: after,
                    marker_added: None,
                    engine_marker_label: None,
                    should_auto_pause: false,
                }
            };
            (action, should_broadcast)
        };
        let (action, should_broadcast) = transition;
        let _ = self.finish_prompter_transition(action, should_broadcast);
    }

    pub(crate) fn on_studio_meter_vad(&self, level_db: f32, dt_ms: u64) {
        let mut follow_win_to_send: Option<FollowWindow> = None;
        let transition = {
            let mut st = lock(&self.studio().state);
            if st.prompter.is_none() || st.active_transport_state() == TransportState::Paused {
                return;
            }
            let sample = SpeechEnvelopeSample::from_level_db(level_db, None);
            let active_rec =
                st.active_transport_state() == TransportState::Recording && !st.count_in_state().0;
            let follow_rec = active_rec && st.prompter_mode == ScriptPrompterMode::FollowVoice;
            let before = st.prompter_state();
            let follow_active = st.follow_session_active;
            let (prev_line, events, next_line_opt, clock_ms, voice_on, waiting_pause, prompt) = {
                let p = st.prompter.as_mut().expect("checked");
                let prev = p.current_line().cloned();
                let evs = if follow_rec {
                    p.step(sample, dt_ms)
                } else {
                    p.feed_vad(sample, dt_ms)
                };
                let next = p.current_line().cloned();
                let clock_ms = p.clock_ms();
                let voice_on = p.is_voice_active();
                let waiting_pause = matches!(
                    p.snapshot().wait_state,
                    PrompterWaitState::ManualPauseMarker { .. } | PrompterWaitState::EndOfScript
                );
                let prompt = if follow_rec && follow_active && voice_on && !waiting_pause {
                    let text = p.initial_prompt();
                    (!text.is_empty()).then_some(text)
                } else {
                    None
                };
                (prev, evs, next, clock_ms, voice_on, waiting_pause, prompt)
            };
            if follow_rec
                && st.follow_session_active
                && voice_on
                && !waiting_pause
                && !st.follow_pcm_ring.is_empty()
                && st
                    .follow_last_window_clock_ms
                    .is_none_or(|prev| clock_ms.saturating_sub(prev) >= FOLLOW_SAMPLE_INTERVAL_MS)
            {
                st.follow_last_window_clock_ms = Some(clock_ms);
                st.follow_window_seq = st.follow_window_seq.saturating_add(1);
                let seq = st.follow_window_seq;
                let samples_i16: Vec<i16> = st.follow_pcm_ring.iter().copied().collect();
                let end_s = clock_ms as f64 / 1000.0;
                let start_s = (end_s - samples_i16.len() as f64 / 16_000.0).max(0.0);
                follow_win_to_send = Some(FollowWindow {
                    job: 0,
                    seq,
                    start_s,
                    end_s,
                    initial_prompt: prompt,
                    samples_i16,
                });
            }
            let after = st.prompter_state();
            let has_line_ev = events.iter().any(|e| {
                matches!(
                    e,
                    PrompterEvent::LineAdvanced { .. }
                        | PrompterEvent::EndOfScript { .. }
                        | PrompterEvent::PausedAtMarker { .. }
                )
            });
            let urgent = if follow_rec {
                has_line_ev
                    || before.line_index != after.line_index
                    || before.waiting_for_manual_pause != after.waiting_for_manual_pause
                    || before.voice_active != after.voice_active
                    || before.follow_state != after.follow_state
                    || before.current_take_no != after.current_take_no
            } else {
                before.voice_active != after.voice_active
            };
            let changed = allow_prompter_broadcast(
                &mut st,
                urgent,
                follow_rec && before != after,
                Instant::now(),
            );
            if !changed && !has_line_ev {
                None
            } else {
                let action = if follow_rec && has_line_ev {
                    Self::process_prompter_events(
                        &mut st,
                        prev_line.as_ref(),
                        next_line_opt.as_ref(),
                        &events,
                        StudioCaller::User,
                    )
                } else {
                    PrompterTransitionAction {
                        state: after,
                        marker_added: None,
                        engine_marker_label: None,
                        should_auto_pause: false,
                    }
                };
                Some((action, changed))
            }
        };
        if let Some(win) = follow_win_to_send {
            self.push_follow_window(win);
        }
        if let Some((action, changed)) = transition {
            let _ = self.finish_prompter_transition(action, changed);
        }
    }

    fn studio_retake_line(&self, by: StudioCaller) -> Response {
        enum RetakeExec {
            InProcess {
                state: PrompterState,
                take_id: String,
                marker: StudioMarker,
            },
            Engine {
                label: String,
                line: nv_script::ScriptLine,
            },
        }

        let exec = {
            let mut st = lock(&self.studio().state);
            if st.prompter.is_none() {
                return err("No script is loaded.");
            }
            if !st.is_recording_or_paused() {
                return err("Cannot retake line: no recording is active or paused.");
            }
            let is_engine = st.engine_rec.is_some();
            let pos = st.active_position();
            let now_iso = st.clock.now().to_iso();
            let take_dir = st.active_take_dir().map(Path::to_path_buf);
            let take_id = take_dir
                .as_deref()
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();

            let line = {
                let p = st.prompter.as_mut().expect("checked");
                p.restart_current_line();
                p.current_line().cloned()
            };
            let Some(line) = line else {
                return err("No active script line to retake.");
            };

            let next_take_no = st.next_line_take_no(&line.id);
            let lm =
                LineMarker::for_script_line(pos, LineMarkerKind::RetakeLine, &line, next_take_no);
            let raw = lm.to_record_marker();

            if !is_engine {
                if let Some((prev_id, from_frame)) = st.active_line_start.take()
                    && let Some(sidecar) = st.script_sidecar.as_mut()
                {
                    if prev_id == line.id {
                        sidecar.take_store.record_take_for_line(
                            &line,
                            from_frame,
                            pos,
                            Some(now_iso),
                        );
                    } else {
                        sidecar
                            .take_store
                            .record_take(prev_id, from_frame, pos, Some(now_iso));
                    }
                }
                if let Err(e) = st.transport.add_marker(&raw.label) {
                    return err(e.to_string());
                }
                let idx = st.transport.journal().map_or(1, |j| j.markers.len());
                let frame = st
                    .transport
                    .journal()
                    .and_then(|j| j.markers.last())
                    .map_or(pos, |m| m.frame);
                st.active_line_start = Some((line.id.clone(), frame));
                if let Some(dir) = take_dir.as_deref()
                    && let Some(sidecar) = st.script_sidecar.as_ref()
                {
                    let saved = sidecar.save_takes_to_take_dir(dir);
                    note_line_takes_saved(&mut st.notes, saved);
                }
                RetakeExec::InProcess {
                    state: st.prompter_state(),
                    take_id,
                    marker: StudioMarker {
                        id: format!("m{idx}"),
                        frame,
                        kind: StudioMarkerKind::User,
                        label: raw.label,
                        by: Some(by),
                    },
                }
            } else {
                RetakeExec::Engine {
                    label: raw.label,
                    line,
                }
            }
        };

        let (state, take_id, marker) = match exec {
            RetakeExec::InProcess {
                state,
                take_id,
                marker,
            } => (state, take_id, marker),
            RetakeExec::Engine { label, line } => {
                let marker = match self.emit_engine_line_marker(label) {
                    Ok(m) => m,
                    Err(msg) => return err(msg),
                };
                let mut st = lock(&self.studio().state);
                let now_iso = st.clock.now().to_iso();
                let take_dir = st.active_take_dir().map(Path::to_path_buf);
                let take_id = take_dir
                    .as_deref()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Some((prev_id, from_frame)) = st.active_line_start.take()
                    && let Some(sidecar) = st.script_sidecar.as_mut()
                {
                    if prev_id == line.id {
                        sidecar.take_store.record_take_for_line(
                            &line,
                            from_frame,
                            marker.frame,
                            Some(now_iso),
                        );
                    } else {
                        sidecar.take_store.record_take(
                            prev_id,
                            from_frame,
                            marker.frame,
                            Some(now_iso),
                        );
                    }
                    if let Some(dir) = take_dir.as_deref() {
                        let saved = sidecar.save_takes_to_take_dir(dir);
                        note_line_takes_saved(&mut st.notes, saved);
                    }
                }
                st.active_line_start = Some((line.id, marker.frame));
                (st.prompter_state(), take_id, marker)
            }
        };

        self.broadcast(&Event::StudioMarkerAdded {
            take: take_id,
            marker: Box::new(marker),
        });
        self.broadcast(&Event::StudioPrompterChanged {
            state: Box::new(state.clone()),
        });
        Response::StudioPrompter { state }
    }

    fn studio_list_line_takes(&self, take: &str) -> Response {
        let dir = {
            let st = lock(&self.studio().state);
            match st.resolve_take_dir(take) {
                Ok(d) => d,
                Err(msg) => return err(msg),
            }
        };
        match load_line_takes_groups(&dir) {
            Ok(lines) => Response::StudioLineTakes {
                take: take.to_owned(),
                lines,
            },
            Err(msg) => err(msg),
        }
    }

    fn studio_select_line_take(
        &self,
        take: &str,
        line: &str,
        take_no: u32,
        by: StudioCaller,
        expect_version: Option<u64>,
    ) -> Response {
        let (dir, rate, total_frames) = match self.editable_take(take) {
            Ok(v) => v,
            Err(msg) => return err(msg),
        };
        if !has_script_sidecar(&dir) {
            return err(format!("Take {take:?} has no script sidecar."));
        }
        let journal = match Journal::read(&dir) {
            Ok(j) => j,
            Err(e) => return err(format!("Could not read take {take:?}: {e}")),
        };
        let mut sidecar = match ScriptSidecar::load_from_take_dir_with_journal(
            &dir,
            &journal,
            Some(total_frames),
        ) {
            Ok(s) => s,
            Err(e) => return err(format!("Could not load script sidecar: {e}")),
        };
        let mut edits = match EditList::open(&dir, rate) {
            Ok(e) => e,
            Err(e) => return err(format!("Could not open edit list: {e}")),
        };
        if let Some(expected) = expect_version
            && edits.version() != expected
        {
            return edit_error_response(nv_record::Error::VersionMismatch {
                expected,
                actual: edits.version(),
            });
        }

        let line_id = LineId::new(line);
        let line_number = sidecar.script.line_by_id(&line_id).map(|l| l.number());
        let plan = match sidecar.take_store.select_take_and_plan(
            &line_id,
            take_no,
            line_number,
            Some(edits.state()),
        ) {
            Ok(p) => p,
            Err(e) => return err(e.to_string()),
        };

        if plan.ops.is_empty() {
            if let Err(e) = sidecar.save_takes_to_take_dir(&dir) {
                return err(format!("Could not save script sidecar: {e}"));
            }
            let edited_frames = edits.edited_len(total_frames);
            let step = edits.history().last().map_or(0, |s| s.id);
            return Response::StudioEditApplied {
                take: take.to_owned(),
                applied: StudioEditApplied {
                    version: edits.version(),
                    step,
                    by,
                    label: plan.label,
                    edited_frames,
                },
            };
        }

        let now = lock(&self.studio().state).clock.now();
        let applied = match edits.apply_with_tool(
            to_record_caller(by),
            &plan.label,
            Some("select-line-take"),
            &plan.ops,
            expect_version,
            now,
        ) {
            Ok(a) => a,
            Err(e) => return edit_error_response(e),
        };
        if let Err(e) = sidecar.save_takes_to_take_dir(&dir) {
            return err(format!("Could not save script sidecar: {e}"));
        }
        self.finish_edit_response(take, &dir, &edits, total_frames, applied)
    }

    // ----- Offline Clean-up & Analysis -----------------------------------------------------------

    fn run_clean_job_with_cancel(
        &self,
        job: CleanJob,
        cancel: &CleanCancelToken,
        on_progress: Option<nv_clean::CleanProgressFn>,
    ) -> Result<CleanJobOutcome, AnalysisFail> {
        if cancel.is_cancelled() {
            return Err(AnalysisFail::Cancelled);
        }
        let handle = spawn_clean_job_with_interval(
            job,
            cancel.clone(),
            on_progress,
            ANALYSIS_PROGRESS_INTERVAL,
        )
        .map_err(|e| AnalysisFail::Error(e.to_string()))?;
        match handle.join() {
            Ok(outcome) => Ok(outcome),
            Err(nv_clean::CleanError::Cancelled) => Err(AnalysisFail::Cancelled),
            Err(e) => Err(AnalysisFail::Error(e.to_string())),
        }
    }

    fn prepare_studio_analysis(
        &self,
        take: &str,
        kind: &StudioAnalysisKind,
        expect_version: Option<u64>,
    ) -> Result<PreparedAnalysis, Box<Response>> {
        let is_mutating = matches!(
            kind,
            StudioAnalysisKind::TightenPauses { preview: false, .. }
                | StudioAnalysisKind::ReduceBreaths { preview: false, .. }
                | StudioAnalysisKind::FixPops { preview: false, .. }
                | StudioAnalysisKind::RoomTone { .. }
                | StudioAnalysisKind::CleanLineGaps { preview: false, .. }
        );
        let dir = if is_mutating {
            let st = lock(&self.studio().state);
            let is_active = st
                .active_take_dir()
                .and_then(|d| d.file_name())
                .and_then(|n| n.to_str())
                == Some(take);
            if is_active && st.is_recording_or_paused() {
                return Err(Box::new(err(
                    "Stop the recording before editing this take.",
                )));
            }
            st.resolve_take_dir(take).map_err(|m| Box::new(err(m)))?
        } else {
            let st = lock(&self.studio().state);
            st.resolve_take_dir(take).map_err(|m| Box::new(err(m)))?
        };

        let summary = inspect_take(&dir)
            .map_err(|e| Box::new(err(format!("Could not read take {take:?}: {e}"))))?;
        if summary.frames == 0 {
            return Err(Box::new(err(format!(
                "Take {take:?} contains no audio frames."
            ))));
        }
        self.sentinel().set_clean_facts(true, true, Source::App);
        if let Err(e) = self.sentinel().check_studio(StudioCapability::Clean) {
            return Err(Box::new(err(e.to_string())));
        }
        let (track_name, wav_path) = pick_primary_track(&summary).map_err(|m| Box::new(err(m)))?;

        let check_edits_version = is_mutating
            && !matches!(
                kind,
                StudioAnalysisKind::RoomTone {
                    capture_only: true,
                    ..
                }
            );
        if check_edits_version && let Some(expected) = expect_version {
            match EditList::open(&dir, summary.rate) {
                Ok(edits) if edits.version() != expected => {
                    return Err(Box::new(edit_error_response(
                        nv_record::Error::VersionMismatch {
                            expected,
                            actual: edits.version(),
                        },
                    )));
                }
                Ok(_) => {}
                Err(e) => return Err(Box::new(err(format!("Could not open edit list: {e}")))),
            }
        }

        // Fast validation of cheap scalar parameters before spawning background workers.
        match kind {
            StudioAnalysisKind::Silences {
                min_s,
                threshold_db,
            } => {
                if let Some(m) = min_s
                    && (!m.is_finite() || *m <= 0.0)
                {
                    return Err(Box::new(err("min_s must be a positive finite number.")));
                }
                if let Some(t) = threshold_db
                    && !t.is_finite()
                {
                    return Err(Box::new(err("threshold_db must be a finite number.")));
                }
            }
            StudioAnalysisKind::Breaths { from, to }
            | StudioAnalysisKind::Pops { from, to }
            | StudioAnalysisKind::Clicks { from, to } => {
                resolve_frame_range(*from, *to, summary.frames).map_err(|m| Box::new(err(m)))?;
            }
            StudioAnalysisKind::RoomTone {
                capture_from: Some(from),
                ..
            } if *from >= summary.frames => {
                return Err(Box::new(err(format!(
                    "capture_from frame {from} is past end of take ({} frames).",
                    summary.frames
                ))));
            }
            StudioAnalysisKind::CleanLineGaps { pause_ms, .. } => {
                line_gaps::check_pause(*pause_ms).map_err(|m| Box::new(err(m)))?;
            }
            StudioAnalysisKind::CheckTarget { target, .. } => {
                let norm = target.trim().to_ascii_lowercase().replace('_', "-");
                if PlatformTarget::from_id(&norm).is_none() {
                    return Err(Box::new(err(format!(
                        "Unknown loudness target {target:?}. Valid targets: youtube-voice, youtube, podcast, acx, ebu-r128."
                    ))));
                }
            }
            StudioAnalysisKind::MatchVoice { reference_take } => {
                let ref_dir = {
                    let st = lock(&self.studio().state);
                    st.resolve_take_dir(reference_take)
                        .map_err(|m| Box::new(err(m)))?
                };
                let ref_summary = inspect_take(&ref_dir).map_err(|e| {
                    Box::new(err(format!(
                        "Could not read reference take {reference_take:?}: {e}"
                    )))
                })?;
                if ref_summary.frames == 0 {
                    return Err(Box::new(err(format!(
                        "Reference take {reference_take:?} contains no audio frames."
                    ))));
                }
                pick_primary_track(&ref_summary).map_err(|m| Box::new(err(m)))?;
            }
            _ => {}
        }

        Ok(PreparedAnalysis {
            dir,
            summary,
            track_name,
            wav_path,
        })
    }

    fn studio_analyse(
        &self,
        take: &str,
        kind: StudioAnalysisKind,
        by: StudioCaller,
        expect_version: Option<u64>,
    ) -> Response {
        let prep = match self.prepare_studio_analysis(take, &kind, expect_version) {
            Ok(p) => p,
            Err(r) => return *r,
        };
        let cancel = CleanCancelToken::new();
        let sync_id = {
            let mut st = lock(&self.studio().state);
            let id = st.next_clean_job_id;
            st.next_clean_job_id += 1;
            st.active_clean_cancels.insert(id, cancel.clone());
            id
        };
        let res =
            self.execute_studio_analysis(take, &prep, kind, by, expect_version, &cancel, None);
        lock(&self.studio().state)
            .active_clean_cancels
            .remove(&sync_id);
        match res {
            Ok(result) => Response::StudioAnalysis { result },
            Err(AnalysisFail::Cancelled) => err("Analysis was cancelled."),
            Err(AnalysisFail::Error(msg)) => err(msg),
            Err(AnalysisFail::Response(r)) => *r,
        }
    }

    fn studio_analyse_start(
        &self,
        take: &str,
        kind: StudioAnalysisKind,
        by: StudioCaller,
    ) -> Response {
        let prep = match self.prepare_studio_analysis(take, &kind, None) {
            Ok(p) => p,
            Err(r) => return *r,
        };

        let (job_id, cancel, active_workers, analysis_cv) = {
            let mut st = lock(&self.studio().state);
            st.join_finished_analyses();
            let id_num = st.next_clean_job_id;
            st.next_clean_job_id += 1;
            let job_id = format!("clean-{id_num}");
            let cancel = CleanCancelToken::new();
            st.analysis_jobs.insert(
                job_id.clone(),
                AnalysisJob {
                    job_id: job_id.clone(),
                    take: take.to_owned(),
                    fraction: 0.0,
                    finished: false,
                    cancel: cancel.clone(),
                    handle: None,
                    outcome: None,
                    by,
                },
            );
            (
                job_id,
                cancel,
                Arc::clone(&st.active_analysis_workers),
                Arc::clone(&st.analysis_cv),
            )
        };

        let weak_svc = self.me();
        let take_owned = take.to_owned();
        let job_id_thread = job_id.clone();
        active_workers.fetch_add(1, Ordering::SeqCst);
        let active_for_thread = Arc::clone(&active_workers);
        let cv_for_thread = Arc::clone(&analysis_cv);

        let spawn_res = std::thread::Builder::new()
            .name(format!("nv-analysis-{job_id}"))
            .spawn(move || {
                let _guard = AnalysisWorkerGuard {
                    active: active_for_thread,
                    cv: cv_for_thread,
                };
                let progress_sink = Arc::new(AnalysisProgressSink {
                    weak_svc: weak_svc.clone(),
                    job_id: job_id_thread.clone(),
                    cancel: cancel.clone(),
                    state: Mutex::new(AnalysisProgressThrottle {
                        last_emit: None,
                        last_fraction: 0.0,
                    }),
                });
                let res = match weak_svc.upgrade() {
                    Some(svc) => svc.execute_studio_analysis(
                        &take_owned,
                        &prep,
                        kind,
                        by,
                        None,
                        &cancel,
                        Some(&progress_sink),
                    ),
                    None => Err(AnalysisFail::Cancelled),
                };

                if let Some(svc) = weak_svc.upgrade() {
                    {
                        let outcome = match &res {
                            Ok(result) => AnalysisOutcome::Done(Box::new(result.clone())),
                            Err(AnalysisFail::Cancelled) => AnalysisOutcome::Cancelled,
                            Err(AnalysisFail::Error(msg)) => AnalysisOutcome::Failed(msg.clone()),
                            Err(AnalysisFail::Response(resp)) => match &**resp {
                                Response::Error { message } => {
                                    AnalysisOutcome::Failed(message.clone())
                                }
                                _ => AnalysisOutcome::Failed("Analysis failed.".into()),
                            },
                        };
                        let mut st = lock(&svc.studio().state);
                        if let Some(job) = st.analysis_jobs.get_mut(&job_id_thread) {
                            job.finished = true;
                            if res.is_ok() {
                                job.fraction = 1.0;
                            }
                            job.outcome = Some(outcome);
                        }
                    }
                    let done_event = match res {
                        Ok(result) => Event::StudioAnalysisDone {
                            job_id: job_id_thread,
                            take: take_owned,
                            result: Some(Box::new(result)),
                            error: None,
                            cancelled: false,
                        },
                        Err(AnalysisFail::Cancelled) => Event::StudioAnalysisDone {
                            job_id: job_id_thread,
                            take: take_owned,
                            result: None,
                            error: None,
                            cancelled: true,
                        },
                        Err(AnalysisFail::Error(msg)) => Event::StudioAnalysisDone {
                            job_id: job_id_thread,
                            take: take_owned,
                            result: None,
                            error: Some(msg),
                            cancelled: false,
                        },
                        Err(AnalysisFail::Response(resp)) => match *resp {
                            Response::Error { message } => Event::StudioAnalysisDone {
                                job_id: job_id_thread,
                                take: take_owned,
                                result: None,
                                error: Some(message),
                                cancelled: false,
                            },
                            _ => Event::StudioAnalysisDone {
                                job_id: job_id_thread,
                                take: take_owned,
                                result: None,
                                error: Some("Analysis failed.".into()),
                                cancelled: false,
                            },
                        },
                    };
                    svc.broadcast(&done_event);
                }
            });

        match spawn_res {
            Ok(handle) => {
                let mut st = lock(&self.studio().state);
                if let Some(job) = st.analysis_jobs.get_mut(&job_id) {
                    job.handle = Some(handle);
                }
                Response::StudioAnalysisJob {
                    job_id,
                    fraction: 0.0,
                }
            }
            Err(e) => {
                active_workers.fetch_sub(1, Ordering::SeqCst);
                let mut st = lock(&self.studio().state);
                st.analysis_jobs.remove(&job_id);
                err(format!("Could not start analysis worker thread: {e}"))
            }
        }
    }

    /// Where a background analysis job is, with its result or error once it ended (F14).
    fn studio_analyse_status(&self, job_id: &str) -> Response {
        let mut st = lock(&self.studio().state);
        st.join_finished_analyses();
        match st.analysis_jobs.get(job_id) {
            Some(job) => Response::StudioAnalysisStatus {
                status: Box::new(job.to_ipc()),
            },
            None => err(format!(
                "No analysis job with id {job_id:?} was found (the service keeps the last \
                 {KEPT_FINISHED_ANALYSES} finished jobs until it restarts)."
            )),
        }
    }

    /// Cancels a background analysis. The assistant (`from_assistant`) may only cancel jobs it
    /// started itself, never the person's (F18).
    fn studio_analyse_cancel(&self, job_id: &str, from_assistant: bool) -> Response {
        let (handle, cv, was_finished) = {
            let mut st = lock(&self.studio().state);
            let cv = Arc::clone(&st.analysis_cv);
            let Some(job) = st.analysis_jobs.get_mut(job_id) else {
                return err(format!("No analysis job with id {job_id:?} was found."));
            };
            if from_assistant && job.by != StudioCaller::Agent {
                return err(
                    "Refused: the person started this job, so only they can cancel it in the \
                     app. Nothing was changed.",
                );
            }
            job.cancel.cancel();
            (job.handle.take(), cv, job.finished)
        };
        if let Some(h) = handle {
            let _ = h.join();
        } else if !was_finished {
            let guard = lock(&cv.0);
            let _ = cv.1.wait_timeout(guard, ANALYSIS_CANCEL_WAIT);
        }
        let mut st = lock(&self.studio().state);
        st.join_finished_analyses();
        match st.analysis_jobs.get(job_id) {
            Some(job) => Response::StudioAnalysisJob {
                job_id: job.job_id.clone(),
                fraction: job.fraction,
            },
            None => err(format!("No analysis job with id {job_id:?} was found.")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_studio_analysis(
        &self,
        take: &str,
        prep: &PreparedAnalysis,
        kind: StudioAnalysisKind,
        by: StudioCaller,
        expect_version: Option<u64>,
        cancel: &CleanCancelToken,
        progress: Option<&Arc<AnalysisProgressSink>>,
    ) -> Result<StudioAnalysisResult, AnalysisFail> {
        let dir = &prep.dir;
        let summary = &prep.summary;
        let track_name = &prep.track_name;
        let wav_path = &prep.wav_path;

        let make_cb = |base: f32, span: f32| -> Option<nv_clean::CleanProgressFn> {
            progress.map(|sink| {
                let s = Arc::clone(sink);
                Box::new(move |p: CleanProgress| {
                    s.report((base + span * p.fraction).clamp(0.0, 1.0));
                }) as nv_clean::CleanProgressFn
            })
        };

        match kind {
            StudioAnalysisKind::Silences {
                min_s,
                threshold_db,
            } => {
                let mut config = SilenceConfig::default();
                if let Some(m) = min_s {
                    if !m.is_finite() || m <= 0.0 {
                        return Err(AnalysisFail::Error(
                            "min_s must be a positive finite number.".into(),
                        ));
                    }
                    config.min_duration_ms = m * 1000.0;
                }
                if let Some(t) = threshold_db {
                    if !t.is_finite() {
                        return Err(AnalysisFail::Error(
                            "threshold_db must be a finite number.".into(),
                        ));
                    }
                    config.threshold_db = Some(t);
                }
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::FindSilences {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::Silences(report) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for Silences.".into(),
                    ));
                };
                let findings = report
                    .silences
                    .iter()
                    .enumerate()
                    .map(|(i, s)| StudioFinding {
                        id: format!("s{}", i + 1),
                        from_frame: s.from,
                        to_frame: s.to,
                        strength_db: Some(s.mean_db),
                        detail: format!(
                            "{:.2}s silence (mean {:.1} dBFS, min {:.1} dBFS)",
                            s.duration_s(report.sample_rate),
                            s.mean_db,
                            s.min_db
                        ),
                    })
                    .collect();
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::TightenPauses {
                longer_than_s,
                to_s,
                keep_breaths,
                preview,
            } => {
                let config = TightenPausesConfig {
                    longer_than_s: f64::from(longer_than_s),
                    target_s: f64::from(to_s),
                    keep_breaths,
                    silence: SilenceConfig {
                        min_duration_ms: longer_than_s * 1000.0,
                        ..SilenceConfig::default()
                    },
                };
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::TightenPauses {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config,
                        preview,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                if cancel.is_cancelled() {
                    return Err(AnalysisFail::Cancelled);
                }
                let CleanOutcomeData::TightenPauses(ref plan) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for TightenPauses.".into(),
                    ));
                };
                let findings: Vec<StudioFinding> = plan
                    .pauses
                    .iter()
                    .enumerate()
                    .map(|(i, p)| StudioFinding {
                        id: format!("tp{}", i + 1),
                        from_frame: p.cut_from,
                        to_frame: p.cut_to,
                        strength_db: Some(p.silence.mean_db),
                        detail: format!(
                            "Cut {:.2}s of {:.2}s pause (keeping {:.2}s)",
                            p.removed_frames() as f64 / f64::from(plan.sample_rate.max(1)),
                            p.silence.duration_s(plan.sample_rate),
                            p.kept_frames as f64 / f64::from(plan.sample_rate.max(1))
                        ),
                    })
                    .collect();

                let applied = if !preview {
                    let mut edits = EditList::open(dir, summary.rate).map_err(|e| {
                        AnalysisFail::Error(format!("Could not open edit list: {e}"))
                    })?;
                    let now = lock(&self.studio().state).clock.now();
                    match outcome.apply_to_edit_list(
                        &mut edits,
                        to_record_caller(by),
                        expect_version,
                        now,
                    ) {
                        Ok(Some(app)) => {
                            Some(self.finish_edit_applied(take, dir, &edits, summary.frames, app))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            return Err(AnalysisFail::Response(Box::new(edit_error_response(e))));
                        }
                    }
                } else {
                    None
                };

                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied,
                })
            }

            StudioAnalysisKind::Breaths { from, to } => {
                let range =
                    resolve_frame_range(from, to, summary.frames).map_err(AnalysisFail::Error)?;
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::FindBreaths {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config: BreathConfig::default(),
                        range,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::Breaths(plan) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for Breaths.".into(),
                    ));
                };
                let findings = plan
                    .breaths
                    .iter()
                    .map(|b| StudioFinding {
                        id: b.id.clone(),
                        from_frame: b.from,
                        to_frame: b.to,
                        strength_db: Some(b.level_db),
                        detail: format!(
                            "Breath ({:.2}s, {:.0}% confidence)",
                            b.duration_s(plan.sample_rate),
                            b.confidence * 100.0
                        ),
                    })
                    .collect();
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::ReduceBreaths {
                db,
                preview,
                skip_ids,
            } => {
                let config = BreathConfig {
                    reduction_db: db,
                    ..BreathConfig::default()
                };
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::ReduceBreaths {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config,
                        // Found on the primary track (the mix when there is one); the level
                        // change applies to every track, so every export is the same (F1).
                        track: None,
                        skip_ids,
                        range: None,
                        preview,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                if cancel.is_cancelled() {
                    return Err(AnalysisFail::Cancelled);
                }
                let CleanOutcomeData::ReduceBreaths { ref plan, .. } = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for ReduceBreaths.".into(),
                    ));
                };
                let findings = plan
                    .active_breaths()
                    .map(|b| StudioFinding {
                        id: b.id.clone(),
                        from_frame: b.from,
                        to_frame: b.to,
                        strength_db: Some(b.level_db),
                        detail: if preview {
                            format!(
                                "Breath ({:.2}s, {:.0}% confidence, preview {:+.1} dB)",
                                b.duration_s(plan.sample_rate),
                                b.confidence * 100.0,
                                db
                            )
                        } else {
                            format!(
                                "Breath ({:.2}s, {:.0}% confidence, lowered {:+.1} dB in the \
                                 edit list)",
                                b.duration_s(plan.sample_rate),
                                b.confidence * 100.0,
                                db
                            )
                        },
                    })
                    .collect();
                let applied = if !preview && outcome.has_edit_ops() {
                    let mut edits = EditList::open(dir, summary.rate).map_err(|e| {
                        AnalysisFail::Error(format!("Could not open edit list: {e}"))
                    })?;
                    let now = lock(&self.studio().state).clock.now();
                    match outcome.apply_to_edit_list(
                        &mut edits,
                        to_record_caller(by),
                        expect_version,
                        now,
                    ) {
                        Ok(Some(app)) => {
                            Some(self.finish_edit_applied(take, dir, &edits, summary.frames, app))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            return Err(AnalysisFail::Response(Box::new(edit_error_response(e))));
                        }
                    }
                } else {
                    None
                };
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied,
                })
            }

            StudioAnalysisKind::Pops { from, to } => {
                let range =
                    resolve_frame_range(from, to, summary.frames).map_err(AnalysisFail::Error)?;
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::FindPops {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config: PopConfig::default(),
                        range,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::Pops(plan) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for Pops.".into(),
                    ));
                };
                let findings = plan
                    .pops
                    .iter()
                    .map(|p| StudioFinding {
                        id: p.id.clone(),
                        from_frame: p.from,
                        to_frame: p.to,
                        strength_db: Some(p.low_peak_db),
                        detail: format!(
                            "Plosive pop at {:.2}s (+{:.1} dB low dominance, {:.0}% confidence)",
                            p.peak_time_s(plan.sample_rate),
                            p.dominance_db,
                            p.confidence * 100.0
                        ),
                    })
                    .collect();
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::FixPops { ids, preview } => {
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::FixPops {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config: PopConfig::default(),
                        only_ids: ids,
                        range: None,
                        preview,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                if cancel.is_cancelled() {
                    return Err(AnalysisFail::Cancelled);
                }
                let CleanOutcomeData::FixPops { ref plan, .. } = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for FixPops.".into(),
                    ));
                };
                let findings = plan
                    .active_pops()
                    .map(|p| StudioFinding {
                        id: p.id.clone(),
                        from_frame: p.from,
                        to_frame: p.to,
                        strength_db: Some(p.low_peak_db),
                        detail: if preview {
                            format!(
                                "Plosive pop at {:.2}s (+{:.1} dB low dominance, preview)",
                                p.peak_time_s(plan.sample_rate),
                                p.dominance_db
                            )
                        } else {
                            format!(
                                "Plosive pop at {:.2}s (+{:.1} dB low dominance, softened \
                                 {:+.1} dB in the edit list)",
                                p.peak_time_s(plan.sample_rate),
                                p.dominance_db,
                                nv_clean::DEFAULT_POP_SOFTEN_DB
                            )
                        },
                    })
                    .collect();
                let applied = if !preview && outcome.has_edit_ops() {
                    let mut edits = EditList::open(dir, summary.rate).map_err(|e| {
                        AnalysisFail::Error(format!("Could not open edit list: {e}"))
                    })?;
                    let now = lock(&self.studio().state).clock.now();
                    match outcome.apply_to_edit_list(
                        &mut edits,
                        to_record_caller(by),
                        expect_version,
                        now,
                    ) {
                        Ok(Some(app)) => {
                            Some(self.finish_edit_applied(take, dir, &edits, summary.frames, app))
                        }
                        Ok(None) => None,
                        Err(e) => {
                            return Err(AnalysisFail::Response(Box::new(edit_error_response(e))));
                        }
                    }
                } else {
                    None
                };
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied,
                })
            }

            StudioAnalysisKind::Clicks { from, to } => {
                // Mouth clicks are strictly marker suggestions only, never auto-cut (D17.29).
                let range =
                    resolve_frame_range(from, to, summary.frames).map_err(AnalysisFail::Error)?;
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::FindClicks {
                        input: CleanAudioInput::wav(wav_path.clone()),
                        config: ClickConfig::default(),
                        range,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::Clicks(report) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for Clicks.".into(),
                    ));
                };
                let findings = report
                    .clicks
                    .iter()
                    .map(|c| StudioFinding {
                        id: c.id.clone(),
                        from_frame: c.from,
                        to_frame: c.to,
                        strength_db: Some(c.peak_db),
                        detail: format!(
                            "Click marker at {:.3}s ({:.1} dBFS, +{:.1} dB spike, {:.1} ms, {:.0}% confidence)",
                            c.time_s,
                            c.peak_db,
                            c.spike_ratio_db,
                            c.duration_ms,
                            c.confidence * 100.0
                        ),
                    })
                    .collect();
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings,
                    loudness: None,
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::CleanLineGaps {
                pause_ms,
                preview,
                skip_ids,
            } => self.studio_clean_line_gaps(
                take,
                prep,
                pause_ms,
                preview,
                &skip_ids,
                by,
                expect_version,
                cancel,
                progress,
            ),

            StudioAnalysisKind::RoomTone {
                capture_from,
                on,
                capture_only,
            } => self.studio_analyse_room_tone(
                take,
                dir,
                summary,
                track_name,
                wav_path,
                capture_from,
                on,
                capture_only,
                by,
                expect_version,
                cancel,
                progress,
            ),

            StudioAnalysisKind::Loudness { from, to, edited } => {
                let (input, buf_frames) = if edited {
                    let journal = Journal::read(dir).map_err(|e| {
                        AnalysisFail::Error(format!("Could not read take {take:?}: {e}"))
                    })?;
                    let edits = EditList::open(dir, summary.rate).map_err(|e| {
                        AnalysisFail::Error(format!("Could not open edit list: {e}"))
                    })?;
                    let buf =
                        load_edited_audio_buf(dir, &journal, summary, track_name, wav_path, &edits)
                            .map_err(AnalysisFail::Error)?;
                    let f = buf.frames() as u64;
                    (CleanAudioInput::buffer(buf), f)
                } else {
                    (CleanAudioInput::wav(wav_path.clone()), summary.frames)
                };
                let range =
                    resolve_frame_range(from, to, buf_frames).map_err(AnalysisFail::Error)?;
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::MeasureLoudness { input, range },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::Loudness(m) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for Loudness.".into(),
                    ));
                };
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings: Vec::new(),
                    loudness: Some(StudioLoudnessStats {
                        lufs_i: m.integrated_lufs,
                        lufs_s_max: m.short_term_max_lufs,
                        lufs_m_max: m.momentary_max_lufs,
                        lra: m.lra_lu,
                        true_peak_dbtp: m.true_peak_dbtp,
                        rms_db: m.rms_db,
                        noise_floor_db: m.noise_floor_db,
                    }),
                    target_check: None,
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::CheckTarget { target, edited } => {
                let norm = target.trim().to_ascii_lowercase().replace('_', "-");
                let Some(platform_target) = PlatformTarget::from_id(&norm) else {
                    return Err(AnalysisFail::Error(format!(
                        "Unknown loudness target {target:?}. Valid targets: youtube-voice, youtube, podcast, acx, ebu-r128."
                    )));
                };
                let input = if edited {
                    let journal = Journal::read(dir).map_err(|e| {
                        AnalysisFail::Error(format!("Could not read take {take:?}: {e}"))
                    })?;
                    let edits = EditList::open(dir, summary.rate).map_err(|e| {
                        AnalysisFail::Error(format!("Could not open edit list: {e}"))
                    })?;
                    let buf =
                        load_edited_audio_buf(dir, &journal, summary, track_name, wav_path, &edits)
                            .map_err(AnalysisFail::Error)?;
                    CleanAudioInput::buffer(buf)
                } else {
                    CleanAudioInput::wav(wav_path.clone())
                };
                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::CheckTarget {
                        input,
                        target: platform_target,
                        range: None,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::TargetCheck(eval) = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for CheckTarget.".into(),
                    ));
                };
                let m = eval.measurement;
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings: Vec::new(),
                    loudness: Some(StudioLoudnessStats {
                        lufs_i: m.integrated_lufs,
                        lufs_s_max: m.short_term_max_lufs,
                        lufs_m_max: m.momentary_max_lufs,
                        lra: m.lra_lu,
                        true_peak_dbtp: m.true_peak_dbtp,
                        rms_db: m.rms_db,
                        noise_floor_db: m.noise_floor_db,
                    }),
                    target_check: Some(StudioTargetCheck {
                        target: eval.target.id().to_owned(),
                        passed: eval.passed,
                        items: eval
                            .checks
                            .into_iter()
                            .map(|c| StudioTargetCheckItem {
                                name: c.metric,
                                passed: c.passed,
                                measured: format!("{:.1} {}", c.measured, c.unit),
                                target: c.requirement,
                            })
                            .collect(),
                    }),
                    suggested_params: Vec::new(),
                    applied: None,
                })
            }

            StudioAnalysisKind::MatchVoice { reference_take } => {
                let ref_dir = {
                    let st = lock(&self.studio().state);
                    st.resolve_take_dir(&reference_take)
                        .map_err(AnalysisFail::Error)?
                };
                let ref_summary = inspect_take(&ref_dir).map_err(|e| {
                    AnalysisFail::Error(format!(
                        "Could not read reference take {reference_take:?}: {e}"
                    ))
                })?;
                if ref_summary.frames == 0 {
                    return Err(AnalysisFail::Error(format!(
                        "Reference take {reference_take:?} contains no audio frames."
                    )));
                }
                let (_, ref_wav) = pick_primary_track(&ref_summary).map_err(AnalysisFail::Error)?;

                let outcome = self.run_clean_job_with_cancel(
                    CleanJob::MatchVoice {
                        reference: CleanAudioInput::wav(ref_wav),
                        target: CleanAudioInput::wav(wav_path.clone()),
                        config: MatchVoiceConfig::default(),
                        preview: true,
                    },
                    cancel,
                    make_cb(0.0, 1.0),
                )?;
                let CleanOutcomeData::MatchVoice { plan, .. } = outcome.data else {
                    return Err(AnalysisFail::Error(
                        "Unexpected clean-up output for MatchVoice.".into(),
                    ));
                };
                let suggested_params = match_voice_suggested_params(&plan);
                Ok(StudioAnalysisResult {
                    take: take.to_owned(),
                    findings: Vec::new(),
                    loudness: None,
                    target_check: None,
                    suggested_params,
                    applied: None,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn studio_analyse_room_tone(
        &self,
        take: &str,
        dir: &Path,
        summary: &nv_record::TakeSummary,
        track_name: &str,
        wav_path: &Path,
        capture_from: Option<u64>,
        on: bool,
        capture_only: bool,
        by: StudioCaller,
        expect_version: Option<u64>,
        cancel: &CleanCancelToken,
        progress: Option<&Arc<AnalysisProgressSink>>,
    ) -> Result<StudioAnalysisResult, AnalysisFail> {
        let room_tone_path = dir.join(ROOM_TONE_FILE);
        let mut findings = Vec::new();
        let make_cb = |base: f32, span: f32| -> Option<nv_clean::CleanProgressFn> {
            progress.map(|sink| {
                let s = Arc::clone(sink);
                Box::new(move |p: CleanProgress| {
                    s.report((base + span * p.fraction).clamp(0.0, 1.0));
                }) as nv_clean::CleanProgressFn
            })
        };

        let do_capture =
            capture_from.is_some() || capture_only || (on && !room_tone_path.is_file());
        if do_capture {
            let (from_dedicated, range, duration_s) = if let Some(from) = capture_from {
                if from >= summary.frames {
                    return Err(AnalysisFail::Error(format!(
                        "capture_from frame {from} is past end of take ({} frames).",
                        summary.frames
                    )));
                }
                let cap_frames = (DEFAULT_CAPTURE_SECONDS * f64::from(summary.rate)).round() as u64;
                let to = from.saturating_add(cap_frames.max(1)).min(summary.frames);
                (true, Some((from, to)), DEFAULT_CAPTURE_SECONDS)
            } else {
                let take_secs = summary.frames as f64 / f64::from(summary.rate.max(1));
                let dur = if take_secs >= DEFAULT_CAPTURE_SECONDS {
                    DEFAULT_CAPTURE_SECONDS
                } else {
                    (take_secs * 0.5).max(0.05)
                };
                (false, None, dur)
            };

            let cap_span = if capture_only { 1.0 } else { 0.4 };
            let cap_outcome = self.run_clean_job_with_cancel(
                CleanJob::CaptureRoomTone {
                    input: CleanAudioInput::wav(wav_path.to_path_buf()),
                    duration_s,
                    from_dedicated_recording: from_dedicated,
                    range,
                    save_to: Some(room_tone_path.clone()),
                },
                cancel,
                make_cb(0.0, cap_span),
            )?;
            if let CleanOutcomeData::CaptureRoomTone(rt) = cap_outcome.data {
                let (rf, rto) = rt
                    .source_range
                    .unwrap_or((0, rt.samples.len() as u64 / u64::from(rt.channels.max(1))));
                save_room_tone_meta(
                    dir,
                    &RoomToneMeta {
                        from_frame: capture_from.or_else(|| rt.source_range.map(|(a, _)| a)),
                        level_db: rt.profile.rms_db,
                    },
                );
                findings.push(StudioFinding {
                    id: "rt-capture".to_owned(),
                    from_frame: rf,
                    to_frame: rto,
                    strength_db: Some(rt.profile.rms_db),
                    detail: format!(
                        "Captured room tone (RMS {:.1} dBFS, peak {:.1} dBFS)",
                        rt.profile.rms_db, rt.profile.peak_db
                    ),
                });
            }
        }

        if capture_only {
            return Ok(StudioAnalysisResult {
                take: take.to_owned(),
                findings,
                loudness: None,
                target_check: None,
                suggested_params: Vec::new(),
                applied: None,
            });
        }

        let mut edits = EditList::open(dir, summary.rate)
            .map_err(|e| AnalysisFail::Error(format!("Could not open edit list: {e}")))?;
        if let Some(expected) = expect_version
            && edits.version() != expected
        {
            return Err(AnalysisFail::Response(Box::new(edit_error_response(
                nv_record::Error::VersionMismatch {
                    expected,
                    actual: edits.version(),
                },
            ))));
        }

        let mut ops: Vec<RecordOp> = Vec::new();
        let label;
        if on {
            label = "Fill room tone".to_owned();
            let mut covered: Vec<(u64, u64)> =
                edits.state().cuts.iter().map(|c| (c.from, c.to)).collect();
            for s in &edits.state().silences {
                covered.push((s.from, s.to));
                if s.fill == SilenceFill::Digital {
                    ops.push(RecordOp::RemoveSilence { id: s.id.clone() });
                    ops.push(RecordOp::Silence {
                        track: s.track.clone(),
                        from: s.from,
                        to: s.to,
                        fill: SilenceFill::RoomTone,
                    });
                    findings.push(StudioFinding {
                        id: s.id.clone(),
                        from_frame: s.from,
                        to_frame: s.to,
                        strength_db: None,
                        detail: format!("Filled silence on {} with room tone", s.track),
                    });
                }
            }

            let find_base = if do_capture { 0.4 } else { 0.0 };
            let find_span = if do_capture { 0.4 } else { 0.7 };
            let sil_outcome = self.run_clean_job_with_cancel(
                CleanJob::FindSilences {
                    input: CleanAudioInput::wav(wav_path.to_path_buf()),
                    config: SilenceConfig::default(),
                },
                cancel,
                make_cb(find_base, find_span),
            )?;
            if let CleanOutcomeData::Silences(report) = sil_outcome.data {
                let uncovered: Vec<(u64, u64)> = report
                    .silences
                    .iter()
                    .filter(|s| !covered.iter().any(|&(cf, ct)| cf < s.to && s.from < ct))
                    .map(|s| (s.from, s.to))
                    .collect();
                if !uncovered.is_empty() {
                    let fill_base = find_base + find_span;
                    let fill_outcome = self.run_clean_job_with_cancel(
                        CleanJob::FillRoomTone {
                            track: track_name.to_owned(),
                            ranges: uncovered.clone(),
                            room_tone: Some(RoomToneInput::Wav(room_tone_path)),
                            audio: None,
                            crossfade_ms: DEFAULT_CROSSFADE_MS,
                            seed: 1,
                            preview: false,
                        },
                        cancel,
                        make_cb(fill_base, 1.0 - fill_base),
                    )?;
                    for (i, (from_f, to_f)) in uncovered.iter().enumerate() {
                        findings.push(StudioFinding {
                            id: format!("rt{}", i + 1),
                            from_frame: *from_f,
                            to_frame: *to_f,
                            strength_db: None,
                            detail: format!("Filled silence on {track_name} with room tone"),
                        });
                    }
                    ops.extend(fill_outcome.edit_ops);
                }
            }
        } else {
            label = "Remove room tone".to_owned();
            for s in &edits.state().silences {
                if s.fill == SilenceFill::RoomTone {
                    ops.push(RecordOp::RemoveSilence { id: s.id.clone() });
                    findings.push(StudioFinding {
                        id: s.id.clone(),
                        from_frame: s.from,
                        to_frame: s.to,
                        strength_db: None,
                        detail: format!("Removed room tone fill on {}", s.track),
                    });
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(AnalysisFail::Cancelled);
        }

        let applied = if !ops.is_empty() {
            let now = lock(&self.studio().state).clock.now();
            let tool_name = if on {
                "fill-room-tone"
            } else {
                "remove-room-tone"
            };
            match edits.apply_with_tool(
                to_record_caller(by),
                &label,
                Some(tool_name),
                &ops,
                expect_version,
                now,
            ) {
                Ok(app) => Some(self.finish_edit_applied(take, dir, &edits, summary.frames, app)),
                Err(e) => return Err(AnalysisFail::Response(Box::new(edit_error_response(e)))),
            }
        } else {
            None
        };

        Ok(StudioAnalysisResult {
            take: take.to_owned(),
            findings,
            loudness: None,
            target_check: None,
            suggested_params: Vec::new(),
            applied,
        })
    }
}

struct AnalysisWorkerGuard {
    active: Arc<AtomicUsize>,
    cv: Arc<(Mutex<()>, Condvar)>,
}

impl Drop for AnalysisWorkerGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        let _g = lock(&self.cv.0);
        self.cv.1.notify_all();
    }
}

struct PreparedAnalysis {
    dir: PathBuf,
    summary: nv_record::TakeSummary,
    track_name: String,
    wav_path: PathBuf,
}

enum AnalysisFail {
    Cancelled,
    Error(String),
    Response(Box<Response>),
}

struct AnalysisProgressThrottle {
    last_emit: Option<Instant>,
    last_fraction: f32,
}

struct AnalysisProgressSink {
    weak_svc: std::sync::Weak<Service>,
    job_id: String,
    cancel: CleanCancelToken,
    state: Mutex<AnalysisProgressThrottle>,
}

impl AnalysisProgressSink {
    fn report(&self, fraction: f32) {
        if self.cancel.is_cancelled() {
            return;
        }
        let emit_frac = {
            let mut st = lock(&self.state);
            let frac = fraction.clamp(0.0, 1.0).max(st.last_fraction);
            let due = st
                .last_emit
                .is_none_or(|t| t.elapsed() >= ANALYSIS_PROGRESS_INTERVAL);
            if !due {
                return;
            }
            st.last_emit = Some(Instant::now());
            st.last_fraction = frac;
            frac
        };
        if let Some(svc) = self.weak_svc.upgrade() {
            {
                let mut st = lock(&svc.studio().state);
                if let Some(job) = st.analysis_jobs.get_mut(&self.job_id) {
                    job.fraction = emit_frac;
                }
            }
            svc.broadcast(&Event::StudioAnalysisProgress {
                job_id: self.job_id.clone(),
                fraction: emit_frac,
            });
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Helpers & Conversions
// -------------------------------------------------------------------------------------------------

fn err(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

fn is_safe_take_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('.') && !id.contains(['/', '\\', '\0'])
}

fn existing_ancestor(mut p: &Path) -> Option<&Path> {
    loop {
        if p.exists() {
            return Some(p);
        }
        p = p.parent()?;
    }
}

fn build_track_specs(
    sources: &[String],
    devices: &[StudioDeviceInfo],
    include_soundboard: bool,
) -> Result<Vec<TrackSpec>, String> {
    let mut track_names: Vec<(String, u16)> = Vec::new();
    for src in sources {
        if let Some(dev) = devices.iter().find(|d| &d.id == src) {
            if dev.model == "wireless-micro" {
                track_names.push(("TX1".into(), 1));
                track_names.push(("TX2".into(), 1));
            } else {
                track_names.push((dev.name.clone(), 1));
            }
        } else if let Some(node) = nv_ipc::pipewire_source_name(src) {
            track_names.push((node.to_owned(), 1));
        }
    }
    if track_names.is_empty() {
        return Err("No recordable audio tracks for selected sources.".into());
    }
    track_names.push(("Mix".into(), 2));
    let files = {
        let name_refs: Vec<&str> = track_names.iter().map(|(n, _)| n.as_str()).collect();
        render_files(DEFAULT_FILE_TEMPLATE, &name_refs, true)
            .map_err(|e| format!("Could not render track filenames: {e}"))?
    };
    let track_count = track_names.len();
    let mut specs: Vec<TrackSpec> = track_names
        .into_iter()
        .zip(files)
        .enumerate()
        .map(|(idx, ((name, channels), file_name))| {
            let is_mix = idx + 1 == track_count;
            TrackSpec {
                name,
                file_name,
                sample_format: if is_mix {
                    SampleFormat::Float32
                } else {
                    SampleFormat::Pcm24
                },
                channels,
            }
        })
        .collect();
    if include_soundboard {
        specs.push(TrackSpec {
            name: "Soundboard".into(),
            file_name: nv_record::SOUNDBOARD_TRACK_FILE.into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        });
    }
    Ok(specs)
}

fn build_engine_tracks(
    sources: &[String],
    devices: &[StudioDeviceInfo],
    existing_journal: Option<&Journal>,
    include_soundboard: bool,
) -> Result<Vec<RecordingTrackSpec>, String> {
    let specs = build_track_specs(sources, devices, include_soundboard)?;
    if let Some(j) = existing_journal {
        let expect: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        let have: Vec<&str> = j.tracks.iter().map(|t| t.name.as_str()).collect();
        if expect != have {
            return Err(
                "The setup is not the same as when the take was recorded (other sources or tracks)."
                    .into(),
            );
        }
    }

    let mut out = Vec::with_capacity(specs.len());
    let mut idx = 0usize;
    let file_for = |i: usize, default_name: String| -> String {
        existing_journal
            .and_then(|j| j.tracks.get(i))
            .map_or(default_name, |t| t.file.clone())
    };
    let fmt_for = |i: usize, default_fmt: SampleFormat| -> SampleFormat {
        existing_journal
            .and_then(|j| j.tracks.get(i))
            .map_or(default_fmt, |t| t.sample_format)
    };

    for src in sources {
        if let Some(dev) = devices.iter().find(|d| &d.id == src) {
            if dev.model == "wireless-micro" {
                for ch in [0u16, 1u16] {
                    let s = &specs[idx];
                    let mut spec = RecordingTrackSpec::raw_mono(
                        s.name.clone(),
                        file_for(idx, s.file_name.clone()),
                        src,
                        ch,
                    );
                    spec.sample_format = Some(fmt_for(idx, s.sample_format));
                    out.push(spec);
                    idx += 1;
                }
            } else {
                let s = &specs[idx];
                let mut spec = RecordingTrackSpec::raw_mono(
                    s.name.clone(),
                    file_for(idx, s.file_name.clone()),
                    src,
                    0,
                );
                spec.sample_format = Some(fmt_for(idx, s.sample_format));
                out.push(spec);
                idx += 1;
            }
        } else if nv_ipc::pipewire_source_name(src).is_some() {
            let s = &specs[idx];
            let mut spec = RecordingTrackSpec::raw_mono(
                s.name.clone(),
                file_for(idx, s.file_name.clone()),
                src,
                0,
            );
            spec.sample_format = Some(fmt_for(idx, s.sample_format));
            out.push(spec);
            idx += 1;
        }
    }

    let mix = &specs[idx];
    let mut mix_spec =
        RecordingTrackSpec::mix(mix.name.clone(), file_for(idx, mix.file_name.clone()), "");
    mix_spec.sample_format = Some(fmt_for(idx, mix.sample_format));
    out.push(mix_spec);
    idx += 1;

    if include_soundboard && let Some(sb) = specs.get(idx) {
        let mut sb_spec =
            RecordingTrackSpec::soundboard(sb.name.clone(), file_for(idx, sb.file_name.clone()));
        sb_spec.sample_format = Some(fmt_for(idx, sb.sample_format));
        out.push(sb_spec);
    }
    Ok(out)
}

struct PrompterTransitionAction {
    state: PrompterState,
    marker_added: Option<(String, StudioMarker)>,
    engine_marker_label: Option<(String, LineId, u64)>,
    should_auto_pause: bool,
}

fn build_take_detail(dir: &Path) -> Result<StudioTakeDetail, String> {
    let summary = inspect_take(dir).map_err(|e| format!("Could not inspect take: {e}"))?;
    let journal = Journal::read(dir).map_err(|e| format!("Could not read take journal: {e}"))?;
    let edits = EditList::open(dir, summary.rate)
        .map_err(|e| format!("Could not read take edit list: {e}"))?;
    // F10: a hand-edited or damaged edits.toml is repaired in memory; say what was wrong.
    for note in edits.load_notes() {
        eprintln!("norse-voiced: take {}: {note}", summary.id);
    }
    let hits = nv_record::read_soundboard_hits(dir);
    let mut markers: Vec<StudioMarker> = journal
        .markers
        .iter()
        .enumerate()
        .map(|(idx, m)| StudioMarker {
            id: format!("m{}", idx + 1),
            frame: m.frame,
            kind: from_record_marker_kind(m.kind),
            label: m.label.clone(),
            // A soundboard marker says who played the pad (F7).
            by: (m.kind == MarkerKind::Soundboard)
                .then(|| hits.iter().find(|h| h.frame == m.frame))
                .flatten()
                .map(|h| from_record_caller(h.by)),
        })
        .collect();
    for m in &edits.state().markers {
        markers.push(StudioMarker {
            id: m.id.clone(),
            frame: m.frame,
            kind: from_record_marker_kind(m.kind),
            label: m.label.clone(),
            by: Some(from_record_caller(m.by)),
        });
    }
    markers.sort_by_key(|m| m.frame);
    let pauses = journal
        .pauses
        .iter()
        .map(|p| StudioPause {
            at_frame: p.at,
            wall_start: p.wall_start.clone(),
            wall_end: p.wall_end.clone(),
            seconds: p.seconds,
            by: map_pause_by(p.by),
            reason: p.reason.clone(),
        })
        .collect();
    let script = load_take_script(dir).ok().flatten();
    let line_takes = script
        .as_ref()
        .map_or_else(Vec::new, |s| line_takes_groups(s, summary.rate));
    let script_parts = script.map_or_else(Vec::new, |s| {
        let part = |(at, name)| StudioPart {
            at,
            name,
            plays_at: None,
        };
        s.section_starts().into_iter().map(part).collect()
    });
    let room_tone = Some(build_room_tone_info(dir, &edits));
    Ok(StudioTakeDetail {
        summary: to_take_summary(&summary, journal.stopped.as_deref()),
        markers,
        pauses,
        edits: to_edit_state(&edits, summary.frames),
        line_takes,
        script_parts,
        room_tone,
        early_speech: crate::early_speech::find(dir, &journal, &edits),
    })
}

fn save_room_tone_meta(dir: &Path, meta: &RoomToneMeta) {
    let Ok(text) = toml::to_string_pretty(meta) else {
        return;
    };
    let tmp = dir.join(format!("{ROOM_TONE_META_FILE}.tmp"));
    if fs::write(&tmp, text.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, dir.join(ROOM_TONE_META_FILE));
    }
}

fn load_room_tone_meta(dir: &Path) -> Option<RoomToneMeta> {
    let text = fs::read_to_string(dir.join(ROOM_TONE_META_FILE)).ok()?;
    toml::from_str(&text).ok()
}

fn build_room_tone_info(dir: &Path, edits: &EditList) -> StudioRoomToneInfo {
    let wav_path = dir.join(ROOM_TONE_FILE);
    let captured = wav_path.is_file();
    let filled_spans = edits
        .state()
        .silences
        .iter()
        .filter(|s| s.fill == SilenceFill::RoomTone)
        .count();
    let (from_frame, level_db) = if captured {
        if let Some(meta) = load_room_tone_meta(dir) {
            (meta.from_frame, Some(meta.level_db))
        } else {
            let lvl = nv_clean::RoomTone::load_wav(&wav_path)
                .ok()
                .map(|rt| rt.profile.rms_db);
            (None, lvl)
        }
    } else {
        (None, None)
    };
    StudioRoomToneInfo {
        captured,
        from_frame,
        level_db,
        filled_spans,
    }
}

fn parse_marker_id(id: &str) -> Option<usize> {
    let n = id.strip_prefix('m')?.parse::<usize>().ok()?;
    n.checked_sub(1)
}

/// Ranges up to this many frames may be read from the audio itself when there is no usable
/// overview (2^20: about 22 s at 48 kHz). Anything longer waits for the rebuild (ytelse F5).
const RAW_WAVEFORM_LIMIT: u64 = 1 << 20;

/// Where one track's waveform comes from.
struct WaveSource<'a> {
    store: &'a PeakStore,
    /// The take folder.
    dir: &'a Path,
    wav: &'a Path,
    peaks: &'a Path,
    /// The take is being recorded (its peak file grows; it is not rebuilt).
    live: bool,
}

/// The waveform bins for `[from_frame, to_frame)` of a track, clamped to its audio.
///
/// From the overview (peak pyramid) in the [`PeakStore`] when it covers the range. A missing
/// overview, one a crash cut off or one shorter than the audio is built again in the
/// background (`ready` is called when it is in place). Meanwhile a short range is read from the
/// audio, and a long one gets an empty answer (`to_frame == from_frame`, no bins): never
/// hundreds of MB read on a request.
fn read_waveform_bins(
    src: &WaveSource<'_>,
    from_frame: u64,
    to_frame: u64,
    max_points: usize,
    ready: PeaksReady,
) -> Result<(u64, u64, Vec<WaveformBin>), String> {
    let total_wav_frames = nv_export::WavReader::open(src.wav)
        .map_err(|e| format!("Could not open WAV: {e}"))?
        .frames();
    let end = to_frame.min(total_wav_frames);
    let clamped_from = from_frame.min(end);
    if clamped_from >= end {
        return Ok((clamped_from, end, Vec::new()));
    }
    let span = end - clamped_from;
    let num_bins = max_points.min(span as usize).max(1);
    let spp = span as f64 / num_bins as f64;
    if spp < BASE_FRAMES as f64 {
        // Finer than the overview: at most `MAX_WAVEFORM_POINTS * 64` frames.
        return raw_waveform_bins(src.wav, clamped_from, end, num_bins);
    }

    let pyr = src.store.pyramid(src.peaks).filter(|p| p.channels > 0);
    let usable = |p: &Pyramid| src.live || p.complete;
    if !src.live
        && pyr
            .as_ref()
            .is_none_or(|p| !p.complete || p.frames < total_wav_frames)
    {
        let state = src.store.rebuild(src.dir, src.wav, src.peaks, ready);
        if let Some(p) = &pyr
            && usable(p)
            && p.frames >= end
        {
            // The old overview still covers this range.
            return Ok((
                clamped_from,
                end,
                pyramid_bins(p, clamped_from, end, num_bins),
            ));
        }
        if span <= RAW_WAVEFORM_LIMIT {
            return raw_waveform_bins(src.wav, clamped_from, end, num_bins);
        }
        match state {
            Rebuild::Running(_) => return Ok((clamped_from, clamped_from, Vec::new())),
            Rebuild::Failed(msg) => {
                return Err(format!(
                    "Could not build the waveform overview for this track: {msg}"
                ));
            }
            Rebuild::Closed => return Err("The service is shutting down.".into()),
            Rebuild::Done => {}
        }
    }
    if let Some(p) = &pyr
        && p.frames >= end
    {
        return Ok((
            clamped_from,
            end,
            pyramid_bins(p, clamped_from, end, num_bins),
        ));
    }
    if span <= RAW_WAVEFORM_LIMIT {
        return raw_waveform_bins(src.wav, clamped_from, end, num_bins);
    }
    // Recording (the overview is up to a second behind the audio), or an overview built again
    // that still ends before the audio: answer what it has.
    if let Some(p) = &pyr
        && p.frames > clamped_from
    {
        let to = p.frames;
        let n = (((to - clamped_from) as f64 / spp).ceil() as usize).clamp(1, num_bins);
        return Ok((clamped_from, to, pyramid_bins(p, clamped_from, to, n)));
    }
    if !src.live {
        // F12: the overview is built (no rebuild is running) but ends before `from`, for example
        // a tail it never covered. An empty answer would read as "being built, ask again" for
        // ever; read a bounded stretch of the audio itself instead and say where it ends.
        let to = end.min(clamped_from.saturating_add(RAW_WAVEFORM_LIMIT));
        let n = (((to - clamped_from) as f64 / spp).ceil() as usize).clamp(1, num_bins);
        return raw_waveform_bins(src.wav, clamped_from, to, n);
    }
    // Recording: the overview is up to a second behind the audio. Empty means "growing".
    Ok((clamped_from, clamped_from, Vec::new()))
}

/// `num_bins` bins over `[from, end)` from a pyramid that covers it (`spp >= 64`), all
/// channels merged.
fn pyramid_bins(pyr: &Pyramid, from: u64, end: u64, num_bins: usize) -> Vec<WaveformBin> {
    let spp = (end - from) as f64 / num_bins as f64;
    let silent = WaveformBin {
        min: 0.0,
        max: 0.0,
        rms: 0.0,
    };
    let Some(ch0) = pyr.columns(0, from, spp, num_bins) else {
        return vec![silent; num_bins];
    };
    let extra: Vec<_> = (1..pyr.channels)
        .filter_map(|c| pyr.columns(c, from, spp, num_bins))
        .collect();
    (0..ch0.columns.len())
        .map(|i| {
            let Some(mut c0) = ch0.columns[i] else {
                return silent;
            };
            let mut sq = f64::from(c0.rms) * f64::from(c0.rms);
            let mut count = 1.0f64;
            for ch_cols in &extra {
                if let Some(Some(c)) = ch_cols.columns.get(i) {
                    c0.min = c0.min.min(c.min);
                    c0.max = c0.max.max(c.max);
                    sq += f64::from(c.rms) * f64::from(c.rms);
                    count += 1.0;
                }
            }
            WaveformBin {
                min: (f32::from(c0.min) / 32767.0).clamp(-1.0, 1.0),
                max: (f32::from(c0.max) / 32767.0).clamp(-1.0, 1.0),
                rms: ((sq / count).sqrt() as f32 / 65535.0).clamp(0.0, 1.0),
            }
        })
        .collect()
}

/// `num_bins` bins over `[from, end)` read from the audio itself (callers keep the range small).
fn raw_waveform_bins(
    wav_path: &Path,
    clamped_from: u64,
    end: u64,
    num_bins: usize,
) -> Result<(u64, u64, Vec<WaveformBin>), String> {
    let mut reader =
        nv_export::WavReader::open(wav_path).map_err(|e| format!("Could not open WAV: {e}"))?;
    let span = end - clamped_from;
    #[derive(Clone, Copy)]
    struct BinAcc {
        min: f32,
        max: f32,
        sum_sq: f64,
        count: u64,
    }
    let mut accs = vec![
        BinAcc {
            min: f32::INFINITY,
            max: f32::NEG_INFINITY,
            sum_sq: 0.0,
            count: 0,
        };
        num_bins
    ];
    let ch = usize::from(reader.channels().max(1));
    const CHUNK_FRAMES: u64 = 16_384;
    let mut cursor = clamped_from;
    while cursor < end {
        let take = CHUNK_FRAMES.min(end - cursor);
        let audio = reader
            .read_frames(cursor, take, &mut |_| Ok(()))
            .map_err(|e| format!("Could not read WAV frames: {e}"))?;
        for (rel_f, frame) in audio.samples.chunks_exact(ch).enumerate() {
            let offset = (cursor - clamped_from) + rel_f as u64;
            let bin_idx = ((u128::from(offset) * num_bins as u128) / u128::from(span)) as usize;
            let acc = &mut accs[bin_idx.min(num_bins - 1)];
            for &s in frame {
                let s = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                acc.min = acc.min.min(s);
                acc.max = acc.max.max(s);
                acc.sum_sq += f64::from(s) * f64::from(s);
                acc.count += 1;
            }
        }
        cursor += take;
    }
    let bins = accs
        .into_iter()
        .map(|a| {
            if a.count == 0 {
                WaveformBin {
                    min: 0.0,
                    max: 0.0,
                    rms: 0.0,
                }
            } else {
                WaveformBin {
                    min: a.min,
                    max: a.max,
                    rms: (a.sum_sq / a.count as f64).sqrt().clamp(0.0, 1.0) as f32,
                }
            }
        })
        .collect();
    Ok((clamped_from, end, bins))
}

fn load_export_dirs(path: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    toml::from_str::<ExportDirsFile>(&text)
        .map(|f| f.dirs)
        .unwrap_or_default()
}

fn save_export_dirs(path: &Path, dirs: &[PathBuf]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = toml::to_string_pretty(&ExportDirsFile {
        dirs: dirs.to_vec(),
    })
    .map_err(|e| e.to_string())?;
    nv_profile::write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
}

fn convert_export_format(spec: ExportFormatSpec) -> Result<Format, String> {
    let depth = |bits: u8, allow_32: bool| -> Result<PcmDepth, String> {
        match bits {
            16 => Ok(PcmDepth::Int16),
            24 => Ok(PcmDepth::Int24),
            32 if allow_32 => Ok(PcmDepth::Float32),
            _ => Err(format!("Unsupported bit depth {bits}.")),
        }
    };
    match spec {
        ExportFormatSpec::Wav { bits } => Ok(Format::Wav(depth(bits, true)?)),
        ExportFormatSpec::Bwf { bits } => Ok(Format::Bwf(depth(bits, false)?)),
        ExportFormatSpec::Aiff { bits } => Ok(Format::Aiff(depth(bits, false)?)),
        ExportFormatSpec::Caf { bits } => Ok(Format::Caf(depth(bits, true)?)),
        ExportFormatSpec::Flac { bits } => {
            if bits != 16 && bits != 24 {
                return Err(format!("FLAC supports 16 or 24 bits, got {bits}."));
            }
            Ok(Format::Flac { bits })
        }
        ExportFormatSpec::Alac => Ok(Format::Alac),
        ExportFormatSpec::Mp3 { kbps } => Ok(Format::Mp3 { kbps }),
        ExportFormatSpec::Opus { kbps } => Ok(Format::Opus { kbps }),
        ExportFormatSpec::Vorbis { kbps } => Ok(Format::Vorbis { kbps }),
        ExportFormatSpec::Aac { kbps } => Ok(Format::Aac { kbps }),
    }
}

fn apply_loudness_override(
    settings: &mut ExportSettings,
    target: StudioLoudnessTarget,
) -> Result<(), String> {
    let check_finite = |name: &str, v: f32| -> Result<(), String> {
        if v.is_finite() {
            Ok(())
        } else {
            Err(format!("Invalid loudness {name}: must be a finite number."))
        }
    };
    match target {
        StudioLoudnessTarget::FollowExport => Ok(()),
        StudioLoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        } => {
            check_finite("integrated_lufs", integrated_lufs)?;
            if !(-70.0..=0.0).contains(&integrated_lufs) {
                return Err(format!(
                    "Invalid loudness integrated_lufs ({integrated_lufs}): expected -70.0..=0.0."
                ));
            }
            if let Some(mono) = mono_lufs {
                check_finite("mono_lufs", mono)?;
                if !(-70.0..=0.0).contains(&mono) {
                    return Err(format!(
                        "Invalid loudness mono_lufs ({mono}): expected -70.0..=0.0."
                    ));
                }
            }
            check_finite("tolerance_lu", tolerance_lu)?;
            if tolerance_lu < 0.0 {
                return Err("Invalid loudness tolerance_lu: must be non-negative.".to_owned());
            }
            check_finite("true_peak_max_db", true_peak_max_db)?;
            if !(-30.0..=0.0).contains(&true_peak_max_db) {
                return Err(format!(
                    "Invalid loudness true_peak_max_db ({true_peak_max_db}): expected -30.0..=0.0."
                ));
            }
            settings.loudness = Some(ExportLoudnessTarget {
                lufs_stereo: f64::from(integrated_lufs),
                lufs_mono: f64::from(mono_lufs.unwrap_or(integrated_lufs)),
                ceiling_dbtp: f64::from(true_peak_max_db),
                // The tolerance the person chose is what "meets the target" is judged by.
                tolerance_lu: f64::from(tolerance_lu),
            });
            Ok(())
        }
        StudioLoudnessTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        } => {
            check_finite("rms_db", rms_db)?;
            check_finite("rms_min_db", rms_min_db)?;
            check_finite("rms_max_db", rms_max_db)?;
            check_finite("peak_max_db", peak_max_db)?;
            check_finite("noise_floor_max_db", noise_floor_max_db)?;
            if !(-70.0..=0.0).contains(&rms_db) {
                return Err(format!(
                    "Invalid loudness rms_db ({rms_db}): expected -70.0..=0.0."
                ));
            }
            if !(-30.0..=0.0).contains(&peak_max_db) {
                return Err(format!(
                    "Invalid loudness peak_max_db ({peak_max_db}): expected -30.0..=0.0."
                ));
            }
            settings.loudness = Some(ExportLoudnessTarget {
                lufs_stereo: f64::from(rms_db),
                lufs_mono: f64::from(rms_db),
                ceiling_dbtp: f64::from(peak_max_db),
                tolerance_lu: 1.0,
            });
            Ok(())
        }
    }
}

fn map_export_stage(stage: ExportCrateStage) -> ExportStage {
    match stage {
        ExportCrateStage::Preparing => ExportStage::Preparing,
        ExportCrateStage::Normalising => ExportStage::Normalising,
        ExportCrateStage::Encoding => ExportStage::Encoding,
        ExportCrateStage::Finishing => ExportStage::Finishing,
    }
}

fn to_export_file_outcome(part_name: Option<String>, out: ExportOutcome) -> ExportFileOutcome {
    // Silence, or less than 0.4 s, has no loudness (minus infinity), and JSON has no number for it.
    let has_loudness = |l: &nv_export::loudness::LoudnessReport| {
        let values = [
            l.measured_lufs,
            l.measured_true_peak_dbtp,
            l.result_lufs,
            l.result_true_peak_dbtp,
        ];
        values.iter().all(|v| v.is_finite())
    };
    ExportFileOutcome {
        path: out.path,
        part_name,
        bytes: out.bytes,
        sample_rate: out.sample_rate,
        channels: out.channels,
        frames: out.frames as u64,
        loudness: out
            .loudness
            .filter(has_loudness)
            .map(|l| ExportLoudnessReport {
                measured_lufs: l.measured_lufs,
                measured_true_peak_dbtp: l.measured_true_peak_dbtp,
                target_lufs: l.target_lufs,
                ceiling_dbtp: l.ceiling_dbtp,
                change_db: l.change_db,
                limited: l.limited,
                result_lufs: l.result_lufs,
                result_true_peak_dbtp: l.result_true_peak_dbtp,
                meets_target: l.meets_target,
            }),
    }
}

fn to_record_caller(c: StudioCaller) -> RecordCaller {
    match c {
        StudioCaller::User => RecordCaller::User,
        StudioCaller::Agent => RecordCaller::Agent,
    }
}

fn from_record_caller(c: RecordCaller) -> StudioCaller {
    match c {
        RecordCaller::User => StudioCaller::User,
        RecordCaller::Agent => StudioCaller::Agent,
    }
}

fn map_transport_state(s: TransportState) -> StudioTransportState {
    match s {
        TransportState::Idle => StudioTransportState::Idle,
        TransportState::Recording => StudioTransportState::Recording,
        TransportState::Paused => StudioTransportState::Paused,
        TransportState::Stopped => StudioTransportState::Stopped,
    }
}

fn map_pause_by(by: PauseBy) -> PauseOrigin {
    match by {
        PauseBy::You => PauseOrigin::You,
        PauseBy::Auto => PauseOrigin::Auto,
        PauseBy::Assistant => PauseOrigin::Assistant,
    }
}

fn map_auto_pause_to_ipc(c: nv_record::AutoPauseConfig) -> AutoPauseConfig {
    AutoPauseConfig {
        tx_dropout: c.tx_dropout,
        silence_secs: c.silence_secs,
        script_end: c.script_end,
    }
}

fn summarize_meter_points(pts: &[nv_ipc::MeterPoint]) -> (f32, f32, Option<f32>, Option<f32>) {
    if pts.is_empty() {
        return (nv_ipc::METER_FLOOR_DB, nv_ipc::METER_FLOOR_DB, None, None);
    }
    let mut peak = nv_ipc::METER_FLOOR_DB;
    let mut rms_pow = 0.0f64;
    let mut rms_count = 0usize;
    let mut lufs_m: Option<f32> = None;
    let mut lufs_s: Option<f32> = None;
    for p in pts {
        if p.peak_db.is_finite() {
            peak = peak.max(p.peak_db.max(nv_ipc::METER_FLOOR_DB));
        }
        if p.rms_db.is_finite() && p.rms_db > nv_ipc::METER_FLOOR_DB {
            rms_pow += 10f64.powf(f64::from(p.rms_db) / 10.0);
            rms_count += 1;
        }
        if let Some(m) = p.lufs_m.filter(|v| v.is_finite()) {
            let m = m.max(nv_ipc::METER_FLOOR_DB);
            lufs_m = Some(lufs_m.map_or(m, |prev| prev.max(m)));
        }
        if let Some(s) = p.lufs_s.filter(|v| v.is_finite()) {
            let s = s.max(nv_ipc::METER_FLOOR_DB);
            lufs_s = Some(lufs_s.map_or(s, |prev| prev.max(s)));
        }
    }
    let rms = if rms_count > 0 {
        (10.0 * (rms_pow / rms_count as f64).log10() as f32).max(nv_ipc::METER_FLOOR_DB)
    } else {
        nv_ipc::METER_FLOOR_DB
    };
    (peak, rms, lufs_m, lufs_s)
}

fn to_record_marker_kind(kind: StudioMarkerKind) -> MarkerKind {
    match kind {
        StudioMarkerKind::User | StudioMarkerKind::Mistake => MarkerKind::User,
        StudioMarkerKind::TxDropped => MarkerKind::TxDropped,
        StudioMarkerKind::TxBack => MarkerKind::TxBack,
        StudioMarkerKind::Dropout => MarkerKind::Dropout,
        StudioMarkerKind::Pause => MarkerKind::Pause,
        StudioMarkerKind::Soundboard => MarkerKind::Soundboard,
        StudioMarkerKind::Split => MarkerKind::Split,
    }
}

fn from_record_marker_kind(kind: MarkerKind) -> StudioMarkerKind {
    match kind {
        MarkerKind::User => StudioMarkerKind::User,
        MarkerKind::TxDropped => StudioMarkerKind::TxDropped,
        MarkerKind::TxBack => StudioMarkerKind::TxBack,
        MarkerKind::Dropout => StudioMarkerKind::Dropout,
        MarkerKind::Pause => StudioMarkerKind::Pause,
        MarkerKind::Soundboard => StudioMarkerKind::Soundboard,
        MarkerKind::Split => StudioMarkerKind::Split,
    }
}

fn to_record_silence_fill(fill: StudioSilenceFill) -> SilenceFill {
    match fill {
        StudioSilenceFill::RoomTone => SilenceFill::RoomTone,
        StudioSilenceFill::Digital => SilenceFill::Digital,
    }
}

fn from_record_silence_fill(fill: SilenceFill) -> StudioSilenceFill {
    match fill {
        SilenceFill::RoomTone => StudioSilenceFill::RoomTone,
        SilenceFill::Digital => StudioSilenceFill::Digital,
    }
}

fn to_take_summary(s: &nv_record::TakeSummary, stopped_iso: Option<&str>) -> StudioTakeSummary {
    StudioTakeSummary {
        id: s.id.clone(),
        name: s.name.clone(),
        path: s.path.clone(),
        started_iso: s.started_iso.clone(),
        stopped_iso: stopped_iso
            .map(str::to_owned)
            .or_else(|| s.stopped.map(|t| t.to_iso())),
        rate: s.rate,
        frames: s.frames,
        duration_secs: s.duration_secs,
        edited_frames: s.edited_frames,
        edited_duration_secs: s.edited_duration_secs,
        channels: s.channels,
        tracks: s
            .tracks
            .iter()
            .map(|t| StudioTrackInfo {
                name: t.name.clone(),
                file: t.file.clone(),
                channels: t.channels,
                sample_format: match t.sample_format {
                    SampleFormat::Pcm24 => "i24".to_owned(),
                    SampleFormat::Float32 => "f32".to_owned(),
                },
                frames: t.frames,
                size_bytes: t.size_bytes,
                exists: t.exists,
            })
            .collect(),
        state: match s.state {
            TakeState::Recording => StudioTakeState::Recording,
            TakeState::Complete => StudioTakeState::Complete,
            TakeState::Recovered => StudioTakeState::Recovered,
        },
        size_bytes: s.size_bytes,
        marker_count: s.marker_count,
        pause_count: s.pause_count,
        has_edits: s.has_edits,
        edits_version: s.edits_version,
    }
}

fn to_edit_state(edits: &EditList, total_frames: u64) -> StudioEditState {
    let st = edits.state();
    StudioEditState {
        version: edits.version(),
        edited_frames: edits.edited_len(total_frames),
        cuts: st
            .cuts
            .iter()
            .map(|c| StudioCut {
                id: c.id.clone(),
                from: c.from,
                to: c.to,
                why: c.why.clone(),
                by: from_record_caller(c.by),
                step: c.step,
            })
            .collect(),
        silences: st
            .silences
            .iter()
            .map(|s| StudioSilenceEntry {
                id: s.id.clone(),
                track: s.track.clone(),
                from: s.from,
                to: s.to,
                fill: from_record_silence_fill(s.fill),
            })
            .collect(),
        shifts: st
            .nudges
            .iter()
            .map(|n| StudioTrackShift {
                track: n.track.clone(),
                samples: n.samples,
            })
            .collect(),
        parts: st
            .parts
            .iter()
            .map(|p| StudioPart {
                at: p.at,
                name: p.name.clone(),
                plays_at: p.plays_at,
            })
            .collect(),
        gains: edits
            .gains()
            .iter()
            .map(|g| StudioGain {
                id: g.id.clone(),
                track: g.track.clone(),
                from_frame: g.from,
                to_frame: g.to,
                gain_db: g.gain_db(),
                fade_ms: g.fade_ms,
                why: g.why.clone(),
            })
            .collect(),
    }
}

/// True when `out` is the approved folder `known` itself, or a folder inside it with no hidden
/// (`.name`) folder on the way (F19): an approved Music folder lets the assistant write to
/// `Music/Podcast`, never to `Music/.config`.
fn export_dir_within(out: &Path, known: &Path) -> bool {
    let Ok(rest) = out.strip_prefix(known) else {
        return false;
    };
    rest.components().all(|c| match c {
        Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
        _ => false,
    })
}

/// Keeps a note for the person when the takes per script line could not be saved (F37): the
/// recording is safe, but "Choose take" would miss the newest takes.
fn note_line_takes_saved<E: std::fmt::Display>(notes: &mut Vec<String>, saved: Result<(), E>) {
    if let Err(e) = saved {
        notes.push(format!(
            "The takes per script line could not be saved ({e}). The recording itself is safe; \
             \"Choose take\" may miss the newest takes."
        ));
    }
}

fn edit_error_response(e: nv_record::Error) -> Response {
    match e {
        nv_record::Error::VersionMismatch { .. } => {
            err("The edits changed since you read them. Read them again.")
        }
        other => err(other.to_string()),
    }
}

fn to_edit_step(step: &nv_record::edits::Step) -> StudioEditStep {
    StudioEditStep {
        id: step.id,
        by: from_record_caller(step.by),
        label: step.label.clone(),
        tool: step.tool.clone(),
        time: step.time.clone(),
        change_count: step.changes.len(),
        reverted: step.reverted,
    }
}

fn to_dsp_listen_stage(stage: MixerStage) -> Option<nv_dsp::ListenStage> {
    match stage {
        MixerStage::PopGuard => Some(nv_dsp::ListenStage::PopGuard),
        MixerStage::NoiseReduction => Some(nv_dsp::ListenStage::NoiseReduction),
        MixerStage::DeEsser => Some(nv_dsp::ListenStage::DeEsser),
        _ => None,
    }
}

fn engine_device_and_channel(channel: &str) -> (&str, u16) {
    if let Some(dev) = channel.strip_suffix("/tx1") {
        (dev, 0)
    } else if let Some(dev) = channel.strip_suffix("/tx2") {
        (dev, 1)
    } else {
        (channel, 0)
    }
}

fn to_ipc_stage(s: StageId) -> MixerStage {
    match s {
        StageId::Trim => MixerStage::Trim,
        StageId::HighPass => MixerStage::HighPass,
        StageId::PopGuard => MixerStage::PopGuard,
        StageId::NoiseReduction => MixerStage::NoiseReduction,
        StageId::Gate => MixerStage::Gate,
        StageId::Compressor => MixerStage::Compressor,
        StageId::DeEsser => MixerStage::DeEsser,
        StageId::VoiceEq => MixerStage::VoiceEq,
        StageId::Body => MixerStage::Body,
        StageId::Shine => MixerStage::Shine,
        StageId::MixLimiter => MixerStage::MixLimiter,
    }
}

fn from_ipc_stage(s: MixerStage) -> StageId {
    match s {
        MixerStage::Trim => StageId::Trim,
        MixerStage::HighPass => StageId::HighPass,
        MixerStage::PopGuard => StageId::PopGuard,
        MixerStage::NoiseReduction => StageId::NoiseReduction,
        MixerStage::Gate => StageId::Gate,
        MixerStage::Compressor => StageId::Compressor,
        MixerStage::DeEsser => StageId::DeEsser,
        MixerStage::VoiceEq => StageId::VoiceEq,
        MixerStage::Body => StageId::Body,
        MixerStage::Shine => StageId::Shine,
        MixerStage::MixLimiter => StageId::MixLimiter,
    }
}

fn to_mixer_param(info: &nv_dsp::ParamInfo, value: f32, writable: bool) -> MixerParam {
    MixerParam {
        id: info.id.to_owned(),
        stage: to_ipc_stage(info.stage),
        key: info.key.to_owned(),
        label: info.label.to_owned(),
        unit: match info.unit {
            nv_dsp::Unit::Db => MixerUnit::Db,
            nv_dsp::Unit::Dbfs => MixerUnit::Dbfs,
            nv_dsp::Unit::Hz => MixerUnit::Hz,
            nv_dsp::Unit::Ms => MixerUnit::Ms,
            nv_dsp::Unit::Percent => MixerUnit::Percent,
            nv_dsp::Unit::Ratio => MixerUnit::Ratio,
            nv_dsp::Unit::Q => MixerUnit::Q,
            nv_dsp::Unit::DbPerOctave => MixerUnit::DbPerOctave,
            nv_dsp::Unit::Switch => MixerUnit::Switch,
        },
        min: info.min,
        max: info.max,
        step: info.step,
        default: info.default,
        scale: match info.scale {
            nv_dsp::Scale::Linear => MixerScale::Linear,
            nv_dsp::Scale::Log => MixerScale::Log,
        },
        stepped: info.stepped,
        simple: info.simple,
        value,
        writable,
        max_step_per_call: None,
    }
}

fn to_voice_preset_summary(entry: &VoicePresetEntry) -> VoicePresetSummary {
    voice_preset_to_summary(&entry.preset, entry.is_built_in())
}

fn voice_preset_to_summary(vp: &nv_dsp::VoicePreset, builtin: bool) -> VoicePresetSummary {
    let params = all_params()
        .filter(|p| p.stage != StageId::MixLimiter)
        .filter_map(|p| {
            vp.chain.get(p.id).map(|value| MixerParamValue {
                id: p.id.to_owned(),
                value,
            })
        })
        .collect();
    VoicePresetSummary {
        id: vp.id.clone(),
        name: vp.name.clone(),
        style: vp.style.clone(),
        builtin,
        target: match vp.target {
            LoudnessTarget::FollowExport => StudioLoudnessTarget::FollowExport,
            LoudnessTarget::Lufs {
                integrated_lufs,
                mono_lufs,
                tolerance_lu,
                true_peak_max_db,
            } => StudioLoudnessTarget::Lufs {
                integrated_lufs,
                mono_lufs,
                tolerance_lu,
                true_peak_max_db,
            },
            LoudnessTarget::Rms {
                rms_db,
                rms_min_db,
                rms_max_db,
                peak_max_db,
                noise_floor_max_db,
            } => StudioLoudnessTarget::Rms {
                rms_db,
                rms_min_db,
                rms_max_db,
                peak_max_db,
                noise_floor_max_db,
            },
        },
        params,
    }
}

fn allow_prompter_broadcast(
    st: &mut StudioState,
    urgent: bool,
    throttled_change: bool,
    now: Instant,
) -> bool {
    let due = urgent
        || (throttled_change
            && st
                .last_prompter_broadcast_at
                .is_none_or(|t| now.duration_since(t) >= PROMPTER_WORD_BROADCAST_INTERVAL));
    if due {
        st.last_prompter_broadcast_at = Some(now);
    }
    due
}

fn to_ipc_follow_state(s: ScriptFollowState) -> FollowState {
    match s {
        ScriptFollowState::VoiceOnly => FollowState::VoiceOnly,
        ScriptFollowState::Following => FollowState::Following,
        ScriptFollowState::Lagging => FollowState::Lagging,
    }
}

fn push_i16_ring(ring: &mut VecDeque<i16>, samples: &[i16]) {
    if samples.len() >= FOLLOW_RING_SAMPLES {
        ring.clear();
        ring.extend(
            samples[samples.len() - FOLLOW_RING_SAMPLES..]
                .iter()
                .copied(),
        );
        return;
    }
    let overflow = (ring.len() + samples.len()).saturating_sub(FOLLOW_RING_SAMPLES);
    for _ in 0..overflow {
        ring.pop_front();
    }
    ring.extend(samples.iter().copied());
}

fn push_follow_f32_to_ring(
    ring: &mut VecDeque<i16>,
    phase: &mut f64,
    buf: &[f32],
    channels: usize,
    rate: u32,
) {
    if buf.is_empty() || channels == 0 || rate == 0 {
        return;
    }
    let frames = buf.len() / channels;
    if frames == 0 {
        return;
    }
    let mono = |idx: usize| -> f32 {
        let base = idx * channels;
        let sum: f32 = buf[base..base + channels].iter().copied().sum();
        sum / channels as f32
    };
    let step = f64::from(rate) / 16_000.0;
    let mut pos = *phase;
    let mut chunk = Vec::with_capacity(((frames as f64 / step).ceil() as usize).max(1));
    while pos < frames as f64 {
        let idx0 = pos as usize;
        let frac = (pos - idx0 as f64) as f32;
        let s0 = mono(idx0);
        let s1 = if idx0 + 1 < frames {
            mono(idx0 + 1)
        } else {
            s0
        };
        let sample = (s0 + (s1 - s0) * frac).clamp(-1.0, 1.0);
        chunk.push((sample * 32_767.0).round() as i16);
        pos += step;
    }
    *phase = pos - frames as f64;
    push_i16_ring(ring, &chunk);
}

fn to_ipc_prompter_mode(m: ScriptPrompterMode) -> PrompterMode {
    match m {
        ScriptPrompterMode::Manual => PrompterMode::Manual,
        ScriptPrompterMode::FixedSpeed => PrompterMode::FixedSpeed,
        ScriptPrompterMode::FollowVoice => PrompterMode::FollowVoice,
    }
}

fn from_ipc_prompter_mode(m: PrompterMode) -> ScriptPrompterMode {
    match m {
        PrompterMode::Manual => ScriptPrompterMode::Manual,
        PrompterMode::FixedSpeed => ScriptPrompterMode::FixedSpeed,
        PrompterMode::FollowVoice => ScriptPrompterMode::FollowVoice,
    }
}

/// The engine's A/B slot for a mixer slot.
fn engine_ab(slot: MixerSlot) -> nv_audio::proto::AbSlot {
    match slot {
        MixerSlot::A => nv_audio::proto::AbSlot::A,
        MixerSlot::B => nv_audio::proto::AbSlot::B,
    }
}

/// Everything the engine needs to run a strip as the service holds it: both A/B slots, so the
/// one that is not selected is right too after the engine restarted (F2), then the selected
/// slot, Compare and Listen. Gives the engine device and the commands in order.
fn strip_engine_commands(ch: &ChannelStrip) -> (String, Vec<EngineCommand>) {
    let (dev_ref, channel) = engine_device_and_channel(&ch.channel);
    let device = dev_ref.to_owned();
    let set_chain = |settings: ChainSettings, slot: MixerSlot| EngineCommand::SetChain {
        device: device.clone(),
        channel,
        settings,
        slot: Some(engine_ab(slot)),
    };
    let commands = vec![
        set_chain(ch.slot_a, MixerSlot::A),
        set_chain(ch.slot_b, MixerSlot::B),
        EngineCommand::SelectSlot {
            device: device.clone(),
            channel,
            slot: engine_ab(ch.slot),
        },
        EngineCommand::SetCompare {
            device: device.clone(),
            channel,
            on: ch.compare,
        },
        EngineCommand::SetListen {
            device: device.clone(),
            channel,
            stage: ch.listen_stage.and_then(to_dsp_listen_stage),
        },
    ];
    (device, commands)
}

/// The mix limiter as the engine takes it: the "Limit at …" switch and the ceiling reach
/// `Mix.wav` too (night decision 2, F3).
fn mix_limiter_command(limiter: &nv_dsp::StageSetting<nv_dsp::LimiterParams>) -> EngineCommand {
    EngineCommand::SetMixLimiter {
        params: limiter.params,
        enabled: limiter.enabled,
    }
}

/// The step limit of [`check_agent_mixer_step`] for every strip parameter a saved preset would
/// change, and for the mix limiter ceiling it brings (F12). Values of a stage the preset leaves
/// off do not sound, so they are not checked; switches have no step limit.
fn check_agent_preset_steps(
    current: &ChainSettings,
    preset: &ChainSettings,
    current_ceiling_db: f32,
    preset_ceiling_db: f32,
) -> Result<(), String> {
    for info in nv_dsp::all_params() {
        if info.stage == StageId::MixLimiter {
            if info.id == "mix-limiter.ceiling" {
                check_agent_mixer_step(info, current_ceiling_db, preset_ceiling_db)?;
            }
            continue;
        }
        if !preset.is_enabled(info.stage) {
            continue;
        }
        let (Some(from), Some(to)) = (current.get(info.id), preset.get(info.id)) else {
            continue;
        };
        check_agent_mixer_step(info, from, to)?;
    }
    Ok(())
}

fn check_agent_mixer_step(
    info: &nv_dsp::ParamInfo,
    current: f32,
    target: f32,
) -> Result<(), String> {
    if !target.is_finite() {
        return Err(format!(
            "{} ({}) was not changed: target must be a finite number.",
            info.label, info.id
        ));
    }
    let limit = match info.unit {
        nv_dsp::Unit::Switch => return Ok(()),
        nv_dsp::Unit::Db | nv_dsp::Unit::Dbfs => 6.0_f32.max(info.step),
        _ => ((info.max - info.min) * 0.10).max(info.step),
    };
    let clamped = target.clamp(info.min, info.max);
    if (clamped - current).abs() <= limit + 1e-3 {
        return Ok(());
    }
    Err(format!(
        "{} ({}) was not changed: an assistant may move it at most {} per call (from {} to {}).",
        info.label, info.id, limit, current, clamped
    ))
}

fn normalize_export_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("Export directory path cannot be empty.".to_owned());
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => clean.push(p.as_os_str()),
            Component::RootDir => clean.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "Export directory {} must not contain '..' path traversal.",
                    path.display()
                ));
            }
            Component::Normal(seg) => clean.push(seg),
        }
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = clean.as_path();
    while fs::symlink_metadata(probe).is_err() {
        let Some(name) = probe.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    let mut resolved = fs::canonicalize(probe).map_err(|e| {
        format!(
            "Export directory {} could not be resolved at {}: {e}",
            path.display(),
            probe.display()
        )
    })?;
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

fn has_hidden_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        std::path::Component::Normal(os) => os.to_str().is_some_and(|s| s.starts_with('.')),
        _ => false,
    })
}

fn validate_script_path(path: &Path, by: StudioCaller) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    validate_script_path_in(path, by, home.as_deref())
}

fn validate_script_path_in(
    path: &Path,
    by: StudioCaller,
    home_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err("Script path must be an absolute path.".to_owned());
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Script path must not contain '..' components.".to_owned());
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.starts_with('.'))
    {
        return Err("Hidden script files are not allowed.".to_owned());
    }
    let has_script_ext = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "txt" | "md" | "markdown"))
    };
    if !has_script_ext(path) {
        return Err("Script file must have a .txt or .md extension.".to_owned());
    }
    let canonical = fs::canonicalize(path)
        .map_err(|e| format!("Could not access script file {}: {e}", path.display()))?;
    if !canonical.is_file() {
        return Err(format!(
            "Script path {} is not a regular file.",
            canonical.display()
        ));
    }
    if canonical
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.starts_with('.'))
    {
        return Err("Hidden script files are not allowed.".to_owned());
    }
    if !has_script_ext(&canonical) {
        return Err("Script file must have a .txt or .md extension.".to_owned());
    }

    if by == StudioCaller::Agent {
        let home_path =
            home_dir.ok_or_else(|| "HOME is not set; cannot verify script path.".to_owned())?;
        let home_canon = fs::canonicalize(home_path).map_err(|e| {
            format!(
                "HOME directory {} could not be resolved: {e}",
                home_path.display()
            )
        })?;
        if let Ok(raw_rel) = path.strip_prefix(home_path)
            && has_hidden_component(raw_rel)
        {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
        if let Ok(raw_rel) = path.strip_prefix(&home_canon)
            && has_hidden_component(raw_rel)
        {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
        let rel = canonical.strip_prefix(&home_canon).map_err(|_| {
            "The assistant can only load scripts inside your home directory.".to_owned()
        })?;
        if has_hidden_component(rel) {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
    } else {
        let in_temp = fs::canonicalize(std::env::temp_dir())
            .ok()
            .is_some_and(|tmp| canonical.starts_with(tmp));
        if !in_temp && has_hidden_component(&canonical) {
            return Err("Hidden files and folders are not allowed for scripts.".to_owned());
        }
    }

    Ok(canonical)
}

fn line_has_manual_pause(script: &Script, line_idx: usize) -> bool {
    let Some(line) = script.lines.get(line_idx) else {
        return false;
    };
    if line
        .segments
        .iter()
        .any(|s| matches!(s, nv_script::LineSegment::Pause(k) if k.is_manual()))
    {
        return true;
    }
    let mut seen_line = false;
    for item in &script.items {
        match item {
            ScriptItem::Line { index } if *index == line_idx => seen_line = true,
            ScriptItem::Line { .. } if seen_line => break,
            ScriptItem::Pause(p) if seen_line && p.kind.is_manual() => return true,
            _ => {}
        }
    }
    false
}

fn map_line_segments(segments: &[LineSegment]) -> Vec<StudioScriptSegment> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        match seg {
            LineSegment::Text { text, emphasis } => {
                if *emphasis == Emphasis::None {
                    out.push(StudioScriptSegment::Text { text: text.clone() });
                } else {
                    out.push(StudioScriptSegment::Emphasis { text: text.clone() });
                }
            }
            LineSegment::Pause(PauseKind::Breath) => {
                out.push(StudioScriptSegment::BreathPause);
            }
            LineSegment::Pause(PauseKind::Timed { duration_ms }) => {
                out.push(StudioScriptSegment::TimedPause {
                    secs: *duration_ms as f32 / 1000.0,
                });
            }
            LineSegment::Pause(PauseKind::Manual | PauseKind::Break) => {}
            LineSegment::Note(text) => {
                out.push(StudioScriptSegment::Direction { text: text.clone() });
            }
        }
    }
    out
}

fn build_studio_script(
    sidecar: &ScriptSidecar,
    source_path: Option<&Path>,
    wpm: u16,
) -> StudioScript {
    let sections = sidecar
        .script
        .sections
        .iter()
        .map(|s| StudioScriptSection {
            index: s.index,
            level: s.level,
            title: s.title.clone(),
            first_line: s.first_line,
        })
        .collect();
    let mut lines: Vec<StudioScriptLine> = sidecar
        .script
        .lines
        .iter()
        .map(|l| StudioScriptLine {
            id: l.id.0.clone(),
            index: l.index,
            section_index: l.section_index,
            section: l.section.clone(),
            speaker: l.speaker.clone(),
            text: l.text.clone(),
            word_count: l.word_count,
            notes: l.notes.clone(),
            has_manual_pause: line_has_manual_pause(&sidecar.script, l.index),
            segments: map_line_segments(&l.segments),
        })
        .collect();

    // Attach standalone `>` directions and standalone timed/breath pauses from `script.items`.
    if !lines.is_empty() {
        let mut pending_leading_dirs: Vec<StudioScriptSegment> = Vec::new();
        let mut last_line_idx: Option<usize> = None;
        for item in &sidecar.script.items {
            match item {
                ScriptItem::Note(n) => {
                    pending_leading_dirs.push(StudioScriptSegment::Direction {
                        text: n.text.clone(),
                    });
                }
                ScriptItem::Pause(p) => {
                    let seg = match p.kind {
                        PauseKind::Breath => Some(StudioScriptSegment::BreathPause),
                        PauseKind::Timed { duration_ms } => Some(StudioScriptSegment::TimedPause {
                            secs: duration_ms as f32 / 1000.0,
                        }),
                        PauseKind::Manual | PauseKind::Break => None,
                    };
                    if let Some(seg) = seg {
                        if let Some(idx) = last_line_idx {
                            if let Some(line) = lines.get_mut(idx) {
                                line.segments.push(seg);
                            }
                        } else {
                            pending_leading_dirs.push(seg);
                        }
                    }
                }
                ScriptItem::Line { index } => {
                    if !pending_leading_dirs.is_empty()
                        && let Some(line) = lines.get_mut(*index)
                    {
                        let mut combined = std::mem::take(&mut pending_leading_dirs);
                        combined.append(&mut line.segments);
                        line.segments = combined;
                    }
                    last_line_idx = Some(*index);
                }
                ScriptItem::Section { .. } => {}
            }
        }
        if !pending_leading_dirs.is_empty()
            && let Some(last) = lines.last_mut()
        {
            last.segments.extend(pending_leading_dirs);
        }
    }

    StudioScript {
        title: sidecar.title.clone(),
        path: source_path.map(Path::to_path_buf),
        sections,
        lines,
        total_words: sidecar.script.total_words,
        estimated_secs: sidecar.script.estimated_duration_secs(wpm),
    }
}

/// The script a take was recorded with and its line takes, when it has one.
fn load_take_script(dir: &Path) -> Result<Option<ScriptSidecar>, String> {
    if !has_script_sidecar(dir) {
        return Ok(None);
    }
    let summary = inspect_take(dir).map_err(|e| format!("Could not inspect take: {e}"))?;
    let journal = Journal::read(dir).map_err(|e| format!("Could not read take journal: {e}"))?;
    ScriptSidecar::load_from_take_dir_with_journal(dir, &journal, Some(summary.frames))
        .map(Some)
        .map_err(|e| format!("Could not load script sidecar: {e}"))
}

const _: () = assert!(nv_ipc::MIN_LINE_FRAMES == nv_script::MIN_READING_FRAMES);

/// The files of an export of each script line.
fn line_ranges(sidecar: &ScriptSidecar) -> Vec<nv_export::NamedRange> {
    sidecar
        .chosen_lines()
        .into_iter()
        .map(|l| nv_export::NamedRange {
            number: l.number,
            from: l.from,
            to: l.to,
            name: nv_ipc::line_title(&l.text),
        })
        .collect()
}

fn cut_unused_takes(
    dir: &Path,
    sidecar: &ScriptSidecar,
    now: nv_record::CivilTime,
) -> nv_record::Result<()> {
    let mut journal = Journal::read(dir)?;
    let mut edits = EditList::open(dir, journal.rate)?;
    let cuts: Vec<(u64, u64)> = edits.state().cuts.iter().map(|c| (c.from, c.to)).collect();
    let unused = nv_ipc::UnusedTakes::find(&line_takes_groups(sidecar, journal.rate), &cuts);
    if unused.ranges.is_empty() {
        return Ok(());
    }
    let cut = |&(from, to): &(u64, u64)| nv_record::Op::Cut {
        from,
        to,
        why: "retake".into(),
    };
    let ops: Vec<nv_record::Op> = unused.ranges.iter().map(cut).collect();
    let before = edits.version();
    let by = RecordCaller::User;
    edits.apply_with_tool(by, &unused.label(), Some("unused-takes"), &ops, None, now)?;
    // The take was stopped with these cuts: it can be continued as before.
    if journal.edits_version == Some(before) {
        journal.edits_version = Some(edits.version());
        journal.write(dir)?;
    }
    Ok(())
}

fn load_line_takes_groups(dir: &Path) -> Result<Vec<LineTakesGroup>, String> {
    let summary = inspect_take(dir).map_err(|e| format!("Could not inspect take: {e}"))?;
    let sidecar = load_take_script(dir)?;
    Ok(sidecar.map_or_else(Vec::new, |s| line_takes_groups(&s, summary.rate)))
}

fn line_takes_groups(sidecar: &ScriptSidecar, rate: u32) -> Vec<LineTakesGroup> {
    let rate = f64::from(rate.max(1));
    sidecar
        .script
        .lines
        .iter()
        .map(|line| {
            let takes = sidecar
                .take_store
                .get(&line.id)
                .map(|g| {
                    g.takes
                        .iter()
                        .map(|t| LineTake {
                            take_no: t.take_number,
                            from_frame: t.from,
                            to_frame: t.to,
                            duration_secs: t.frame_len() as f64 / rate,
                            chosen: t.selected,
                        })
                        .collect()
                })
                .unwrap_or_default();
            LineTakesGroup {
                line_id: line.id.0.clone(),
                line_index: line.index,
                text: line.text.clone(),
                takes,
            }
        })
        .collect()
}

/// The number in a job id like `clean-12`, for ordering.
fn analysis_job_number(id: &str) -> u64 {
    id.rsplit('-')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn pick_primary_track(summary: &nv_record::TakeSummary) -> Result<(String, PathBuf), String> {
    let track = summary
        .tracks
        .iter()
        .find(|t| t.exists && t.name.eq_ignore_ascii_case("mix"))
        .or_else(|| summary.tracks.iter().find(|t| t.exists))
        .ok_or_else(|| "Take has no existing track WAV files.".to_owned())?;
    Ok((track.name.clone(), summary.path.join(&track.file)))
}

fn load_edited_audio_buf(
    dir: &Path,
    journal: &Journal,
    summary: &nv_record::TakeSummary,
    track_name: &str,
    wav_path: &Path,
    edits: &EditList,
) -> Result<AudioBuf, String> {
    let state = edits.state();
    if state.cuts.is_empty()
        && state.silences.is_empty()
        && state.nudges.is_empty()
        && state.gains.is_empty()
    {
        return AudioBuf::read_wav(wav_path).map_err(|e| e.to_string());
    }
    let plan = edits.plan_take(summary.frames, &[track_name]);
    if plan.frames == 0 {
        return Err("Edited take has zero frames.".to_owned());
    }
    let mut ctl = nv_export::Control::none();
    let assembly = AssemblyOptions {
        gains: (!state.gains.is_empty()).then(|| state.clone()),
        ..AssemblyOptions::default()
    };
    let audio =
        assemble_part_plan(dir, journal, &plan, &assembly, &mut ctl).map_err(|e| e.to_string())?;
    AudioBuf::new(audio.sample_rate, audio.channels, audio.samples).map_err(|e| e.to_string())
}

fn resolve_frame_range(
    from: Option<u64>,
    to: Option<u64>,
    total_frames: u64,
) -> Result<Option<(u64, u64)>, String> {
    match (from, to) {
        (None, None) => Ok(None),
        (Some(f), Some(t)) => {
            if f > t || t > total_frames {
                return Err(format!(
                    "Frame range [{f}, {t}) is out of bounds for {total_frames} frames."
                ));
            }
            Ok(Some((f, t)))
        }
        (Some(f), None) => {
            if f > total_frames {
                return Err(format!(
                    "Start frame {f} is out of bounds for {total_frames} frames."
                ));
            }
            Ok(Some((f, total_frames)))
        }
        (None, Some(t)) => {
            if t > total_frames {
                return Err(format!(
                    "End frame {t} is out of bounds for {total_frames} frames."
                ));
            }
            Ok(Some((0, t)))
        }
    }
}

fn clamp_mixer_param(id: &str, value: f32) -> MixerParamValue {
    let clamped = match param_info(id) {
        Some(info) => value.clamp(info.min, info.max),
        None => value,
    };
    MixerParamValue {
        id: id.to_owned(),
        value: clamped,
    }
}

fn match_voice_suggested_params(plan: &nv_clean::MatchVoicePlan) -> Vec<MixerParamValue> {
    vec![
        clamp_mixer_param("voice-eq.enabled", 1.0),
        clamp_mixer_param("voice-eq.warmth", plan.voice_eq.warmth_db),
        clamp_mixer_param("voice-eq.warmth-freq", plan.voice_eq.warmth_hz),
        clamp_mixer_param("voice-eq.mud-cut", plan.voice_eq.mud_cut_db),
        clamp_mixer_param("voice-eq.mud-cut-freq", plan.voice_eq.mud_cut_hz),
        clamp_mixer_param("voice-eq.mud-cut-q", plan.voice_eq.mud_cut_q),
        clamp_mixer_param("voice-eq.presence", plan.voice_eq.presence_db),
        clamp_mixer_param("voice-eq.presence-freq", plan.voice_eq.presence_hz),
        clamp_mixer_param("voice-eq.presence-q", plan.voice_eq.presence_q),
        clamp_mixer_param("voice-eq.air", plan.voice_eq.air_db),
        clamp_mixer_param("voice-eq.air-freq", plan.voice_eq.air_hz),
        clamp_mixer_param("trim.gain", plan.level_offset_db),
    ]
}

fn caller_to_pause_origin(by: StudioCaller) -> PauseOrigin {
    match by {
        StudioCaller::User => PauseOrigin::You,
        StudioCaller::Agent => PauseOrigin::Assistant,
    }
}

fn run_pending_ttl_timer(weak: std::sync::Weak<Service>) {
    let studio = {
        let Some(svc) = weak.upgrade() else {
            return;
        };
        svc.studio_arc()
    };
    loop {
        let mut st = lock(&studio.state);
        if st.shutting_down {
            st.pending_timer_active = false;
            return;
        }
        let expired = st.prune_expired_pending();
        if !expired.is_empty() {
            let remaining = st.active_pending();
            drop(st);
            if let Some(svc) = weak.upgrade() {
                svc.emit_expired_pending(expired, &remaining);
            } else {
                return;
            }
            continue;
        }
        let Some(deadline) = st.pending.iter().map(|e| e.created + e.ttl).min() else {
            st.pending_timer_active = false;
            return;
        };
        let now = Instant::now();
        if deadline <= now {
            drop(st);
            continue;
        }
        let wait = deadline.saturating_duration_since(now);
        let (guard, _) = studio
            .pending_cv
            .wait_timeout(st, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(guard);
    }
}

fn run_count_in_timer(weak: std::sync::Weak<Service>) {
    let (studio, devices) = {
        let Some(svc) = weak.upgrade() else {
            return;
        };
        (svc.studio_arc(), svc.studio_devices())
    };
    loop {
        let mut st = lock(&studio.state);
        if st.shutting_down {
            st.count_in_timer_active = false;
            return;
        }
        let Some(until) = st.count_in_until else {
            st.count_in_timer_active = false;
            return;
        };
        let now = Instant::now();
        if now >= until {
            st.count_in_until = None;
            let status = (st.active_transport_state() == TransportState::Recording)
                .then(|| st.status_snapshot(&devices));
            if status.is_some() {
                st.prompter_last_tick = Some(Instant::now());
            }
            st.count_in_timer_active = false;
            drop(st);
            if let Some(status) = status
                && let Some(svc) = weak.upgrade()
            {
                svc.sync_prompter_timer();
                svc.broadcast(&Event::StudioTransportChanged {
                    status: Box::new(status),
                });
            }
            return;
        }
        let wait = until.saturating_duration_since(now);
        let (guard, _) = studio
            .count_in_cv
            .wait_timeout(st, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(guard);
    }
}

fn should_run_prompter_fixed_timer(st: &StudioState) -> bool {
    !st.shutting_down
        && st.active_transport_state() == TransportState::Recording
        && !st.count_in_state().0
        && st.prompter_mode == ScriptPrompterMode::FixedSpeed
        && st
            .prompter
            .as_ref()
            .is_some_and(|p| p.ms_until_next_fixed_event().is_some())
}

fn run_prompter_fixed_timer(weak: std::sync::Weak<Service>) {
    let studio = {
        let Some(svc) = weak.upgrade() else {
            return;
        };
        svc.studio_arc()
    };
    loop {
        let transition = {
            let mut st = lock(&studio.state);
            if !should_run_prompter_fixed_timer(&st) {
                st.prompter_timer_active = false;
                st.prompter_last_tick = None;
                return;
            }
            let Some(wait_ms) = st
                .prompter
                .as_ref()
                .and_then(Prompter::ms_until_next_fixed_event)
            else {
                st.prompter_timer_active = false;
                st.prompter_last_tick = None;
                return;
            };
            let last = *st.prompter_last_tick.get_or_insert_with(Instant::now);
            let elapsed_ms = last.elapsed().as_millis() as u64;
            if elapsed_ms >= wait_ms {
                st.prompter_last_tick = Some(Instant::now());
                let before = st.prompter_state();
                let (prev_line, events, next_line_opt) = {
                    let p = st.prompter.as_mut().expect("checked");
                    let prev = p.current_line().cloned();
                    let evs = p.tick(elapsed_ms.max(1));
                    let next = p.current_line().cloned();
                    (prev, evs, next)
                };
                let after = st.prompter_state();
                let changed = before.line_index != after.line_index
                    || before.waiting_for_manual_pause != after.waiting_for_manual_pause
                    || before.current_take_no != after.current_take_no
                    || before.mode != after.mode
                    || before.wpm != after.wpm;
                let action = Service::process_prompter_events(
                    &mut st,
                    prev_line.as_ref(),
                    next_line_opt.as_ref(),
                    &events,
                    StudioCaller::User,
                );
                Some((action, changed))
            } else {
                let sleep_dur = Duration::from_millis((wait_ms - elapsed_ms).max(1));
                let (guard, _) = studio
                    .prompter_cv
                    .wait_timeout(st, sleep_dur)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(guard);
                None
            }
        };
        if let Some((action, changed)) = transition {
            let Some(svc) = weak.upgrade() else {
                return;
            };
            let _ = svc.finish_prompter_transition(action, changed);
        }
    }
}

// ----- Non-destructive version staging & strength blending for playback and export -----

struct StageDirGuard {
    dir: PathBuf,
}

impl StageDirGuard {
    fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Linearly blends `original` and `enhanced` PCM (`original + strength * (enhanced - original)`),
/// scaled by `gain_lin`. At `strength == 0.0` (or `NaN`) and `gain_lin == 1.0`, `out` equals
/// `original` bit for bit; at `strength == 1.0` and `gain_lin == 1.0`, `out` equals `enhanced`
/// bit for bit.
pub(crate) fn blend_pcm_samples(
    original: &[f32],
    enhanced: &[f32],
    strength: f32,
    gain_lin: f32,
    out: &mut [f32],
) {
    let s = if strength.is_nan() {
        0.0
    } else {
        strength.clamp(0.0, 1.0)
    };
    let unity = (gain_lin - 1.0).abs() < 1e-6;
    for ((dst, &orig), &enh) in out.iter_mut().zip(original).zip(enhanced) {
        let mixed = if s == 0.0 {
            orig
        } else if s == 1.0 {
            enh
        } else {
            orig + s * (enh - orig)
        };
        *dst = if unity { mixed } else { mixed * gain_lin };
    }
}

fn preview_ab_gain_db(aud: &crate::processing::PreviewAuditionState) -> f32 {
    if !aud.loudness_matched {
        return 0.0;
    }
    let (Some(orig), Some(enh)) = (aud.orig_lufs, aud.enh_lufs) else {
        return 0.0;
    };
    if !(orig.is_finite() && enh.is_finite()) || orig <= -70.0 || enh <= -70.0 {
        return 0.0;
    }
    let s = if aud.strength.is_nan() {
        0.0
    } else {
        aud.strength.clamp(0.0, 1.0)
    };
    let eff_enh = orig + (enh - orig) * f64::from(s);
    if aud.enhanced && eff_enh > orig {
        ((orig - eff_enh) as f32).clamp(-24.0, 0.0)
    } else if !aud.enhanced && orig > eff_enh {
        ((eff_enh - orig) as f32).clamp(-24.0, 0.0)
    } else {
        0.0
    }
}

fn symlink_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(not(unix))]
    {
        fs::copy(src, dst).map(|_| ())
    }
}

fn write_blended_track_wav(
    original: &Path,
    enhanced: Option<&Path>,
    output: &Path,
    strength: f32,
    gain_db: f32,
    preview_span: Option<(u64, u64, &Path)>,
) -> Result<(), String> {
    let mut orig_reader =
        nv_export::WavReader::open(original).map_err(|e| format!("open original WAV: {e}"))?;
    let rate = orig_reader.sample_rate();
    let channels = orig_reader.channels();
    let total = orig_reader.frames();

    let mut enh_reader = enhanced
        .map(|p| nv_export::WavReader::open(p).map_err(|e| format!("open enhanced WAV: {e}")))
        .transpose()?;
    if let Some(ref er) = enh_reader
        && (er.sample_rate(), er.channels(), er.frames()) != (rate, channels, total)
    {
        return Err(format!(
            "enhanced WAV ({} Hz, {} ch, {} frames) does not match original ({rate} Hz, {channels} ch, {total} frames)",
            er.sample_rate(),
            er.channels(),
            er.frames()
        ));
    }

    let mut prev_reader = preview_span
        .map(|(_, _, p)| {
            nv_export::WavReader::open(p).map_err(|e| format!("open preview WAV: {e}"))
        })
        .transpose()?;

    let mut writer = nv_record::WavWriter::create(
        output,
        nv_record::Format {
            sample_format: nv_record::SampleFormat::Float32,
            channels,
            rate,
        },
        nv_record::BextInfo {
            description: String::new(),
            start: nv_record::CivilTime {
                year: 2026,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            },
            time_reference: 0,
        },
        nv_record::DEFAULT_RF64_LIMIT,
    )
    .map_err(|e| format!("create staged WAV: {e}"))?;

    const BLOCK: u64 = 48_000;
    let gain_lin = nv_dsp::db_to_lin(gain_db);
    let mut done = 0u64;
    let mut out_buf = Vec::new();

    while done < total {
        let n = BLOCK.min(total - done);
        let orig_chunk = orig_reader
            .read_frames(done, n, &mut |_| Ok(()))
            .map_err(|e| format!("read original WAV: {e}"))?;

        if let Some(ref mut er) = enh_reader {
            let enh_chunk = er
                .read_frames(done, n, &mut |_| Ok(()))
                .map_err(|e| format!("read enhanced WAV: {e}"))?;
            out_buf.resize(orig_chunk.samples.len(), 0.0);
            blend_pcm_samples(
                &orig_chunk.samples,
                &enh_chunk.samples,
                strength,
                gain_lin,
                &mut out_buf,
            );
            writer
                .write_f32(&out_buf)
                .map_err(|e| format!("write staged WAV: {e}"))?;
        } else if let (Some((p_from, p_to, _)), Some(pr)) = (preview_span, prev_reader.as_mut()) {
            let chunk_end = done + n;
            let overlap_start = done.max(p_from);
            let overlap_end = chunk_end.min(p_to);
            if overlap_start < overlap_end {
                let ch = usize::from(channels);
                out_buf.resize(orig_chunk.samples.len(), 0.0);
                out_buf.copy_from_slice(&orig_chunk.samples);
                // If non-preview samples also need loudness-match scaling, keep consistent gain over
                // the preview window only (outside preview window, original plays normally).
                let p_off = overlap_start - p_from;
                let p_len = (overlap_end - overlap_start).min(pr.frames().saturating_sub(p_off));
                if p_len > 0 {
                    let prev_chunk = pr
                        .read_frames(p_off, p_len, &mut |_| Ok(()))
                        .map_err(|e| format!("read preview WAV: {e}"))?;
                    let local_start = (overlap_start - done) as usize * ch;
                    let local_end = local_start + p_len as usize * ch;
                    let mut blended = vec![0.0f32; prev_chunk.samples.len()];
                    blend_pcm_samples(
                        &orig_chunk.samples[local_start..local_end],
                        &prev_chunk.samples,
                        strength,
                        gain_lin,
                        &mut blended,
                    );
                    out_buf[local_start..local_end].copy_from_slice(&blended);
                }
                writer
                    .write_f32(&out_buf)
                    .map_err(|e| format!("write staged WAV: {e}"))?;
            } else {
                writer
                    .write_f32(&orig_chunk.samples)
                    .map_err(|e| format!("write staged WAV: {e}"))?;
            }
        } else if (gain_lin - 1.0).abs() >= 1e-6 {
            out_buf.resize(orig_chunk.samples.len(), 0.0);
            for (dst, &s) in out_buf.iter_mut().zip(&orig_chunk.samples) {
                *dst = s * gain_lin;
            }
            writer
                .write_f32(&out_buf)
                .map_err(|e| format!("write staged WAV: {e}"))?;
        } else {
            writer
                .write_f32(&orig_chunk.samples)
                .map_err(|e| format!("write staged WAV: {e}"))?;
        }
        done += n;
    }

    writer
        .finish(&[])
        .map_err(|e| format!("finish staged WAV: {e}"))?;
    Ok(())
}

fn copy_optional_sidecar(take_dir: &Path, stage_dir: &Path, name: &str) -> Result<(), String> {
    let src = take_dir.join(name);
    if src.is_file() {
        symlink_file(&src, &stage_dir.join(name))
            .map_err(|e| format!("link {name} into staging dir: {e}"))?;
    }
    Ok(())
}

fn populate_versioned_dir(
    take_dir: &Path,
    stage_dir: &Path,
    versions: &crate::processing::VersionsFile,
    preview: Option<&crate::processing::PreviewAuditionState>,
) -> Result<(), String> {
    let _ = fs::remove_dir_all(stage_dir);
    fs::create_dir_all(stage_dir).map_err(|e| format!("create staging dir: {e}"))?;

    let mut journal =
        Journal::read(take_dir).map_err(|e| format!("read take.toml for staging: {e}"))?;
    copy_optional_sidecar(take_dir, stage_dir, nv_record::EDITS_FILE)?;
    copy_optional_sidecar(take_dir, stage_dir, ROOM_TONE_FILE)?;

    let preview_gain_db = preview.map_or(0.0, preview_ab_gain_db);
    let preview_active = preview.is_some_and(|p| p.enhanced || preview_gain_db < -1e-4);
    // Soundboard hits taken out of the mix: those versions stand in for the recorded files.
    let hits_removed = hit_removal::active(take_dir);
    // A voice effect is applied to the voices and the mix without those hits, so its version and
    // its preview are used on top of them.
    let fx_preview = preview_active && preview.is_some_and(|p| p.voice_fx);

    for jt in &mut journal.tracks {
        let dst_path = stage_dir.join(&jt.file);
        let without_hits = hits_removed.as_ref().and_then(|a| a.for_track(&jt.file));
        let with_fx = voice_fx_apply::chosen_version(
            versions,
            take_dir,
            &jt.file,
            &jt.name,
            hits_removed.as_ref(),
        );
        if let Some(version) = without_hits
            && !fx_preview
            && with_fx.is_none()
        {
            // The mix's Enhance version (and a preview) still holds the hits, so it is not
            // blended in here; the job's note says to run Enhance again.
            symlink_file(version, &dst_path)
                .map_err(|e| format!("link the version of {} without the hits: {e}", jt.file))?;
            jt.sample_format = nv_record::SampleFormat::Float32;
            continue;
        }
        let orig_path = match without_hits {
            Some(p) if fx_preview => p.to_path_buf(),
            _ => take_dir.join(&jt.file),
        };
        if !orig_path.is_file() {
            continue;
        }
        let stem = Path::new(&jt.file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&jt.file);
        let preview_wav = take_dir
            .join(crate::processing::ENHANCED_DIR)
            .join(format!("{stem}.preview.wav"));

        if let Some(p) = preview
            && preview_active
            && preview_wav.is_file()
            && jt.file != nv_record::SOUNDBOARD_TRACK_FILE
            && jt.name != "Soundboard"
        {
            if p.enhanced {
                write_blended_track_wav(
                    &orig_path,
                    None,
                    &dst_path,
                    p.strength,
                    preview_gain_db,
                    Some((p.range.from_frame, p.range.to_frame, &preview_wav)),
                )?;
            } else {
                // Original side with loudness-match attenuation on the preview window.
                write_blended_track_wav(
                    &orig_path,
                    None,
                    &dst_path,
                    0.0,
                    preview_gain_db,
                    Some((p.range.from_frame, p.range.to_frame, &preview_wav)),
                )?;
            }
            jt.sample_format = nv_record::SampleFormat::Float32;
            continue;
        }

        if let Some(v) = with_fx {
            // Through the recorder's WAV writer, for the header (see below).
            write_blended_track_wav(
                &orig_path,
                Some(&take_dir.join(&v.file)),
                &dst_path,
                1.0,
                0.0,
                None,
            )?;
            jt.sample_format = nv_record::SampleFormat::Float32;
            continue;
        }

        let (selected, enh_opt) = versions.selected_for(&jt.file);
        if selected == crate::processing::ENHANCED_VERSION
            && let Some(enh) = enh_opt
        {
            let enh_path = take_dir.join(&enh.file);
            if enh_path.is_file() {
                let s = if enh.strength.is_nan() {
                    0.0
                } else {
                    enh.strength.clamp(0.0, 1.0)
                };
                if s == 0.0 {
                    symlink_file(&orig_path, &dst_path)
                        .map_err(|e| format!("link original WAV {}: {e}", jt.file))?;
                } else {
                    // Stage via BWF WavWriter (690-byte header) even at strength 1.0: enhanced
                    // tracks from nv-enhance have a 120-byte WAV header, which would make
                    // nv_record::inspect_take undercount frames by (690 - 120) / frame_bytes.
                    let eff = if (s - 1.0).abs() < 1e-6 { 1.0 } else { s };
                    write_blended_track_wav(
                        &orig_path,
                        Some(&enh_path),
                        &dst_path,
                        eff,
                        0.0,
                        None,
                    )?;
                    jt.sample_format = nv_record::SampleFormat::Float32;
                }
                continue;
            }
        }
        symlink_file(&orig_path, &dst_path)
            .map_err(|e| format!("link track WAV {}: {e}", jt.file))?;
    }

    journal
        .write(stage_dir)
        .map_err(|e| format!("write staged take.toml: {e}"))?;
    Ok(())
}

/// True when at least one track of the take has an Enhance version on disk.
fn take_has_enhanced_version(take_dir: &Path) -> bool {
    crate::processing::VersionsFile::load(take_dir).is_ok_and(|versions| {
        versions.tracks.iter().any(|t| {
            t.versions.iter().any(|v| {
                v.id == crate::processing::ENHANCED_VERSION && take_dir.join(&v.file).is_file()
            })
        })
    })
}

/// Stages the take for an Enhanced export: every track that has an Enhance version uses it (at
/// the strength the person set), whichever version playback has selected; the other tracks are
/// raw. `None` when no track has one.
fn prepare_export_take_dir(take_dir: &Path, job_id: &str) -> Result<Option<StageDirGuard>, String> {
    let mut versions = crate::processing::VersionsFile::load(take_dir)
        .map_err(|e| format!("load versions.toml: {e}"))?;
    let mut needs_stage = false;
    for t in &mut versions.tracks {
        if t.versions.iter().any(|v| {
            v.id == crate::processing::ENHANCED_VERSION && take_dir.join(&v.file).is_file()
        }) {
            t.selected = crate::processing::ENHANCED_VERSION.to_owned();
            needs_stage = true;
        }
    }
    if !needs_stage {
        return Ok(None);
    }
    let root = take_dir.parent().unwrap_or(take_dir);
    let stage_dir = root
        .join(nv_ipc::worker::SCRATCH_DIR)
        .join(format!("export-{job_id}"));
    populate_versioned_dir(take_dir, &stage_dir, &versions, None)?;
    Ok(Some(StageDirGuard { dir: stage_dir }))
}

/// Stages the take for an Edited export when soundboard hits are taken out of its mix or a
/// version with a voice effect is chosen: those versions stand in for the recorded files, the
/// other tracks are raw. `None` when there are none.
fn prepare_hits_export_take_dir(
    take_dir: &Path,
    job_id: &str,
) -> Result<Option<StageDirGuard>, String> {
    let hits = hit_removal::active(take_dir);
    let with_fx = voice_fx_apply::chosen(take_dir, hits.as_ref())?;
    if hits.is_none() && with_fx.is_none() {
        return Ok(None);
    }
    let root = take_dir.parent().unwrap_or(take_dir);
    let stage_dir = root
        .join(nv_ipc::worker::SCRATCH_DIR)
        .join(format!("export-{job_id}"));
    populate_versioned_dir(take_dir, &stage_dir, &with_fx.unwrap_or_default(), None)?;
    Ok(Some(StageDirGuard { dir: stage_dir }))
}

fn stage_playback_take_dir(
    take_id: &str,
    take_dir: &Path,
    preview: Option<&crate::processing::PreviewAuditionState>,
) -> Result<PathBuf, String> {
    let versions = crate::processing::VersionsFile::load(take_dir)
        .map_err(|e| format!("load versions.toml: {e}"))?;
    let preview_gain_db = preview.map_or(0.0, preview_ab_gain_db);
    let preview_active = preview.is_some_and(|p| {
        (p.enhanced || preview_gain_db < -1e-4)
            && take_dir.join(crate::processing::ENHANCED_DIR).is_dir()
    });
    let versions_active = versions.tracks.iter().any(|t| {
        t.selected == crate::processing::ENHANCED_VERSION
            && t.versions.iter().any(|v| {
                v.id == crate::processing::ENHANCED_VERSION && take_dir.join(&v.file).is_file()
            })
    });
    let hits_removed = hit_removal::active(take_dir);
    let versions_active =
        versions_active || voice_fx_apply::chosen(take_dir, hits_removed.as_ref())?.is_some();
    let root = take_dir.parent().unwrap_or(take_dir);
    let stage_dir = root
        .join(nv_ipc::worker::SCRATCH_DIR)
        .join("playback")
        .join(take_id);
    if !preview_active && !versions_active && hits_removed.is_none() {
        if stage_dir.exists() {
            let _ = fs::remove_dir_all(&stage_dir);
        }
        return Ok(take_dir.to_path_buf());
    }

    let stamp = format!(
        "v:{:?}|p:{:?}|g:{:.4}",
        versions
            .tracks
            .iter()
            .map(|t| (
                &t.file,
                &t.selected,
                t.versions
                    .iter()
                    .map(|v| (&v.file, v.strength, v.created_unix))
                    .collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        preview.map(|p| (
            p.range.from_frame,
            p.range.to_frame,
            p.enhanced,
            p.strength,
            p.loudness_matched
        )),
        preview_gain_db
    );
    let stamp = match &hits_removed {
        Some(a) => format!("{stamp}|h:{}", a.stamp),
        None => stamp,
    };
    let stamp_path = stage_dir.join(".version-stamp");
    if stage_dir.join(nv_record::JOURNAL_FILE).is_file()
        && fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str())
    {
        return Ok(stage_dir);
    }

    populate_versioned_dir(take_dir, &stage_dir, &versions, preview)?;
    let _ = fs::write(&stamp_path, stamp.as_bytes());
    Ok(stage_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::EngineConfig;
    use nv_guard::Sentinel;
    use nv_record::ManualClock;
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    struct StudioHarness {
        _tmp: tempfile::TempDir,
        svc: Arc<Service>,
        clock: Arc<ManualClock>,
        rec_dir: PathBuf,
        export_dir: PathBuf,
    }

    impl StudioHarness {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let rec_dir = tmp.path().join("recordings");
            let presets_dir = tmp.path().join("voice-presets");
            let export_dirs_path = tmp.path().join("state/export-dirs.toml");
            let export_dir = tmp.path().join("exports");
            fs::create_dir_all(&rec_dir).unwrap();
            fs::create_dir_all(&export_dir).unwrap();
            Self::with_temp_and_dirs(tmp, rec_dir, presets_dir, export_dirs_path, export_dir)
        }

        fn with_temp_and_dirs(
            tmp: tempfile::TempDir,
            rec_dir: PathBuf,
            presets_dir: PathBuf,
            export_dirs_path: PathBuf,
            export_dir: PathBuf,
        ) -> Self {
            let guard =
                norse_rustguard::GuardBuilder::new("nv-daemon-studio-test").start_detached();
            let cfg = StudioConfig {
                recordings_dir: Some(rec_dir.clone()),
                voice_presets_dir: Some(presets_dir),
                export_dirs_path: Some(export_dirs_path),
                logind: LogindTarget::Disabled,
            };
            let svc = Service::with_studio(
                Sentinel::new(guard),
                None,
                None,
                EngineConfig::default(),
                cfg,
            );
            let clock = Arc::new(ManualClock::new(CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 10,
                minute: 0,
                second: 0,
            }));
            svc.set_studio_clock(clock.clone());
            Self {
                _tmp: tmp,
                svc,
                clock,
                rec_dir,
                export_dir,
            }
        }

        fn restart_in_place(self) -> Self {
            let rec_dir = self.rec_dir.clone();
            let export_dir = self.export_dir.clone();
            let presets_dir = self._tmp.path().join("voice-presets");
            let export_dirs_path = self._tmp.path().join("state/export-dirs.toml");
            let tmp = self._tmp;
            drop(self.svc);
            Self::with_temp_and_dirs(tmp, rec_dir, presets_dir, export_dirs_path, export_dir)
        }

        fn subscribe(&self) -> BufReader<UnixStream> {
            let (ours, theirs) = UnixStream::pair().unwrap();
            theirs
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            self.svc.subscribe(&ours).unwrap();
            let mut reader = BufReader::new(theirs);
            let ack = nv_ipc::recv::<Response>(&mut reader).unwrap().unwrap();
            assert_eq!(ack, Response::Subscribed);
            reader
        }
    }

    fn next_event(r: &mut BufReader<UnixStream>) -> Event {
        nv_ipc::recv::<Event>(r).unwrap().unwrap()
    }

    fn collect_events(r: &mut BufReader<UnixStream>) -> Vec<Event> {
        let _ = r
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(80)));
        let mut out = Vec::new();
        while let Ok(Some(ev)) = nv_ipc::recv::<Event>(r) {
            out.push(ev);
        }
        out
    }

    fn wait_event<F>(r: &mut BufReader<UnixStream>, timeout: Duration, mut pred: F) -> Option<Event>
    where
        F: FnMut(&Event) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let _ = r
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(50)));
        while Instant::now() < deadline {
            if let Ok(Some(ev)) = nv_ipc::recv::<Event>(r)
                && pred(&ev)
            {
                let _ = r.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
                return Some(ev);
            }
        }
        let _ = r.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
        None
    }

    fn sine_samples(frames: usize, channels: u16, freq: f32, amp: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * usize::from(channels));
        for i in 0..frames {
            let s = amp * (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin();
            for _ in 0..channels {
                out.push(s);
            }
        }
        out
    }

    #[test]
    fn agent_cannot_start_or_resume_without_in_app_confirmation() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let mut events = h.subscribe();

        // Direct StudioStart by Agent without valid confirm_token must fail and stay Idle.
        let resp = h.svc.handle(Request::StudioStart {
            name: Some("Unapproved".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::Agent,
            confirm_token: None,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");
        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("expected status");
        };
        assert_eq!(status.state, StudioTransportState::Idle);

        // Agent even with a bogus token must be refused.
        let resp = h.svc.handle(Request::StudioStart {
            name: Some("Bogus".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::Agent,
            confirm_token: Some("fake-token".into()),
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        // Agent requests start -> creates PendingConfirmation + emits StudioPendingChanged.
        let Response::StudioPending { pending } = h.svc.handle(Request::StudioRequestStart {
            name: Some("Episode 14".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: Some(1.0),
        }) else {
            panic!("expected StudioPending");
        };
        assert_eq!(pending.state, PendingState::Pending);
        assert_eq!(pending.requested_by, StudioCaller::Agent);

        let ev = next_event(&mut events);
        assert!(
            matches!(ev, Event::StudioPendingChanged { pending: ref list } if list.len() == 1 && list[0].id == pending.id),
            "{ev:?}"
        );

        let Response::StudioPendingList { pending: list } =
            h.svc.handle(Request::StudioPendingList)
        else {
            panic!("expected pending list");
        };
        assert_eq!(list.len(), 1);

        // Confirming pending actually starts recording and emits PendingResolved + TransportChanged.
        let Response::StudioPendingResolved {
            pending: resolved,
            status: Some(started),
        } = h.svc.handle(Request::StudioConfirmPending {
            id: pending.id.clone(),
            confirm_token: None,
        })
        else {
            panic!("expected confirmed pending");
        };
        assert_eq!(resolved.state, PendingState::Confirmed);
        assert_eq!(started.state, StudioTransportState::CountIn);
        assert!(
            started
                .count_in_left_secs
                .is_some_and(|s| s > 0.0 && s <= 1.0),
            "{started:?}"
        );
        assert_eq!(started.take_name.as_deref(), Some("Episode 14"));

        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(e, Event::StudioPendingResolved { pending } if pending.state == PendingState::Confirmed)),
            "{evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(e, Event::StudioTransportChanged { status } if status.state == StudioTransportState::CountIn)),
            "{evs:?}"
        );
        // Count-in timer finishes and broadcasts Recording transition.
        let rec_ev = wait_event(&mut events, Duration::from_secs(3), |e| {
            matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Recording
                        && status.count_in_left_secs.is_none()
            )
        });
        assert!(rec_ev.is_some(), "expected CountIn -> Recording event");

        // Write some audio, then Agent can pause without confirmation.
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 1, 440.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(2, &sine_samples(48_000, 2, 440.0, 0.25))
            .unwrap();

        let Response::StudioTransport { status: paused } = h.svc.handle(Request::StudioPause {
            by: StudioCaller::Agent,
            reason: None,
        }) else {
            panic!("agent pause failed");
        };
        assert_eq!(paused.state, StudioTransportState::Paused);
        assert_eq!(paused.paused_by, Some(PauseOrigin::Assistant));

        // Agent cannot resume directly!
        let resp = h.svc.handle(Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::Agent,
            confirm_token: None,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        // Agent requests resume, then user rejects it -> stays Paused.
        let Response::StudioPending { pending: p_res } =
            h.svc.handle(Request::StudioRequestResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
            })
        else {
            panic!("expected pending resume");
        };
        let Response::StudioPendingResolved {
            pending: rejected,
            status: None,
        } = h.svc.handle(Request::StudioRejectPending {
            id: p_res.id,
            reason: Some("Take a sip of water".into()),
        })
        else {
            panic!("expected rejected");
        };
        assert_eq!(rejected.state, PendingState::Rejected);
        let Response::StudioStatus {
            status: still_paused,
        } = h.svc.handle(Request::StudioStatus)
        else {
            panic!("expected status");
        };
        assert_eq!(still_paused.state, StudioTransportState::Paused);

        // Request resume again and confirm -> resumes!
        let Response::StudioPending { pending: p_res2 } =
            h.svc.handle(Request::StudioRequestResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
            })
        else {
            panic!("expected pending resume 2");
        };
        h.clock.advance_secs(5);
        let Response::StudioPendingResolved {
            pending: confirmed2,
            status: Some(resumed),
        } = h.svc.handle(Request::StudioConfirmPending {
            id: p_res2.id,
            confirm_token: None,
        })
        else {
            panic!("expected confirmed resume");
        };
        assert_eq!(confirmed2.state, PendingState::Confirmed);
        assert_eq!(resumed.state, StudioTransportState::Recording);

        // Agent can stop without confirmation.
        let Response::StudioTransport { status: stopped } = h.svc.handle(Request::StudioStop {
            by: StudioCaller::Agent,
        }) else {
            panic!("agent stop failed");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        let take_id = stopped.take_id.unwrap();

        // Agent cannot continue take without confirmation.
        let resp = h.svc.handle(Request::StudioContinueTake {
            take: take_id.clone(),
            allow_edited: false,
            by: StudioCaller::Agent,
            confirm_token: None,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        // Agent requests continue, user confirms -> recording resumes on same take.
        let Response::StudioPending { pending: p_cont } =
            h.svc.handle(Request::StudioRequestContinueTake {
                take: take_id.clone(),
                allow_edited: false,
            })
        else {
            panic!("expected pending continue");
        };
        h.clock.advance_secs(120);
        let Response::StudioPendingResolved {
            status: Some(continued),
            ..
        } = h.svc.handle(Request::StudioConfirmPending {
            id: p_cont.id,
            confirm_token: None,
        })
        else {
            panic!("expected confirmed continue");
        };
        assert_eq!(continued.state, StudioTransportState::Recording);
        assert_eq!(continued.take_id.as_deref(), Some(take_id.as_str()));
        assert_eq!(continued.pause_count, 2);

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
    }

    #[test]
    fn takes_markers_recovery_and_waveform_work_end_to_end() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        // Start as User directly.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Narration".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        assert_eq!(status.state, StudioTransportState::Recording);
        let take_id = status.take_id.clone().unwrap();

        // Write 2 seconds (96,000 frames) of audio to track 0 (mono) and track 1 (Mix stereo).
        h.svc
            .studio_write_frames(0, &sine_samples(96_000, 1, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(96_000, 2, 220.0, 0.5))
            .unwrap();

        // Add live marker.
        let Response::StudioMarkerAdded { marker } = h.svc.handle(Request::StudioRecordMarker {
            label: Some("Flub".into()),
            kind: StudioMarkerKind::Mistake,
            by: StudioCaller::User,
        }) else {
            panic!("record marker failed");
        };
        assert_eq!(marker.frame, 96_000);
        assert_eq!(marker.label, "Flub");

        // Stop cleanly.
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // List & Get take.
        let Response::StudioTakes { takes } = h.svc.handle(Request::StudioListTakes) else {
            panic!("list takes failed");
        };
        assert_eq!(takes.len(), 1);
        assert_eq!(takes[0].id, take_id);
        assert_eq!(takes[0].frames, 96_000);
        assert_eq!(takes[0].state, StudioTakeState::Complete);

        let Response::StudioTake { take: detail } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("get take failed");
        };
        assert_eq!(detail.markers.len(), 1);

        // Waveform from pyramid (>= 64 spp) and raw (< 64 spp).
        let Response::StudioWaveform { bins, .. } = h.svc.handle(Request::StudioGetWaveform {
            take: take_id.clone(),
            track: "Mix".into(),
            from_frame: 0,
            to_frame: 96_000,
            points: 100,
        }) else {
            panic!("waveform failed");
        };
        assert_eq!(bins.len(), 100);
        assert!(
            bins.iter()
                .any(|b| b.max > 0.3 && b.min < -0.3 && b.rms > 0.1)
        );

        let Response::StudioWaveform { bins: raw_bins, .. } =
            h.svc.handle(Request::StudioGetWaveform {
                take: take_id.clone(),
                track: "Mix".into(),
                from_frame: 0,
                to_frame: 200,
                points: 50,
            })
        else {
            panic!("raw waveform failed");
        };
        assert_eq!(raw_bins.len(), 50);

        // Add and remove take marker.
        let Response::StudioMarkerAdded { marker: m2 } =
            h.svc.handle(Request::StudioAddTakeMarker {
                take: take_id.clone(),
                at_frame: 24_000,
                label: Some("Click".into()),
                kind: StudioMarkerKind::User,
                by: StudioCaller::Agent,
            })
        else {
            panic!("add take marker failed");
        };
        let Response::StudioTake { take: after_add } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("get take failed");
        };
        assert_eq!(after_add.markers.len(), 2);

        let Response::StudioTake { take: after_rem } =
            h.svc.handle(Request::StudioRemoveTakeMarker {
                take: take_id.clone(),
                id: m2.id,
                by: StudioCaller::User,
            })
        else {
            panic!("remove marker failed");
        };
        assert_eq!(after_rem.markers.len(), 1);

        // Create an interrupted take (`state = recording`) and recover it.
        let crash_dir = h.rec_dir.join("2026-12-13 0900 Crash");
        {
            let mut t = nv_record::Take::create(TakeOptions::new(
                crash_dir.clone(),
                "Crash",
                48_000,
                h.clock.now(),
                vec![TrackSpec {
                    name: "Mix".into(),
                    file_name: "Mix.wav".into(),
                    sample_format: SampleFormat::Float32,
                    channels: 2,
                }],
            ))
            .unwrap();
            t.write(0, &sine_samples(4800, 2, 330.0, 0.4)).unwrap();
            t.sync().unwrap();
            // Simulate crash by forgetting `t` without `finish()`.
            std::mem::forget(t);
        }
        let Response::StudioTake { take: recovered } = h.svc.handle(Request::StudioRecoverTake {
            take: "2026-12-13 0900 Crash".into(),
        }) else {
            panic!("recover failed");
        };
        assert_eq!(recovered.summary.state, StudioTakeState::Recovered);
        assert_eq!(recovered.summary.frames, 4800);
    }

    #[test]
    fn a_stage_fault_report_from_the_engine_turns_the_stage_off_end_to_end() {
        let h = StudioHarness::new();
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let enabled = |h: &StudioHarness| {
            let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
                panic!("mixer get failed");
            };
            let ch = state.channels.iter().find(|c| c.channel == wmicro).unwrap();
            ch.params
                .iter()
                .find(|p| p.id == "high-pass.enabled")
                .map(|p| p.value)
                .unwrap()
        };
        let resp = h.svc.handle(Request::StudioMixerSetStage {
            channel: wmicro.clone(),
            stage: MixerStage::HighPass,
            enabled: true,
            by: StudioCaller::User,
        });
        assert!(!matches!(resp, Response::Error { .. }), "{resp:?}");
        assert_eq!(enabled(&h), 1.0);

        let generation = h.svc.test_install_stand_in_engine();
        let mut events = h.subscribe();
        let report = |generation| {
            // Through the wire format, as the engine sends it.
            let wire = serde_json::to_string(&nv_audio::proto::Report::StageFault {
                device: wmicro.clone(),
                channel: 0,
                stage: StageId::HighPass,
                reason: "its output was not a number (NaN or infinity)".into(),
            })
            .unwrap();
            h.svc
                .test_engine_report(generation, serde_json::from_str(&wire).unwrap());
        };
        // A report from an older engine is ignored.
        report(generation - 1);
        assert_eq!(enabled(&h), 1.0, "an old engine's fault changes nothing");
        report(generation);
        h.svc.test_remove_stand_in_engine();
        assert_eq!(enabled(&h), 0.0, "the mixer shows the stage as off");
        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioMixerParamChanged { param, value, .. }
                    if param == "high-pass.enabled" && *value == 0.0
            )),
            "{evs:?}"
        );
    }

    #[test]
    fn an_old_engine_crash_never_ends_a_take_in_the_new_engine() {
        let h = StudioHarness::new();
        let take_dir = h.rec_dir.join("2026-12-18 0100 Race");
        fs::create_dir_all(&take_dir).unwrap();
        let rec = |generation| EngineRecordingState {
            state: TransportState::Recording,
            dir: take_dir.clone(),
            take_id: "2026-12-18 0100 Race".into(),
            take_name: "Race".into(),
            rate: 48_000,
            frames: 4_800,
            sources: vec!["sim-podmic-usb".into()],
            paused_by: None,
            pause_started: None,
            pause_count: 0,
            auto_pause: None,
            disk_free_bytes: None,
            disk_left_secs: None,
            pending_pause_by: None,
            pending_auto_pause: None,
            pending_marker_by: None,
            pending_marker_kind: None,
            marker_seq: 0,
            has_soundboard: false,
            engine_generation: Some(generation),
        };
        // A take started in engine 2 and waits for its answer, while engine 1's crash is
        // still on its way to the studio side.
        lock(&h.svc.studio().state).engine_rec = Some(rec(2));
        {
            let mut w = lock(&h.svc.studio().engine_wait.0);
            w.seq += 1;
            w.waiting_kind = Some(EngineWaitKind::State);
            w.reply = None;
            w.engine_generation = Some(2);
        }

        h.svc
            .on_studio_engine_exit(1, "engine 1 stopped unexpectedly");
        assert!(
            lock(&h.svc.studio().engine_wait.0).reply.is_none(),
            "the new take does not get the old engine's error"
        );
        assert!(
            lock(&h.svc.studio().state).engine_rec.is_some(),
            "the new take keeps its recording state"
        );
        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("status failed");
        };
        assert_eq!(status.state, StudioTransportState::Recording);

        // Its own engine's crash does end it.
        h.svc
            .on_studio_engine_exit(2, "engine 2 stopped unexpectedly");
        assert!(matches!(
            lock(&h.svc.studio().engine_wait.0).reply,
            Some(EngineWaitReply::Error(_))
        ));
        assert!(lock(&h.svc.studio().state).engine_rec.is_none());
        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("status failed");
        };
        assert_eq!(status.state, StudioTransportState::Stopped);
        assert_eq!(status.position_frames, 4_800);
        let mut w = lock(&h.svc.studio().engine_wait.0);
        w.waiting_kind = None;
        w.reply = None;
    }

    #[test]
    fn engine_stage_fault_turns_the_stage_off_as_one_undoable_step() {
        let h = StudioHarness::new();
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let enabled = |h: &StudioHarness| {
            let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
                panic!("mixer get failed");
            };
            let ch = state.channels.iter().find(|c| c.channel == wmicro).unwrap();
            ch.params
                .iter()
                .find(|p| p.id == "high-pass.enabled")
                .map(|p| p.value)
                .unwrap()
        };
        let resp = h.svc.handle(Request::StudioMixerSetStage {
            channel: wmicro.clone(),
            stage: MixerStage::HighPass,
            enabled: true,
            by: StudioCaller::User,
        });
        assert!(!matches!(resp, Response::Error { .. }), "{resp:?}");
        assert_eq!(enabled(&h), 1.0);

        let step = h.svc.on_engine_stage_fault(
            &wmicro,
            0,
            StageId::HighPass,
            "the output was not a number",
        );
        assert!(step.is_some(), "the fault is one mixer step");
        assert_eq!(
            enabled(&h),
            0.0,
            "the mixer shows the stage as off, as the engine has it"
        );

        // Nothing more to turn off: no new step.
        assert!(
            h.svc
                .on_engine_stage_fault(&wmicro, 0, StageId::HighPass, "again")
                .is_none()
        );
        // A device without a strip changes nothing.
        assert!(
            h.svc
                .on_engine_stage_fault("no-such-device", 0, StageId::Gate, "x")
                .is_none()
        );

        // Undo turns it on again, to retry.
        let Response::StudioMixerState { .. } = h.svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        }) else {
            panic!("undo failed");
        };
        assert_eq!(enabled(&h), 1.0);
    }

    #[test]
    fn mixer_metadata_undo_redo_recording_lock_and_voice_presets() {
        let h = StudioHarness::new();
        let podmic = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
            panic!("mixer get failed");
        };
        assert_eq!(state.channels.len(), 2);
        let pod_ch = state.channels.iter().find(|c| c.channel == podmic).unwrap();
        assert!(!pod_ch.software_processing_allowed, "D17.6 for PodMic USB");
        assert!(pod_ch.params.iter().all(|p| !p.writable));

        let wm_ch = state.channels.iter().find(|c| c.channel == wmicro).unwrap();
        assert!(wm_ch.software_processing_allowed);
        assert_eq!(
            wm_ch.params.len(),
            all_params()
                .filter(|p| p.stage != StageId::MixLimiter)
                .count()
        );
        assert_eq!(
            state.mix_params.len(),
            all_params()
                .filter(|p| p.stage == StageId::MixLimiter)
                .count()
        );

        // PodMic software strip changes are refused; mix limiter is allowed.
        let resp = h.svc.handle(Request::StudioMixerSet {
            channel: podmic.clone(),
            param: "voice-eq.presence".into(),
            value: 2.0,
            by: StudioCaller::User,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        let Response::StudioMixerParamSet { value, .. } = h.svc.handle(Request::StudioMixerSet {
            channel: "mix".into(),
            param: "mix-limiter.ceiling".into(),
            value: -2.0,
            by: StudioCaller::User,
        }) else {
            panic!("mix limiter set failed");
        };
        assert!((value - (-2.0)).abs() < 1e-5);

        // Set parameter & stage on Wireless Micro, test clamping, A/B, and undo/redo.
        let Response::StudioMixerParamSet {
            value: presence,
            step_id,
            ..
        } = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro.clone(),
            param: "voice-eq.presence".into(),
            value: 99.0, // clamped to max 6.0
            by: StudioCaller::Agent,
        })
        else {
            panic!("mixer set failed");
        };
        assert_eq!(presence, 6.0);
        assert!(step_id.is_some());

        let Response::StudioMixerAbChanged { slot, .. } =
            h.svc.handle(Request::StudioMixerSelectAb {
                channel: wmicro.clone(),
                slot: MixerSlot::B,
                by: StudioCaller::User,
            })
        else {
            panic!("select ab failed");
        };
        assert_eq!(slot, MixerSlot::B);

        // Switch back via Undo (User undo works on User step; Agent undo fails on User step).
        let resp = h.svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::Agent),
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        let Response::StudioMixerState { state: undone } = h.svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        }) else {
            panic!("user undo failed");
        };
        assert_eq!(
            undone
                .channels
                .iter()
                .find(|c| c.channel == wmicro)
                .unwrap()
                .slot,
            MixerSlot::A
        );

        let Response::StudioMixerState { state: redone } = h.svc.handle(Request::StudioMixerRedo)
        else {
            panic!("redo failed");
        };
        assert_eq!(
            redone
                .channels
                .iter()
                .find(|c| c.channel == wmicro)
                .unwrap()
                .slot,
            MixerSlot::B
        );

        // Voice presets CRUD + refuse silent overwrite!
        let Response::StudioVoicePresets { presets } = h.svc.handle(Request::StudioVoicePresets)
        else {
            panic!("voice presets failed");
        };
        assert!(
            presets
                .iter()
                .any(|p| p.id == "youtube-narration" && p.builtin)
        );

        let Response::StudioMixerState { state: applied } =
            h.svc.handle(Request::StudioApplyVoicePreset {
                channel: wmicro.clone(),
                preset: "youtube-narration".into(),
                by: StudioCaller::User,
            })
        else {
            panic!("apply preset failed");
        };
        let wm = applied
            .channels
            .iter()
            .find(|c| c.channel == wmicro)
            .unwrap();
        assert_eq!(wm.preset.as_deref(), Some("youtube-narration"));
        assert!(wm.latency_ms > 0.0, "noise reduction adds ~20 ms latency");

        let Response::StudioVoicePresetSaved { preset: saved } =
            h.svc.handle(Request::StudioSaveVoicePreset {
                channel: wmicro.clone(),
                name: "My Voice".into(),
                create_only: true,
                by: StudioCaller::Agent,
                values: None,
            })
        else {
            panic!("save preset failed");
        };
        assert_eq!(saved.name, "My Voice");

        // Saving again with same name (even case-variant) and create_only or Agent MUST refuse!
        let dup = h.svc.handle(Request::StudioSaveVoicePreset {
            channel: wmicro.clone(),
            name: "my voice".into(),
            create_only: false,
            by: StudioCaller::Agent,
            values: None,
        });
        assert!(matches!(dup, Response::Error { .. }), "{dup:?}");

        let dup2 = h.svc.handle(Request::StudioSaveVoicePreset {
            channel: wmicro.clone(),
            name: "My Voice".into(),
            create_only: true,
            by: StudioCaller::User,
            values: None,
        });
        assert!(matches!(dup2, Response::Error { .. }), "{dup2:?}");

        // Rename & Delete user preset.
        let Response::StudioVoicePresetSaved { preset: renamed } =
            h.svc.handle(Request::StudioRenameVoicePreset {
                id: saved.id,
                name: "Main Narration".into(),
            })
        else {
            panic!("rename preset failed");
        };
        assert_eq!(renamed.name, "Main Narration");

        let Response::StudioVoicePresetDeleted { id: del_id } =
            h.svc.handle(Request::StudioDeleteVoicePreset {
                id: renamed.id.clone(),
            })
        else {
            panic!("delete preset failed");
        };
        assert_eq!(del_id, renamed.id);

        // Agent mixer changes blocked during active recording unless allowed!
        h.svc.handle(Request::StudioStart {
            name: Some("RecLock".into()),
            sources: vec![wmicro.clone()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        });
        let blocked = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro.clone(),
            param: "trim.gain".into(),
            value: 3.0,
            by: StudioCaller::Agent,
        });
        assert!(matches!(blocked, Response::Error { .. }), "{blocked:?}");

        h.svc
            .handle(Request::StudioSetAgentMixerInRecording { allow: true });
        let ok = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro,
            param: "trim.gain".into(),
            value: 3.0,
            by: StudioCaller::Agent,
        });
        assert!(matches!(ok, Response::StudioMixerParamSet { .. }), "{ok:?}");

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
    }

    #[test]
    fn export_worker_emits_progress_exits_cleanly_and_supports_cancel() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = h.subscribe();

        // Create a take with 1 second of audio.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("ExportMe".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 440.0, 0.2))
            .unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        let _ = collect_events(&mut events);

        // Agent cannot export to an unknown directory.
        let resp = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        // Approve the export dir, then Agent export succeeds!
        let Response::StudioExportDirs { dirs } = h.svc.handle(Request::StudioExportAllowDir {
            dir: h.export_dir.clone(),
        }) else {
            panic!("allow dir failed");
        };
        assert_eq!(dirs.len(), 1);

        // Enhanced is only offered when the take has an Enhance version (decision 7).
        let resp = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: true,
        });
        let Response::Error { message } = resp else {
            panic!("Enhanced without an Enhance version must be refused: {resp:?}");
        };
        assert!(message.contains("no Enhance version"), "{message}");

        assert_eq!(h.svc.studio_active_export_workers(), 0);
        let Response::StudioExportJob { job } = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("export start failed");
        };

        h.svc.studio_wait_exports();
        assert_eq!(
            h.svc.studio_active_export_workers(),
            0,
            "worker thread must exit on completion"
        );

        let Response::StudioExportJob { job: done_job } =
            h.svc.handle(Request::StudioExportStatus {
                job_id: job.job_id.clone(),
            })
        else {
            panic!("export status failed");
        };
        assert_eq!(done_job.state, ExportJobState::Done);
        assert_eq!(done_job.files.len(), 1);
        assert!(done_job.files[0].path.is_file());

        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(
                |e| matches!(e, Event::StudioExportProgress { job_id, .. } if job_id == &job.job_id)
            ),
            "{evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(e, Event::StudioExportDone { job: j } if j.job_id == job.job_id && j.state == ExportJobState::Done)),
            "{evs:?}"
        );

        // Now test cancellation on a longer take (5 seconds MP3).
        let long_dir = h.rec_dir.join("2026-12-13 1015 Long");
        {
            let mut t = nv_record::Take::create(TakeOptions::new(
                long_dir.clone(),
                "Long",
                48_000,
                h.clock.now(),
                vec![TrackSpec {
                    name: "Mix".into(),
                    file_name: "Mix.wav".into(),
                    sample_format: SampleFormat::Float32,
                    channels: 2,
                }],
            ))
            .unwrap();
            t.write(0, &sine_samples(48_000 * 5, 2, 440.0, 0.2))
                .unwrap();
            t.set_stopped(&h.clock.now().to_iso(), None);
            t.finish().unwrap();
        }
        let Response::StudioExportJob { job: cjob } = h.svc.handle(Request::StudioExportStart {
            take: "2026-12-13 1015 Long".into(),
            preset: Some("podcast-mp3-128-mono".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: None, // defaults to Export/ inside take folder
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("long export start failed");
        };
        let Response::StudioExportJob { job: cancelled } =
            h.svc.handle(Request::StudioExportCancel {
                job_id: cjob.job_id,
            })
        else {
            panic!("export cancel failed");
        };
        assert!(
            matches!(
                cancelled.state,
                ExportJobState::Cancelled | ExportJobState::Done
            ),
            "{cancelled:?}"
        );
        assert_eq!(
            h.svc.studio_active_export_workers(),
            0,
            "worker thread must exit cleanly after cancel"
        );
    }

    #[test]
    fn a5_export_start_supports_extended_options_files_planned_and_refuses_agent_replace() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        // Record a 2-second take with a pause at 1 second.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("ExtendedExport".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 440.0, 0.2))
            .unwrap();
        let Response::StudioTransport { .. } = h.svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: Some("breath".into()),
        }) else {
            panic!("pause failed");
        };
        let Response::StudioTransport { .. } = h.svc.handle(Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("resume failed");
        };
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 440.0, 0.2))
            .unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // 1. Agent with conflict: Replace MUST be refused.
        let agent_replace = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: None,
            edited: true,
            by: StudioCaller::Agent,
            base_name: Some("Custom".into()),
            conflict: Some(ExportConflictPolicy::Replace),
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        });
        assert!(
            matches!(agent_replace, Response::Error { .. }),
            "{agent_replace:?}"
        );

        // 2. Invalid range rejected upfront.
        let bad_range = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: None,
            conflict: None,
            tracks: None,
            range: Some(ExportFrameRange {
                from_frame: 100,
                to_frame: 200_000,
            }),
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        });
        assert!(matches!(bad_range, Response::Error { .. }), "{bad_range:?}");

        // 3. base_name + range + tracks + loudness_override + files_planned.
        let Response::StudioExportJob { job: custom_job } =
            h.svc.handle(Request::StudioExportStart {
                take: take_id.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(h.export_dir.clone()),
                edited: true,
                by: StudioCaller::User,
                base_name: Some("My Custom Export".into()),
                conflict: Some(ExportConflictPolicy::KeepBoth),
                tracks: Some(ExportTrackSelection::Track("Mix".into())),
                range: Some(ExportFrameRange {
                    from_frame: 0,
                    to_frame: 48_000,
                }),
                split_at_pauses: false,
                loudness_override: Some(StudioLoudnessTarget::Lufs {
                    integrated_lufs: -14.0,
                    mono_lufs: Some(-14.0),
                    tolerance_lu: 0.5,
                    true_peak_max_db: -1.0,
                }),
                chapter_timestamps: false,
                enhanced: false,
            })
        else {
            panic!("custom export failed");
        };
        assert_eq!(custom_job.files_planned.len(), 1);
        assert!(
            custom_job.files_planned[0]
                .file_name()
                .unwrap()
                .to_string_lossy()
                == "My Custom Export.wav",
            "{:?}",
            custom_job.files_planned
        );
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: custom_done } =
            h.svc.handle(Request::StudioExportStatus {
                job_id: custom_job.job_id.clone(),
            })
        else {
            panic!("status failed");
        };
        assert_eq!(custom_done.state, ExportJobState::Done);
        assert_eq!(custom_done.files.len(), 1);
        assert_eq!(custom_done.files[0].path, custom_job.files_planned[0]);
        assert_eq!(custom_done.files[0].frames, 48_000);
        let l = custom_done.files[0].loudness.unwrap();
        assert!((l.target_lufs + 14.0).abs() < 1e-6, "{l:?}");

        // 4. User with conflict: Replace overwrites the existing file cleanly.
        let Response::StudioExportJob { job: replace_job } =
            h.svc.handle(Request::StudioExportStart {
                take: take_id.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(h.export_dir.clone()),
                edited: true,
                by: StudioCaller::User,
                base_name: Some("My Custom Export".into()),
                conflict: Some(ExportConflictPolicy::Replace),
                tracks: None,
                range: Some(ExportFrameRange {
                    from_frame: 0,
                    to_frame: 24_000,
                }),
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            })
        else {
            panic!("replace export failed");
        };
        assert_eq!(replace_job.files_planned, custom_job.files_planned);
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: replace_done } =
            h.svc.handle(Request::StudioExportStatus {
                job_id: replace_job.job_id,
            })
        else {
            panic!("status failed");
        };
        assert_eq!(replace_done.state, ExportJobState::Done);
        assert_eq!(replace_done.files[0].path, custom_job.files_planned[0]);
        assert_eq!(replace_done.files[0].frames, 24_000);

        // 5. split_at_pauses: true splits across the pause at 48_000 into 2 planned/exported files.
        let Response::StudioExportJob { job: split_job } =
            h.svc.handle(Request::StudioExportStart {
                take: take_id,
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(h.export_dir.clone()),
                edited: true,
                by: StudioCaller::User,
                base_name: None,
                conflict: Some(ExportConflictPolicy::KeepBoth),
                tracks: None,
                range: None,
                split_at_pauses: true,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            })
        else {
            panic!("split export failed");
        };
        assert_eq!(split_job.files_planned.len(), 2, "{split_job:?}");
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: split_done } =
            h.svc.handle(Request::StudioExportStatus {
                job_id: split_job.job_id,
            })
        else {
            panic!("status failed");
        };
        assert_eq!(split_done.state, ExportJobState::Done);
        assert_eq!(split_done.files.len(), 2);
        assert_eq!(split_done.files[0].path, split_job.files_planned[0]);
        assert_eq!(split_done.files[1].path, split_job.files_planned[1]);
    }

    #[test]
    fn edit_list_apply_undo_redo_and_revert_agent() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Editable".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000 * 3, 1, 220.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000 * 3, 2, 220.0, 0.2))
            .unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        let Response::StudioEditApplied { applied, .. } = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![
                StudioEditOp::Cut {
                    from: 0,
                    to: 48_000,
                    why: "silence-agent".into(),
                },
                StudioEditOp::Split {
                    at: 48_000,
                    name: "Body".into(),
                },
            ],
            by: StudioCaller::Agent,
            label: "Trim intro".into(),
            expect_version: Some(0),
        }) else {
            panic!("edit apply failed");
        };
        assert_eq!(applied.version, 1);
        assert_eq!(applied.edited_frames, 96_000);

        let Response::StudioEditHistory {
            version,
            cursor,
            steps,
            state,
            ..
        } = h.svc.handle(Request::StudioEditHistory {
            take: take_id.clone(),
        })
        else {
            panic!("edit history failed");
        };
        assert_eq!(version, 1);
        assert_eq!(cursor, 1);
        assert_eq!(steps.len(), 1);
        assert_eq!(state.cuts.len(), 1);
        assert_eq!(state.parts.len(), 1);

        let Response::StudioEditApplied { applied: rev, .. } =
            h.svc.handle(Request::StudioEditRevertAgentSince {
                take: take_id,
                since_step: 1,
                expect_version: Some(1),
            })
        else {
            panic!("revert agent failed");
        };
        assert_eq!(rev.edited_frames, 144_000);
    }

    /// Records one second of count-in and two seconds after it, with `mic` on the microphone.
    fn take_with_count_in(h: &StudioHarness, mic: &[f32]) -> StudioTakeDetail {
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Early".into()),
            sources: vec![dev],
            count_in_secs: Some(1.0),
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let stereo: Vec<f32> = mic.iter().flat_map(|s| [*s, *s]).collect();
        h.svc.studio_write_frames(0, mic).unwrap();
        h.svc.studio_write_frames(1, &stereo).unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        get_take(h, &status.take_id.unwrap())
    }

    fn get_take(h: &StudioHarness, take: &str) -> StudioTakeDetail {
        match h.svc.handle(Request::StudioGetTake { take: take.into() }) {
            Response::StudioTake { take } => take,
            other => panic!("no take: {other:?}"),
        }
    }

    #[test]
    fn a_take_says_when_someone_spoke_in_the_count_in_until_it_is_restored() {
        use crate::early_speech::tests::{room, speak};
        let h = StudioHarness::new();
        let mut mic = room(3.0);
        speak(&mut mic, 0.4, 2.5, 0.1);
        let take = take_with_count_in(&h, &mic);
        let early = take.early_speech.clone().expect("early speech");
        let cut = &take.edits.cuts[0];
        assert_eq!((early.from, early.to), (0, 48_000));
        assert_eq!(early.cut_id, cut.id);
        assert!(early.speech_from.abs_diff(19_200) < 5_760, "{early:?}");
        assert_ne!(early.track, "Mix");

        // Other edits leave it; restoring the cut answers it, and undo asks again.
        let apply = |ops: Vec<StudioEditOp>| {
            let r = h.svc.handle(Request::StudioEditApply {
                take: take.summary.id.clone(),
                ops,
                by: StudioCaller::User,
                label: "Edit".into(),
                expect_version: None,
            });
            assert!(matches!(r, Response::StudioEditApplied { .. }), "{r:?}");
            get_take(&h, &take.summary.id).early_speech
        };
        assert_eq!(
            apply(vec![StudioEditOp::Cut {
                from: 120_000,
                to: 130_000,
                why: "you".into(),
            }]),
            Some(early.clone())
        );
        assert_eq!(
            apply(vec![StudioEditOp::Restore { id: early.cut_id }]),
            None
        );
    }

    #[test]
    fn a_quiet_count_in_says_nothing() {
        use crate::early_speech::tests::{room, speak};
        let h = StudioHarness::new();
        let mut mic = room(3.0);
        speak(&mut mic, 1.1, 2.8, 0.1);
        let take = take_with_count_in(&h, &mic);
        assert_eq!(take.edits.cuts.len(), 1, "the count-in is cut");
        assert_eq!(take.early_speech, None);
    }

    fn create_recorded_take(h: &StudioHarness, name: &str, secs: usize) -> (String, PathBuf) {
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some(name.into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let take_dir = status.take_dir.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000 * secs, 1, 220.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000 * secs, 2, 220.0, 0.2))
            .unwrap();
        let Response::StudioTransport { status: stopped } = h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        }) else {
            panic!("stop failed");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        assert_eq!(stopped.position_frames, (48_000 * secs) as u64);
        assert!((stopped.position_secs - secs as f64).abs() < 1e-6);
        (take_id, take_dir)
    }

    #[test]
    fn edit_list_batch_limit_atomicity_and_active_recording_guard() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        // Start a recording and verify all edit mutations are refused while Recording & Paused.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Guarded".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let take_dir = status.take_dir.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000 * 3, 1, 220.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000 * 3, 2, 220.0, 0.2))
            .unwrap();

        for req in [
            Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 0,
                    to: 1000,
                    why: "you".into(),
                }],
                by: StudioCaller::User,
                label: "Cut".into(),
                expect_version: None,
            },
            Request::StudioEditUndo {
                take: take_id.clone(),
                by: None,
                expect_version: None,
            },
            Request::StudioEditRedo {
                take: take_id.clone(),
                expect_version: None,
            },
            Request::StudioEditRevertAgentSince {
                take: take_id.clone(),
                since_step: 1,
                expect_version: None,
            },
        ] {
            let resp = h.svc.handle(req);
            assert!(
                matches!(resp, Response::Error { ref message } if message == "Stop the recording before editing this take."),
                "{resp:?}"
            );
        }

        h.svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        });
        let paused_edit = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: 0,
                to: 1000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "While paused".into(),
            expect_version: None,
        });
        assert!(
            matches!(paused_edit, Response::StudioEditApplied { .. }),
            "Non-destructive edit within recorded frames while Paused must succeed: {paused_edit:?}"
        );
        let paused_oob = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: 200_000,
                to: 201_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Past recorded frames".into(),
            expect_version: None,
        });
        assert!(
            matches!(paused_oob, Response::Error { .. }),
            "Editing beyond recorded frames while Paused must be refused: {paused_oob:?}"
        );

        let Response::StudioTransport { status: stopped } = h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        }) else {
            panic!("stop failed");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        assert_eq!(stopped.position_frames, 144_000);
        assert_eq!(stopped.pause_count, 1);
        assert_eq!(
            EditList::open(&take_dir, 48_000).unwrap().version(),
            1,
            "Paused edit must persist across Stop"
        );

        // Empty ops rejected.
        let empty = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![],
            by: StudioCaller::Agent,
            label: "Empty".into(),
            expect_version: Some(1),
        });
        assert!(matches!(empty, Response::Error { .. }), "{empty:?}");

        // Agent batch > 200 rejected; <= 200 accepted as one step; User > 200 accepted.
        let too_many_ops: Vec<StudioEditOp> = (0..201)
            .map(|i| StudioEditOp::Cut {
                from: i * 100,
                to: i * 100 + 50,
                why: "pace".into(),
            })
            .collect();
        let rejected = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: too_many_ops,
            by: StudioCaller::Agent,
            label: "Too big".into(),
            expect_version: Some(1),
        });
        assert!(
            matches!(rejected, Response::Error { ref message } if message.contains("200")),
            "{rejected:?}"
        );
        assert_eq!(EditList::open(&take_dir, 48_000).unwrap().version(), 1);

        let exact_200: Vec<StudioEditOp> = (0..200)
            .map(|i| StudioEditOp::Cut {
                from: i * 100,
                to: i * 100 + 50,
                why: "pace".into(),
            })
            .collect();
        let Response::StudioEditApplied { applied: b200, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: exact_200,
                by: StudioCaller::Agent,
                label: "Batch 200".into(),
                expect_version: Some(1),
            })
        else {
            panic!("200 ops for Agent should succeed");
        };
        assert_eq!(b200.version, 2);
        assert_eq!(b200.by, StudioCaller::Agent);

        // Failing op in batch leaves version & state untouched.
        let bad_batch = h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![
                StudioEditOp::Split {
                    at: 48_000,
                    name: "Body".into(),
                },
                StudioEditOp::Restore { id: "c9999".into() },
            ],
            by: StudioCaller::User,
            label: "Fails atomically".into(),
            expect_version: Some(2),
        });
        assert!(matches!(bad_batch, Response::Error { .. }), "{bad_batch:?}");

        // RenamePart at 0 works without a prior Split at 0, and User > 200 ops works.
        let mut user_ops: Vec<StudioEditOp> = (0..205)
            .map(|i| StudioEditOp::Cut {
                from: 30_000 + i * 100,
                to: 30_000 + i * 100 + 40,
                why: "you".into(),
            })
            .collect();
        user_ops.push(StudioEditOp::RenamePart {
            at: 0,
            name: "Intro".into(),
        });
        let Response::StudioEditApplied { applied: b206, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: user_ops,
                by: StudioCaller::User,
                label: "User batch + rename part 0".into(),
                expect_version: Some(2),
            })
        else {
            panic!("User >200 batch should succeed");
        };
        assert_eq!(b206.version, 3);

        let Response::StudioEditHistory {
            version,
            cursor,
            steps,
            state,
            ..
        } = h.svc.handle(Request::StudioEditHistory { take: take_id })
        else {
            panic!("history failed");
        };
        assert_eq!(version, 3);
        assert_eq!(cursor, 3);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1].change_count, 200);
        assert_eq!(steps[2].change_count, 206);
        assert_eq!(
            state.parts,
            vec![StudioPart {
                at: 0,
                name: "Intro".into(),
                plays_at: None,
            }]
        );
        assert!(!take_dir.join("edits.toml.tmp").exists());
    }

    #[test]
    fn edit_list_version_conflicts_author_undo_redo_and_events() {
        let h = StudioHarness::new();
        let (take_id, _take_dir) = create_recorded_take(&h, "Conflicts", 4);
        let mut events = h.subscribe();

        // Step 1 by User.
        let Response::StudioEditApplied { applied: s1, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 0,
                    to: 48_000,
                    why: "you".into(),
                }],
                by: StudioCaller::User,
                label: "User trim".into(),
                expect_version: Some(0),
            })
        else {
            panic!("step 1 failed");
        };
        assert_eq!(s1.version, 1);

        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTakeEdited { take, version: 1, edited_frames: 144_000, step }
                    if take == &take_id && step.by == StudioCaller::User && step.label == "User trim"
            )),
            "{evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTakeChanged { take } if take.id == take_id && take.edits_version == Some(1)
            )),
            "{evs:?}"
        );

        // Agent cannot undo User step.
        let agent_undo_user = h.svc.handle(Request::StudioEditUndo {
            take: take_id.clone(),
            by: Some(StudioCaller::Agent),
            expect_version: Some(1),
        });
        assert!(
            matches!(agent_undo_user, Response::Error { ref message } if message.contains("person, not the assistant")),
            "{agent_undo_user:?}"
        );

        // Step 2 by Agent.
        let Response::StudioEditApplied { applied: s2, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 48_000,
                    to: 72_000,
                    why: "silence-agent".into(),
                }],
                by: StudioCaller::Agent,
                label: "Agent trim".into(),
                expect_version: Some(1),
            })
        else {
            panic!("step 2 failed");
        };
        assert_eq!(s2.version, 2);

        // Stale expect_version must fail with the exact conflict message across all mutations.
        let conflict_msg = "The edits changed since you read them. Read them again.";
        for req in [
            Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 72_000,
                    to: 96_000,
                    why: "you".into(),
                }],
                by: StudioCaller::User,
                label: "Stale apply".into(),
                expect_version: Some(1),
            },
            Request::StudioEditUndo {
                take: take_id.clone(),
                by: Some(StudioCaller::Agent),
                expect_version: Some(1),
            },
            Request::StudioEditRedo {
                take: take_id.clone(),
                expect_version: Some(1),
            },
            Request::StudioEditRevertAgentSince {
                take: take_id.clone(),
                since_step: s2.step,
                expect_version: Some(1),
            },
        ] {
            let resp = h.svc.handle(req);
            assert!(
                matches!(resp, Response::Error { ref message } if message == conflict_msg),
                "expected conflict message, got {resp:?}"
            );
        }

        // Agent can undo its own top step.
        let Response::StudioEditApplied { applied: u1, .. } =
            h.svc.handle(Request::StudioEditUndo {
                take: take_id.clone(),
                by: Some(StudioCaller::Agent),
                expect_version: Some(2),
            })
        else {
            panic!("agent undo failed");
        };
        assert_eq!(u1.version, 3);
        assert_eq!(u1.step, s2.step);
        assert_eq!(u1.edited_frames, 144_000);

        // Redo restores step 2.
        let Response::StudioEditApplied { applied: r1, .. } =
            h.svc.handle(Request::StudioEditRedo {
                take: take_id.clone(),
                expect_version: Some(3),
            })
        else {
            panic!("redo failed");
        };
        assert_eq!(r1.version, 4);
        assert_eq!(r1.edited_frames, 120_000);

        // User can undo an Agent step when by is User or None.
        let Response::StudioEditApplied { applied: u2, .. } =
            h.svc.handle(Request::StudioEditUndo {
                take: take_id.clone(),
                by: Some(StudioCaller::User),
                expect_version: Some(4),
            })
        else {
            panic!("user undo of agent step failed");
        };
        assert_eq!(u2.version, 5);
        assert_eq!(u2.edited_frames, 144_000);
    }

    #[test]
    fn edit_list_revert_agent_since_preserves_interleaved_user_edits_and_persists_restart() {
        let h = StudioHarness::new();
        let (take_id, take_dir) = create_recorded_take(&h, "Interleaved", 5);

        // Step 1: User cut
        let Response::StudioEditApplied { applied: st1, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 0,
                    to: 10_000,
                    why: "you".into(),
                }],
                by: StudioCaller::User,
                label: "User 1".into(),
                expect_version: Some(0),
            })
        else {
            panic!("st1");
        };
        // Step 2: Agent cut (before N, should be kept)
        let Response::StudioEditApplied { applied: st2, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![StudioEditOp::Cut {
                    from: 20_000,
                    to: 30_000,
                    why: "silence-agent".into(),
                }],
                by: StudioCaller::Agent,
                label: "Agent 1".into(),
                expect_version: Some(st1.version),
            })
        else {
            panic!("st2");
        };
        // Step 3: Agent batch (N, should be reverted)
        let Response::StudioEditApplied { applied: st3, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![
                    StudioEditOp::Cut {
                        from: 40_000,
                        to: 55_000,
                        why: "pace".into(),
                    },
                    StudioEditOp::Split {
                        at: 60_000,
                        name: "AgentPart".into(),
                    },
                ],
                by: StudioCaller::Agent,
                label: "Agent 2".into(),
                expect_version: Some(st2.version),
            })
        else {
            panic!("st3");
        };
        // Step 4: User interleaved edit (must be preserved)
        let Response::StudioEditApplied { applied: st4, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![
                    StudioEditOp::Cut {
                        from: 70_000,
                        to: 80_000,
                        why: "you".into(),
                    },
                    StudioEditOp::Silence {
                        track: "Mix".into(),
                        from: 85_000,
                        to: 90_000,
                        fill: StudioSilenceFill::RoomTone,
                    },
                ],
                by: StudioCaller::User,
                label: "User 2".into(),
                expect_version: Some(st3.version),
            })
        else {
            panic!("st4");
        };
        // Step 5: Agent edit after user edit (must be reverted)
        let Response::StudioEditApplied { applied: st5, .. } =
            h.svc.handle(Request::StudioEditApply {
                take: take_id.clone(),
                ops: vec![
                    StudioEditOp::Shift {
                        track: "Mix".into(),
                        samples: 128,
                    },
                    StudioEditOp::Cut {
                        from: 100_000,
                        to: 110_000,
                        why: "pace".into(),
                    },
                ],
                by: StudioCaller::Agent,
                label: "Agent 3".into(),
                expect_version: Some(st4.version),
            })
        else {
            panic!("st5");
        };

        let Response::StudioEditApplied { applied: rev, .. } =
            h.svc.handle(Request::StudioEditRevertAgentSince {
                take: take_id.clone(),
                since_step: st3.step,
                expect_version: Some(st5.version),
            })
        else {
            panic!("revert agent since failed");
        };
        assert_eq!(rev.by, StudioCaller::User);
        assert_eq!(rev.version, 6);
        // Kept cuts: 10_000 (st1) + 10_000 (st2) + 10_000 (st4) = 30_000 cut out of 240_000.
        assert_eq!(rev.edited_frames, 210_000);
        assert!(take_dir.join(nv_record::edits::EDITS_FILE).is_file());
        assert!(!take_dir.join("edits.toml.tmp").exists());

        // Restart the service against the same recordings directory and verify persisted history.
        let h2 = h.restart_in_place();
        let Response::StudioEditHistory {
            version,
            cursor,
            steps,
            state,
            ..
        } = h2.svc.handle(Request::StudioEditHistory {
            take: take_id.clone(),
        })
        else {
            panic!("history after restart failed");
        };
        assert_eq!(version, 6);
        assert_eq!(cursor, 6);
        assert_eq!(steps.len(), 6);
        assert_eq!(steps[0].by, StudioCaller::User);
        assert_eq!(steps[1].by, StudioCaller::Agent);
        assert_eq!(steps[2].by, StudioCaller::Agent);
        assert_eq!(steps[3].by, StudioCaller::User);
        assert_eq!(steps[4].by, StudioCaller::Agent);
        assert_eq!(steps[5].by, StudioCaller::User);
        assert_eq!(state.cuts.len(), 3);
        assert_eq!(state.silences.len(), 1);
        assert!(state.shifts.is_empty());
        assert!(state.parts.is_empty());

        // The revert step is itself undoable and redoable after restart.
        let Response::StudioEditApplied {
            applied: undone_rev,
            ..
        } = h2.svc.handle(Request::StudioEditUndo {
            take: take_id.clone(),
            by: Some(StudioCaller::User),
            expect_version: Some(6),
        })
        else {
            panic!("undo revert after restart failed");
        };
        assert_eq!(undone_rev.version, 7);
        assert_eq!(undone_rev.edited_frames, 185_000);

        let Response::StudioEditApplied {
            applied: redone_rev,
            ..
        } = h2.svc.handle(Request::StudioEditRedo {
            take: take_id,
            expect_version: Some(7),
        })
        else {
            panic!("redo revert after restart failed");
        };
        assert_eq!(redone_rev.version, 8);
        assert_eq!(redone_rev.edited_frames, 210_000);
    }

    #[test]
    fn lost_sound_is_in_the_status_and_its_marker_never_answers_for_another() {
        let h = StudioHarness::new();
        let take_dir = h.rec_dir.join("2026-12-13 1007 Lossy");
        fs::create_dir_all(&take_dir).unwrap();
        let status = |h: &StudioHarness| match h.svc.handle(Request::StudioStatus) {
            Response::StudioStatus { status } => status,
            other => panic!("status failed: {other:?}"),
        };
        {
            let mut st = lock(&h.svc.studio().state);
            st.last_rate = 48_000;
            st.engine_last_stopped = false;
            st.engine_rec = Some(EngineRecordingState {
                state: TransportState::Recording,
                dir: take_dir.clone(),
                take_id: "2026-12-13 1007 Lossy".into(),
                take_name: "Lossy".into(),
                rate: 48_000,
                frames: 960_000,
                sources: vec!["sim-podmic-usb".into()],
                paused_by: None,
                pause_started: None,
                pause_count: 0,
                auto_pause: None,
                disk_free_bytes: None,
                disk_left_secs: None,
                pending_pause_by: None,
                pending_auto_pause: None,
                // The person has just asked for a marker.
                pending_marker_by: Some(StudioCaller::User),
                pending_marker_kind: Some(StudioMarkerKind::Mistake),
                marker_seq: 0,
                has_soundboard: false,
                engine_generation: None,
            });
        }
        assert_eq!(status(&h).sound_lost_secs, None);

        let mut events = h.subscribe();
        h.svc
            .on_studio_recording_report(EngineReport::RecordingMarker {
                frame: 480_000,
                kind: MarkerKind::Dropout,
                label: "Sound lost (1.5 s)".into(),
            });
        h.svc
            .on_studio_recording_report(EngineReport::RecordingSoundLost {
                frames: 72_000,
                total_frames: 72_000,
            });
        assert_eq!(status(&h).sound_lost_secs, Some(1.5));
        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioMarkerAdded { marker, .. }
                    if marker.kind == StudioMarkerKind::Dropout
                        && marker.frame == 480_000
                        && marker.by.is_none()
            )),
            "{evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTransportChanged { status } if status.sound_lost_secs == Some(1.5)
            )),
            "{evs:?}"
        );
        {
            let st = lock(&h.svc.studio().state);
            let er = st.engine_rec.as_ref().unwrap();
            assert_eq!(er.pending_marker_by, Some(StudioCaller::User));
            assert_eq!(er.pending_marker_kind, Some(StudioMarkerKind::Mistake));
        }

        // It is still told after the take is stopped.
        h.svc
            .on_studio_recording_report(EngineReport::RecordingState {
                state: RecordingTransportState::Stopped,
                dir: Some(take_dir),
                frames: 960_000,
                rate: 48_000,
                auto_pause: None,
            });
        let after = status(&h);
        assert_eq!(after.state, StudioTransportState::Stopped);
        assert_eq!(after.sound_lost_secs, Some(1.5));
    }

    #[test]
    fn stopped_status_retains_final_frames_for_engine_and_spontaneous_stop() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let take_dir = h.rec_dir.join("2026-12-13 1005 Engine");
        fs::create_dir_all(&take_dir).unwrap();

        // Simulate an active engine recording that paused once and reached 96_000 frames.
        {
            let mut st = lock(&h.svc.studio().state);
            st.selected_sources = vec![dev];
            st.last_take_id = Some("2026-12-13 1005 Engine".into());
            st.last_take_name = Some("Engine".into());
            st.last_take_dir = Some(take_dir.clone());
            st.last_rate = 48_000;
            st.engine_last_stopped = false;
            st.engine_rec = Some(EngineRecordingState {
                state: TransportState::Recording,
                dir: take_dir.clone(),
                take_id: "2026-12-13 1005 Engine".into(),
                take_name: "Engine".into(),
                rate: 48_000,
                frames: 48_000,
                sources: vec!["sim-podmic-usb".into()],
                paused_by: None,
                pause_started: None,
                pause_count: 1,
                auto_pause: None,
                disk_free_bytes: None,
                disk_left_secs: None,
                pending_pause_by: None,
                pending_auto_pause: None,
                pending_marker_by: None,
                pending_marker_kind: None,
                marker_seq: 0,
                has_soundboard: false,
                engine_generation: None,
            });
        }

        // Spontaneous stop report from the audio engine with final frames = 96_000.
        let mut events = h.subscribe();
        h.svc
            .on_studio_recording_report(EngineReport::RecordingState {
                state: RecordingTransportState::Stopped,
                dir: Some(take_dir.clone()),
                frames: 96_000,
                rate: 48_000,
                auto_pause: None,
            });

        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("status failed");
        };
        assert_eq!(status.state, StudioTransportState::Stopped);
        assert_eq!(status.position_frames, 96_000);
        assert!((status.position_secs - 2.0).abs() < 1e-6);
        assert_eq!(status.pause_count, 1);

        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Stopped
                        && status.position_frames == 96_000
                        && (status.position_secs - 2.0).abs() < 1e-6
            )),
            "{evs:?}"
        );

        // Engine crash / exit fallback also retains last known frames.
        {
            let mut st = lock(&h.svc.studio().state);
            st.engine_last_stopped = false;
            st.engine_rec = Some(EngineRecordingState {
                state: TransportState::Recording,
                dir: take_dir.clone(),
                take_id: "2026-12-13 1005 Engine".into(),
                take_name: "Engine".into(),
                rate: 48_000,
                frames: 120_000,
                sources: vec!["sim-podmic-usb".into()],
                paused_by: None,
                pause_started: None,
                pause_count: 0,
                auto_pause: None,
                disk_free_bytes: None,
                disk_left_secs: None,
                pending_pause_by: None,
                pending_auto_pause: None,
                pending_marker_by: None,
                pending_marker_kind: None,
                marker_seq: 0,
                has_soundboard: false,
                engine_generation: None,
            });
        }
        h.svc.on_studio_engine_exit(1, "engine exited");
        let Response::StudioStatus { status: exited } = h.svc.handle(Request::StudioStatus) else {
            panic!("status after exit failed");
        };
        assert_eq!(exited.state, StudioTransportState::Stopped);
        assert_eq!(exited.position_frames, 120_000);
        assert!((exited.position_secs - 2.5).abs() < 1e-6);

        // Starting a new take resets frames to 0.
        let Response::StudioTransport { status: started } = h.svc.handle(Request::StudioStart {
            name: Some("Fresh".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start fresh failed");
        };
        assert_eq!(started.state, StudioTransportState::Recording);
        assert_eq!(started.position_frames, 0);
        assert_eq!(started.pause_count, 0);
    }

    static CLEAN_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct CleanRng(u64);

    impl CleanRng {
        fn next_f64(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
        }
    }

    fn db_to_lin(db: f64) -> f32 {
        10f64.powf(db / 20.0) as f32
    }

    fn sec_frames(s: f64, rate: u32) -> usize {
        (s * f64::from(rate)).round() as usize
    }

    fn sine_rms_mono(freq_hz: f64, rms_db: f64, rate: u32, frames: usize) -> Vec<f32> {
        let amp = db_to_lin(rms_db) * std::f32::consts::SQRT_2;
        (0..frames)
            .map(|i| {
                (2.0 * std::f64::consts::PI * freq_hz * i as f64 / f64::from(rate)).sin() as f32
                    * amp
            })
            .collect()
    }

    fn white_noise_rms_mono(rms_db: f64, frames: usize, seed: u64) -> Vec<f32> {
        let mut rng = CleanRng(seed);
        let mut out: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
        let sum_sq: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let cur = (sum_sq / frames.max(1) as f64).sqrt();
        if cur > 0.0 {
            let scale = db_to_lin(rms_db) / cur as f32;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }

    fn voiced_phrase_mono(
        f0_hz: f64,
        rms_db: f64,
        rate: u32,
        frames: usize,
        tilt_high: f64,
    ) -> Vec<f32> {
        let mut out = vec![0.0f32; frames];
        let harmonics = [
            (1.0, 1.0),
            (2.0, 0.7),
            (3.0, 0.45 * tilt_high),
            (4.0, 0.25 * tilt_high),
            (6.0, 0.18 * tilt_high),
        ];
        for (i, dst) in out.iter_mut().enumerate() {
            let t = i as f64 / f64::from(rate);
            let mut s = 0.0f64;
            for &(mul, amp) in &harmonics {
                s += amp * (2.0 * std::f64::consts::PI * f0_hz * mul * t).sin();
            }
            *dst = s as f32;
        }
        let sq: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let cur = (sq / frames.max(1) as f64).sqrt() as f32;
        if cur > 0.0 {
            let gain = db_to_lin(rms_db) / cur;
            for s in &mut out {
                *s *= gain;
            }
        }
        out
    }

    fn breath_noise_mono(rms_db: f64, rate: u32, frames: usize, seed: u64) -> Vec<f32> {
        let mut rng = CleanRng(seed);
        let mut buf: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
        let hp_a = (-2.0 * std::f64::consts::PI * 400.0 / f64::from(rate)).exp();
        let lp_a = (-2.0 * std::f64::consts::PI * 4500.0 / f64::from(rate)).exp();
        let mut prev_x = 0.0f64;
        let mut hp_y = 0.0f64;
        let mut lp_y = 0.0f64;
        for s in &mut buf {
            let x = f64::from(*s);
            hp_y = hp_a * (hp_y + x - prev_x);
            prev_x = x;
            lp_y = (1.0 - lp_a) * hp_y + lp_a * lp_y;
            *s = lp_y as f32;
        }
        let sq: f64 = buf.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let cur = (sq / frames.max(1) as f64).sqrt() as f32;
        if cur > 0.0 {
            let gain = db_to_lin(rms_db) / cur;
            for s in &mut buf {
                *s *= gain;
            }
        }
        buf
    }

    fn mono_to_stereo(mono: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(mono.len() * 2);
        for &s in mono {
            out.push(s);
            out.push(s);
        }
        out
    }

    fn create_take_with_mono_audio(
        h: &StudioHarness,
        folder: &str,
        name: &str,
        mono: &[f32],
    ) -> (String, PathBuf) {
        let dir = h.rec_dir.join(folder);
        let stereo = mono_to_stereo(mono);
        let mut t = nv_record::Take::create(TakeOptions::new(
            dir.clone(),
            name,
            48_000,
            h.clock.now(),
            vec![TrackSpec {
                name: "Mix".into(),
                file_name: "Mix.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 2,
            }],
        ))
        .unwrap();
        t.write(0, &stereo).unwrap();
        t.set_stopped(&h.clock.now().to_iso(), None);
        t.finish().unwrap();
        (folder.to_owned(), dir)
    }

    #[test]
    fn studio_analyse_silences_tighten_pauses_room_tone_loudness_and_target() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        let h = StudioHarness::new();
        let rate = 48_000u32;
        let mut mono = Vec::new();
        mono.extend(sine_rms_mono(240.0, -16.0, rate, sec_frames(1.0, rate)));
        mono.extend(white_noise_rms_mono(-65.0, sec_frames(1.5, rate), 11));
        mono.extend(sine_rms_mono(260.0, -16.0, rate, sec_frames(1.0, rate)));
        mono.extend(white_noise_rms_mono(-65.0, sec_frames(2.2, rate), 22));
        mono.extend(sine_rms_mono(220.0, -16.0, rate, sec_frames(1.0, rate)));
        let total_frames = mono.len() as u64;
        let (take_id, take_dir) =
            create_take_with_mono_audio(&h, "2026-12-13 1200 Pauses", "Pauses", &mono);

        // 1. FindSilences
        let Response::StudioAnalysis { result: sil } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Silences {
                min_s: Some(0.5),
                threshold_db: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("expected StudioAnalysis for Silences");
        };
        assert_eq!(nv_clean::active_clean_jobs(), 0);
        assert_eq!(sil.findings.len(), 2);
        assert!(sil.applied.is_none());

        // 2. TightenPauses preview == true leaves EditList untouched.
        let Response::StudioAnalysis { result: preview_tp } =
            h.svc.handle(Request::StudioAnalyse {
                take: take_id.clone(),
                kind: StudioAnalysisKind::TightenPauses {
                    longer_than_s: 0.7,
                    to_s: 0.4,
                    keep_breaths: true,
                    preview: true,
                },
                by: StudioCaller::Agent,
                expect_version: Some(0),
            })
        else {
            panic!("expected StudioAnalysis for TightenPauses preview");
        };
        assert_eq!(preview_tp.findings.len(), 2);
        assert!(preview_tp.applied.is_none());
        assert!(!take_dir.join(nv_record::edits::EDITS_FILE).exists());

        // 3. TightenPauses preview == false applies cuts as 1 undoable step.
        let mut events = h.subscribe();
        let Response::StudioAnalysis { result: applied_tp } =
            h.svc.handle(Request::StudioAnalyse {
                take: take_id.clone(),
                kind: StudioAnalysisKind::TightenPauses {
                    longer_than_s: 0.7,
                    to_s: 0.4,
                    keep_breaths: true,
                    preview: false,
                },
                by: StudioCaller::Agent,
                expect_version: Some(0),
            })
        else {
            panic!("expected StudioAnalysis for TightenPauses apply");
        };
        assert_eq!(nv_clean::active_clean_jobs(), 0);
        let app = applied_tp.applied.expect("applied edit step");
        assert_eq!(app.version, 1);
        assert_eq!(app.by, StudioCaller::Agent);
        assert!(app.edited_frames < total_frames);

        let evs = collect_events(&mut events);
        assert!(
            evs.iter()
                .any(|e| matches!(e, Event::StudioTakeEdited { version: 1, .. })),
            "{evs:?}"
        );

        // Stale expect_version must be refused.
        let stale = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::TightenPauses {
                longer_than_s: 0.7,
                to_s: 0.4,
                keep_breaths: true,
                preview: false,
            },
            by: StudioCaller::Agent,
            expect_version: Some(0),
        });
        assert!(matches!(stale, Response::Error { .. }), "{stale:?}");

        // Undo restores full length in 1 step.
        let Response::StudioEditApplied {
            applied: undone, ..
        } = h.svc.handle(Request::StudioEditUndo {
            take: take_id.clone(),
            by: Some(StudioCaller::Agent),
            expect_version: Some(1),
        })
        else {
            panic!("undo tighten pauses failed");
        };
        assert_eq!(undone.version, 2);
        assert_eq!(undone.edited_frames, total_frames);

        // 4. RoomTone capture & fill (on: true) -> 1 undo step, then on: false -> 1 undo step.
        let Response::StudioAnalysis { result: rt_on } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: Some(sec_frames(1.2, rate) as u64),
                on: true,
                capture_only: false,
            },
            by: StudioCaller::Agent,
            expect_version: Some(2),
        }) else {
            panic!("expected StudioAnalysis for RoomTone on");
        };
        assert_eq!(nv_clean::active_clean_jobs(), 0);
        assert!(take_dir.join(ROOM_TONE_FILE).is_file());
        assert!(rt_on.findings.iter().any(|f| f.id == "rt-capture"));
        let rt_app = rt_on.applied.expect("RoomTone on applied step");
        assert_eq!(rt_app.version, 3);

        let Response::StudioEditHistory {
            state: rt_state, ..
        } = h.svc.handle(Request::StudioEditHistory {
            take: take_id.clone(),
        })
        else {
            panic!("history failed");
        };
        assert!(!rt_state.silences.is_empty());
        assert!(
            rt_state
                .silences
                .iter()
                .all(|s| s.fill == StudioSilenceFill::RoomTone)
        );

        let Response::StudioAnalysis { result: rt_off } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: false,
                capture_only: false,
            },
            by: StudioCaller::User,
            expect_version: Some(3),
        }) else {
            panic!("expected StudioAnalysis for RoomTone off");
        };
        assert_eq!(rt_off.applied.expect("RoomTone off step").version, 4);

        let Response::StudioEditHistory {
            state: rt_cleared, ..
        } = h.svc.handle(Request::StudioEditHistory {
            take: take_id.clone(),
        })
        else {
            panic!("history failed");
        };
        assert!(rt_cleared.silences.is_empty());

        // 5. Loudness (raw vs edited) and CheckTarget
        let Response::StudioAnalysis { result: loud_raw } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Loudness {
                from: None,
                to: None,
                edited: false,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("loudness raw failed");
        };
        let stats_raw = loud_raw.loudness.expect("loudness stats");
        assert!(stats_raw.lufs_i > -30.0 && stats_raw.lufs_i < -5.0);

        // Cut the quiet middle segment and measure edited loudness with range.
        h.svc.handle(Request::StudioEditApply {
            take: take_id.clone(),
            ops: vec![StudioEditOp::Cut {
                from: sec_frames(1.0, rate) as u64,
                to: sec_frames(2.5, rate) as u64,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Cut silence".into(),
            expect_version: Some(4),
        });
        let Response::StudioAnalysis { result: loud_ed } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Loudness {
                from: Some(0),
                to: Some(sec_frames(2.0, rate) as u64),
                edited: true,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("loudness edited failed");
        };
        assert!(loud_ed.loudness.is_some());

        let Response::StudioAnalysis { result: chk } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::CheckTarget {
                target: "youtube-voice".into(),
                edited: true,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("check target failed");
        };
        let tc = chk.target_check.expect("target check");
        assert_eq!(tc.target, "youtube-voice");
        assert!(!tc.items.is_empty());
        assert!(chk.loudness.is_some());

        let bad_target = h.svc.handle(Request::StudioAnalyse {
            take: take_id,
            kind: StudioAnalysisKind::CheckTarget {
                target: "unknown-target".into(),
                edited: false,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        });
        assert!(
            matches!(bad_target, Response::Error { .. }),
            "{bad_target:?}"
        );
        assert_eq!(nv_clean::active_clean_jobs(), 0);
    }

    #[test]
    fn studio_analyse_breaths_pops_clicks_match_voice_and_recording_guard() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        let h = StudioHarness::new();
        let rate = 48_000u32;

        // Take with breath, pop, and mouth click.
        let mut mono = Vec::new();
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.2, rate), 1));
        mono.extend(voiced_phrase_mono(
            150.0,
            -18.0,
            rate,
            sec_frames(0.9, rate),
            1.0,
        ));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 2));
        mono.extend(breath_noise_mono(-36.0, rate, sec_frames(0.32, rate), 3));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 4));
        mono.extend(voiced_phrase_mono(
            165.0,
            -18.0,
            rate,
            sec_frames(0.9, rate),
            1.0,
        ));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.6, rate), 5));

        // Inject a 60 Hz plosive burst at 2.85 s.
        let pop_start = sec_frames(2.85, rate);
        let pop_len = sec_frames(0.055, rate);
        for i in 0..pop_len {
            let env = (std::f64::consts::PI * i as f64 / pop_len as f64).sin();
            let val =
                0.35 * env * (2.0 * std::f64::consts::PI * 60.0 * i as f64 / f64::from(rate)).sin();
            mono[pop_start + i] += val as f32;
        }
        // Inject a short ~2 ms high-frequency mouth click at 3.05 s.
        let click_start = sec_frames(3.05, rate);
        let click_len = sec_frames(0.002, rate).max(4);
        for d in 0..click_len {
            let w = (std::f64::consts::PI * d as f64 / click_len as f64).sin() as f32;
            mono[click_start + d] += 0.25
                * w
                * (2.0 * std::f64::consts::PI * 4200.0 * d as f64 / f64::from(rate)).sin() as f32;
        }

        let (take_id, take_dir) =
            create_take_with_mono_audio(&h, "2026-12-13 1215 Clean2", "Clean2", &mono);

        // Breaths & ReduceBreaths
        let Response::StudioAnalysis { result: br } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Breaths {
                from: None,
                to: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("breaths failed");
        };
        assert!(!br.findings.is_empty(), "expected breath detection");

        let Response::StudioAnalysis { result: red_br } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::ReduceBreaths {
                db: -10.0,
                preview: false,
                skip_ids: Vec::new(),
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("reduce breaths failed");
        };
        assert!(!red_br.findings.is_empty());
        // F1: the breaths are really lowered: one undo step with one level change per breath.
        let applied_br = red_br
            .applied
            .as_ref()
            .expect("ReduceBreaths must apply an edit");
        let edits = EditList::open(&take_dir, rate).unwrap();
        assert_eq!(edits.history().len(), 1);
        assert_eq!(edits.history()[0].id, applied_br.step);
        assert_eq!(edits.history()[0].tool.as_deref(), Some("reduce-breaths"));
        assert_eq!(edits.gains().len(), red_br.findings.len());
        assert!(
            edits
                .gains()
                .iter()
                .all(|g| g.gain_mdb == -10_000 && g.track.is_none() && g.why == "breath")
        );
        assert!(red_br.findings[0].detail.contains("lowered -10.0 dB"));

        // Pops & FixPops
        let Response::StudioAnalysis { result: pops } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Pops {
                from: None,
                to: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("pops failed");
        };
        assert!(!pops.findings.is_empty(), "expected pop detection");
        let first_pop_id = pops.findings[0].id.clone();

        let Response::StudioAnalysis { result: fix_p } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::FixPops {
                ids: Some(vec![first_pop_id]),
                preview: false,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("fix pops failed");
        };
        assert_eq!(fix_p.findings.len(), 1);
        // F1: the chosen pop gets one soft level dip, as its own undo step.
        let applied_p = fix_p.applied.as_ref().expect("FixPops must apply an edit");
        let edits = EditList::open(&take_dir, rate).unwrap();
        assert_eq!(edits.history().len(), 2);
        assert_eq!(edits.history()[1].id, applied_p.step);
        assert_eq!(edits.history()[1].tool.as_deref(), Some("fix-pops"));
        let pop_gains: Vec<_> = edits.gains().iter().filter(|g| g.why == "pop").collect();
        assert_eq!(pop_gains.len(), 1);
        assert_eq!(pop_gains[0].from, fix_p.findings[0].from_frame);

        // Clicks: markers only, never auto-cut audio!
        let Response::StudioAnalysis { result: clicks } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Clicks {
                from: None,
                to: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("clicks failed");
        };
        assert!(!clicks.findings.is_empty(), "expected click detection");
        assert!(clicks.applied.is_none());
        assert_eq!(
            EditList::open(&take_dir, rate).unwrap().history().len(),
            2,
            "clicks never add an edit step"
        );

        // MatchVoice against a brighter reference take
        let mut ref_mono = Vec::new();
        ref_mono.extend(voiced_phrase_mono(
            160.0,
            -16.0,
            rate,
            sec_frames(1.2, rate),
            2.5,
        ));
        let (ref_id, _) = create_take_with_mono_audio(&h, "2026-12-13 1210 Ref", "Ref", &ref_mono);

        let Response::StudioAnalysis { result: mv } = h.svc.handle(Request::StudioAnalyse {
            take: take_id,
            kind: StudioAnalysisKind::MatchVoice {
                reference_take: ref_id,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        }) else {
            panic!("match voice failed");
        };
        assert!(
            mv.suggested_params
                .iter()
                .any(|p| p.id == "voice-eq.presence")
        );
        assert!(mv.suggested_params.iter().any(|p| p.id == "trim.gain"));

        // Mutating Clean up ops must be refused while recording or paused!
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status: rec } = h.svc.handle(Request::StudioStart {
            name: Some("RecCleanGuard".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let active_id = rec.take_id.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 220.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 220.0, 0.2))
            .unwrap();
        let refused = h.svc.handle(Request::StudioAnalyse {
            take: active_id.clone(),
            kind: StudioAnalysisKind::TightenPauses {
                longer_than_s: 0.7,
                to_s: 0.4,
                keep_breaths: true,
                preview: false,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        });
        assert!(
            matches!(refused, Response::Error { ref message } if message == "Stop the recording before editing this take."),
            "{refused:?}"
        );
        h.svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        });
        let refused_paused = h.svc.handle(Request::StudioAnalyse {
            take: active_id,
            kind: StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: true,
                capture_only: false,
            },
            by: StudioCaller::User,
            expect_version: None,
        });
        assert!(
            matches!(refused_paused, Response::Error { .. }),
            "{refused_paused:?}"
        );
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        assert_eq!(nv_clean::active_clean_jobs(), 0);
    }

    #[test]
    fn a_file_without_measurable_loudness_survives_the_wire() {
        let report = nv_export::loudness::LoudnessReport {
            measured_lufs: f64::NEG_INFINITY,
            measured_true_peak_dbtp: -40.0,
            target_lufs: -16.0,
            ceiling_dbtp: -1.0,
            change_db: 0.0,
            limited: false,
            result_lufs: f64::NEG_INFINITY,
            result_true_peak_dbtp: -40.0,
            meets_target: false,
        };
        let out = ExportOutcome {
            path: "/x/short.wav".into(),
            bytes: 100,
            sample_rate: 48_000,
            channels: 1,
            frames: 4_000,
            format: Format::Wav(PcmDepth::Int24),
            measured: None,
            loudness: Some(report),
        };
        let file = to_export_file_outcome(None, out);
        let text = serde_json::to_string(&file).unwrap();
        let back: ExportFileOutcome = serde_json::from_str(&text).unwrap();
        assert_eq!(back, file);
    }

    #[test]
    fn a_chapter_is_read_again_and_plays_in_its_place() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let write = |hz: f32| {
            h.svc
                .studio_write_frames(0, &sine_samples(48_000, 1, hz, 0.25))
                .unwrap();
            h.svc
                .studio_write_frames(1, &sine_samples(48_000, 2, hz, 0.25))
                .unwrap();
        };
        let next = || {
            h.svc.handle(Request::StudioNextLine {
                by: StudioCaller::User,
            })
        };
        h.svc.handle(Request::StudioLoadScript {
            text: Some("# Intro\nFirst line.\n\n# Body\nSecond line.\n".into()),
            path: None,
            one_line_per_row: false,
            by: StudioCaller::User,
        });
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Chapters".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take = status.take_id.unwrap();
        write(220.0); // Intro 0..48k
        next();
        write(330.0); // Body 48k..96k
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // The assistant cannot start it; it can only ask.
        assert!(matches!(
            h.svc.handle(Request::StudioRetakeChapter {
                take: take.clone(),
                chapter: 1,
                count_in_secs: None,
                by: StudioCaller::Agent,
                confirm_token: None,
            }),
            Response::Error { .. }
        ));
        let Response::StudioPending { pending } =
            h.svc.handle(Request::StudioRequestRetakeChapter {
                take: take.clone(),
                chapter: 1,
                count_in_secs: None,
            })
        else {
            panic!("request failed");
        };
        assert!(matches!(
            pending.action,
            PendingAction::RetakeChapter { chapter: 1, .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioRequestRetakeChapter {
                take: take.clone(),
                chapter: 9,
                count_in_secs: None,
            }),
            Response::Error { .. }
        ));

        // The person retakes the Intro: the take goes on, on the chapter's first line.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioRetakeChapter {
            take: take.clone(),
            chapter: 1,
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("retake failed");
        };
        assert_eq!(status.state, StudioTransportState::Recording);
        let Response::StudioPrompter { state } = h.svc.handle(Request::StudioPrompterStatus) else {
            panic!("prompter status failed");
        };
        assert_eq!(state.retake_chapter, Some(1));
        assert_eq!(state.line_index, 0);
        write(440.0); // Intro again 96k..144k
        // Past the chapter's last line: the recording stops by itself.
        next();
        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("status failed");
        };
        assert_eq!(status.state, StudioTransportState::Stopped);

        let chapters = |h: &StudioHarness| {
            let Response::StudioChapters { chapters, .. } = h
                .svc
                .handle(Request::StudioListChapters { take: take.clone() })
            else {
                panic!("list chapters failed");
            };
            chapters
        };
        let list = chapters(&h);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "Intro");
        assert_eq!(list[0].readings.len(), 2);
        assert!(!list[0].readings[0].in_use && list[0].readings[1].in_use);
        assert_eq!(list[0].readings[1].from_frame, 96_000);
        // The new Intro plays first, the Body after it.
        assert_eq!((list[0].from_frame, list[0].to_frame), (0, 48_000));
        assert_eq!((list[1].from_frame, list[1].to_frame), (48_000, 96_000));

        // Use the previous reading: one undoable step, and the new one can come back.
        let Response::StudioEditApplied { applied, .. } =
            h.svc.handle(Request::StudioChooseChapterReading {
                take: take.clone(),
                chapter: 1,
                reading: 1,
                by: StudioCaller::Agent,
                expect_version: None,
            })
        else {
            panic!("choose failed");
        };
        assert_eq!(applied.edited_frames, 96_000);
        let list = chapters(&h);
        assert!(list[0].readings[0].in_use && !list[0].readings[1].in_use);
        h.svc.handle(Request::StudioEditUndo {
            take: take.clone(),
            by: None,
            expect_version: None,
        });
        let list = chapters(&h);
        assert!(list[0].readings[1].in_use);
        assert!(matches!(
            h.svc.handle(Request::StudioChooseChapterReading {
                take,
                chapter: 1,
                reading: 3,
                by: StudioCaller::User,
                expect_version: None,
            }),
            Response::Error { .. }
        ));
    }

    #[test]
    fn script_prompter_retakes_selection_and_end_of_script_autopause() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = h.subscribe();

        // Initially no script loaded.
        let Response::StudioScript {
            script: none_script,
            prompter: init_p,
        } = h.svc.handle(Request::StudioGetScript)
        else {
            panic!("get script failed");
        };
        assert!(none_script.is_none());
        assert!(!init_p.loaded);

        // Path validation: reject hidden file, traversal, non-script ext, and outside-HOME for Agent.
        let hidden_file = h._tmp.path().join(".hidden.md");
        fs::write(&hidden_file, "# Secret\nHidden line.\n").unwrap();
        assert!(matches!(
            h.svc.handle(Request::StudioLoadScript {
                text: None,
                path: Some(hidden_file),
                one_line_per_row: false,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioLoadScript {
                text: None,
                path: Some(PathBuf::from("/etc/passwd")),
                one_line_per_row: false,
                by: StudioCaller::Agent,
            }),
            Response::Error { .. }
        ));
        let rs_file = h._tmp.path().join("bad.rs");
        fs::write(&rs_file, "fn main() {}\n").unwrap();
        assert!(matches!(
            h.svc.handle(Request::StudioLoadScript {
                text: None,
                path: Some(rs_file),
                one_line_per_row: false,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));

        // Load valid Markdown script from regular file as User.
        let script_path = h._tmp.path().join("episode.md");
        fs::write(
            &script_path,
            "# Intro\nFirst line spoken.\n[pause]\n\n# Body\nSecond line spoken.\n",
        )
        .unwrap();
        let Response::StudioScript {
            script: Some(loaded),
            prompter: p_state,
        } = h.svc.handle(Request::StudioLoadScript {
            text: None,
            path: Some(script_path),
            one_line_per_row: false,
            by: StudioCaller::User,
        })
        else {
            panic!("load script failed");
        };
        assert_eq!(loaded.sections.len(), 2);
        assert_eq!(loaded.lines.len(), 2);
        assert!(loaded.lines[0].has_manual_pause);
        assert!(!loaded.lines[1].has_manual_pause);
        assert!(p_state.loaded);
        assert_eq!(p_state.line_index, 0);
        assert_eq!(
            p_state.line_id.as_deref(),
            Some(loaded.lines[0].id.as_str())
        );

        // PrompterSet works when Idle.
        let Response::StudioPrompter { state: set_p } = h.svc.handle(Request::StudioPrompterSet {
            mode: Some(PrompterMode::FixedSpeed),
            wpm: Some(170),
            line: Some(0),
            visible: Some(true),
            missing_only: None,
            take: None,
            by: StudioCaller::User,
        }) else {
            panic!("prompter set failed");
        };
        assert_eq!(set_p.mode, PrompterMode::FixedSpeed);
        assert_eq!(set_p.wpm, 170);
        assert!(set_p.visible);

        // Start recording -> sidecar persisted and initial LineStart marker written.
        let Response::StudioTransport { status: started } = h.svc.handle(Request::StudioStart {
            name: Some("Scripted".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = started.take_id.unwrap();
        let take_dir = started.take_dir.unwrap();
        assert!(nv_script::has_script_sidecar(&take_dir));
        assert!(started.auto_pause_config.script_end);

        // PrompterSet changing mode/line MUST be refused while recording! (wpm and visible are ok).
        for bad_set in [
            Request::StudioPrompterSet {
                mode: Some(PrompterMode::Manual),
                wpm: None,
                line: None,
                visible: None,
                missing_only: None,
                take: None,
                by: StudioCaller::Agent,
            },
            Request::StudioPrompterSet {
                mode: None,
                wpm: None,
                line: Some(1),
                visible: None,
                missing_only: None,
                take: None,
                by: StudioCaller::User,
            },
        ] {
            assert!(
                matches!(h.svc.handle(bad_set), Response::Error { .. }),
                "mode/line changes must be refused while recording"
            );
        }
        assert!(matches!(
            h.svc.handle(Request::StudioPrompterSet {
                mode: None,
                wpm: Some(140),
                line: None,
                visible: None,
                missing_only: None,
                take: None,
                by: StudioCaller::Agent,
            }),
            Response::StudioPrompter { ref state } if state.wpm == 140
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioLoadScript {
                text: Some("Another script.".into()),
                path: None,
                one_line_per_row: false,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));

        // Write 1s for Line 1 Take 1 (0..48_000).
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 220.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 220.0, 0.25))
            .unwrap();

        // Retake line 1 -> emits RetakeLine marker, increments current_take_no to 2.
        let Response::StudioPrompter {
            state: after_retake,
        } = h.svc.handle(Request::StudioRetakeLine {
            by: StudioCaller::User,
        })
        else {
            panic!("retake line failed");
        };
        assert_eq!(after_retake.line_index, 0);
        assert_eq!(after_retake.current_take_no, 2);

        // Write 1s for Line 1 Take 2 (48_000..96_000).
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 330.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 330.0, 0.25))
            .unwrap();

        // Next line -> advances to Line 2 and emits LineStart marker at 96_000.
        let Response::StudioPrompter { state: line2_p } = h.svc.handle(Request::StudioNextLine {
            by: StudioCaller::User,
        }) else {
            panic!("next line failed");
        };
        assert_eq!(line2_p.line_index, 1);
        assert_eq!(
            line2_p.line_id.as_deref(),
            Some(loaded.lines[1].id.as_str())
        );
        assert_eq!(line2_p.current_take_no, 1);

        // Write 1s for Line 2 Take 1 (96_000..144_000).
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 440.0, 0.25))
            .unwrap();

        // Next line past last line -> EndOfScript triggers studio_on_script_end() -> auto-pauses!
        let Response::StudioPrompter { state: end_p } = h.svc.handle(Request::StudioNextLine {
            by: StudioCaller::User,
        }) else {
            panic!("end of script next line failed");
        };
        assert!(end_p.line_id.is_none());

        let Response::StudioStatus {
            status: auto_paused,
        } = h.svc.handle(Request::StudioStatus)
        else {
            panic!("status failed");
        };
        assert_eq!(auto_paused.state, StudioTransportState::Paused);
        assert_eq!(auto_paused.paused_by, Some(PauseOrigin::Auto));
        assert_eq!(
            auto_paused.auto_pause.as_ref().map(|n| n.reason.as_str()),
            Some("script_end")
        );

        // PrompterSet allows line/mode/wpm changes while Paused (while StudioLoadScript stays blocked).
        assert!(matches!(
            h.svc.handle(Request::StudioPrompterSet {
                mode: Some(PrompterMode::Manual),
                wpm: Some(155),
                line: Some(0),
                visible: None,
                missing_only: None,
                take: None,
                by: StudioCaller::User,
            }),
            Response::StudioPrompter { ref state }
                if state.mode == PrompterMode::Manual && state.wpm == 155 && state.line_index == 0
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioLoadScript {
                text: Some("Another script.".into()),
                path: None,
                one_line_per_row: false,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));

        // Stop recording cleanly.
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // StudioGetTake populates line_takes, and StudioListLineTakes matches!
        let Response::StudioTake { take: detail } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("get take failed");
        };
        assert_eq!(detail.line_takes.len(), 2);
        assert_eq!(detail.line_takes[0].takes.len(), 2);
        assert!(!detail.line_takes[0].takes[0].chosen);
        assert!(detail.line_takes[0].takes[1].chosen);
        assert_eq!(detail.line_takes[0].takes[0].from_frame, 0);
        assert_eq!(detail.line_takes[0].takes[0].to_frame, 48_000);
        assert_eq!(detail.line_takes[0].takes[1].from_frame, 48_000);
        assert_eq!(detail.line_takes[0].takes[1].to_frame, 96_000);
        assert_eq!(detail.line_takes[1].takes.len(), 1);
        assert!(detail.line_takes[1].takes[0].chosen);
        // Stopping cut the first try of line 1.
        assert_eq!(detail.edits.version, 1);
        assert_eq!(detail.edits.edited_frames, 96_000);

        let Response::StudioLineTakes {
            lines: lt_groups, ..
        } = h.svc.handle(Request::StudioListLineTakes {
            take: take_id.clone(),
        })
        else {
            panic!("list line takes failed");
        };
        assert_eq!(lt_groups, detail.line_takes);

        // Select take 1 of line 1 -> cuts take 2 (48_000..96_000) as 1 undoable step & updates sidecar!
        let Response::StudioEditApplied { applied: sel1, .. } =
            h.svc.handle(Request::StudioSelectLineTake {
                take: take_id.clone(),
                line: loaded.lines[0].id.clone(),
                take_no: 1,
                by: StudioCaller::Agent,
                expect_version: Some(1),
            })
        else {
            panic!("select line take 1 failed");
        };
        assert_eq!(sel1.version, 2);
        assert_eq!(sel1.edited_frames, 96_000);

        let Response::StudioLineTakes {
            lines: after_sel, ..
        } = h.svc.handle(Request::StudioListLineTakes {
            take: take_id.clone(),
        })
        else {
            panic!("list line takes after select failed");
        };
        assert!(after_sel[0].takes[0].chosen);
        assert!(!after_sel[0].takes[1].chosen);

        // Select back take 2 -> restores take 2 and cuts take 1 as 1 undoable step!
        let Response::StudioEditApplied { applied: sel2, .. } =
            h.svc.handle(Request::StudioSelectLineTake {
                take: take_id.clone(),
                line: loaded.lines[0].id.clone(),
                take_no: 2,
                by: StudioCaller::User,
                expect_version: Some(2),
            })
        else {
            panic!("select line take 2 failed");
        };
        assert_eq!(sel2.version, 3);
        assert_eq!(sel2.edited_frames, 96_000);

        // Undo reverts to version 2's selection edits.
        let Response::StudioEditApplied { applied: u_sel, .. } =
            h.svc.handle(Request::StudioEditUndo {
                take: take_id,
                by: None,
                expect_version: Some(3),
            })
        else {
            panic!("undo select line take failed");
        };
        assert_eq!(u_sel.version, 4);
        assert_eq!(u_sel.edited_frames, 96_000);

        let evs = collect_events(&mut events);
        assert!(
            evs.iter()
                .any(|e| matches!(e, Event::StudioScriptLoaded { .. })),
            "{evs:?}"
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, Event::StudioPrompterChanged { .. })),
            "{evs:?}"
        );
    }

    #[test]
    fn security_pending_expiry_token_binding_one_time_and_rustguard() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let mut events = h.subscribe();

        // StudioRequestStart rejects invalid count_in_secs (NaN / > 10) and unknown sources.
        assert!(matches!(
            h.svc.handle(Request::StudioRequestStart {
                name: Some("Bad".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: Some(f32::NAN),
            }),
            Response::Error { .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioRequestStart {
                name: Some("Bad2".into()),
                sources: vec!["no-such-mic".into()],
                count_in_secs: Some(0.0),
            }),
            Response::Error { .. }
        ));

        // Expired pending confirmation (> 60s) must be rejected on confirm AND reject,
        // and emit PendingState::Expired.
        let Response::StudioPending { pending: p_exp } =
            h.svc.handle(Request::StudioRequestStart {
                name: Some("WillExpire".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
            })
        else {
            panic!("expected pending");
        };
        {
            let mut st = lock(&h.svc.studio().state);
            let entry = st
                .pending
                .iter_mut()
                .find(|p| p.confirmation.id == p_exp.id)
                .unwrap();
            entry.created = Instant::now() - Duration::from_secs(PENDING_EXPIRY_SECS + 1);
        }
        let confirm_exp = h.svc.handle(Request::StudioConfirmPending {
            id: p_exp.id.clone(),
            confirm_token: None,
        });
        assert!(
            matches!(confirm_exp, Response::Error { ref message } if message.contains("expired")),
            "{confirm_exp:?}"
        );
        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(|e| matches!(
                e,
                Event::StudioPendingResolved { pending }
                    if pending.id == p_exp.id && pending.state == PendingState::Expired
            )),
            "{evs:?}"
        );

        // Action-bound & one-time approved_tokens: mismatch is rejected AND consumes token;
        // expired token (>60s) is rejected; valid matching token works once then cannot be reused.
        {
            let mut st = lock(&h.svc.studio().state);
            st.approved_tokens.insert(
                "tok-wrong-action".into(),
                ApprovedToken {
                    action: PendingAction::StartRecording {
                        name: Some("ApprovedName".into()),
                        sources: vec![dev_id.clone()],
                        count_in_secs: None,
                    },
                    created: Instant::now(),
                },
            );
            st.approved_tokens.insert(
                "tok-expired".into(),
                ApprovedToken {
                    action: PendingAction::StartRecording {
                        name: Some("ExpiredTok".into()),
                        sources: vec![dev_id.clone()],
                        count_in_secs: None,
                    },
                    created: Instant::now() - Duration::from_secs(PENDING_EXPIRY_SECS + 1),
                },
            );
            st.approved_tokens.insert(
                "tok-once".into(),
                ApprovedToken {
                    action: PendingAction::StartRecording {
                        name: Some("Once".into()),
                        sources: vec![dev_id.clone()],
                        count_in_secs: None,
                    },
                    created: Instant::now(),
                },
            );
        }
        // Parameter mismatch ("OtherName" != "ApprovedName") refused and token consumed.
        assert!(matches!(
            h.svc.handle(Request::StudioStart {
                name: Some("OtherName".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
                by: StudioCaller::Agent,
                confirm_token: Some("tok-wrong-action".into()),
            }),
            Response::Error { .. }
        ));
        assert!(
            !lock(&h.svc.studio().state)
                .approved_tokens
                .contains_key("tok-wrong-action")
        );

        // Expired token refused.
        assert!(matches!(
            h.svc.handle(Request::StudioStart {
                name: Some("ExpiredTok".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
                by: StudioCaller::Agent,
                confirm_token: Some("tok-expired".into()),
            }),
            Response::Error { .. }
        ));

        // Valid matching token starts once, resets RECORD_CONFIRMED afterwards, and cannot be reused.
        let Response::StudioTransport { status: started } = h.svc.handle(Request::StudioStart {
            name: Some("Once".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::Agent,
            confirm_token: Some("tok-once".into()),
        }) else {
            panic!("expected start with valid token");
        };
        assert_eq!(started.state, StudioTransportState::Recording);
        assert!(
            h.svc
                .sentinel()
                .check_studio(StudioCapability::Record)
                .is_err(),
            "RECORD_CONFIRMED must be reset immediately after recording starts"
        );
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        // Reuse of tok-once must fail.
        assert!(matches!(
            h.svc.handle(Request::StudioStart {
                name: Some("Once".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
                by: StudioCaller::Agent,
                confirm_token: Some("tok-once".into()),
            }),
            Response::Error { .. }
        ));

        // Tripping RustGuard studio.record breaker blocks even User starts.
        for _ in 0..nv_guard::STUDIO_RECORD_FAILURES {
            h.svc
                .sentinel()
                .studio_failed(StudioCapability::Record, "simulated record failure");
        }
        let blocked = h.svc.handle(Request::StudioStart {
            name: Some("BlockedByGuard".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        });
        assert!(matches!(blocked, Response::Error { .. }), "{blocked:?}");
    }

    #[test]
    fn security_export_bounds_symlinks_mixer_steps_presets_and_script_paths() {
        let h = StudioHarness::new();
        let podmic = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        // Agent mixer step limit is enforced in daemon too (6 dB max).
        let big_jump = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro.clone(),
            param: "trim.gain".into(),
            value: 12.0,
            by: StudioCaller::Agent,
        });
        assert!(matches!(big_jump, Response::Error { .. }), "{big_jump:?}");
        // User is not step-limited.
        assert!(matches!(
            h.svc.handle(Request::StudioMixerSet {
                channel: wmicro.clone(),
                param: "trim.gain".into(),
                value: 12.0,
                by: StudioCaller::User,
            }),
            Response::StudioMixerParamSet { .. }
        ));
        // PodMic USB software strip remains locked out (D17.6).
        assert!(matches!(
            h.svc.handle(Request::StudioMixerSet {
                channel: podmic.clone(),
                param: "trim.gain".into(),
                value: 1.0,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));

        // save_voice_preset refuses built-in preset IDs as well as display names.
        let builtin_id_clash = h.svc.handle(Request::StudioSaveVoicePreset {
            channel: wmicro,
            name: "youtube-narration".into(),
            create_only: true,
            by: StudioCaller::Agent,
            values: None,
        });
        assert!(
            matches!(builtin_id_clash, Response::Error { .. }),
            "{builtin_id_clash:?}"
        );

        // Create a stopped take to test export bounds.
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("BoundTake".into()),
            sources: vec![podmic],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let take_dir = status.take_dir.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(24_000, 1, 440.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(24_000, 2, 440.0, 0.25))
            .unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        let approved = h._tmp.path().join("approved");
        let outside = h._tmp.path().join("outside");
        let prefix_sibling = h._tmp.path().join("approved-evil");
        fs::create_dir_all(&approved).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&prefix_sibling).unwrap();

        // StudioExportAllowDir rejects `..` traversal and missing dirs.
        assert!(matches!(
            h.svc.handle(Request::StudioExportAllowDir {
                dir: approved.join("../outside"),
            }),
            Response::Error { .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioExportAllowDir {
                dir: h._tmp.path().join("does-not-exist"),
            }),
            Response::Error { .. }
        ));

        // Approve `approved/`.
        assert!(matches!(
            h.svc.handle(Request::StudioExportAllowDir {
                dir: approved.clone(),
            }),
            Response::StudioExportDirs { .. }
        ));

        // Traversal via non-existent subdir + `..`, prefix sibling, and symlinks must all be refused.
        for bad_dir in [
            approved.join("missing/../../outside"),
            prefix_sibling,
            outside.clone(),
        ] {
            let resp = h.svc.handle(Request::StudioExportStart {
                take: take_id.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(bad_dir),
                edited: true,
                by: StudioCaller::Agent,
                base_name: None,
                conflict: None,
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            });
            assert!(matches!(resp, Response::Error { .. }), "{resp:?}");
        }

        #[cfg(unix)]
        {
            let link_out = approved.join("escape-link");
            std::os::unix::fs::symlink(&outside, &link_out).unwrap();
            assert!(matches!(
                h.svc.handle(Request::StudioExportStart {
                    take: take_id.clone(),
                    preset: Some("youtube-voice-wav".into()),
                    format: None,
                    what: ExportWhat::Mix,
                    target_dir: Some(link_out),
                    edited: true,
                    by: StudioCaller::Agent,
                    base_name: None,
                    conflict: None,
                    tracks: None,
                    range: None,
                    split_at_pauses: false,
                    loudness_override: None,
                    chapter_timestamps: false,
                    enhanced: false,
                }),
                Response::Error { .. }
            ));

            // Dangling symlink inside approved/ pointing outside must also be refused.
            let dangling = approved.join("dangling-link");
            std::os::unix::fs::symlink(outside.join("missing"), &dangling).unwrap();
            assert!(matches!(
                h.svc.handle(Request::StudioExportStart {
                    take: take_id.clone(),
                    preset: Some("youtube-voice-wav".into()),
                    format: None,
                    what: ExportWhat::Mix,
                    target_dir: Some(dangling),
                    edited: true,
                    by: StudioCaller::Agent,
                    base_name: None,
                    conflict: None,
                    tracks: None,
                    range: None,
                    split_at_pauses: false,
                    loudness_override: None,
                    chapter_timestamps: false,
                    enhanced: false,
                }),
                Response::Error { .. }
            ));

            // Symlinked take Export/ pointing outside take_dir must be refused for Agent!
            let take_export = take_dir.join("Export");
            std::os::unix::fs::symlink(&outside, &take_export).unwrap();
            assert!(matches!(
                h.svc.handle(Request::StudioExportStart {
                    take: take_id.clone(),
                    preset: Some("youtube-voice-wav".into()),
                    format: None,
                    what: ExportWhat::Mix,
                    target_dir: Some(take_export),
                    edited: true,
                    by: StudioCaller::Agent,
                    base_name: None,
                    conflict: None,
                    tracks: None,
                    range: None,
                    split_at_pauses: false,
                    loudness_override: None,
                    chapter_timestamps: false,
                    enhanced: false,
                }),
                Response::Error { .. }
            ));
            assert!(matches!(
                h.svc.handle(Request::StudioExportStart {
                    take: take_id,
                    preset: Some("youtube-voice-wav".into()),
                    format: None,
                    what: ExportWhat::Mix,
                    target_dir: None,
                    edited: true,
                    by: StudioCaller::Agent,
                    base_name: None,
                    conflict: None,
                    tracks: None,
                    range: None,
                    split_at_pauses: false,
                    loudness_override: None,
                    chapter_timestamps: false,
                    enhanced: false,
                }),
                Response::Error { .. }
            ));

            // Hidden-dir symlink inside $HOME pointing to visible script must be refused for Agent.
            let home_sim = h._tmp.path().join("home-sim");
            fs::create_dir_all(home_sim.join("visible")).unwrap();
            fs::create_dir_all(home_sim.join(".secret")).unwrap();
            let visible_md = home_sim.join("visible/script.md");
            fs::write(&visible_md, "# Hello\nWorld.\n").unwrap();
            let hidden_link = home_sim.join(".secret/alias.md");
            std::os::unix::fs::symlink(&visible_md, &hidden_link).unwrap();
            assert!(
                validate_script_path_in(&hidden_link, StudioCaller::Agent, Some(&home_sim))
                    .is_err()
            );
            assert!(
                validate_script_path_in(&visible_md, StudioCaller::Agent, Some(&home_sim)).is_ok()
            );
        }
    }

    #[test]
    fn pw_podmic_usb_enforces_d17_6_software_lockout_across_all_mappings() {
        let h = StudioHarness::new();
        let usb_podmic = h.svc.add_seen(nv_drivers::detect::Seen {
            port: "3-2".into(),
            vendor: 0x19f7,
            product: 0x004a,
            firmware: "1.1.9".into(),
            model: Some(&nv_drivers::models::PODMIC_USB),
        });
        assert_eq!(usb_podmic, "usb-3-2");

        // 1. Direct PipeWire node name matching PodMic USB without prior AudioSources probe.
        let direct_pw = "pw:alsa_input.usb-RODE_PodMic_USB-00.mono-fallback";
        let resp = h.svc.handle(Request::StudioMixerSet {
            channel: direct_pw.into(),
            param: "voice-eq.presence".into(),
            value: 2.0,
            by: StudioCaller::User,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");
        let resp = h.svc.handle(Request::StudioApplyVoicePreset {
            channel: direct_pw.into(),
            preset: "radio".into(),
            by: StudioCaller::User,
        });
        assert!(matches!(resp, Response::Error { .. }), "{resp:?}");

        // 2. Arbitrary PipeWire node name linked via USB overlay from AudioSources (`device: Some("usb-3-2")`)
        //    and via node description (`description: "PodMic USB Mono"`).
        let overlay_pw = "pw:custom.desk.mic.1";
        let desc_pw = "pw:custom.desk.mic.2";
        let other_pw = "pw:alsa_input.pci-0000_00_1f.3.analog-stereo";

        // Before overlay, an arbitrary node name allows software processing.
        assert!(matches!(
            h.svc.handle(Request::StudioMixerSet {
                channel: overlay_pw.into(),
                param: "voice-eq.presence".into(),
                value: 1.5,
                by: StudioCaller::User,
            }),
            Response::StudioMixerParamSet { .. }
        ));

        h.svc.record_probed_audio_sources(&[
            nv_ipc::AudioSource {
                name: "custom.desk.mic.1".into(),
                serial: Some(10),
                description: "Generic USB Audio".into(),
                channels: Some(1),
                device: Some(usb_podmic.clone()),
            },
            nv_ipc::AudioSource {
                name: "custom.desk.mic.2".into(),
                serial: Some(11),
                description: "PodMic USB Mono".into(),
                channels: Some(1),
                device: None,
            },
            nv_ipc::AudioSource {
                name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                serial: Some(12),
                description: "Built-in Audio Analog Stereo".into(),
                channels: Some(2),
                device: None,
            },
        ]);

        // Also verify open engine AudioNode mapping for a third arbitrary node name.
        let engine_pw = "pw:engine.opened.podmic";
        h.svc.record_open_audio_nodes(&[nv_ipc::AudioNode {
            device: usb_podmic.clone(),
            node: Some("engine.opened.podmic".into()),
            channels: Some(1),
            rate: Some(48_000),
            error: None,
        }]);

        // Ensure all PodMic pw: channels report software_processing_allowed = false and refuse DSP edits.
        for pw_ch in [direct_pw, overlay_pw, desc_pw, engine_pw] {
            let err = h.svc.handle(Request::StudioMixerSet {
                channel: pw_ch.into(),
                param: "comp.ratio".into(),
                value: 3.0,
                by: StudioCaller::User,
            });
            assert!(
                matches!(err, Response::Error { .. }),
                "expected D17.6 refusal on {pw_ch}, got {err:?}"
            );
            let preset_err = h.svc.handle(Request::StudioApplyVoicePreset {
                channel: pw_ch.into(),
                preset: "podcast-host".into(),
                by: StudioCaller::User,
            });
            assert!(
                matches!(preset_err, Response::Error { .. }),
                "expected D17.6 preset refusal on {pw_ch}, got {preset_err:?}"
            );
        }

        // Generic non-PodMic PipeWire source still allows software strip processing.
        assert!(matches!(
            h.svc.handle(Request::StudioMixerSet {
                channel: other_pw.into(),
                param: "voice-eq.presence".into(),
                value: 2.0,
                by: StudioCaller::User,
            }),
            Response::StudioMixerParamSet { .. }
        ));

        let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
            panic!("mixer get failed");
        };
        for pw_ch in [direct_pw, overlay_pw, desc_pw, engine_pw] {
            let strip = state
                .channels
                .iter()
                .find(|c| c.channel == pw_ch)
                .unwrap_or_else(|| panic!("missing channel {pw_ch}"));
            assert!(
                !strip.software_processing_allowed,
                "expected software_processing_allowed = false for {pw_ch}"
            );
            assert!(
                strip.params.iter().all(|p| !p.writable),
                "expected all strip params non-writable for {pw_ch}"
            );
        }
        let other_strip = state
            .channels
            .iter()
            .find(|c| c.channel == other_pw)
            .unwrap();
        assert!(other_strip.software_processing_allowed);
    }

    #[test]
    fn stopped_by_and_count_in_left_secs_track_caller_and_auto_transition() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = h.subscribe();

        // Starting with count_in_secs > 0 starts in CountIn with count_in_left_secs populated.
        let Response::StudioTransport { status: counting } = h.svc.handle(Request::StudioStart {
            name: Some("CountIn Take".into()),
            sources: vec![dev_id.clone()],
            count_in_secs: Some(0.35),
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioTransport");
        };
        assert_eq!(counting.state, StudioTransportState::CountIn);
        assert_eq!(counting.stopped_by, None);
        assert!(
            counting
                .count_in_left_secs
                .is_some_and(|s| s > 0.0 && s <= 0.35),
            "{counting:?}"
        );

        // One-shot count-in timer transitions to Recording automatically and exits.
        let rec_ev = wait_event(&mut events, Duration::from_secs(3), |e| {
            matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Recording
                        && status.count_in_left_secs.is_none()
            )
        });
        assert!(rec_ev.is_some(), "expected CountIn -> Recording event");
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if !lock(&h.svc.studio().state).count_in_timer_active {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!lock(&h.svc.studio().state).count_in_timer_active);
        }

        // Stopping as User sets stopped_by = Some(PauseOrigin::You).
        let Response::StudioTransport { status: stopped } = h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        }) else {
            panic!("expected StudioTransport on StudioStop");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        assert_eq!(stopped.stopped_by, Some(PauseOrigin::You));
        assert_eq!(stopped.count_in_left_secs, None);

        // Continuing the take clears stopped_by; stopping as Agent sets PauseOrigin::Assistant.
        let take_id = stopped.take_id.expect("take_id");
        let Response::StudioTransport { status: resumed } =
            h.svc.handle(Request::StudioContinueTake {
                take: take_id,
                allow_edited: false,
                by: StudioCaller::User,
                confirm_token: None,
            })
        else {
            panic!("expected StudioContinueTake");
        };
        assert_eq!(resumed.state, StudioTransportState::Recording);
        assert_eq!(resumed.stopped_by, None);

        let Response::StudioTransport {
            status: stopped_agent,
        } = h.svc.handle(Request::StudioStop {
            by: StudioCaller::Agent,
        })
        else {
            panic!("expected StudioTransport on StudioStop");
        };
        assert_eq!(stopped_agent.state, StudioTransportState::Stopped);
        assert_eq!(stopped_agent.stopped_by, Some(PauseOrigin::Assistant));

        // Starting a new take clears stopped_by back to None.
        let Response::StudioTransport { status: next_rec } = h.svc.handle(Request::StudioStart {
            name: Some("Take 2".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioStart");
        };
        assert_eq!(next_rec.state, StudioTransportState::Recording);
        assert_eq!(next_rec.stopped_by, None);
    }

    #[test]
    fn pending_ttl_timer_expires_and_emits_event_without_follow_up_request() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        h.svc.set_studio_pending_ttl(Duration::from_millis(80));
        let mut events = h.subscribe();

        let Response::StudioPending { pending } = h.svc.handle(Request::StudioRequestStart {
            name: Some("Auto Expire".into()),
            sources: vec![dev_id],
            count_in_secs: None,
        }) else {
            panic!("expected StudioPending");
        };
        assert_eq!(pending.state, PendingState::Pending);

        // Without sending any follow-up request, nv-pending-ttl emits Expired + cleared PendingChanged.
        let expired_ev = wait_event(&mut events, Duration::from_secs(3), |e| {
            matches!(
                e,
                Event::StudioPendingResolved { pending: p }
                    if p.id == pending.id && p.state == PendingState::Expired
            )
        });
        assert!(
            expired_ev.is_some(),
            "expected automatic StudioPendingResolved(Expired)"
        );

        let cleared_ev = wait_event(
            &mut events,
            Duration::from_secs(2),
            |e| matches!(e, Event::StudioPendingChanged { pending } if pending.is_empty()),
        );
        assert!(cleared_ev.is_some(), "expected StudioPendingChanged([])");

        // Timer thread exits cleanly with zero idle threads once pending queue is empty.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !lock(&h.svc.studio().state).pending_timer_active {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!lock(&h.svc.studio().state).pending_timer_active);

        let Response::StudioStatus { status } = h.svc.handle(Request::StudioStatus) else {
            panic!("expected StudioStatus");
        };
        assert!(status.pending.is_empty());
    }

    #[test]
    fn waveform_clamps_to_frame_at_eof_and_peaks_grew_is_throttled() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = h.subscribe();

        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("WaveClamp".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();

        // Three rapid paired track writes inside <1s must emit at most ONE StudioPeaksGrew event.
        h.svc
            .studio_write_frames(0, &sine_samples(24_000, 1, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(24_000, 2, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(24_000, 1, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(24_000, 2, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 220.0, 0.5))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 220.0, 0.5))
            .unwrap();

        let peaks_grew_count = collect_events(&mut events)
            .into_iter()
            .filter(|ev| matches!(ev, Event::StudioPeaksGrew { take, .. } if take == &take_id))
            .count();
        assert_eq!(
            peaks_grew_count, 1,
            "expected 1 Hz throttle on StudioPeaksGrew"
        );

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // Requesting past EOF (500_000 > 96_000) clamps to_frame to 96_000.
        let Response::StudioWaveform {
            from_frame,
            to_frame,
            bins,
            ..
        } = h.svc.handle(Request::StudioGetWaveform {
            take: take_id,
            track: "PodMic USB".into(),
            from_frame: 0,
            to_frame: 500_000,
            points: 80,
        })
        else {
            panic!("waveform failed");
        };
        assert_eq!(from_frame, 0);
        assert_eq!(to_frame, 96_000);
        assert_eq!(bins.len(), 80);
    }

    #[test]
    fn mixer_compare_listen_copy_ab_and_event_attribution() {
        let h = StudioHarness::new();
        let podmic = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let mut events = h.subscribe();

        // Verify PodMic USB refuses Compare, Listen, and Copy A/B (D17.6).
        assert!(matches!(
            h.svc.handle(Request::StudioMixerCompare {
                channel: podmic.clone(),
                on: true,
            }),
            Response::Error { .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioMixerListen {
                channel: podmic.clone(),
                stage: Some(MixerStage::Gate),
            }),
            Response::Error { .. }
        ));
        assert!(matches!(
            h.svc.handle(Request::StudioMixerCopyAb {
                channel: podmic,
                from: MixerSlot::A,
                by: StudioCaller::User,
            }),
            Response::Error { .. }
        ));

        // Software strip: set value in A and verify StudioMixerParamChanged + StudioMixerChanged carry by + step_id.
        let Response::StudioMixerParamSet { step_id, .. } = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro.clone(),
            param: "voice-eq.presence".into(),
            value: 3.5,
            by: StudioCaller::Agent,
        }) else {
            panic!("expected param set");
        };
        assert!(step_id.is_some());

        let ev_param = wait_event(&mut events, Duration::from_secs(1), |e| {
            matches!(e, Event::StudioMixerParamChanged { .. })
        })
        .expect("StudioMixerParamChanged");
        assert!(matches!(
            ev_param,
            Event::StudioMixerParamChanged {
                by: Some(StudioCaller::Agent),
                step_id: Some(id),
                ..
            } if Some(id) == step_id
        ));
        let ev_changed = wait_event(&mut events, Duration::from_secs(1), |e| {
            matches!(e, Event::StudioMixerChanged { .. })
        })
        .expect("StudioMixerChanged");
        assert!(matches!(
            ev_changed,
            Event::StudioMixerChanged {
                by: Some(StudioCaller::Agent),
                step_id: Some(id),
                ..
            } if Some(id) == step_id
        ));

        // Audition-only Compare & Listen set channel flags without changing chain params.
        let Response::StudioMixerState { state: cmp_on } =
            h.svc.handle(Request::StudioMixerCompare {
                channel: wmicro.clone(),
                on: true,
            })
        else {
            panic!("compare failed");
        };
        let ch = cmp_on
            .channels
            .iter()
            .find(|c| c.channel == wmicro)
            .unwrap();
        assert!(ch.compare);
        assert_eq!(
            ch.params
                .iter()
                .find(|p| p.id == "voice-eq.presence")
                .unwrap()
                .value,
            3.5
        );

        let Response::StudioMixerState { state: lst_on } =
            h.svc.handle(Request::StudioMixerListen {
                channel: wmicro.clone(),
                stage: Some(MixerStage::DeEsser),
            })
        else {
            panic!("listen failed");
        };
        let ch = lst_on
            .channels
            .iter()
            .find(|c| c.channel == wmicro)
            .unwrap();
        assert_eq!(ch.listen_stage, Some(MixerStage::DeEsser));

        // Copy A -> B as ONE undo step, verify slot B receives 3.5, then single undo restores B's default (0.0).
        let Response::StudioMixerState { state: copied } =
            h.svc.handle(Request::StudioMixerCopyAb {
                channel: wmicro.clone(),
                from: MixerSlot::A,
                by: StudioCaller::User,
            })
        else {
            panic!("copy A/B failed");
        };
        assert!(copied.can_undo);
        let _ = h.svc.handle(Request::StudioMixerSelectAb {
            channel: wmicro.clone(),
            slot: MixerSlot::B,
            by: StudioCaller::User,
        });
        let Response::StudioMixerState { state: slot_b } = h.svc.handle(Request::StudioMixerGet)
        else {
            panic!("get failed");
        };
        assert_eq!(
            slot_b
                .channels
                .iter()
                .find(|c| c.channel == wmicro)
                .unwrap()
                .params
                .iter()
                .find(|p| p.id == "voice-eq.presence")
                .unwrap()
                .value,
            3.5
        );
        // First undo reverts SelectAb (B -> A); second undo reverts CopyAb (restores B to 0.0).
        let _ = h.svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        });
        let _ = h.svc.handle(Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        });
        let _ = h.svc.handle(Request::StudioMixerSelectAb {
            channel: wmicro.clone(),
            slot: MixerSlot::B,
            by: StudioCaller::User,
        });
        let Response::StudioMixerState { state: reverted_b } =
            h.svc.handle(Request::StudioMixerGet)
        else {
            panic!("get failed");
        };
        assert_eq!(
            reverted_b
                .channels
                .iter()
                .find(|c| c.channel == wmicro)
                .unwrap()
                .params
                .iter()
                .find(|p| p.id == "voice-eq.presence")
                .unwrap()
                .value,
            0.0
        );

        // Recording lock blocks Agent Copy A/B unless allow_agent_during_recording is set.
        h.svc.handle(Request::StudioStart {
            name: Some("CopyLock".into()),
            sources: vec![wmicro.clone()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        });
        assert!(matches!(
            h.svc.handle(Request::StudioMixerCopyAb {
                channel: wmicro,
                from: MixerSlot::A,
                by: StudioCaller::Agent,
            }),
            Response::Error { .. }
        ));
    }

    #[test]
    fn mixer_telemetry_save_explicit_preset_and_restore_work() {
        let h = StudioHarness::new();
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        // Inject audio telemetry and verify cpu_pct + mix_limiter_db surface on IPC.
        h.svc.inject_test_telemetry(
            &wmicro,
            vec![nv_ipc::MeterPoint {
                id: "in.1".into(),
                peak_db: -6.0,
                rms_db: -18.0,
                clip: false,
                lufs_m: Some(-17.0),
                lufs_s: Some(-17.5),
                true_peak_db: None,
            }],
            vec![nv_dsp::GainReduction {
                pop_guard_db: 0.0,
                gate_db: -1.5,
                compressor_db: -2.5,
                de_esser_db: -0.5,
            }],
            -3.2,
            14.7,
        );

        let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
            panic!("mixer get failed");
        };
        assert_eq!(state.cpu_pct, Some(14.7));

        let Response::StudioMixerMeters { channels } =
            h.svc.handle(Request::StudioMixerMeters { seconds: None })
        else {
            panic!("mixer meters failed");
        };
        let mix = channels.iter().find(|m| m.channel == "mix").unwrap();
        assert!((mix.reduction.mix_limiter_db - (-3.2)).abs() < 1e-4);

        // Save voice preset using explicit values without specifying a channel ID.
        let Response::StudioVoicePresetSaved { preset } =
            h.svc.handle(Request::StudioSaveVoicePreset {
                channel: "".into(),
                name: "Explicit Strip".into(),
                create_only: true,
                by: StudioCaller::User,
                values: Some(vec![
                    MixerParamValue {
                        id: "voice-eq.presence".into(),
                        value: 4.0,
                    },
                    MixerParamValue {
                        id: "gate.enabled".into(),
                        value: 1.0,
                    },
                ]),
            })
        else {
            panic!("explicit preset save failed");
        };
        assert_eq!(preset.name, "Explicit Strip");

        // create_only still refuses duplicate.
        assert!(matches!(
            h.svc.handle(Request::StudioSaveVoicePreset {
                channel: "".into(),
                name: "Explicit Strip".into(),
                create_only: true,
                by: StudioCaller::User,
                values: Some(vec![]),
            }),
            Response::Error { .. }
        ));

        // Delete & restore voice preset cleanly.
        assert!(matches!(
            h.svc.handle(Request::StudioDeleteVoicePreset {
                id: preset.id.clone(),
            }),
            Response::StudioVoicePresetDeleted { .. }
        ));
        let Response::StudioVoicePresets { presets: restored } =
            h.svc.handle(Request::StudioRestoreVoicePreset {
                id: preset.id.clone(),
            })
        else {
            panic!("restore preset failed");
        };
        assert!(restored.iter().any(|p| p.id == preset.id));

        // Playback tracks respect mixer solo and mute states.
        let take_dir = h.rec_dir.join("solo-mute-take");
        std::fs::create_dir_all(&take_dir).unwrap();
        let journal = nv_record::Journal {
            version: 1,
            name: "SoloMute".into(),
            state: nv_record::TakeState::Complete,
            rate: 48_000,
            started: "2026-12-13T10:00:00".into(),
            time_reference: 0,
            stopped: Some("2026-12-13T10:00:01".into()),
            edits_version: None,
            recovery: None,
            tracks: vec![
                nv_record::JournalTrack {
                    name: wmicro.clone(),
                    file: "01.wav".into(),
                    channels: 1,
                    sample_format: nv_record::SampleFormat::Pcm24,
                    frames_written: 48_000,
                    frames_flushed: 48_000,
                    frames_synced: 48_000,
                    final_frames: Some(48_000),
                },
                nv_record::JournalTrack {
                    name: "Mic 2".into(),
                    file: "02.wav".into(),
                    channels: 1,
                    sample_format: nv_record::SampleFormat::Pcm24,
                    frames_written: 48_000,
                    frames_flushed: 48_000,
                    frames_synced: 48_000,
                    final_frames: Some(48_000),
                },
            ],
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(&take_dir).unwrap();
        assert!(nv_record::Journal::read(&take_dir).is_ok());
        assert!(matches!(
            h.svc.handle(Request::StudioMixerSetControl {
                channel: wmicro.clone(),
                fader_db: None,
                pan: None,
                mute: Some(true),
                solo: None,
                by: StudioCaller::User,
            }),
            Response::StudioMixerState { .. }
        ));
        let (tracks, muted) = h.svc.studio_playback_tracks_for_mixer(&take_dir);
        assert!(!muted);
        assert_eq!(tracks, vec!["Mic 2".to_owned()]);

        assert!(matches!(
            h.svc.handle(Request::StudioMixerSetControl {
                channel: wmicro,
                fader_db: None,
                pan: None,
                mute: None,
                solo: Some(true),
                by: StudioCaller::User,
            }),
            Response::StudioMixerState { .. }
        ));
        let (tracks_solo, muted_solo) = h.svc.studio_playback_tracks_for_mixer(&take_dir);
        assert!(muted_solo, "soloed + muted channel yields silence");
        assert!(tracks_solo.is_empty());
    }

    #[test]
    fn async_analysis_start_progress_cancel_and_drop_teardown() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        let h = StudioHarness::new();
        let mut events = h.subscribe();
        let rate = 48_000u32;

        // Build an 8-second take with breaths and voiced phrases so progress advances across chunks.
        let mut mono = Vec::new();
        for i in 0..4u64 {
            mono.extend(voiced_phrase_mono(
                150.0,
                -18.0,
                rate,
                sec_frames(1.4, rate),
                1.0,
            ));
            mono.extend(white_noise_rms_mono(
                -68.0,
                sec_frames(0.15, rate),
                i * 2 + 1,
            ));
            mono.extend(breath_noise_mono(
                -36.0,
                rate,
                sec_frames(0.30, rate),
                i * 2 + 2,
            ));
            mono.extend(white_noise_rms_mono(
                -68.0,
                sec_frames(0.15, rate),
                i * 2 + 10,
            ));
        }
        let (take_id, _dir) =
            create_take_with_mono_audio(&h, "2026-12-13 1020 AsyncAna", "AsyncAna", &mono);

        // 1. StudioAnalyseStart emits throttled progress (<= 4 Hz) and StudioAnalysisDone.
        assert_eq!(h.svc.studio_active_analysis_workers(), 0);
        let Response::StudioAnalysisJob { job_id, fraction } =
            h.svc.handle(Request::StudioAnalyseStart {
                take: take_id.clone(),
                kind: StudioAnalysisKind::Breaths {
                    from: None,
                    to: None,
                },
                by: StudioCaller::Agent,
            })
        else {
            panic!("expected StudioAnalysisJob");
        };
        assert_eq!(fraction, 0.0);

        let mut progress_points: Vec<(Instant, f32)> = Vec::new();
        let mut seen_other: Vec<Event> = Vec::new();
        let mut done_ev = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        let _ = events
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(50)));
        while Instant::now() < deadline {
            match nv_ipc::recv::<Event>(&mut events) {
                Ok(Some(ev)) => match &ev {
                    Event::StudioAnalysisProgress {
                        job_id: j,
                        fraction,
                    } if j == &job_id => {
                        progress_points.push((Instant::now(), *fraction));
                    }
                    Event::StudioAnalysisDone { job_id: j, .. } if j == &job_id => {
                        done_ev = Some(ev);
                        break;
                    }
                    _ => seen_other.push(ev),
                },
                Ok(None) => break,
                Err(_) => {}
            }
        }
        let Some(Event::StudioAnalysisDone {
            take,
            result: Some(res),
            error: None,
            cancelled: false,
            ..
        }) = done_ev
        else {
            panic!(
                "expected completed StudioAnalysisDone, got {done_ev:?}; progress={progress_points:?}; other={seen_other:?}; workers={}",
                h.svc.studio_active_analysis_workers()
            );
        };
        assert_eq!(take, take_id);
        assert!(!res.findings.is_empty());

        // F14: a client that did not listen to the event reads the same result by job id.
        let Response::StudioAnalysisStatus { status } =
            h.svc.handle(Request::StudioAnalyseStatus {
                job_id: job_id.clone(),
            })
        else {
            panic!("expected StudioAnalysisStatus");
        };
        assert_eq!(status.state, nv_ipc::StudioAnalysisJobState::Done);
        assert_eq!(status.take, take_id);
        assert_eq!(status.fraction, 1.0);
        assert_eq!(status.result.as_ref(), Some(&*res));
        assert!(status.error.is_none());
        let unknown = h.svc.handle(Request::StudioAnalyseStatus {
            job_id: "clean-999999".into(),
        });
        assert!(
            matches!(unknown, Response::Error { ref message } if message.contains("No analysis job")),
            "{unknown:?}"
        );

        // Verify monotonic progress and <= 4 Hz intermediate spacing (~250ms, allow >= 180ms jitter).
        let mut prev_frac = -0.1f32;
        let mut prev_mid_at: Option<Instant> = None;
        for (at, frac) in &progress_points {
            assert!((0.0..=1.0).contains(frac), "invalid fraction {frac}");
            assert!(
                *frac >= prev_frac,
                "non-monotonic progress: {prev_frac} -> {frac}"
            );
            prev_frac = *frac;
            if *frac > 0.0 && *frac < 1.0 {
                if let Some(prev_t) = prev_mid_at {
                    assert!(
                        at.duration_since(prev_t) >= Duration::from_millis(180),
                        "progress exceeded 4 Hz cap: {:?}",
                        at.duration_since(prev_t)
                    );
                }
                prev_mid_at = Some(*at);
            }
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && h.svc.studio_active_analysis_workers() > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(h.svc.studio_active_analysis_workers(), 0);
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        // 2. Cancellation via StudioAnalyseCancel emits cancelled: true and leaves 0 workers.
        let mut long_mono = Vec::with_capacity(sec_frames(60.0, rate));
        for _ in 0..30 {
            long_mono.extend(&mono[..sec_frames(2.0, rate)]);
        }
        let (long_id, _) =
            create_take_with_mono_audio(&h, "2026-12-13 1021 LongAna", "LongAna", &long_mono);

        let Response::StudioAnalysisJob {
            job_id: cancel_id, ..
        } = h.svc.handle(Request::StudioAnalyseStart {
            take: long_id.clone(),
            kind: StudioAnalysisKind::Pops {
                from: None,
                to: None,
            },
            by: StudioCaller::User,
        })
        else {
            panic!("expected StudioAnalysisJob for cancel test");
        };
        let cancel_resp = h.svc.handle(Request::StudioAnalyseCancel {
            job_id: cancel_id.clone(),
        });
        assert!(
            matches!(cancel_resp, Response::StudioAnalysisJob { ref job_id, .. } if job_id == &cancel_id),
            "{cancel_resp:?}"
        );
        let cancel_done = wait_event(
            &mut events,
            Duration::from_secs(10),
            |e| matches!(e, Event::StudioAnalysisDone { job_id, .. } if job_id == &cancel_id),
        );
        assert!(
            matches!(
                cancel_done,
                Some(Event::StudioAnalysisDone {
                    cancelled: true,
                    result: None,
                    ..
                })
            ),
            "expected cancelled StudioAnalysisDone, got {cancel_done:?}"
        );
        let Response::StudioAnalysisStatus { status } =
            h.svc.handle(Request::StudioAnalyseStatus {
                job_id: cancel_id.clone(),
            })
        else {
            panic!("expected StudioAnalysisStatus for the cancelled job");
        };
        assert_eq!(status.state, nv_ipc::StudioAnalysisJobState::Cancelled);
        assert!(status.result.is_none());
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && h.svc.studio_active_analysis_workers() > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(h.svc.studio_active_analysis_workers(), 0);
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        // 3. Dropping Service while analysis is running joins cleanly with 0 leaked clean jobs.
        let Response::StudioAnalysisJob { .. } = h.svc.handle(Request::StudioAnalyseStart {
            take: long_id,
            kind: StudioAnalysisKind::Pops {
                from: None,
                to: None,
            },
            by: StudioCaller::User,
        }) else {
            panic!("expected StudioAnalysisJob before drop");
        };
        // The analysis thread may still hold the service; teardown then runs when it lets go.
        drop(h);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && nv_clean::active_clean_jobs() > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(nv_clean::active_clean_jobs(), 0);
    }

    #[test]
    fn reduce_breaths_skip_ids_and_room_tone_status_capture_only() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        assert_eq!(nv_clean::active_clean_jobs(), 0);

        let h = StudioHarness::new();
        let rate = 48_000u32;
        let mut mono = Vec::new();
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(1.5, rate), 1));
        mono.extend(voiced_phrase_mono(
            150.0,
            -18.0,
            rate,
            sec_frames(1.0, rate),
            1.0,
        ));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 2));
        mono.extend(breath_noise_mono(-35.0, rate, sec_frames(0.32, rate), 3));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 4));
        mono.extend(voiced_phrase_mono(
            160.0,
            -18.0,
            rate,
            sec_frames(1.0, rate),
            1.0,
        ));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 5));
        mono.extend(breath_noise_mono(-35.0, rate, sec_frames(0.32, rate), 6));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(0.15, rate), 7));
        mono.extend(voiced_phrase_mono(
            155.0,
            -18.0,
            rate,
            sec_frames(1.0, rate),
            1.0,
        ));
        mono.extend(white_noise_rms_mono(-68.0, sec_frames(1.5, rate), 8));

        let (take_id, take_dir) =
            create_take_with_mono_audio(&h, "2026-12-13 1022 BreathsRoom", "BreathsRoom", &mono);

        // Before capture, StudioGetTake reports room_tone captured: false.
        let Response::StudioTake { take: before_take } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("expected StudioTake");
        };
        assert_eq!(
            before_take.room_tone,
            Some(StudioRoomToneInfo {
                captured: false,
                from_frame: None,
                level_db: None,
                filled_spans: 0,
            })
        );

        // Detect breaths, then run ReduceBreaths skipping the first breath ID.
        let Response::StudioAnalysis { result: breaths } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::Breaths {
                from: None,
                to: None,
            },
            by: StudioCaller::User,
            expect_version: None,
        }) else {
            panic!("expected Breaths result");
        };
        assert!(
            breaths.findings.len() >= 2,
            "expected >= 2 breaths, got {:?}",
            breaths.findings
        );
        let skip_id = breaths.findings[0].id.clone();
        let kept_id = breaths.findings[1].id.clone();

        let Response::StudioAnalysis { result: reduced } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::ReduceBreaths {
                db: -12.0,
                preview: false,
                skip_ids: vec![skip_id.clone()],
            },
            by: StudioCaller::User,
            expect_version: None,
        }) else {
            panic!("expected ReduceBreaths result");
        };
        assert!(!reduced.findings.iter().any(|f| f.id == skip_id));
        assert!(reduced.findings.iter().any(|f| f.id == kept_id));
        assert_eq!(reduced.applied.as_ref().map(|a| a.version), Some(1));
        let gains = EditList::open(&take_dir, rate).unwrap().gains().to_vec();
        assert_eq!(
            gains.len(),
            reduced.findings.len(),
            "the skipped breath is left alone"
        );
        assert!(gains.iter().all(|g| g.gain_mdb == -12_000));

        // RoomTone with capture_only: true captures and persists metadata WITHOUT adding an edit step.
        let capture_at = sec_frames(0.1, rate) as u64;
        let Response::StudioAnalysis { result: cap_only } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: Some(capture_at),
                on: false,
                capture_only: true,
            },
            by: StudioCaller::User,
            expect_version: None,
        }) else {
            panic!("expected RoomTone capture_only result");
        };
        assert!(cap_only.applied.is_none());
        assert!(take_dir.join(ROOM_TONE_FILE).is_file());
        assert!(cap_only.findings.iter().any(|f| f.id == "rt-capture"));

        let Response::StudioTake { take: after_cap } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("expected StudioTake after capture_only");
        };
        let rt_info = after_cap.room_tone.expect("room_tone present");
        assert!(rt_info.captured);
        assert_eq!(rt_info.from_frame, Some(capture_at));
        assert!(rt_info.level_db.is_some());
        assert_eq!(rt_info.filled_spans, 0);

        // Now fill room tone (`on: true`), then re-capture (`capture_only: true`) from another frame
        // and verify filled_spans is NOT cleared!
        let Response::StudioAnalysis { result: rt_fill } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: true,
                capture_only: false,
            },
            by: StudioCaller::User,
            // Version 1 is the Reduce breaths step above (F1: it really changes the edit list).
            expect_version: Some(1),
        }) else {
            panic!("expected RoomTone fill");
        };
        assert_eq!(rt_fill.applied.as_ref().map(|a| a.version), Some(2));

        let Response::StudioTake { take: filled_take } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("expected StudioTake after fill");
        };
        let filled_spans = filled_take
            .room_tone
            .as_ref()
            .expect("room_tone")
            .filled_spans;
        assert!(filled_spans > 0);

        let second_capture = sec_frames(4.7, rate) as u64;
        let Response::StudioAnalysis { result: recap } = h.svc.handle(Request::StudioAnalyse {
            take: take_id.clone(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: Some(second_capture),
                on: false,
                capture_only: true,
            },
            by: StudioCaller::User,
            expect_version: Some(2),
        }) else {
            panic!("expected second capture_only");
        };
        assert!(recap.applied.is_none());

        let Response::StudioTake { take: after_recap } =
            h.svc.handle(Request::StudioGetTake { take: take_id })
        else {
            panic!("expected StudioTake after recap");
        };
        let rt2 = after_recap.room_tone.expect("room_tone");
        assert!(rt2.captured);
        assert_eq!(rt2.from_frame, Some(second_capture));
        assert_eq!(rt2.filled_spans, filled_spans);
        assert_eq!(nv_clean::active_clean_jobs(), 0);
    }

    #[test]
    fn studio_mixer_set_many_single_undo_and_atomic_prevalidation() {
        let h = StudioHarness::new();
        let ch = "pw:custom.studio.mic";

        // 1. Valid batch as User applies all parameters in a single undoable step.
        let resp_batch = h.svc.handle(Request::StudioMixerSetMany {
            channel: ch.into(),
            params: vec![
                MixerParamValue {
                    id: "compressor.threshold".into(),
                    value: -24.0,
                },
                MixerParamValue {
                    id: "compressor.ratio".into(),
                    value: 3.5,
                },
                MixerParamValue {
                    id: "voice-eq.presence".into(),
                    value: 2.0,
                },
            ],
            label: Some("Polish vocal".into()),
            by: StudioCaller::User,
        });
        let Response::StudioMixerState { state: after_batch } = resp_batch else {
            panic!("expected StudioMixerState, got {resp_batch:?}");
        };
        let c = after_batch
            .channels
            .iter()
            .find(|c| c.channel == ch)
            .unwrap();
        let get_val =
            |st: &MixerChannelState, id: &str| st.params.iter().find(|p| p.id == id).unwrap().value;
        assert_eq!(lock(&h.svc.studio().state).mixer.history.len(), 1);
        assert!(after_batch.can_undo);
        let orig_thresh = {
            // Undo back to defaults in ONE step to inspect original values.
            let Response::StudioMixerState { state: undone } =
                h.svc.handle(Request::StudioMixerUndo {
                    by: Some(StudioCaller::User),
                })
            else {
                panic!("undo failed");
            };
            assert!(!undone.can_undo);
            assert!(undone.can_redo);
            let uc = undone.channels.iter().find(|c| c.channel == ch).unwrap();
            assert_ne!(get_val(uc, "compressor.threshold"), -24.0);
            assert_ne!(get_val(uc, "voice-eq.presence"), 2.0);
            get_val(uc, "compressor.threshold")
        };
        assert_eq!(get_val(c, "compressor.threshold"), -24.0);
        assert_eq!(get_val(c, "compressor.ratio"), 3.5);
        assert_eq!(get_val(c, "voice-eq.presence"), 2.0);

        // Redo brings all 3 back in 1 step.
        let Response::StudioMixerState { state: redone } = h.svc.handle(Request::StudioMixerRedo)
        else {
            panic!("redo failed");
        };
        let rc = redone.channels.iter().find(|c| c.channel == ch).unwrap();
        assert_eq!(get_val(rc, "compressor.threshold"), -24.0);
        assert_eq!(get_val(rc, "voice-eq.presence"), 2.0);
        assert_eq!(lock(&h.svc.studio().state).mixer.history.len(), 1);

        // 2. Atomic validation: if 2nd param violates Agent ±6 dB step limit, 1st valid param is untouched!
        let bad_agent = h.svc.handle(Request::StudioMixerSetMany {
            channel: ch.into(),
            params: vec![
                MixerParamValue {
                    id: "voice-eq.presence".into(),
                    value: 3.0, // +1 dB (valid for Agent)
                },
                MixerParamValue {
                    id: "compressor.threshold".into(),
                    value: -40.0, // -16 dB delta (> 6 dB Agent limit!)
                },
            ],
            label: None,
            by: StudioCaller::Agent,
        });
        assert!(matches!(bad_agent, Response::Error { .. }), "{bad_agent:?}");

        let Response::StudioMixerState { state: unchanged } = h.svc.handle(Request::StudioMixerGet)
        else {
            panic!("expected StudioMixerGet");
        };
        let uc2 = unchanged.channels.iter().find(|c| c.channel == ch).unwrap();
        assert_eq!(get_val(uc2, "voice-eq.presence"), 2.0);
        assert_eq!(get_val(uc2, "compressor.threshold"), -24.0);

        // 3. Valid Agent batch records 1 Agent step (undoable by Agent).
        let Response::StudioMixerState { state: agent_ok } =
            h.svc.handle(Request::StudioMixerSetMany {
                channel: ch.into(),
                params: vec![MixerParamValue {
                    id: "voice-eq.presence".into(),
                    value: 3.5,
                }],
                label: None,
                by: StudioCaller::Agent,
            })
        else {
            panic!("expected StudioMixerState for valid agent batch");
        };
        let ac = agent_ok.channels.iter().find(|c| c.channel == ch).unwrap();
        assert_eq!(get_val(ac, "voice-eq.presence"), 3.5);
        assert_eq!(
            lock(&h.svc.studio().state)
                .mixer
                .history
                .last()
                .map(|s| s.by),
            Some(StudioCaller::Agent)
        );

        // 4. PodMic USB D17.6 software lockout blocks batch before applying anything.
        let podmic_pw = "pw:alsa_input.usb-RODE_PodMic_USB-00.mono-fallback";
        let locked = h.svc.handle(Request::StudioMixerSetMany {
            channel: podmic_pw.into(),
            params: vec![MixerParamValue {
                id: "voice-eq.presence".into(),
                value: 2.0,
            }],
            label: None,
            by: StudioCaller::User,
        });
        assert!(matches!(locked, Response::Error { .. }), "{locked:?}");

        // 5. Agent is blocked during active recording (unless allowed), while User can adjust live.
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        h.svc.handle(Request::StudioStart {
            name: Some("RecLock".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        });
        let during_rec_agent = h.svc.handle(Request::StudioMixerSetMany {
            channel: ch.into(),
            params: vec![MixerParamValue {
                id: "compressor.threshold".into(),
                value: orig_thresh,
            }],
            label: None,
            by: StudioCaller::Agent,
        });
        assert!(
            matches!(during_rec_agent, Response::Error { .. }),
            "{during_rec_agent:?}"
        );
        let during_rec_user = h.svc.handle(Request::StudioMixerSetMany {
            channel: ch.into(),
            params: vec![MixerParamValue {
                id: "compressor.threshold".into(),
                value: orig_thresh,
            }],
            label: None,
            by: StudioCaller::User,
        });
        assert!(
            matches!(during_rec_user, Response::StudioMixerState { .. }),
            "{during_rec_user:?}"
        );
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
    }

    #[test]
    fn studio_add_take_markers_single_undo_and_recording_guard() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        // Start recording -> StudioAddTakeMarkers is blocked while Recording and Paused.
        let Response::StudioTransport { status: started } = h.svc.handle(Request::StudioStart {
            name: Some("MarkersBatch".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = started.take_id.unwrap();
        h.svc
            .studio_write_frames(0, &sine_samples(48_000 * 3, 1, 220.0, 0.25))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000 * 3, 2, 220.0, 0.25))
            .unwrap();

        let err_rec = h.svc.handle(Request::StudioAddTakeMarkers {
            take: take_id.clone(),
            markers: vec![StudioNewMarker {
                at_frame: 12_000,
                label: "Pop".into(),
                kind: StudioMarkerKind::User,
            }],
            label: None,
            by: StudioCaller::Agent,
        });
        assert!(matches!(err_rec, Response::Error { .. }), "{err_rec:?}");

        h.svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        });
        let ok_paused = h.svc.handle(Request::StudioAddTakeMarkers {
            take: take_id.clone(),
            markers: vec![StudioNewMarker {
                at_frame: 12_000,
                label: "Pop".into(),
                kind: StudioMarkerKind::User,
            }],
            label: None,
            by: StudioCaller::Agent,
        });
        assert!(
            matches!(ok_paused, Response::StudioEditApplied { .. }),
            "Markers within recorded frames while Paused must succeed: {ok_paused:?}"
        );
        let err_paused_oob = h.svc.handle(Request::StudioAddTakeMarkers {
            take: take_id.clone(),
            markers: vec![StudioNewMarker {
                at_frame: 200_000,
                label: "Past".into(),
                kind: StudioMarkerKind::User,
            }],
            label: None,
            by: StudioCaller::Agent,
        });
        assert!(
            matches!(err_paused_oob, Response::Error { .. }),
            "Markers beyond recorded frames while Paused must be refused: {err_paused_oob:?}"
        );
        h.svc.handle(Request::StudioEditUndo {
            take: take_id.clone(),
            by: Some(StudioCaller::Agent),
            expect_version: Some(1),
        });

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // Stopped take: add 3 markers as ONE undo step with Agent default label "Assistant".
        let Response::StudioEditApplied { applied, .. } =
            h.svc.handle(Request::StudioAddTakeMarkers {
                take: take_id.clone(),
                markers: vec![
                    StudioNewMarker {
                        at_frame: 24_000,
                        label: "Mouth click".into(),
                        kind: StudioMarkerKind::User,
                    },
                    StudioNewMarker {
                        at_frame: 48_000,
                        label: "Stumble".into(),
                        kind: StudioMarkerKind::Mistake,
                    },
                    StudioNewMarker {
                        at_frame: 96_000,
                        label: "Check room".into(),
                        kind: StudioMarkerKind::Pause,
                    },
                ],
                label: None,
                by: StudioCaller::Agent,
            })
        else {
            panic!("expected StudioEditApplied");
        };
        assert_eq!(applied.version, 3);
        assert_eq!(applied.by, StudioCaller::Agent);
        assert_eq!(applied.label, "Assistant");

        let resp_get = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        });
        let Response::StudioTake { take: detail1 } = resp_get else {
            panic!("expected StudioTake, got {resp_get:?}");
        };
        assert_eq!(detail1.markers.len(), 3);
        assert_eq!(detail1.summary.marker_count, 3);
        assert_eq!(detail1.markers[0].label, "Mouth click");
        assert_eq!(detail1.markers[1].kind, StudioMarkerKind::User);
        assert_eq!(detail1.markers[2].kind, StudioMarkerKind::Pause);

        // One Undo removes all 3 markers.
        let Response::StudioEditApplied {
            applied: undone, ..
        } = h.svc.handle(Request::StudioEditUndo {
            take: take_id.clone(),
            by: Some(StudioCaller::User),
            expect_version: Some(3),
        })
        else {
            panic!("undo failed");
        };
        assert_eq!(undone.version, 4);
        let Response::StudioTake { take: detail2 } = h.svc.handle(Request::StudioGetTake {
            take: take_id.clone(),
        }) else {
            panic!("expected StudioTake after undo");
        };
        assert!(detail2.markers.is_empty());

        // Redo restores all 3, and removing one em* marker works cleanly.
        h.svc.handle(Request::StudioEditRedo {
            take: take_id.clone(),
            expect_version: Some(4),
        });
        let Response::StudioTake { take: after_remove } =
            h.svc.handle(Request::StudioRemoveTakeMarker {
                take: take_id,
                id: detail1.markers[1].id.clone(),
                by: StudioCaller::User,
            })
        else {
            panic!("expected StudioTake on StudioRemoveTakeMarker");
        };
        assert_eq!(after_remove.markers.len(), 2);
    }

    #[test]
    fn prompter_fixed_speed_timer_vad_prev_line_relaxed_locks_and_segments() {
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let mut events = h.subscribe();

        // 1. Standalone `>` direction + inline *emphasis* + [breath] + [pause 0.2s] populate segments.
        let Response::StudioScript {
            script: Some(loaded),
            prompter: p0,
        } = h.svc.handle(Request::StudioLoadScript {
            text: Some(
                "> Warm smile\nHello *everybody* // welcome [pause 0.2s].\n\
                 Second line continues.\n[pause]\nThird line.\n"
                    .into(),
            ),
            path: None,
            one_line_per_row: false,
            by: StudioCaller::User,
        })
        else {
            panic!("load script failed");
        };
        assert_eq!(loaded.lines.len(), 3);
        assert!(!p0.voice_active);
        let segs0 = &loaded.lines[0].segments;
        assert!(
            segs0.iter().any(|s| matches!(s, StudioScriptSegment::Direction { text } if text.contains("Warm smile"))),
            "{segs0:?}"
        );
        assert!(
            segs0.iter().any(
                |s| matches!(s, StudioScriptSegment::Emphasis { text } if text == "everybody")
            ),
            "{segs0:?}"
        );
        assert!(
            segs0.contains(&StudioScriptSegment::BreathPause),
            "{segs0:?}"
        );
        assert!(
            segs0.iter().any(|s| matches!(s, StudioScriptSegment::TimedPause { secs } if (*secs - 0.2).abs() < 0.01)),
            "{segs0:?}"
        );

        // 2. VAD updates voice_active even in Idle + Manual mode via on_studio_meter_vad.
        for _ in 0..8 {
            h.svc.on_studio_meter_vad(-20.0, 25);
        }
        let Response::StudioPrompter { state: vad_on } =
            h.svc.handle(Request::StudioPrompterStatus)
        else {
            panic!("status failed");
        };
        assert!(vad_on.voice_active);
        for _ in 0..16 {
            h.svc.on_studio_meter_vad(-90.0, 25);
        }
        let Response::StudioPrompter { state: vad_off } =
            h.svc.handle(Request::StudioPrompterStatus)
        else {
            panic!("status failed");
        };
        assert!(!vad_off.voice_active);

        // 3. FixedSpeed while Idle does NOT start daemon timer thread.
        h.svc.handle(Request::StudioPrompterSet {
            mode: Some(PrompterMode::FixedSpeed),
            wpm: Some(300),
            line: None,
            visible: None,
            missing_only: None,
            take: None,
            by: StudioCaller::User,
        });
        assert!(!lock(&h.svc.studio().state).prompter_timer_active);

        // 4. Start with CountIn: timer must NOT run during CountIn, then starts once Recording begins!
        let _ = collect_events(&mut events);
        let Response::StudioTransport { status: ci_status } = h.svc.handle(Request::StudioStart {
            name: Some("FixedSpeedTimer".into()),
            sources: vec![dev],
            count_in_secs: Some(0.35),
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start with count-in failed");
        };
        assert_eq!(ci_status.state, StudioTransportState::CountIn);
        assert!(
            !lock(&h.svc.studio().state).prompter_timer_active,
            "FixedSpeed timer must not run during CountIn"
        );

        let rec_ev = wait_event(&mut events, Duration::from_secs(3), |e| {
            matches!(
                e,
                Event::StudioTransportChanged { status }
                    if status.state == StudioTransportState::Recording
            )
        });
        assert!(rec_ev.is_some(), "expected CountIn -> Recording");

        // FixedSpeed timer advances words/lines and emits StudioPrompterChanged until manual pause!
        let paused_at_marker = wait_event(&mut events, Duration::from_secs(6), |e| {
            matches!(
                e,
                Event::StudioPrompterChanged { state } if state.waiting_for_manual_pause
            )
        });
        assert!(
            paused_at_marker.is_some(),
            "expected FixedSpeed timer to advance through line 0 and line 1 to manual pause"
        );

        // StudioPrevLine backs out of the manual pause onto line 1, and a second call moves to line 0.
        let Response::StudioPrompter { state: after_prev1 } =
            h.svc.handle(Request::StudioPrevLine {
                by: StudioCaller::User,
            })
        else {
            panic!("prev line 1 failed");
        };
        assert_eq!(after_prev1.line_index, 1);
        assert!(!after_prev1.waiting_for_manual_pause);
        let Response::StudioPrompter { state: after_prev2 } =
            h.svc.handle(Request::StudioPrevLine {
                by: StudioCaller::User,
            })
        else {
            panic!("prev line 2 failed");
        };
        assert_eq!(after_prev2.line_index, 0);

        let Response::StudioPrompter { state: wpm_rec } =
            h.svc.handle(Request::StudioPrompterSet {
                mode: None,
                wpm: Some(180),
                line: None,
                visible: None,
                missing_only: None,
                take: None,
                by: StudioCaller::User,
            })
        else {
            panic!("wpm set while Recording failed");
        };
        assert_eq!(wpm_rec.wpm, 180);

        // Pause -> FixedSpeed timer thread exits cleanly, and StudioPrompterSet allows line/mode/wpm.
        h.svc.handle(Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && lock(&h.svc.studio().state).prompter_timer_active {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !lock(&h.svc.studio().state).prompter_timer_active,
            "FixedSpeed timer thread must exit on Pause"
        );

        let Response::StudioPrompter { state: jumped } = h.svc.handle(Request::StudioPrompterSet {
            mode: Some(PrompterMode::Manual),
            wpm: Some(150),
            line: Some(2),
            visible: None,
            missing_only: None,
            take: None,
            by: StudioCaller::User,
        }) else {
            panic!("PrompterSet line/mode/wpm while Paused failed");
        };
        assert_eq!(jumped.mode, PrompterMode::Manual);
        assert_eq!(jumped.wpm, 150);
        assert_eq!(jumped.line_index, 2);

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        assert!(!lock(&h.svc.studio().state).prompter_timer_active);
    }

    #[test]
    fn blend_pcm_samples_strength_zero_one_and_midpoint() {
        let orig = [0.2f32, -0.4, 0.0, 0.8];
        let enh = [0.6f32, 0.4, -0.5, 0.2];
        let mut out = vec![0.0f32; orig.len()];

        blend_pcm_samples(&orig, &enh, 0.0, 1.0, &mut out);
        for (a, b) in out.iter().zip(orig.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "0% strength must be bit-identical original"
            );
        }

        blend_pcm_samples(&orig, &enh, 1.0, 1.0, &mut out);
        for (a, b) in out.iter().zip(enh.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "100% strength must match enhanced"
            );
        }

        blend_pcm_samples(&orig, &enh, 0.5, 1.0, &mut out);
        assert!((out[0] - 0.4).abs() < 1e-6);
        assert!((out[1] - 0.0).abs() < 1e-6);
        assert!((out[2] - (-0.25)).abs() < 1e-6);
        assert!((out[3] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn choose_version_persists_separately_and_drives_playback_and_export() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);

        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("EnhanceTest".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let mut orig_mix = vec![0.0f32; 24_000 * 2];
        orig_mix.extend(sine_samples(24_000, 2, 440.0, 0.25));
        let mut orig_mic = vec![0.0f32; 24_000];
        orig_mic.extend(sine_samples(24_000, 1, 440.0, 0.25));
        h.svc.studio_write_frames(0, &orig_mic).unwrap();
        h.svc.studio_write_frames(1, &orig_mix).unwrap();

        // While recording is active, ChooseVersion is blocked.
        let rec_block = h
            .svc
            .handle(Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                job: nv_ipc::ProcessingJobSpec::ChooseVersion {
                    take: take_id.clone(),
                    track: Some("Mix.wav".into()),
                    version: Some("enhanced".into()),
                    strength: Some(0.5),
                },
                by: StudioCaller::User,
            }));
        assert!(matches!(rec_block, Response::Error { .. }), "{rec_block:?}");

        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        let take_dir = h.rec_dir.join(&take_id);
        let orig_mix_bytes = fs::read(take_dir.join("Mix.wav")).unwrap();
        let orig_toml_bytes = fs::read(take_dir.join("take.toml")).unwrap();

        // Choosing "enhanced" before enhanced file exists must fail cleanly.
        let missing = h
            .svc
            .handle(Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                job: nv_ipc::ProcessingJobSpec::ChooseVersion {
                    take: take_id.clone(),
                    track: Some("Mix.wav".into()),
                    version: Some("enhanced".into()),
                    strength: Some(0.5),
                },
                by: StudioCaller::User,
            }));
        assert!(matches!(missing, Response::Error { .. }), "{missing:?}");

        // Write enhanced/Mix.enhanced.wav: 0.4 sine in first half (where original is silent).
        let enh_dir = take_dir.join("enhanced");
        fs::create_dir_all(&enh_dir).unwrap();
        let mut enh_mix = sine_samples(24_000, 2, 440.0, 0.4);
        enh_mix.extend(sine_samples(24_000, 2, 440.0, 0.25));
        {
            let mut w = nv_record::WavWriter::create(
                &enh_dir.join("Mix.enhanced.wav"),
                nv_record::Format {
                    sample_format: SampleFormat::Float32,
                    channels: 2,
                    rate: 48_000,
                },
                nv_record::BextInfo {
                    description: String::new(),
                    start: nv_record::CivilTime {
                        year: 2026,
                        month: 12,
                        day: 13,
                        hour: 12,
                        minute: 0,
                        second: 0,
                    },
                    time_reference: 0,
                },
                nv_record::DEFAULT_RF64_LIMIT,
            )
            .unwrap();
            w.write_f32(&enh_mix).unwrap();
            w.finish(&[]).unwrap();
        }
        let vf = crate::processing::VersionsFile {
            schema: 1,
            tracks: vec![crate::processing::TrackVersions {
                file: "Mix.wav".into(),
                selected: "original".into(),
                versions: vec![crate::processing::VersionEntry {
                    id: "enhanced".into(),
                    file: "enhanced/Mix.enhanced.wav".into(),
                    model: "deepfilternet3".into(),
                    strength: 1.0,
                    by: "you".into(),
                    created_unix: 1_765_622_400,
                    voice_fx: None,
                }],
            }],
        };
        vf.save(&take_dir).unwrap();

        // Playback resolution stays on original take_dir when "original" is selected.
        let orig_pb = h.svc.studio_resolve_take_for_playback(&take_id).unwrap();
        assert_eq!(orig_pb, take_dir);

        // ChooseVersion to "enhanced" at 50% strength.
        let Response::ProcessingJob(chosen) =
            h.svc
                .handle(Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                    job: nv_ipc::ProcessingJobSpec::ChooseVersion {
                        take: take_id.clone(),
                        track: Some("Mix.wav".into()),
                        version: Some("enhanced".into()),
                        strength: Some(0.5),
                    },
                    by: StudioCaller::User,
                }))
        else {
            panic!("choose version failed");
        };
        assert_eq!(chosen.job.state, nv_ipc::ProcessingState::Completed);
        assert_eq!(chosen.job.version.as_deref(), Some("enhanced"));
        assert_eq!(chosen.job.strength, Some(0.5));
        assert_eq!(
            chosen
                .job
                .versions
                .as_ref()
                .and_then(|v| v.tracks.iter().find(|t| t.file == "Mix.wav"))
                .map(|t| t.selected.as_str()),
            Some("enhanced")
        );

        // Original audio and take.toml must remain untouched!
        assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), orig_mix_bytes);
        assert_eq!(
            fs::read(take_dir.join("take.toml")).unwrap(),
            orig_toml_bytes
        );
        assert!(take_dir.join(crate::processing::VERSIONS_FILE).is_file());

        // ProcessingStatus reflects active versions for the take.
        let Response::Processing(st_resp) = h.svc.handle(Request::ProcessingStatus(
            nv_ipc::ProcessingStatusRequest::default(),
        )) else {
            panic!("processing status failed");
        };
        let tv = st_resp
            .status
            .versions
            .iter()
            .find(|v| v.take == take_id)
            .expect("take versions in status");
        let mix_v = tv.tracks.iter().find(|t| t.file == "Mix.wav").unwrap();
        assert_eq!(mix_v.selected, "enhanced");
        let mix_enh = mix_v.versions.iter().find(|v| v.id == "enhanced").unwrap();
        assert!((mix_enh.strength - 0.5).abs() < 1e-6);

        // Playback resolution now stages a blended directory with 0.5 blend of silent orig + 0.4 enh = 0.2 amplitude.
        let enh_pb = h.svc.studio_resolve_take_for_playback(&take_id).unwrap();
        assert_ne!(enh_pb, take_dir);
        let mut pb_reader = nv_export::WavReader::open(&enh_pb.join("Mix.wav")).unwrap();
        let first_half_pb = pb_reader.read_frames(0, 24_000, &mut |_| Ok(())).unwrap();
        let pb_peak = first_half_pb
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            (pb_peak - 0.2).abs() < 0.01,
            "expected ~0.2 blended peak in staged playback WAV, got {pb_peak}"
        );

        // An edited export uses the chosen enhanced version + strength blend too!
        let Response::StudioExportDirs { .. } = h.svc.handle(Request::StudioExportAllowDir {
            dir: h.export_dir.clone(),
        }) else {
            panic!("allow dir failed");
        };
        let Response::StudioExportJob { job } = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: true,
            by: StudioCaller::User,
            base_name: Some("enhanced-check".into()),
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: true,
        }) else {
            panic!("export start failed");
        };
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: done } = h
            .svc
            .handle(Request::StudioExportStatus { job_id: job.job_id })
        else {
            panic!("export status failed");
        };
        assert_eq!(done.state, ExportJobState::Done);
        let out_wav = &done.files[0].path;
        let mut exp_reader = nv_export::WavReader::open(out_wav).unwrap();
        let first_half_exp = exp_reader.read_frames(0, 24_000, &mut |_| Ok(())).unwrap();
        let exp_peak = first_half_exp
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            exp_peak > 0.05,
            "expected non-silent enhanced audio in first half of export, got {exp_peak}"
        );

        // "Original" is the raw recording: no edits and no Enhance (decision 7, F35).
        let Response::StudioExportJob { job } = h.svc.handle(Request::StudioExportStart {
            take: take_id.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(h.export_dir.clone()),
            edited: false,
            by: StudioCaller::User,
            base_name: Some("original-check".into()),
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("export start failed");
        };
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: done } = h
            .svc
            .handle(Request::StudioExportStatus { job_id: job.job_id })
        else {
            panic!("export status failed");
        };
        assert_eq!(done.state, ExportJobState::Done);
        let mut raw_reader = nv_export::WavReader::open(&done.files[0].path).unwrap();
        let first_half_raw = raw_reader.read_frames(0, 24_000, &mut |_| Ok(())).unwrap();
        let raw_peak = first_half_raw
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            raw_peak < 0.01,
            "an Original export must not carry the Enhanced version, got peak {raw_peak}"
        );

        // "Edited" is the edits on the raw tracks: no Enhance either, even though playback has
        // the Enhanced version selected (decision 7).
        let start = |name: &str, edited: bool, enhanced: bool| {
            h.svc.handle(Request::StudioExportStart {
                take: take_id.clone(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(h.export_dir.clone()),
                edited,
                by: StudioCaller::User,
                base_name: Some(name.into()),
                conflict: None,
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced,
            })
        };
        let Response::StudioExportJob { job } = start("edited-check", true, false) else {
            panic!("export start failed");
        };
        h.svc.studio_wait_exports();
        let Response::StudioExportJob { job: done } = h
            .svc
            .handle(Request::StudioExportStatus { job_id: job.job_id })
        else {
            panic!("export status failed");
        };
        assert_eq!(done.state, ExportJobState::Done);
        let mut ed_reader = nv_export::WavReader::open(&done.files[0].path).unwrap();
        let ed_peak = ed_reader
            .read_frames(0, 24_000, &mut |_| Ok(()))
            .unwrap()
            .samples
            .iter()
            .copied()
            .fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            ed_peak < 0.01,
            "an Edited export must not carry the Enhanced version, got peak {ed_peak}"
        );

        // Enhanced without the edits is refused with a reason.
        let Response::Error { message } = start("bad", false, true) else {
            panic!("Enhanced + Original must be refused");
        };
        assert!(message.contains("Enhanced"), "{message}");
    }

    #[test]
    fn staged_enhanced_strength_one_preserves_exact_frame_count_for_120_byte_wav() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Header120Test".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let orig_frames = 240u64;
        h.svc
            .studio_write_frames(0, &sine_samples(orig_frames as usize, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(orig_frames as usize, 2, 440.0, 0.2))
            .unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        let take_dir = h.rec_dir.join(&take_id);
        let enh_dir = take_dir.join("enhanced");
        fs::create_dir_all(&enh_dir).unwrap();
        let enh_samples = sine_samples(orig_frames as usize, 2, 440.0, 0.35);
        // Write a minimal 120-byte header f32 WAV matching nv-enhance::F32Writer's layout.
        {
            let data_bytes = (enh_samples.len() * 4) as u32;
            let riff_bytes = 120u32 - 8 + data_bytes;
            let mut buf = Vec::with_capacity(120 + data_bytes as usize);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&riff_bytes.to_le_bytes());
            buf.extend_from_slice(b"WAVE");
            buf.extend_from_slice(b"JUNK");
            buf.extend_from_slice(&28u32.to_le_bytes());
            buf.extend_from_slice(&[0u8; 28]);
            buf.extend_from_slice(b"fmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
            buf.extend_from_slice(&2u16.to_le_bytes());
            buf.extend_from_slice(&48_000u32.to_le_bytes());
            buf.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
            buf.extend_from_slice(&8u16.to_le_bytes());
            buf.extend_from_slice(&32u16.to_le_bytes());
            buf.extend_from_slice(b"nvEh");
            buf.extend_from_slice(&32u32.to_le_bytes());
            buf.extend_from_slice(&[0u8; 32]);
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&data_bytes.to_le_bytes());
            assert_eq!(buf.len(), 120);
            for s in &enh_samples {
                buf.extend_from_slice(&s.to_le_bytes());
            }
            fs::write(enh_dir.join("Mix.enhanced.wav"), buf).unwrap();
        }
        let vf = crate::processing::VersionsFile {
            schema: 1,
            tracks: vec![crate::processing::TrackVersions {
                file: "Mix.wav".into(),
                selected: "enhanced".into(),
                versions: vec![crate::processing::VersionEntry {
                    id: "enhanced".into(),
                    file: "enhanced/Mix.enhanced.wav".into(),
                    model: "deepfilternet3".into(),
                    strength: 1.0,
                    by: "you".into(),
                    created_unix: 1_765_622_400,
                    voice_fx: None,
                }],
            }],
        };
        vf.save(&take_dir).unwrap();

        let staged_pb = h.svc.studio_resolve_take_for_playback(&take_id).unwrap();
        let pb_summary = inspect_take(&staged_pb).unwrap();
        assert_eq!(pb_summary.frames, orig_frames);

        let staged_exp = prepare_export_take_dir(&take_dir, "test-120")
            .unwrap()
            .unwrap();
        let exp_summary = inspect_take(staged_exp.dir()).unwrap();
        assert_eq!(exp_summary.frames, orig_frames);
        let mut r = nv_export::WavReader::open(&staged_exp.dir().join("Mix.wav")).unwrap();
        let got = r.read_frames(0, orig_frames, &mut |_| Ok(())).unwrap();
        assert_eq!(
            got.samples.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
            enh_samples.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn waveform_peaks_and_enhanced_playback_align_on_click_tracks_44_1_and_48_khz() {
        let h = StudioHarness::new();
        for &(rate, strength) in &[
            (48_000u32, 1.0f32),
            (48_000, 0.5),
            (44_100, 1.0),
            (44_100, 0.5),
        ] {
            let tag = format!("diag-{rate}-{}", (strength * 10.0) as u32);
            let take_dir = h.rec_dir.join(&tag);
            fs::create_dir_all(&take_dir).unwrap();
            let total = u64::from(rate) * 2;
            let click_orig = u64::from(rate) / 2; // 0.50 s
            let click_after_cut = (u64::from(rate) * 3) / 2; // 1.50 s
            let cut_from = (u64::from(rate) * 3) / 4; // 0.75 s
            let cut_to = u64::from(rate); // 1.00 s

            let mut orig_samples = vec![0.0f32; total as usize * 2];
            orig_samples[click_orig as usize * 2] = 0.9;
            orig_samples[click_orig as usize * 2 + 1] = 0.9;
            orig_samples[click_after_cut as usize * 2] = 0.9;
            orig_samples[click_after_cut as usize * 2 + 1] = 0.9;

            let write_stereo_wav = |path: &Path, samples: &[f32]| {
                let mut w = nv_record::WavWriter::create(
                    path,
                    nv_record::Format {
                        sample_format: SampleFormat::Float32,
                        channels: 2,
                        rate,
                    },
                    nv_record::BextInfo {
                        description: String::new(),
                        start: nv_record::CivilTime {
                            year: 2026,
                            month: 12,
                            day: 14,
                            hour: 9,
                            minute: 0,
                            second: 0,
                        },
                        time_reference: 0,
                    },
                    nv_record::DEFAULT_RF64_LIMIT,
                )
                .unwrap();
                w.write_f32(samples).unwrap();
                w.finish(&[]).unwrap();
            };

            write_stereo_wav(&take_dir.join("Mix.wav"), &orig_samples);
            let enh_dir = take_dir.join("enhanced");
            fs::create_dir_all(&enh_dir).unwrap();
            write_stereo_wav(&enh_dir.join("Mix.enhanced.wav"), &orig_samples);

            let journal = Journal {
                version: 1,
                name: tag.clone(),
                state: TakeState::Complete,
                rate,
                started: "2026-12-14T09:00:00Z".into(),
                time_reference: 0,
                recovery: None,
                stopped: Some("2026-12-14T09:00:02Z".into()),
                edits_version: None,
                tracks: vec![nv_record::JournalTrack {
                    name: "Mix".into(),
                    file: "Mix.wav".into(),
                    channels: 2,
                    sample_format: SampleFormat::Float32,
                    frames_written: total,
                    frames_flushed: total,
                    frames_synced: total,
                    final_frames: Some(total),
                }],
                markers: Vec::new(),
                pauses: Vec::new(),
            };
            journal.write(&take_dir).unwrap();

            // Build .nvpk pyramid so Pyramid::columns path is exercised too.
            let pk_path = peaks_path(&take_dir, "Mix.wav");
            if let Some(p) = pk_path.parent() {
                fs::create_dir_all(p).unwrap();
            }
            nv_record::peaks::rebuild_from_wav(
                &take_dir.join("Mix.wav"),
                Some(&pk_path),
                &mut |_, _| true,
            )
            .unwrap();

            let mut edits = EditList::new(&take_dir, rate);
            edits
                .apply(
                    nv_record::Caller::User,
                    "Cut",
                    &[nv_record::Op::Cut {
                        from: cut_from,
                        to: cut_to,
                        why: "you".into(),
                    }],
                    None,
                    nv_record::CivilTime {
                        year: 2026,
                        month: 12,
                        day: 14,
                        hour: 9,
                        minute: 0,
                        second: 0,
                    },
                )
                .unwrap();

            let vf = crate::processing::VersionsFile {
                schema: 1,
                tracks: vec![crate::processing::TrackVersions {
                    file: "Mix.wav".into(),
                    selected: "enhanced".into(),
                    versions: vec![crate::processing::VersionEntry {
                        id: "enhanced".into(),
                        file: "enhanced/Mix.enhanced.wav".into(),
                        model: "deepfilternet3".into(),
                        strength,
                        by: "you".into(),
                        created_unix: 1_765_622_400,
                        voice_fx: None,
                    }],
                }],
            };
            vf.save(&take_dir).unwrap();

            // Check waveform peak bins at multiple resolutions (including Pyramid path >= 64 spp).
            for &(from, to, points) in &[
                (0u64, total, 1000u32),
                (click_orig - 200, click_orig + 200, 400),
                (click_after_cut - 1024, click_after_cut + 1024, 32),
            ] {
                let Response::StudioWaveform { bins, .. } =
                    h.svc.handle(Request::StudioGetWaveform {
                        take: tag.clone(),
                        track: "Mix".into(),
                        from_frame: from,
                        to_frame: to,
                        points,
                    })
                else {
                    panic!("expected StudioWaveform");
                };
                let span = (to - from) as f64;
                for &cf in &[click_orig, click_after_cut] {
                    if cf >= from && cf < to {
                        let expected_bin =
                            ((cf - from) as f64 * bins.len() as f64 / span).floor() as usize;
                        let lo = expected_bin.saturating_sub(1);
                        let hi = (expected_bin + 1).min(bins.len() - 1);
                        let local_max = bins[lo..=hi].iter().map(|b| b.max).fold(0.0f32, f32::max);
                        assert!(
                            local_max >= 0.85,
                            "{tag} ({from}..{to}/{points}): click at {cf} expected near bin {expected_bin}, local_max={local_max}"
                        );
                    }
                }
            }

            // Check staged playback source aligns click frames in edited time.
            let staged_dir = h.svc.studio_resolve_take_for_playback(&tag).unwrap();
            let mut src = nv_audio::EditedAudioSource::open_take(
                &staged_dir,
                &[],
                0,
                None,
                nv_audio::DEFAULT_CUT_FADE_MS,
            )
            .unwrap();
            assert_eq!(src.rate(), rate);
            let mut out = vec![0.0f32; (total as usize) * 2];
            let mut written = 0usize;
            while written * 2 < out.len() {
                let n = src.fill_stereo_chunk(&mut out[written * 2..]).unwrap();
                if n == 0 {
                    break;
                }
                written += n;
            }
            let expected_ed_1 = click_orig as usize;
            let expected_ed_2 = (click_after_cut - (cut_to - cut_from)) as usize;
            assert!(out[expected_ed_1 * 2] > 0.7, "{tag}: click 1 missing");
            assert!(out[expected_ed_2 * 2] > 0.7, "{tag}: click 2 missing");
        }
    }

    #[test]
    fn trash_take_blocks_active_playback_and_running_export() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Guard Unit Take".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let take_dir = h.rec_dir.join(&take_id);
        let samples = sine_samples(24_000, 2, 440.0, 0.25);
        h.svc.studio_write_frames(0, &samples[..24_000]).unwrap();
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });

        // 1. Playing or paused playback on this take blocks trashing.
        for pb_status in [
            nv_ipc::PlaybackStatus::Playing,
            nv_ipc::PlaybackStatus::Paused,
        ] {
            h.svc.set_playback_for_test(Some(nv_ipc::PlaybackState {
                state: pb_status,
                dir: Some(take_dir.clone()),
                frame: 100,
                total_frames: 24_000,
                rate: 48_000,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            }));
            match h.svc.handle(Request::StudioTrashTake {
                take: take_id.clone(),
                permanent: false,
            }) {
                Response::Error { message } => {
                    assert!(
                        message.to_lowercase().contains("playback"),
                        "expected playback guard error, got {message:?}"
                    );
                }
                other => panic!("expected Error for playback {pb_status:?}, got {other:?}"),
            }
            assert!(take_dir.is_dir());
        }
        h.svc.set_playback_for_test(None);

        // 2. Queued or Running export job on this take blocks trashing.
        for job_state in [ExportJobState::Queued, ExportJobState::Running] {
            {
                let mut st = lock(&h.svc.studio().state);
                st.export_jobs.insert(
                    "exp-guard".into(),
                    ExportJob {
                        status: ExportJobStatus {
                            job_id: "exp-guard".into(),
                            take: take_id.clone(),
                            preset: None,
                            format: None,
                            what: ExportWhat::Mix,
                            target_dir: h.export_dir.clone(),
                            edited: true,
                            state: job_state,
                            stage: None,
                            fraction: 0.25,
                            files_planned: Vec::new(),
                            files: Vec::new(),
                            chapter_timestamps_file: None,
                            error: None,
                        },
                        cancel: nv_export::CancelToken::new(),
                        handle: None,
                        by: StudioCaller::User,
                    },
                );
            }
            match h.svc.handle(Request::StudioTrashTake {
                take: take_id.clone(),
                permanent: false,
            }) {
                Response::Error { message } => {
                    assert!(
                        message.to_lowercase().contains("export"),
                        "expected export guard error, got {message:?}"
                    );
                }
                other => panic!("expected Error for export {job_state:?}, got {other:?}"),
            }
            assert!(take_dir.is_dir());
            lock(&h.svc.studio().state).export_jobs.clear();
        }
    }

    /// F2: a freshly started engine gets both A/B slots, not only the selected one, so a switch
    /// to B after an engine restart plays B's settings, not a bypassed chain.
    #[test]
    fn a_restarted_engine_gets_both_ab_slots_then_the_selected_one() {
        let h = StudioHarness::new();
        let wmicro = h.svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        let select = |slot| {
            let resp = h.svc.handle(Request::StudioMixerSelectAb {
                channel: wmicro.clone(),
                slot,
                by: StudioCaller::User,
            });
            assert!(
                matches!(resp, Response::StudioMixerAbChanged { .. }),
                "{resp:?}"
            );
        };
        select(MixerSlot::B);
        let resp = h.svc.handle(Request::StudioMixerSet {
            channel: wmicro.clone(),
            param: "voice-eq.presence".into(),
            value: 4.0,
            by: StudioCaller::User,
        });
        assert!(
            matches!(resp, Response::StudioMixerParamSet { .. }),
            "{resp:?}"
        );
        select(MixerSlot::A);

        let (updates, limiter) = h.svc.mixer_engine_commands(std::slice::from_ref(&wmicro));
        let cmds: Vec<&EngineCommand> = updates.iter().flat_map(|(_, c)| c).collect();
        let chain_at = |want: nv_audio::proto::AbSlot| {
            cmds.iter().enumerate().find_map(|(i, c)| match c {
                EngineCommand::SetChain {
                    settings,
                    slot: Some(slot),
                    ..
                } if *slot == want => Some((i, *settings)),
                _ => None,
            })
        };
        let (a_at, a) = chain_at(nv_audio::proto::AbSlot::A).expect("slot A is sent");
        let (b_at, b) = chain_at(nv_audio::proto::AbSlot::B).expect("slot B is sent");
        assert_eq!(b.get("voice-eq.presence"), Some(4.0));
        assert_ne!(a.get("voice-eq.presence"), Some(4.0));
        let select_at = cmds
            .iter()
            .position(|c| {
                matches!(
                    c,
                    EngineCommand::SelectSlot {
                        slot: nv_audio::proto::AbSlot::A,
                        ..
                    }
                )
            })
            .expect("the selected slot is sent");
        assert!(select_at > a_at && select_at > b_at, "{cmds:?}");
        // Night decision 2: the mix limiter is on by default, and its switch is sent.
        assert!(
            matches!(limiter, EngineCommand::SetMixLimiter { enabled: true, .. }),
            "{limiter:?}"
        );
    }

    /// Records a short in-process take on a simulated PodMic and returns its id.
    fn w5_record(h: &StudioHarness, name: &str, secs: usize) -> String {
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some(name.into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take_id = status.take_id.unwrap();
        let n = 48_000 * secs;
        h.svc
            .studio_write_frames(0, &sine_samples(n, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(n, 2, 440.0, 0.2))
            .unwrap();
        take_id
    }

    fn w5_stop(h: &StudioHarness) {
        let resp = h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        assert!(matches!(resp, Response::StudioTransport { .. }), "{resp:?}");
    }

    #[test]
    fn rename_take_changes_only_the_display_name_and_waits_for_stop() {
        let h = StudioHarness::new();
        let take_id = w5_record(&h, "Episode 1", 1);
        let refused = h.svc.handle(Request::StudioRenameTake {
            take: take_id.clone(),
            name: "Episode 2".into(),
        });
        assert!(
            matches!(&refused, Response::Error { message } if message.contains("Stop the recording")),
            "{refused:?}"
        );
        w5_stop(&h);
        let take_dir = h.rec_dir.join(&take_id);
        let files_before: Vec<_> = fs::read_dir(&take_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let mut events = h.subscribe();
        let Response::StudioTake { take } = h.svc.handle(Request::StudioRenameTake {
            take: take_id.clone(),
            name: "  Episode 2  ".into(),
        }) else {
            panic!("rename failed");
        };
        assert_eq!(take.summary.id, take_id, "the folder stays");
        assert_eq!(take.summary.name, "Episode 2");
        assert_eq!(Journal::read(&take_dir).unwrap().name, "Episode 2");
        assert!(take_dir.is_dir());
        let mut files_after: Vec<_> = fs::read_dir(&take_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        files_after.retain(|f| f != "take.toml.tmp");
        assert_eq!(
            files_after.len(),
            files_before.len(),
            "no file added or gone"
        );
        let evs = collect_events(&mut events);
        assert!(
            evs.iter().any(
                |e| matches!(e, Event::StudioTakeChanged { take } if take.name == "Episode 2")
            ),
            "{evs:?}"
        );
        for bad in ["", "   ", "line\nbreak"] {
            let r = h.svc.handle(Request::StudioRenameTake {
                take: take_id.clone(),
                name: bad.into(),
            });
            assert!(matches!(r, Response::Error { .. }), "{bad:?}: {r:?}");
        }
        let long = "x".repeat(121);
        let r = h.svc.handle(Request::StudioRenameTake {
            take: take_id,
            name: long,
        });
        assert!(matches!(r, Response::Error { .. }), "{r:?}");
    }

    #[test]
    fn soundboard_hits_are_written_on_stop_with_who_played_them() {
        let h = StudioHarness::new();
        let take_id = w5_record(&h, "With pads", 2);
        // A one-shot of 0.5 s by the person, then a loop by the assistant that is stopped.
        h.svc.studio_soundboard_hit(
            "default",
            "pad-1",
            "Applause",
            StudioCaller::User,
            Some(500),
            true,
        );
        h.svc
            .studio_write_frames(0, &sine_samples(48_000, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(48_000, 2, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_soundboard_hit("default", "pad-2", "Rain", StudioCaller::Agent, None, false);
        h.svc
            .studio_write_frames(0, &sine_samples(24_000, 1, 440.0, 0.2))
            .unwrap();
        h.svc
            .studio_write_frames(1, &sine_samples(24_000, 2, 440.0, 0.2))
            .unwrap();
        h.svc.studio_soundboard_hit_stopped(Some("pad-2"));
        w5_stop(&h);

        let Response::StudioSoundboardHits { rate, hits, .. } =
            h.svc.handle(Request::StudioListSoundboardHits {
                take: take_id.clone(),
            })
        else {
            panic!("list hits failed");
        };
        assert_eq!(rate, 48_000);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].pad, "pad-1");
        assert_eq!(hits[0].from_frame, 96_000);
        assert_eq!(
            hits[0].to_frame,
            Some(96_000 + 24_000),
            "ends after its clip"
        );
        assert_eq!(hits[0].by, StudioCaller::User);
        assert_eq!(hits[1].pad, "pad-2");
        assert_eq!(hits[1].from_frame, 144_000);
        assert_eq!(hits[1].to_frame, Some(168_000), "ends where it was stopped");
        assert_eq!(hits[1].by, StudioCaller::Agent);
        assert_eq!(hits[1].bank.as_deref(), Some("default"));

        // The journal still reads, and a later journal write keeps the hits.
        let take_dir = h.rec_dir.join(&take_id);
        let j = Journal::read(&take_dir).unwrap();
        j.write(&take_dir).unwrap();
        assert_eq!(nv_record::read_soundboard_hits(&take_dir).len(), 2);
        // Nothing is noted when there is no recording.
        h.svc.studio_soundboard_hit(
            "default",
            "pad-1",
            "Applause",
            StudioCaller::User,
            Some(500),
            true,
        );
        assert!(lock(&h.svc.studio().state).sb_hits.is_empty());
    }

    #[test]
    fn the_assistant_cannot_cancel_the_persons_analysis() {
        let h = StudioHarness::new();
        let take_id = w5_record(&h, "Analyse me", 1);
        w5_stop(&h);
        let Response::StudioAnalysisJob { job_id, .. } =
            h.svc.handle(Request::StudioAnalyseStart {
                take: take_id,
                kind: StudioAnalysisKind::Silences {
                    min_s: Some(0.3),
                    threshold_db: None,
                },
                by: StudioCaller::User,
            })
        else {
            panic!("analyse start failed");
        };
        let refused = h.svc.handle_for_client(
            Request::StudioAnalyseCancel {
                job_id: job_id.clone(),
            },
            "mcp",
        );
        assert!(
            matches!(&refused, Response::Error { message } if message.contains("only they can cancel")),
            "{refused:?}"
        );
        let r = h.svc.handle(Request::StudioAnalyseCancel { job_id });
        assert!(matches!(r, Response::StudioAnalysisJob { .. }), "{r:?}");
    }

    #[test]
    fn cli_requests_are_the_persons_own_not_the_assistants() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioPending { pending } = h.svc.handle_for_client(
            Request::StudioRequestStart {
                name: Some("From the shell".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
            },
            "cli",
        ) else {
            panic!("cli request start failed");
        };
        assert_eq!(pending.requested_by, StudioCaller::User);
        assert_eq!(pending.client, "cli");
        assert!(
            pending
                .summary
                .starts_with("You asked from the command line"),
            "{}",
            pending.summary
        );
        let Response::StudioPending { pending } = h.svc.handle_for_client(
            Request::StudioRequestStart {
                name: Some("From the assistant".into()),
                sources: vec![dev_id],
                count_in_secs: None,
            },
            "mcp",
        ) else {
            panic!("mcp request start failed");
        };
        assert_eq!(pending.requested_by, StudioCaller::Agent);
        assert!(pending.summary.starts_with("The assistant asks"));
    }

    #[test]
    fn the_assistant_moves_pan_in_small_steps_and_nothing_else_changes() {
        let h = StudioHarness::new();
        let dev_id = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        lock(&h.svc.studio().state).selected_sources = vec![dev_id.clone()];
        let set = |pan: f32, fader: Option<f32>, by| {
            h.svc.handle(Request::StudioMixerSetControl {
                channel: dev_id.clone(),
                fader_db: fader,
                pan: Some(pan),
                mute: None,
                solo: None,
                by,
            })
        };
        let r = set(1.0, Some(-3.0), StudioCaller::Agent);
        assert!(
            matches!(&r, Response::Error { message } if message.contains("Pan") && message.contains("at most 0.5")),
            "{r:?}"
        );
        let Response::StudioMixerState { state } = h.svc.handle(Request::StudioMixerGet) else {
            panic!("mixer get failed");
        };
        let ch = state
            .channels
            .iter()
            .find(|c| c.channel == dev_id)
            .expect("channel");
        assert_eq!(ch.pan, 0.0);
        assert_eq!(ch.fader_db, 0.0, "a refused pan leaves the fader alone");
        assert!(matches!(
            set(0.5, None, StudioCaller::Agent),
            Response::StudioMixerState { .. }
        ));
        assert!(matches!(
            set(-1.0, None, StudioCaller::User),
            Response::StudioMixerState { .. }
        ));
    }

    #[test]
    fn approved_export_folders_cover_plain_subfolders_only() {
        let known = Path::new("/srv/music");
        assert!(export_dir_within(Path::new("/srv/music"), known));
        assert!(export_dir_within(
            Path::new("/srv/music/podcast/ep1"),
            known
        ));
        assert!(!export_dir_within(Path::new("/srv/music/.config"), known));
        assert!(!export_dir_within(
            Path::new("/srv/music/a/.hidden/b"),
            known
        ));
        assert!(!export_dir_within(Path::new("/srv/musicals"), known));
        assert!(!export_dir_within(Path::new("/srv"), known));
    }

    #[test]
    fn an_older_take_can_be_continued_after_a_restart() {
        let h = StudioHarness::new();
        let first = w5_record(&h, "First", 1);
        w5_stop(&h);
        let _second = w5_record(&h, "Second", 1);
        w5_stop(&h);
        let h = h.restart_in_place();
        let _dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let r = h.svc.handle(Request::StudioContinueTake {
            take: first.clone(),
            allow_edited: false,
            by: StudioCaller::User,
            confirm_token: None,
        });
        let Response::StudioTransport { status } = r else {
            panic!("continue failed: {r:?}");
        };
        assert_eq!(status.take_id.as_deref(), Some(first.as_str()));
        assert_eq!(status.state, StudioTransportState::Recording);
        w5_stop(&h);
    }

    /// A voice-like line: 140 Hz with harmonics in 180 ms syllables, quiet room noise around.
    fn gap_test_line(secs: f64, speech: (f64, f64), click_at: Option<f64>, seed: u64) -> Vec<f32> {
        let n = (secs * 48_000.0) as usize;
        let mut x = seed | 1;
        let mut out = Vec::with_capacity(n);
        let mut phase = 0.0f64;
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let noise = ((x >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32 * 0.0013;
            let t = i as f64 / 48_000.0;
            phase += 2.0 * std::f64::consts::PI * 140.0 / 48_000.0;
            let mut v = noise;
            if t >= speech.0 && t < speech.1 && ((t - speech.0) % 0.22) < 0.18 {
                let env = (std::f64::consts::PI * ((t - speech.0) % 0.22) / 0.18).sin();
                let harm: f64 = (1..=8)
                    .map(|h| (phase * f64::from(h)).sin() / f64::from(h))
                    .sum();
                v += (0.08 * env.sqrt() * harm) as f32;
            }
            if let Some(c) = click_at
                && t >= c
                && t < c + 0.006
            {
                v += 0.6 * (-((t - c) / 0.0012) as f32).exp() * if i % 2 == 0 { 1.0 } else { -1.0 };
            }
            out.push(v);
        }
        out
    }

    fn gap_test_write(h: &StudioHarness, mono: &[f32]) {
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s, s]).collect();
        h.svc.studio_write_frames(0, mono).unwrap();
        h.svc.studio_write_frames(1, &stereo).unwrap();
    }

    #[test]
    fn clean_gaps_between_lines_previews_applies_as_one_step_and_undoes() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        let h = StudioHarness::new();
        let dev = h.svc.add_simulated(&nv_drivers::models::PODMIC_USB);
        let Response::StudioScript { .. } = h.svc.handle(Request::StudioLoadScript {
            text: Some("The first line is here.\nThe second line follows.\n".into()),
            path: None,
            one_line_per_row: true,
            by: StudioCaller::User,
        }) else {
            panic!("load script failed");
        };
        let Response::StudioTransport { status } = h.svc.handle(Request::StudioStart {
            name: Some("Gaps".into()),
            sources: vec![dev],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("start failed");
        };
        let take = status.take_id.unwrap();
        gap_test_write(&h, &gap_test_line(3.0, (0.6, 1.9), None, 3));
        // The person presses Next line: the key click opens line 2, then a pause.
        h.svc.handle(Request::StudioNextLine {
            by: StudioCaller::User,
        });
        // Refused while the take records.
        let busy = h.svc.handle(Request::StudioAnalyse {
            take: take.clone(),
            kind: StudioAnalysisKind::CleanLineGaps {
                pause_ms: 500,
                preview: false,
                skip_ids: Vec::new(),
            },
            by: StudioCaller::Agent,
            expect_version: None,
        });
        assert!(matches!(busy, Response::Error { .. }), "{busy:?}");
        gap_test_write(&h, &gap_test_line(3.0, (1.0, 2.3), Some(0.02), 5));
        h.svc.handle(Request::StudioStop {
            by: StudioCaller::User,
        });
        let Response::StudioTake { take: before } =
            h.svc.handle(Request::StudioGetTake { take: take.clone() })
        else {
            panic!("get take failed");
        };
        assert_eq!(before.line_takes.len(), 2);
        let version = before.edits.version;

        let analyse = |preview: bool, pause_ms: u32| {
            h.svc.handle(Request::StudioAnalyse {
                take: take.clone(),
                kind: StudioAnalysisKind::CleanLineGaps {
                    pause_ms,
                    preview,
                    skip_ids: Vec::new(),
                },
                by: StudioCaller::Agent,
                expect_version: Some(version),
            })
        };
        assert!(matches!(analyse(true, 100), Response::Error { .. }));
        let Response::StudioAnalysis { result: preview } = analyse(true, 500) else {
            panic!("preview failed");
        };
        assert!(preview.applied.is_none());
        let gaps: Vec<&StudioFinding> = preview
            .findings
            .iter()
            .filter(|f| f.id.starts_with('g') && f.id != nv_ipc::LINE_GAPS_SUMMARY_ID)
            .collect();
        assert_eq!(gaps.len(), 3, "{:?}", preview.findings);
        let summary = preview
            .findings
            .iter()
            .find(|f| f.id == nv_ipc::LINE_GAPS_SUMMARY_ID)
            .expect("summary");
        assert!(summary.detail.starts_with("3 gaps, "), "{}", summary.detail);
        let Response::StudioTake { take: same } =
            h.svc.handle(Request::StudioGetTake { take: take.clone() })
        else {
            panic!("get take failed");
        };
        assert_eq!(same.edits.version, version, "preview changes nothing");

        let Response::StudioAnalysis { result: done } = analyse(false, 500) else {
            panic!("apply failed");
        };
        let applied = done.applied.expect("one step");
        assert_eq!(applied.by, StudioCaller::Agent);
        assert!(applied.edited_frames < before.edits.edited_frames);
        assert!(h.rec_dir.join(&take).join(ROOM_TONE_FILE).is_file());
        let Response::StudioTake { take: after } =
            h.svc.handle(Request::StudioGetTake { take: take.clone() })
        else {
            panic!("get take failed");
        };
        assert!(after.edits.cuts.iter().any(|c| c.why == "line-gap"));
        assert!(
            after
                .edits
                .silences
                .iter()
                .all(|s| s.fill == StudioSilenceFill::RoomTone)
        );
        assert_eq!(after.edits.version, version + 1);

        h.svc.handle(Request::StudioEditUndo {
            take: take.clone(),
            by: None,
            expect_version: None,
        });
        let Response::StudioTake { take: undone } =
            h.svc.handle(Request::StudioGetTake { take: take.clone() })
        else {
            panic!("get take failed");
        };
        assert!(!undone.edits.cuts.iter().any(|c| c.why == "line-gap"));
        assert!(undone.edits.silences.is_empty());
        assert_eq!(undone.edits.edited_frames, before.edits.edited_frames);
    }

    #[test]
    fn clean_gaps_says_so_when_a_take_has_no_lines() {
        let _guard = CLEAN_TEST_LOCK.lock().unwrap();
        let h = StudioHarness::new();
        let mono = gap_test_line(3.0, (0.5, 2.0), None, 9);
        let (take, _) = create_take_with_mono_audio(&h, "2026-12-18 0300 Plain", "Plain", &mono);
        let r = h.svc.handle(Request::StudioAnalyse {
            take,
            kind: StudioAnalysisKind::CleanLineGaps {
                pause_ms: 500,
                preview: true,
                skip_ids: Vec::new(),
            },
            by: StudioCaller::User,
            expect_version: None,
        });
        let Response::Error { message } = r else {
            panic!("expected an error: {r:?}");
        };
        assert!(message.contains("no teleprompter lines"), "{message}");
    }
}
