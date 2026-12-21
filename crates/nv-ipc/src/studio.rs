//! Recording Studio protocol types (IPC v4, D17).
//!
//! Wire representations for transport, pending confirmations, non-destructive edit lists,
//! channel-strip mixer parameters (driven by `nv-dsp` metadata), voice presets, export jobs,
//! teleprompter scripts, line takes, and offline clean-up analysis.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn default_user_marker() -> StudioMarkerKind {
    StudioMarkerKind::User
}

/// Who initiated a studio action: the person in the app/CLI, or an assistant over MCP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StudioCaller {
    /// The person using the app or CLI.
    #[default]
    #[serde(rename = "you", alias = "user")]
    User,
    /// An AI assistant over MCP.
    #[serde(rename = "assistant", alias = "agent")]
    Agent,
}

/// Who paused a take (persisted in the take journal).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PauseOrigin {
    /// Paused by the person (button, key, tray, or CLI).
    #[serde(rename = "you", alias = "user")]
    You,
    /// Paused by an automatic rule (transmitter dropout, silence, script end, or sleep).
    #[serde(rename = "auto")]
    Auto,
    /// Paused by an assistant over MCP.
    #[serde(rename = "assistant", alias = "agent")]
    Assistant,
}

// -----------------------------------------------------------------------------------------------
// Transport & Takes
// -----------------------------------------------------------------------------------------------

/// The studio recorder's transport state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StudioTransportState {
    /// No take is open for recording.
    #[default]
    Idle,
    /// Counting in before active audio capture begins.
    CountIn,
    /// Actively recording audio to disk.
    Recording,
    /// Paused in the middle of an open take (nothing written, meters active).
    Paused,
    /// The last take was stopped cleanly.
    Stopped,
}

/// How recording resumes from a pause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResumeMode {
    /// Continue seamlessly from the pause frame.
    #[default]
    Here,
    /// Discard the attempt since a prior frame (`pick_up_from`) into a restorable `retake` cut.
    PickUp,
}

/// Automatic pause rules for an active recording (D17.29).
///
/// Pausing before system sleep is always enabled and therefore not configurable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoPauseConfig {
    /// Pause when a wireless transmitter drops out.
    pub tx_dropout: bool,
    /// Pause after this many seconds of silence (10 to 300), or `None` when disabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence_secs: Option<u32>,
    /// Pause when the teleprompter reaches the end of the script.
    pub script_end: bool,
}

/// Explanation of an automatic pause, shown under the transport timer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoPauseNote {
    /// Machine-readable reason (`"transmitter_dropout"`, `"silence"`, `"script_end"`, `"before_sleep"`).
    pub reason: String,
    /// Plain English message for the person.
    pub message: String,
}

/// Live wireless transmitter summary in [`StudioStatus`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransmitterState {
    /// Transmitter identifier (for example `"tx1"` or `"tx2"`).
    pub id: String,
    /// Whether the transmitter is currently connected to the receiver.
    pub connected: bool,
    /// Battery percentage when reported by the device; `None` when it was not read (the
    /// service does not read it today, so this is never a guess).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_pct: Option<u8>,
    /// Whether the transmitter is muted; `None` when it was not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
}

/// A soundboard pad played while a take was recorded (`[[soundboard_hit]]` in `take.toml`,
/// soundboard.md F2 step 1). Only pads that were heard in the recording are listed (not
/// "cue only" pads).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioSoundboardHit {
    /// Pad id.
    pub pad: String,
    /// Bank id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bank: Option<String>,
    /// The pad's label when it was played.
    #[serde(default)]
    pub label: String,
    /// Raw frame where it started.
    pub from_frame: u64,
    /// Raw frame where it stopped (stopped, ended, or the take ended); `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_frame: Option<u64>,
    /// Who played it.
    pub by: StudioCaller,
    /// Taken out of the mix after the recording (`StudioSoundboardHitsEdit`): still listed, but
    /// playback and the Edited and Enhanced exports use a mix without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

/// Kind of marker in a take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudioMarkerKind {
    /// A general marker placed by the person or assistant.
    #[default]
    User,
    /// A flub/retake marker ("mark mistake").
    Mistake,
    /// A wireless transmitter dropped out.
    TxDropped,
    /// A wireless transmitter reconnected.
    TxBack,
    /// An audio graph gap (xrun).
    Dropout,
    /// A pause/resume seam.
    Pause,
    /// A soundboard clip trigger (D17.33).
    Soundboard,
    /// A split point on every track ("Split at playhead"), set after recording in the edit list.
    /// The pieces between split points can be picked and deleted (the gap closes in Edited).
    Split,
}

/// One marker to add to a take in a batch ([`crate::Request::StudioAddTakeMarkers`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioNewMarker {
    /// Raw frame position in the recording.
    pub at_frame: u64,
    /// Optional label or note.
    #[serde(default)]
    pub label: String,
    /// Marker category.
    #[serde(default = "default_user_marker")]
    pub kind: StudioMarkerKind,
}

/// Captured room tone status and fill count for a take.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StudioRoomToneInfo {
    /// Whether a captured `room-tone.wav` exists for this take.
    pub captured: bool,
    /// Start frame where the room tone was captured from, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_frame: Option<u64>,
    /// Measured RMS level of the captured room tone in dBFS, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_db: Option<f32>,
    /// Number of silence spans currently filled with room tone in `edits.toml`.
    pub filled_spans: usize,
}

/// A marker in a take's timeline and journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioMarker {
    /// Stable marker identifier within the take (for removal).
    pub id: String,
    /// Frame position in the raw recording.
    pub frame: u64,
    /// Marker category.
    pub kind: StudioMarkerKind,
    /// Optional label or note.
    #[serde(default)]
    pub label: String,
    /// Who placed the marker, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<StudioCaller>,
}

/// A pause seam recorded in a take journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioPause {
    /// Raw frame where the pause occurred.
    pub at_frame: u64,
    /// Local wall-clock start time (`YYYY-MM-DDTHH:MM:SS`).
    pub wall_start: String,
    /// Local wall-clock resume time (`YYYY-MM-DDTHH:MM:SS`), absent while still paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_end: Option<String>,
    /// Duration of the pause in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
    /// Who initiated the pause.
    pub by: PauseOrigin,
    /// Machine-readable reason (`"user"`, `"agent"`, `"continued"`, etc.).
    pub reason: String,
}

/// Metadata for one recorded WAV track inside a take folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioTrackInfo {
    /// Display name (for example `"PodMic USB"` or `"TX1"`).
    pub name: String,
    /// File name inside the take folder.
    pub file: String,
    /// Number of audio channels in the track.
    pub channels: u16,
    /// Sample format identifier (`"i24"` or `"f32"`).
    pub sample_format: String,
    /// Audio frames on disk.
    pub frames: u64,
    /// File size on disk in bytes.
    pub size_bytes: u64,
    /// Whether the WAV file exists on disk.
    #[serde(default)]
    pub exists: bool,
}

/// Lifecycle state of a recorded take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudioTakeState {
    /// Currently recording, or interrupted before clean stop.
    Recording,
    /// Stopped cleanly.
    Complete,
    /// Repaired by crash recovery.
    Recovered,
}

/// Summary metadata for one take in the recordings folder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioTakeSummary {
    /// Folder name (take identifier).
    pub id: String,
    /// Human-readable take name.
    pub name: String,
    /// Full path to the take folder.
    pub path: PathBuf,
    /// Local start timestamp (`YYYY-MM-DDTHH:MM:SS`).
    pub started_iso: String,
    /// Local stop timestamp (`YYYY-MM-DDTHH:MM:SS`), if stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_iso: Option<String>,
    /// Sample rate in Hz.
    pub rate: u32,
    /// Raw duration in frames.
    pub frames: u64,
    /// Raw duration in seconds.
    pub duration_secs: f64,
    /// Duration in frames after applying the edit list.
    pub edited_frames: u64,
    /// Edited duration in seconds.
    pub edited_duration_secs: f64,
    /// Total channel count across tracks.
    pub channels: u16,
    /// Track metadata.
    #[serde(default)]
    pub tracks: Vec<StudioTrackInfo>,
    /// Take state from `take.toml`.
    pub state: StudioTakeState,
    /// Total bytes across files in the take folder.
    pub size_bytes: u64,
    /// Number of markers in the take.
    pub marker_count: usize,
    /// Number of pauses in the take.
    pub pause_count: usize,
    /// Whether `edits.toml` exists.
    #[serde(default)]
    pub has_edits: bool,
    /// Current edit-list version, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits_version: Option<u64>,
}

/// Full details of one take, returned by `StudioGetTake`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioTakeDetail {
    /// Summary metadata.
    pub summary: StudioTakeSummary,
    /// Markers in chronological frame order.
    #[serde(default)]
    pub markers: Vec<StudioMarker>,
    /// Pauses recorded in the journal.
    #[serde(default)]
    pub pauses: Vec<StudioPause>,
    /// Current non-destructive edit state.
    pub edits: StudioEditState,
    /// Takes grouped per script line, when a script was used.
    #[serde(default)]
    pub line_takes: Vec<LineTakesGroup>,
    /// Where the script's headings start in the recording. An export uses them as chapters while
    /// the take has none of its own (`edits.parts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_parts: Vec<StudioPart>,
    /// Captured room tone status and fill count, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_tone: Option<StudioRoomToneInfo>,
    /// Speech found in the count-in that is cut away at the start, when there is any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_speech: Option<StudioEarlySpeech>,
}

/// Someone spoke before the count-in was over. The count-in is recorded and cut (`why` is
/// `"handle"`), so restoring cut `cut_id` keeps what was said. Gone once the cut is restored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioEarlySpeech {
    /// The count-in's cut.
    pub cut_id: String,
    /// First raw frame of the cut.
    pub from: u64,
    /// Its end.
    pub to: u64,
    /// Where the speech starts, in raw frames.
    pub speech_from: u64,
    /// The track it was heard on.
    pub track: String,
}

/// One waveform bin from the peak pyramid.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaveformBin {
    /// Minimum sample amplitude in `[-1.0, 1.0]`.
    pub min: f32,
    /// Maximum sample amplitude in `[-1.0, 1.0]`.
    pub max: f32,
    /// Root-mean-square amplitude in `[0.0, 1.0]`.
    pub rms: f32,
}

/// Summary of a take recently moved to the freedesktop Trash (D17.39).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashedTakeSummary {
    /// Original take folder id.
    pub id: String,
    /// Human-readable take name.
    pub name: String,
    /// Destination path inside the Trash (`<trash>/files/<entry>`).
    pub trash_path: PathBuf,
    /// Entry name inside `<trash>/files/<entry>` and `<trash>/info/<entry>.trashinfo`.
    pub trash_entry: String,
    /// Local deletion timestamp (`YYYY-MM-DDTHH:MM:SS`).
    pub deleted_at: String,
}

/// Live snapshot of the Recording Studio.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StudioStatus {
    /// Current transport state.
    pub state: StudioTransportState,
    /// Open or last take id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_id: Option<String>,
    /// Open or last take name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_name: Option<String>,
    /// Open or last take folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_dir: Option<PathBuf>,
    /// Sample rate in Hz while a take is open.
    pub rate: u32,
    /// Current write position in frames.
    pub position_frames: u64,
    /// Current write position in seconds.
    pub position_secs: f64,
    /// Seconds elapsed since the current pause started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused_secs: Option<u64>,
    /// Who paused the open take, when paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused_by: Option<PauseOrigin>,
    /// Who stopped the last take, when stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<PauseOrigin>,
    /// Remaining count-in seconds while `state == StudioTransportState::CountIn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_in_left_secs: Option<f32>,
    /// Automatic pause note when paused by an auto-pause rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_pause: Option<AutoPauseNote>,
    /// Number of pauses in the open take.
    pub pause_count: usize,
    /// Remaining free bytes on the recordings filesystem.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_free_bytes: Option<u64>,
    /// Estimated remaining recording time in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_left_secs: Option<u64>,
    /// Seconds of sound the open or last take lost because the disk or the computer could not keep
    /// up. The take holds silence there, and a [`StudioMarkerKind::Dropout`] marker. `None` when
    /// nothing was lost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound_lost_secs: Option<f64>,
    /// Active source ids (`device` or `pw:<node.name>`).
    pub sources: Vec<String>,
    /// Connected wireless transmitters.
    pub transmitters: Vec<TransmitterState>,
    /// Momentary loudness (LUFS) of the mix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lufs_m: Option<f32>,
    /// Short-term loudness (LUFS) of the mix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lufs_s: Option<f32>,
    /// Integrated loudness (LUFS) of the open take.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lufs_i: Option<f32>,
    /// Active auto-pause configuration.
    pub auto_pause_config: AutoPauseConfig,
    /// Whether assistants are permitted to adjust the mixer during an active recording (D17.29).
    pub allow_agent_mixer_during_recording: bool,
    /// Pending confirmation requests awaiting in-app approval (D17.10, D17.17, D17.29).
    pub pending: Vec<PendingConfirmation>,
    /// Most recently trashed take in this session (for status/undo visibility, D17.39).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_trashed_take: Option<TrashedTakeSummary>,
}

// -----------------------------------------------------------------------------------------------
// Pending Confirmations
// -----------------------------------------------------------------------------------------------

/// Resolution state of a pending confirmation request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingState {
    /// Waiting for the person to confirm or reject in the app.
    #[default]
    Pending,
    /// Approved by the person in the app.
    Confirmed,
    /// Declined by the person in the app.
    Rejected,
    /// Timed out before the person responded (for example after 60 s).
    Expired,
    /// Cancelled by the requester or superseded.
    Cancelled,
}

/// The action awaiting in-app confirmation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PendingAction {
    /// Start a new recording take (D17.10).
    StartRecording {
        /// Optional take name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Source ids to record (`device` or `pw:<node.name>`).
        #[serde(default)]
        sources: Vec<String>,
        /// Optional count-in duration in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
    },
    /// Resume a paused recording take (D17.29).
    ResumeRecording {
        /// Resume mode (`here` or `pick-up`).
        #[serde(default)]
        mode: ResumeMode,
        /// Source frame to pick up from when `mode` is `pick-up`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick_up_from: Option<u64>,
        /// Pre-roll seconds in headphones before resuming.
        #[serde(default)]
        preroll_secs: f32,
    },
    /// Reopen a stopped take to append more audio.
    ContinueTake {
        /// Take id to reopen.
        take: String,
        /// Whether to allow continuing an already-edited take.
        #[serde(default)]
        allow_edited: bool,
    },
    /// Overwrite an existing user voice preset.
    OverwriteVoicePreset {
        /// Preset id.
        id: String,
        /// Preset display name.
        name: String,
    },
    /// Move a take folder to the XDG trash.
    TrashTake {
        /// Take id.
        take: String,
    },
    /// Continue a take to read one chapter again ("Retake chapter").
    RetakeChapter {
        /// Take id.
        take: String,
        /// 1-based chapter number in play order.
        chapter: u32,
        /// Optional count-in in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
    },
}

/// A request that requires explicit confirmation in the app (D17.10, D17.17, D17.29).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingConfirmation {
    /// Unique confirmation id.
    pub id: String,
    /// Structured description of the requested action.
    pub action: PendingAction,
    /// Who asked for the action.
    pub requested_by: StudioCaller,
    /// Client label (`"mcp"`, `"cli"`, `"gui"`).
    #[serde(default)]
    pub client: String,
    /// Plain English prompt shown to the person in the app and tray.
    pub summary: String,
    /// Local creation timestamp (`YYYY-MM-DDTHH:MM:SS`).
    pub created_at: String,
    /// Timeout in seconds after which the request expires if unanswered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
    /// Current status of the confirmation request.
    pub state: PendingState,
}

// -----------------------------------------------------------------------------------------------
// Non-destructive Edit List (klippliste)
// -----------------------------------------------------------------------------------------------

/// What fills a silenced stretch in one track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StudioSilenceFill {
    /// Captured room tone with a 50 ms crossfade.
    RoomTone,
    /// Digital silence.
    Digital,
}

/// A non-destructive cut across all tracks in `[from, to)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioCut {
    /// Cut identifier (for example `"c1"`).
    pub id: String,
    /// Inclusive start frame in raw time.
    pub from: u64,
    /// Exclusive end frame in raw time.
    pub to: u64,
    /// Reason (`"you"`, `"pace"`, `"retake"`, `"handle"`, `"silence-agent"`, etc.).
    pub why: String,
    /// Author of the cut.
    pub by: StudioCaller,
    /// History step id that created this cut.
    pub step: u64,
}

/// A silenced stretch on a single track in `[from, to)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioSilenceEntry {
    /// Silence entry identifier (for example `"s1"`).
    pub id: String,
    /// Track name.
    pub track: String,
    /// Inclusive start frame in raw time.
    pub from: u64,
    /// Exclusive end frame in raw time.
    pub to: u64,
    /// Fill mode.
    pub fill: StudioSilenceFill,
}

/// A per-track sample offset relative to the common timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioTrackShift {
    /// Track name.
    pub track: String,
    /// Offset in samples (positive shifts later).
    pub samples: i64,
}

/// A part/chapter boundary in raw time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioPart {
    /// Boundary position in raw frames.
    pub at: u64,
    /// Part name.
    pub name: String,
    /// A chapter read again later in the take ("Retake chapter"): this part plays where the part
    /// that starts at `plays_at` plays, right after it. `None`: it plays where it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays_at: Option<u64>,
}

/// One stretch between two part boundaries, `[from, to)` in raw frames, and the chapter it
/// plays in (`key`: the raw start of that chapter's first reading). See [`part_windows`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartWindow {
    /// Raw start.
    pub from: u64,
    /// Raw end (exclusive).
    pub to: u64,
    /// The chapter it plays in.
    pub key: u64,
    /// Part name (may be empty).
    pub name: String,
}

/// The stretches between the part boundaries of a take of `total` frames, in play order: by
/// chapter, and inside a chapter by raw position (the first reading, then its retakes). The same
/// order as the service's edit list (`nv_record::EditState::part_windows`).
pub fn part_windows(parts: &[StudioPart], total: u64) -> Vec<PartWindow> {
    let mut sorted: Vec<&StudioPart> = parts.iter().filter(|p| p.at < total).collect();
    sorted.sort_by_key(|p| p.at);
    let mut starts: Vec<(u64, String, Option<u64>)> = vec![(0, String::new(), None)];
    for p in sorted {
        if p.at == 0 {
            starts[0].1.clone_from(&p.name);
        } else if starts.last().is_some_and(|l| l.0 != p.at) {
            starts.push((p.at, p.name.clone(), p.plays_at));
        }
    }
    let mut out: Vec<PartWindow> = Vec::with_capacity(starts.len());
    for (i, (from, name, plays_at)) in starts.iter().enumerate() {
        let to = starts.get(i + 1).map_or(total, |s| s.0);
        let key = match plays_at {
            Some(at) if *at < *from => out
                .iter()
                .rev()
                .find(|w| w.from <= *at)
                .map_or(*at, |w| w.key),
            _ => *from,
        };
        out.push(PartWindow {
            from: *from,
            to,
            key,
            name: name.clone(),
        });
    }
    out.retain(|w| w.from < w.to);
    out.sort_by_key(|w| (w.key, w.from));
    out
}

/// Snapshot of a take's non-destructive edit state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StudioEditState {
    /// Monotonic edit-list version used for optimistic concurrency (`expect_version`).
    pub version: u64,
    /// Effective output length in frames after cuts.
    pub edited_frames: u64,
    /// Active cuts.
    pub cuts: Vec<StudioCut>,
    /// Active per-track silences.
    pub silences: Vec<StudioSilenceEntry>,
    /// Active per-track shifts.
    pub shifts: Vec<StudioTrackShift>,
    /// Part boundaries.
    pub parts: Vec<StudioPart>,
    /// Non-destructive level changes ("Reduce breaths", "Fix pops"), sorted by id number.
    #[serde(default)]
    pub gains: Vec<StudioGain>,
}

/// A non-destructive level change on `[from_frame, to_frame)` in raw take time. The raw files
/// are never touched; playback and export multiply what they read by the gain, with
/// raised-cosine edges of `fade_ms` at each end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioGain {
    /// Gain identifier (for example `"g4"`).
    pub id: String,
    /// The track it applies to; `None` means every track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    /// Inclusive start frame in raw time.
    pub from_frame: u64,
    /// Exclusive end frame in raw time.
    pub to_frame: u64,
    /// Level change in dB (for example `-10.0`).
    pub gain_db: f32,
    /// Length of the soft edge at each end, in milliseconds.
    pub fade_ms: u32,
    /// Reason (`"breath"`, `"pop"`, ...).
    pub why: String,
}

// `gain_db` comes from whole millidecibels in the edit list and is never NaN.
impl Eq for StudioGain {}

impl StudioGain {
    /// The linear factor in the middle of the stretch (`10^(gain_db / 20)`).
    pub fn factor(&self) -> f32 {
        10f32.powf(self.gain_db / 20.0)
    }

    /// True when it applies to `track` (every track when `track` is `None`).
    pub fn applies_to(&self, track: &str) -> bool {
        self.track.as_deref().is_none_or(|t| t == track)
    }

    /// The linear factor at raw frame `t` for a take at `rate` Hz: 1.0 outside the stretch, the
    /// full gain in the middle and a raised-cosine ramp over the edges (as the service plays it).
    pub fn factor_at(&self, t: u64, rate: u32) -> f32 {
        if t < self.from_frame || t >= self.to_frame {
            return 1.0;
        }
        let target = f64::from(self.factor());
        let len = self.to_frame - self.from_frame;
        let fade =
            ((f64::from(self.fade_ms) * f64::from(rate) / 1000.0).round() as u64).min(len / 2);
        let idx = t - self.from_frame;
        let w = if fade == 0 {
            1.0
        } else if idx < fade {
            0.5 * (1.0 - (std::f64::consts::PI * (idx as f64 + 0.5) / fade as f64).cos())
        } else if idx >= len - fade {
            let k = len - 1 - idx;
            0.5 * (1.0 - (std::f64::consts::PI * (k as f64 + 0.5) / fade as f64).cos())
        } else {
            1.0
        };
        (1.0 + (target - 1.0) * w) as f32
    }
}

/// One non-destructive edit operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum StudioEditOp {
    /// Cut `[from, to)` across all tracks.
    Cut {
        /// Inclusive start frame.
        from: u64,
        /// Exclusive end frame.
        to: u64,
        /// Reason tag (for example `"you"`, `"retake"`, `"silence-agent"`).
        #[serde(default)]
        why: String,
    },
    /// Restore a cut by id.
    Restore {
        /// Cut id.
        id: String,
    },
    /// Restore `[from, to)` across any cuts covering it.
    RestoreRange {
        /// Inclusive start frame.
        from: u64,
        /// Exclusive end frame.
        to: u64,
    },
    /// Insert a named part boundary at `at` frames.
    Split {
        /// Frame position.
        at: u64,
        /// Part name.
        name: String,
    },
    /// Remove a part boundary at `at` frames.
    RemovePart {
        /// Frame position.
        at: u64,
    },
    /// Rename an existing part boundary at `at` frames.
    RenamePart {
        /// Frame position.
        at: u64,
        /// New part name.
        name: String,
    },
    /// Silence one track in `[from, to)` without changing overall duration.
    Silence {
        /// Track name.
        track: String,
        /// Inclusive start frame.
        from: u64,
        /// Exclusive end frame.
        to: u64,
        /// Fill kind.
        fill: StudioSilenceFill,
    },
    /// Remove a silence entry by id.
    RemoveSilence {
        /// Silence entry id.
        id: String,
    },
    /// Shift one track against the others by `samples` (0 clears the shift).
    Shift {
        /// Track name.
        track: String,
        /// Sample offset (positive shifts later).
        samples: i64,
    },
}

/// One step in a take's undo/redo edit history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioEditStep {
    /// Monotonic step id.
    pub id: u64,
    /// Who made this edit step.
    pub by: StudioCaller,
    /// Human-readable label shown in the history panel.
    pub label: String,
    /// Timestamp (`YYYY-MM-DDTHH:MM:SS`).
    pub time: String,
    /// Number of atomic changes inside this step.
    #[serde(default)]
    pub change_count: usize,
    /// Clean-up or editing tool identifier (`"tighten-pauses"`, `"reduce-breaths"`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// True when this assistant step was later reverted via `StudioEditRevertAgentSince`.
    #[serde(default)]
    pub reverted: bool,
}

/// Result of applying, undoing, redoing, or reverting an edit step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioEditApplied {
    /// New edit-list version after the operation.
    pub version: u64,
    /// Step id applied, undone, redone, or created by revert.
    pub step: u64,
    /// Who authored the resulting step.
    pub by: StudioCaller,
    /// Human-readable label.
    pub label: String,
    /// Effective output length in frames after the operation.
    pub edited_frames: u64,
}

// -----------------------------------------------------------------------------------------------
// Mixer / Channel Strip (driven by nv-dsp metadata)
// -----------------------------------------------------------------------------------------------

/// Processing stage in the voice channel strip or mix bus (matches `nv_dsp::StageId`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixerStage {
    Trim,
    HighPass,
    PopGuard,
    NoiseReduction,
    Gate,
    Compressor,
    DeEsser,
    VoiceEq,
    Body,
    Shine,
    MixLimiter,
}

/// Physical unit of a mixer parameter (matches `nv_dsp::Unit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixerUnit {
    Db,
    Dbfs,
    Hz,
    Ms,
    Percent,
    Ratio,
    Q,
    DbPerOctave,
    Switch,
}

/// Slider response curve of a mixer parameter (matches `nv_dsp::Scale`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixerScale {
    Linear,
    Log,
}

/// A/B comparison slot on a channel strip (matches `nv_dsp::Slot`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixerSlot {
    #[default]
    A,
    B,
}

/// Metadata and current value for one mixer parameter, derived from `nv_dsp::ParamInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerParam {
    /// Stable `"<stage>.<key>"` identifier (for example `"voice-eq.presence"`).
    pub id: String,
    /// Processing stage.
    pub stage: MixerStage,
    /// Parameter key within the stage.
    pub key: String,
    /// Human-readable label.
    pub label: String,
    /// Display unit.
    pub unit: MixerUnit,
    /// Minimum allowed value.
    pub min: f32,
    /// Maximum allowed value.
    pub max: f32,
    /// UI step increment.
    pub step: f32,
    /// Default value.
    pub default: f32,
    /// Linear or logarithmic scaling.
    pub scale: MixerScale,
    /// True when values snap to `min + k * step` (switches and slope).
    pub stepped: bool,
    /// True when shown in Simple view.
    pub simple: bool,
    /// Current value on this channel or mix bus.
    pub value: f32,
    /// True when writable right now.
    pub writable: bool,
    /// Maximum delta permitted per MCP call, when bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_step_per_call: Option<f32>,
}

/// A compact parameter id + value pair (used in preset summaries and EQ suggestions).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerParamValue {
    /// Stable `"<stage>.<key>"` identifier.
    pub id: String,
    /// Parameter value.
    pub value: f32,
}

/// State of one input channel strip in the studio mixer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerChannelState {
    /// Channel / source id.
    pub channel: String,
    /// Display name.
    pub label: String,
    /// Active A/B comparison slot.
    pub slot: MixerSlot,
    /// Active voice preset id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// True if parameters were modified since applying `preset`.
    #[serde(default)]
    pub preset_edited: bool,
    /// Channel fader gain in dB.
    #[serde(default)]
    pub fader_db: f32,
    /// Stereo pan in `[-1.0, 1.0]`.
    #[serde(default)]
    pub pan: f32,
    /// Channel mute state.
    #[serde(default)]
    pub mute: bool,
    /// Channel solo state.
    #[serde(default)]
    pub solo: bool,
    /// False when software strip processing is disallowed (for example PodMic USB per D17.6).
    #[serde(default = "default_true")]
    pub software_processing_allowed: bool,
    /// Total processing latency of active stages on this channel, in ms (`Chain::latency_ms`).
    #[serde(default)]
    pub latency_ms: f32,
    /// True when the device sends the same voice on all its channels (a wireless receiver in
    /// Merged mode): this strip then shapes all of them, and the mix holds the voice once.
    #[serde(default)]
    pub one_voice: bool,
    /// True when Compare (audition unprocessed latency-aligned input) is active.
    #[serde(default)]
    pub compare: bool,
    /// Active "Listen to what is removed" monitoring stage, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_stage: Option<MixerStage>,
    /// Strip parameters with metadata and current values.
    #[serde(default)]
    pub params: Vec<MixerParam>,
}

/// Complete state of the studio mixer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixerState {
    /// Per-source channel strips.
    pub channels: Vec<MixerChannelState>,
    /// Mix-bus parameters (`mix-limiter.*`).
    pub mix_params: Vec<MixerParam>,
    /// Master mix fader in dB.
    pub mix_fader_db: f32,
    /// Whether assistants may change mixer parameters while recording (D17.29: false by default).
    pub allow_agent_during_recording: bool,
    /// Whether a mixer undo step is available.
    pub can_undo: bool,
    /// Whether a mixer redo step is available.
    pub can_redo: bool,
    /// Measured DSP chain CPU usage percentage (`0.0..=100.0`), when engine is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f32>,
}

/// Loudness target of a voice preset (matches `nv_dsp::LoudnessTarget`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StudioLoudnessTarget {
    /// Follow the export preset's target; mix limiter stays at -1 dBFS.
    FollowExport,
    /// EBU R128 / ITU-R BS.1770 LUFS target.
    Lufs {
        /// Stereo integrated loudness target in LUFS.
        integrated_lufs: f32,
        /// Optional mono integrated loudness target in LUFS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mono_lufs: Option<f32>,
        /// Allowed deviation in LU.
        tolerance_lu: f32,
        /// True-peak ceiling in dBTP.
        true_peak_max_db: f32,
    },
    /// RMS + peak + noise floor target (audiobooks / ACX).
    Rms {
        /// Target RMS in dB.
        rms_db: f32,
        /// Minimum RMS in dB.
        rms_min_db: f32,
        /// Maximum RMS in dB.
        rms_max_db: f32,
        /// Maximum peak in dBFS.
        peak_max_db: f32,
        /// Maximum noise floor in dBFS.
        noise_floor_max_db: f32,
    },
}

/// Summary of a built-in or user-saved voice preset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoicePresetSummary {
    /// Stable preset id (`a-z`, `0-9`, `-`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Short description ("In the style of ...").
    #[serde(default)]
    pub style: String,
    /// True for built-in presets; false for user presets on disk.
    pub builtin: bool,
    /// Loudness target.
    pub target: StudioLoudnessTarget,
    /// Parameter values set by this preset.
    #[serde(default)]
    pub params: Vec<MixerParamValue>,
}

/// Dynamic gain reduction readings per stage in dB (`<= 0.0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixerGainReduction {
    pub pop_guard_db: f32,
    pub gate_db: f32,
    pub compressor_db: f32,
    pub de_esser_db: f32,
    pub mix_limiter_db: f32,
}

/// Snapshot of channel meters and loudness statistics for the mixer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerChannelMeters {
    /// Channel / source id (or `"mix"`).
    pub channel: String,
    /// Peak level in dBFS.
    pub peak_db: f32,
    /// RMS level in dBFS.
    pub rms_db: f32,
    /// Momentary loudness in LUFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_m: Option<f32>,
    /// Short-term loudness in LUFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_s: Option<f32>,
    /// Integrated loudness in LUFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_i: Option<f32>,
    /// Estimated noise floor in dBFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noise_floor_db: Option<f32>,
    /// Voice activity percentage in `[0.0, 100.0]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_activity_pct: Option<f32>,
    /// Dynamic stage gain reduction.
    #[serde(default)]
    pub reduction: MixerGainReduction,
}

// -----------------------------------------------------------------------------------------------
// Export Presets & Jobs
// -----------------------------------------------------------------------------------------------

/// What scope an export produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportWhat {
    /// Single mixed output file across the whole take.
    #[default]
    Mix,
    /// One output file per raw track.
    Tracks,
    /// One output file per part boundary (D17.16). A take without parts of its own uses the
    /// headings of its script.
    Parts,
    /// One output file per script line, with the chosen take of each.
    Lines,
}

/// How filename collisions on disk are handled during export (matches `nv_export::ConflictPolicy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportConflictPolicy {
    /// Never overwrite existing files: append `" (2)"`, `" (3)"`, ...
    #[default]
    KeepBoth,
    /// Replace an existing file on disk (in-app / CLI only; refused for MCP / assistant).
    Replace,
}

/// Which track(s) from a take to include in an export (matches `nv_export::TrackSelection`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportTrackSelection {
    /// Export the take's `"Mix"` track if present; otherwise sum all tracks in the take.
    #[default]
    Mix,
    /// Sum the named tracks (when empty, sums all non-`"Mix"` tracks).
    Sum(Vec<String>),
    /// Export a single named track (for example `"TX1"` or `"Mix"`).
    Track(String),
    /// Export one file per track (when empty, exports every track in the take).
    PerTrack(Vec<String>),
}

/// Frame range `[from_frame, to_frame)` for exporting a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExportFrameRange {
    /// Inclusive start frame (in edited coordinates when `edited` is true).
    pub from_frame: u64,
    /// Exclusive end frame (in edited coordinates when `edited` is true).
    pub to_frame: u64,
}

/// Output format specification when overriding or describing an export format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "kebab-case")]
pub enum ExportFormatSpec {
    Wav { bits: u8 },
    Bwf { bits: u8 },
    Aiff { bits: u8 },
    Caf { bits: u8 },
    Flac { bits: u8 },
    Alac,
    Mp3 { kbps: u16 },
    Opus { kbps: u16 },
    Vorbis { kbps: u16 },
    Aac { kbps: u16 },
}

/// Summary of an export preset from `nv-export`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportPresetSummary {
    /// Stable preset id (for example `"youtube-voice"`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Format label (`"WAV"`, `"MP3 (CBR)"`, etc.).
    pub format: String,
    /// File extension without dot.
    pub extension: String,
    /// True for lossy codecs.
    pub lossy: bool,
    /// True when external `ffmpeg` is required (AAC).
    pub needs_ffmpeg: bool,
    /// True when usable on this system right now.
    pub available: bool,
    /// True when meant to run per track instead of on the mix.
    pub per_track: bool,
    /// Stereo loudness target in LUFS, if normalizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lufs_stereo: Option<f64>,
    /// Mono loudness target in LUFS, if normalizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lufs_mono: Option<f64>,
    /// True-peak ceiling in dBTP, if normalizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceiling_dbtp: Option<f64>,
    /// Displayable `(label, value)` settings summary.
    #[serde(default)]
    pub settings_summary: Vec<(String, String)>,
}

/// Stage of an export job (matches `nv_export::Stage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportStage {
    Preparing,
    Normalising,
    Encoding,
    Finishing,
}

/// Lifecycle state of an export job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportJobState {
    Queued,
    Running,
    Done,
    Cancelled,
    Failed,
}

/// Loudness normalisation report for one exported file.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportLoudnessReport {
    pub measured_lufs: f64,
    pub measured_true_peak_dbtp: f64,
    pub target_lufs: f64,
    pub ceiling_dbtp: f64,
    pub change_db: f64,
    pub limited: bool,
    pub result_lufs: f64,
    pub result_true_peak_dbtp: f64,
    pub meets_target: bool,
}

/// One output file produced by an export job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportFileOutcome {
    /// Finished file path.
    pub path: PathBuf,
    /// Part name with [`ExportWhat::Parts`], or the line's first words with
    /// [`ExportWhat::Lines`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_name: Option<String>,
    /// File size in bytes.
    pub bytes: u64,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Output channel count.
    pub channels: u16,
    /// Exported frame count.
    pub frames: u64,
    /// Loudness measurement/normalisation report, when normalized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<ExportLoudnessReport>,
}

/// Status and progress of an export job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportJobStatus {
    /// Unique job identifier.
    pub job_id: String,
    /// Take id being exported.
    pub take: String,
    /// Export preset id, if a preset was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Explicit format override, if specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ExportFormatSpec>,
    /// Export scope (`mix`, `tracks`, or `parts`).
    pub what: ExportWhat,
    /// Target output directory.
    pub target_dir: PathBuf,
    /// Whether the non-destructive edit list was applied.
    #[serde(default = "default_true")]
    pub edited: bool,
    /// Current job state.
    pub state: ExportJobState,
    /// Current pipeline stage while running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<ExportStage>,
    /// Progress fraction in `[0.0, 1.0]`.
    #[serde(default)]
    pub fraction: f32,
    /// Output files planned before encoding starts.
    #[serde(default)]
    pub files_planned: Vec<PathBuf>,
    /// Output files produced once done.
    #[serde(default)]
    pub files: Vec<ExportFileOutcome>,
    /// Path to the generated YouTube-ready chapter timestamps `.txt` file, if requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter_timestamps_file: Option<PathBuf>,
    /// Plain English error message when `state` is [`ExportJobState::Failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// -----------------------------------------------------------------------------------------------
// Script, Teleprompter & Line Takes
// -----------------------------------------------------------------------------------------------

/// Teleprompter scroll/advance mode (D17.19).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrompterMode {
    /// Advances on Space, pedal, or `StudioNextLine`.
    #[default]
    Manual,
    /// Advances at a fixed words-per-minute rate.
    FixedSpeed,
    /// Waits during silence and advances while speaking.
    FollowVoice,
}

/// A section heading in a loaded script (maps to exportable parts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioScriptSection {
    pub index: usize,
    pub level: u8,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_line: Option<usize>,
}

/// One inline or attached segment inside a [`StudioScriptLine`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StudioScriptSegment {
    /// Normal spoken text.
    Text { text: String },
    /// Breath pause marker (`//`).
    BreathPause,
    /// Timed pause marker (`[pause 2s]`, `[pause 500ms]`).
    TimedPause { secs: f32 },
    /// Emphasised spoken text (`*word*`, `**word**`).
    Emphasis { text: String },
    /// Stage/cue direction or standalone `>` note (`[note: ...]`, `> ...`).
    Direction { text: String },
}

/// One spoken line in a loaded script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioScriptLine {
    /// Stable line identifier (`L-...`).
    pub id: String,
    /// 0-based line index.
    pub index: usize,
    /// Enclosing section index, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_index: Option<usize>,
    /// Enclosing section title, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Optional speaker cue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// Spoken text.
    pub text: String,
    /// Spoken word count.
    pub word_count: usize,
    /// Inline stage/cue notes attached to this line.
    #[serde(default)]
    pub notes: Vec<String>,
    /// True if followed by a manual `[pause]` marker.
    #[serde(default)]
    pub has_manual_pause: bool,
    /// Parsed inline segments, breath/timed pauses, emphasis, and directions for this line.
    #[serde(default)]
    pub segments: Vec<StudioScriptSegment>,
}

/// A parsed teleprompter script.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StudioScript {
    /// Script title (first heading or file name), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Source file path, if loaded from disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Sections in document order.
    pub sections: Vec<StudioScriptSection>,
    /// Spoken lines in reading order.
    pub lines: Vec<StudioScriptLine>,
    /// Total spoken word count.
    pub total_words: usize,
    /// Estimated spoken duration in seconds at current speed.
    pub estimated_secs: f64,
}

/// Live speech-follow alignment state while in [`PrompterMode::FollowVoice`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FollowState {
    /// Voice-only advance (no active speech aligner, or paused/waiting).
    #[default]
    VoiceOnly,
    /// Speech recognition is keeping up and aligning words to the script.
    Following,
    /// Speech recognition is falling behind real time (or timing out).
    Lagging,
}

/// Current teleprompter state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrompterState {
    /// Whether a script is currently loaded.
    pub loaded: bool,
    /// Active advance mode.
    pub mode: PrompterMode,
    /// Configured words per minute.
    pub wpm: u16,
    /// Measured speaking rate in words per minute, when learned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learned_wpm: Option<u16>,
    /// 0-based active line index.
    pub line_index: usize,
    /// Stable id of the active line, if loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_id: Option<String>,
    /// 0-based active word index within the current line.
    pub word_index: usize,
    /// 1-based take counter for the current line.
    pub current_take_no: u32,
    /// True when paused at a manual `[pause]` marker waiting for Space/Next.
    #[serde(default)]
    pub waiting_for_manual_pause: bool,
    /// True when voice activity is currently detected on the active capture input.
    #[serde(default)]
    pub voice_active: bool,
    /// Live speech-follow alignment state (`voice-only`, `following`, or `lagging`).
    #[serde(default)]
    pub follow_state: FollowState,
    /// True when the active or selected Follow speech model runs on CPU.
    #[serde(default)]
    pub follow_on_cpu: bool,
    /// Whether the prompter view is currently visible in the app.
    pub visible: bool,
    /// True when the prompter is in "Record missing lines" mode (skipping lines with takes).
    #[serde(default)]
    pub missing_only: bool,
    /// The chapter being read again ("Retake chapter", 1-based), while that recording runs. The
    /// prompter holds only that chapter's lines, and the recording stops after its last line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retake_chapter: Option<u32>,
}

/// One reading of a chapter: the first, or one read again later with "Retake chapter".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioChapterReading {
    /// 1-based reading number (1 is the first reading).
    pub number: u32,
    /// Raw start frame.
    pub from_frame: u64,
    /// Raw end frame (exclusive).
    pub to_frame: u64,
    /// Raw length in seconds.
    pub duration_secs: f64,
    /// True when this is the reading that is heard (the others are cut as `chapter-retake`).
    pub in_use: bool,
}

/// A chapter of a take in play order, with its readings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioChapter {
    /// 1-based chapter number in play order.
    pub number: u32,
    /// Chapter name (`"Chapter N"` when the part has none).
    pub name: String,
    /// Start in edited time (frames).
    pub from_frame: u64,
    /// End in edited time (frames, exclusive).
    pub to_frame: u64,
    /// Edited length in seconds.
    pub duration_secs: f64,
    /// The readings, first reading first.
    pub readings: Vec<StudioChapterReading>,
    /// 1-based script line numbers of the chapter (empty without a script).
    #[serde(default)]
    pub lines: Vec<usize>,
}

/// `Cut::why` of a chapter reading that another reading of the same chapter was chosen over.
pub const CHAPTER_RETAKE_WHY: &str = "chapter-retake";

/// One recorded attempt of a script line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineTake {
    /// 1-based take number for this line.
    pub take_no: u32,
    /// Start frame in raw recording time.
    pub from_frame: u64,
    /// End frame in raw recording time.
    pub to_frame: u64,
    /// Duration in seconds.
    pub duration_secs: f64,
    /// True for the currently selected take (others are cut as `retake`).
    pub chosen: bool,
}

/// The takes of script lines that another take was chosen over and that no cut covers yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnusedTakes {
    /// How many takes.
    pub takes: usize,
    /// What to cut, in raw frames: sorted, joined where they touch, without the chosen takes and
    /// what is cut already.
    pub ranges: Vec<(u64, u64)>,
}

impl UnusedTakes {
    /// Finds them in a take's lines, with its cuts in raw frames in any order.
    pub fn find(lines: &[LineTakesGroup], cuts: &[(u64, u64)]) -> Self {
        let read = |t: &&LineTake| t.from_frame < t.to_frame;
        let mut keep: Vec<(u64, u64)> = cuts.iter().copied().filter(|c| c.0 < c.1).collect();
        let chosen = lines.iter().flat_map(|g| &g.takes).filter(|t| t.chosen);
        keep.extend(chosen.filter(read).map(|t| (t.from_frame, t.to_frame)));
        keep.sort_unstable();
        let mut out = Self::default();
        for group in lines {
            if !group.takes.iter().any(|t| t.chosen) {
                continue;
            }
            for t in group.takes.iter().filter(|t| !t.chosen).filter(read) {
                let before = out.ranges.len();
                let mut at = t.from_frame;
                for &(a, b) in &keep {
                    if a >= t.to_frame {
                        break;
                    }
                    if a > at {
                        out.ranges.push((at, a));
                    }
                    at = at.max(b);
                }
                if at < t.to_frame {
                    out.ranges.push((at, t.to_frame));
                }
                out.takes += usize::from(out.ranges.len() > before);
            }
        }
        out.ranges.sort_unstable();
        out.ranges.dedup_by(|next, last| {
            let touch = next.0 <= last.1;
            if touch {
                last.1 = last.1.max(next.1);
            }
            touch
        });
        out
    }

    /// The same for a whole take.
    pub fn of(take: &StudioTakeDetail) -> Self {
        let cuts: Vec<(u64, u64)> = take.edits.cuts.iter().map(|c| (c.from, c.to)).collect();
        Self::find(&take.line_takes, &cuts)
    }

    /// The cuts, for one undoable step.
    pub fn ops(&self) -> Vec<StudioEditOp> {
        let cut = |&(from, to): &(u64, u64)| StudioEditOp::Cut {
            from,
            to,
            why: "retake".into(),
        };
        self.ranges.iter().map(cut).collect()
    }

    /// The name of that step.
    pub fn label(&self) -> String {
        match self.takes {
            1 => "Cut 1 unused take".into(),
            n => format!("Cut {n} unused takes"),
        }
    }
}

/// A line's chosen take shorter than this (0.4 s at 48 kHz) was passed on the way to another line,
/// not read, and is no file in an export of [`ExportWhat::Lines`].
pub const MIN_LINE_FRAMES: u64 = 19_200;

/// The first words of a script line, short enough for a file name.
pub fn line_title(text: &str) -> String {
    const MAX_CHARS: usize = 40;
    let mut out = String::new();
    for word in text.split_whitespace() {
        let len = out.chars().count() + 1 + word.chars().count();
        if !out.is_empty() && len > MAX_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().take(MAX_CHARS));
    }
    out.trim_end_matches([',', ';', ':', '.', '-', ' '])
        .to_owned()
}

/// All recorded attempts for one script line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineTakesGroup {
    /// Stable line identifier.
    pub line_id: String,
    /// 0-based line index.
    pub line_index: usize,
    /// Spoken line text.
    pub text: String,
    /// Attempts in chronological order.
    #[serde(default)]
    pub takes: Vec<LineTake>,
}

// -----------------------------------------------------------------------------------------------
// Offline Analysis / Clean Up
// -----------------------------------------------------------------------------------------------

/// Offline analysis or clean-up operation on a recorded take.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum StudioAnalysisKind {
    /// Find silent spans.
    Silences {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_s: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        threshold_db: Option<f32>,
    },
    /// Shorten pauses longer than `longer_than_s` down to `to_s`.
    TightenPauses {
        longer_than_s: f32,
        to_s: f32,
        #[serde(default)]
        keep_breaths: bool,
        #[serde(default)]
        preview: bool,
    },
    /// Detect breath sounds.
    Breaths {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
    },
    /// Attenuate detected breaths by `db` (-3 to -20 dB).
    ReduceBreaths {
        db: f32,
        #[serde(default)]
        preview: bool,
        #[serde(default)]
        skip_ids: Vec<String>,
    },
    /// Detect plosive pops.
    Pops {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
    },
    /// Fix detected plosive pops.
    FixPops {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ids: Option<Vec<String>>,
        #[serde(default)]
        preview: bool,
    },
    /// Detect mouth clicks (reported as findings/markers only per D17.29).
    Clicks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
    },
    /// Capture or apply room tone fill.
    RoomTone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_from: Option<u64>,
        on: bool,
        #[serde(default)]
        capture_only: bool,
    },
    /// Measure loudness statistics over a take or range.
    Loudness {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<u64>,
        #[serde(default = "default_true")]
        edited: bool,
    },
    /// Evaluate loudness against a named platform target (`youtube-voice`, `podcast`, `acx`, etc.).
    CheckTarget {
        target: String,
        #[serde(default = "default_true")]
        edited: bool,
    },
    /// Suggest Voice EQ and trim adjustments to match another take.
    MatchVoice { reference_take: String },
    /// "Clean gaps between lines" (D17.47): between teleprompter lines (and before the first and
    /// after the last), the breath and key or mouse click become a pause of `pause_ms` (250 to
    /// 1500) filled with room tone. Findings: one per gap (`g1`, `g2`, ...: the stretch that
    /// becomes room tone), one per line change left as is (`u1`, ...), and a summary
    /// ([`LINE_GAPS_SUMMARY_ID`]). Without `preview` it applies the gaps not in `skip_ids` as
    /// one undo step (cuts with `why = "line-gap"` and room tone silences).
    CleanLineGaps {
        #[serde(default = "default_line_gap_pause_ms")]
        pause_ms: u32,
        #[serde(default)]
        preview: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skip_ids: Vec<String>,
    },
}

/// The pause "Clean gaps between lines" leaves when none is given, in ms.
pub const DEFAULT_LINE_GAP_PAUSE_MS: u32 = 500;
/// The shortest and longest pause "Clean gaps between lines" takes, in ms.
pub const LINE_GAP_PAUSE_MS: (u32, u32) = (250, 1500);
/// The id of the summary finding of [`StudioAnalysisKind::CleanLineGaps`] ("4 gaps, 3.2 s
/// removed"). Its frames are 0.
pub const LINE_GAPS_SUMMARY_ID: &str = "gaps-total";

fn default_line_gap_pause_ms() -> u32 {
    DEFAULT_LINE_GAP_PAUSE_MS
}

/// One detected region or event from offline analysis.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioFinding {
    pub id: String,
    pub from_frame: u64,
    pub to_frame: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength_db: Option<f32>,
    #[serde(default)]
    pub detail: String,
}

/// One pass/fail check item inside [`StudioTargetCheck`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioTargetCheckItem {
    pub name: String,
    pub passed: bool,
    pub measured: String,
    pub target: String,
}

/// Result of evaluating a take against a platform loudness target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioTargetCheck {
    pub target: String,
    pub passed: bool,
    #[serde(default)]
    pub items: Vec<StudioTargetCheckItem>,
}

/// Measured loudness statistics for a take or segment.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioLoudnessStats {
    pub lufs_i: f64,
    pub lufs_s_max: f64,
    pub lufs_m_max: f64,
    pub lra: f64,
    pub true_peak_dbtp: f64,
    pub rms_db: f64,
    pub noise_floor_db: f64,
}

/// Response payload for `StudioAnalyse`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioAnalysisResult {
    pub take: String,
    #[serde(default)]
    pub findings: Vec<StudioFinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<StudioLoudnessStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_check: Option<StudioTargetCheck>,
    #[serde(default)]
    pub suggested_params: Vec<MixerParamValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<StudioEditApplied>,
}

/// Lifecycle state of a background analysis or clean-up job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StudioAnalysisJobState {
    /// Still working.
    Running,
    /// Finished; `result` holds what it found (and `applied`, for a clean-up that changed the
    /// edit list).
    Done,
    /// Stopped with an error; `error` says why.
    Failed,
    /// Cancelled before it finished.
    Cancelled,
}

/// Where a background analysis or clean-up job is ([`crate::Request::StudioAnalyseStatus`]).
/// The service keeps the last finished jobs for a while, so a client that missed
/// [`crate::Event::StudioAnalysisDone`] can still read the outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioAnalysisJobStatus {
    pub job_id: String,
    pub take: String,
    pub state: StudioAnalysisJobState,
    /// Progress in `[0.0, 1.0]`.
    pub fraction: f32,
    /// The result once the job is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<StudioAnalysisResult>,
    /// Plain-English error once the job failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// -----------------------------------------------------------------------------------------------
// Live Monitoring & Edited Playback Status (IPC v4, D17)
// -----------------------------------------------------------------------------------------------

/// How live monitoring audio is sourced (matches `nv_audio::MonitorMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorMode {
    /// Raw capture audio routed directly to the monitor output.
    #[default]
    Direct,
    /// Routed through the active low-latency voice DSP chain.
    ProcessedLowLatency,
}

/// Detected Bluetooth audio profile for a PipeWire sink (matches `nv_audio::BluetoothProfile`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BluetoothProfile {
    /// High-quality unidirectional playback (A2DP) — high wireless latency (~100–300 ms).
    A2dp,
    /// Bidirectional headset / hands-free profile (HFP/HSP) — latency and echo/quality risk.
    Hfp,
    /// Bluetooth sink whose profile could not be determined from properties.
    Unknown,
}

/// Inspected metadata and safety classification for a PipeWire output sink
/// (matches `nv_audio::OutputInfo`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// PipeWire sink `node.name`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink_name: Option<String>,
    /// Human-readable sink description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Detected output kind (`headphones`, `speaker`, or `unknown`).
    pub kind: crate::OutputKind,
    /// Active output port or route name, when reported by PipeWire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_name: Option<String>,
    /// True when the sink routes over Bluetooth (`bluez5` / `device.bus = bluetooth`).
    pub is_bluetooth: bool,
    /// Detected Bluetooth profile when `is_bluetooth` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_profile: Option<BluetoothProfile>,
    /// True when PipeWire marks this sink as the current default audio sink.
    #[serde(default)]
    pub is_default: bool,
    /// Estimated baseline output latency in milliseconds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    /// Clear plain-English warnings for Bluetooth latency/echo or open speaker feedback risk.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Live monitoring state, output warnings, or feedback-guard trip for one device
/// (matches `nv_audio::proto::Report::MonitorStatus`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorStatus {
    /// Device or source id.
    pub device: String,
    /// Whether monitoring is currently active.
    pub enabled: bool,
    /// Active routing mode.
    pub mode: MonitorMode,
    /// Configured monitor level in dB.
    pub level_db: f32,
    /// Whether the user confirmed wearing headphones.
    pub headphones_confirmed: bool,
    /// True when the feedback guard tripped and muted monitoring.
    pub feedback_tripped: bool,
    /// Estimated total monitoring latency in milliseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f32>,
    /// Inspected output sink classification and properties.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputInfo>,
    /// Plain-English warnings (Bluetooth latency/echo, open speakers, or feedback trip).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Plain-English reason monitoring was blocked from starting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Requested buffer quantum in frames (`256` default, or `128` for "Lower delay").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_quantum: Option<u32>,
    /// Actual buffer quantum in frames observed from the audio backend, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_quantum: Option<u32>,
    /// True when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realtime_priority: Option<bool>,
    /// True when "Lower delay" (`128` frames) is available (requires real-time priority).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_delay_available: Option<bool>,
}

/// Edited-time audition or pre-roll playback state (matches `nv_audio::proto::PlaybackStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlaybackStatus {
    /// Audio is actively playing to the monitor output.
    Playing,
    /// Playback is paused at the current edited frame.
    Paused,
    /// Playback is stopped and the playback worker/stream is closed.
    Stopped,
}

/// Edited-time audition or pre-roll playback state transition
/// (matches `nv_audio::proto::Report::PlaybackState`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackState {
    /// Current playback state.
    pub state: PlaybackStatus,
    /// Take directory being played, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Current position in edited frames (or pre-roll frame).
    pub frame: u64,
    /// Total frames in the active playback window.
    pub total_frames: u64,
    /// Sample rate in Hz.
    pub rate: u32,
    /// Start frame of the active playback range, when bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_from: Option<u64>,
    /// Exclusive end frame of the active playback range, when bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_to: Option<u64>,
    /// True when playing in raw recording time (ignoring cuts, e.g. auditioning retakes).
    #[serde(default)]
    pub raw: bool,
    /// Plain-English error or reason playback was blocked/stopped, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Plain-English output warnings (e.g. Bluetooth latency/echo).
    #[serde(default)]
    pub warnings: Vec<String>,
}

// -----------------------------------------------------------------------------------------------
// Loopback Latency Measurement (L3, IPC v4)
// -----------------------------------------------------------------------------------------------

/// Lifecycle state of an acoustic loopback latency measurement (L3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoopbackState {
    /// Measurement chirp is currently playing/capturing on an on-demand worker.
    Measuring,
    /// Measurement succeeded and produced [`LoopbackResult`].
    Completed,
    /// Measurement was cancelled by the user before completion.
    Cancelled,
    /// Measurement failed or was blocked (for example speakers without confirmation).
    Failed,
}

/// Measured round-trip acoustic loopback latency and signal quality metrics (L3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopbackResult {
    /// Measured round-trip delay in samples (sub-sample accurate via parabolic interpolation).
    pub latency_samples: f64,
    /// Measured round-trip delay in milliseconds (`latency_samples * 1000.0 / sample_rate`).
    pub latency_ms: f64,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Estimated input signal-to-noise ratio in dB.
    pub snr_db: f64,
    /// Matched-filter correlation peak-to-noise-floor ratio in dB.
    pub peak_snr_db: f64,
    /// Normalized cross-correlation peak magnitude in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Actual graph buffer quantum observed during the measurement, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_quantum: Option<u32>,
    /// Plain-English output warnings (for example Bluetooth latency or higher graph quantum).
    #[serde(default)]
    pub warnings: Vec<String>,
}
