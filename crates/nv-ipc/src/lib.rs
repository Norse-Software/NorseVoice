//! The protocol between `norse-voiced` and its clients (D3).
//!
//! One JSON object per line over a Unix socket in `$XDG_RUNTIME_DIR/norse-voice/daemon.sock`. The
//! socket is created with mode 0600 in a 0700 folder, so only the same user can talk to it. No
//! network, ever.
//!
//! Limits that keep one bad peer from hurting the other side: the service reads request lines of
//! at most [`MAX_REQUEST_LINE`] bytes (a longer one closes the connection), a client reads answer
//! lines of at most [`MAX_RESPONSE_LINE`] bytes, and [`Client::call`] waits at most
//! [`CALL_TIMEOUT`] for an answer. An event stream ([`Events`]) waits without a timeout (it is idle
//! while nothing changes) and can be closed from another thread with an [`EventsStop`].

use nv_core::{Capability, ParamKind, Value, Verification};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

mod soundboard;
mod studio;
pub use soundboard::*;
pub use studio::*;
mod jobs;
pub use jobs::*;
mod voice_fx;
pub use voice_fx::*;
mod voice_fx_apply;
pub use voice_fx_apply::{VOICE_FX_VERSION, VoiceFxApplied, VoiceFxApply};

/// The protocol version. A client and the service with different versions refuse each other.
///
/// Version 2 added `delete-profile`, `set-default-profile`, `save-profile`'s `create_only`,
/// [`DeviceSummary::reason`] and [`ProfileSummary::default`]. Version 3 (D17) added the audio
/// engine: `audio-status`, `audio-retry` and `meters`, [`Response::AudioStatus`],
/// [`Event::AudioChanged`] and [`Event::Meter`]. Version 4 added the Recording Studio protocol:
/// transport, pending confirmations, edit list, channel-strip mixer, voice presets, export jobs,
/// teleprompter script & line takes, offline analysis, live monitoring / playback events
/// ([`Event::MonitorStatus`], [`Event::PlaybackState`], and [`AudioStatus`] monitoring/playback
/// fields), acoustic loopback measurement (`StudioMeasureLoopback` / `Event::LoopbackResult`),
/// and the soundboard protocol (`Soundboard*`, `Event::SoundboardChanged`,
/// `Event::SoundboardState`). Voice effects (D17.56: `voice-fx-*`, [`Response::VoiceFx`],
/// [`Event::VoiceFxChanged`]) came later. Everything is additive.
pub const VERSION: u32 = 4;

/// How many [`Event::Meter`] lines a meter stream carries per second at most.
pub const MAX_METER_RATE: u32 = 30;

/// The lowest level a meter reports, in dBFS. Silence (and anything quieter) is reported as this,
/// because JSON has no minus infinity.
pub const METER_FLOOR_DB: f32 = -120.0;

/// The longest request line the service reads. A request is a few hundred bytes; a longer line
/// closes the connection, so a bad client cannot make the service allocate without bound.
pub const MAX_REQUEST_LINE: usize = 64 * 1024;

/// The longest answer or event line a client reads (a profile list can be long, but not this).
pub const MAX_RESPONSE_LINE: usize = 4 * 1024 * 1024;

/// How long [`Client::call`] waits for an answer before it gives up.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Prefix for addressing any PipeWire audio source by its `node.name` (D17.30).
pub const PW_SOURCE_PREFIX: &str = "pw:";

/// Returns the PipeWire `node.name` when `source` is a `pw:<node.name>` source id.
pub fn pipewire_source_name(source: &str) -> Option<&str> {
    source
        .strip_prefix(PW_SOURCE_PREFIX)
        .filter(|n| !n.is_empty())
}

/// Formats a PipeWire `node.name` as a source id (`pw:<node.name>`).
pub fn pipewire_source_id(name: &str) -> String {
    format!("{PW_SOURCE_PREFIX}{name}")
}

/// Default live monitoring output level in dB.
fn default_monitor_level_db() -> f32 {
    -20.0
}

/// The socket folder: `$XDG_RUNTIME_DIR/norse-voice`.
pub fn socket_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("norse-voice"))
}

/// The socket path.
pub fn socket_path() -> Option<PathBuf> {
    socket_dir().map(|d| d.join("daemon.sock"))
}

/// A request from a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// Protocol handshake.
    Hello {
        /// The client's protocol version.
        version: u32,
        /// Which client (`"gui"`, `"tray"`, `"cli"`, `"mcp"`).
        client: String,
    },
    /// Connected devices.
    Devices,
    /// Everything about one device: its parameters and their values.
    State {
        /// Device id from [`DeviceSummary::id`].
        device: String,
    },
    /// Change one setting.
    Set {
        /// Device id.
        device: String,
        /// Parameter id.
        param: String,
        /// New value.
        value: Value,
    },
    /// Saved profiles.
    Profiles,
    /// Apply a saved profile to a device.
    ApplyProfile {
        /// Device id.
        device: String,
        /// Profile name.
        name: String,
    },
    /// Turn this connection into an event stream: after [`Response::Subscribed`] the service sends
    /// one [`Event`] per line whenever something changes, and nothing while nothing changes (no
    /// polling, D3 and the zero-idle-cost rule). Use a second connection for requests.
    Subscribe,
    /// Save the device's current settings as a profile (a file on this computer, never anything
    /// stored on the device).
    SaveProfile {
        /// Device id.
        device: String,
        /// Profile name.
        name: String,
        /// Refuse when a profile with this name exists (names compared without case and
        /// surrounding spaces). The check and the write happen together in the service, so two
        /// clients cannot race past it. The MCP server always sets it (D6).
        #[serde(default)]
        create_only: bool,
    },
    /// Delete a saved profile (its file on this computer). Devices that had it as their profile
    /// lose the marker, and a default-profile entry that names it is removed.
    DeleteProfile {
        /// Profile name.
        name: String,
    },
    /// Set or clear the profile applied when a device of `model` appears (`[default-profile]` in
    /// the service's `config.toml`).
    SetDefaultProfile {
        /// Device model key (`"podmic-usb"`), as in [`DeviceSummary::model`].
        model: String,
        /// Profile name, or `None` for no default.
        name: Option<String>,
    },
    /// Read the USB devices again and try once more to bind every one that is only listed (after
    /// the person set up access, for example). Answered with [`Response::Devices`]. Sends nothing
    /// to any device.
    Rescan,
    /// The person's answer when a device that forgets its settings (D17.50) came back with other
    /// settings than last time ([`KeptState::Conflict`]): put Norse Voice's settings back, or keep
    /// what is on the device and make that Norse Voice's. Answered with
    /// [`Response::SettingsResolved`]. Refused for the assistant (MCP): only the person chooses.
    ResolveSettings {
        /// Device id.
        device: String,
        /// Which settings win.
        choice: KeptChoice,
    },
    /// The audio engine's state (D17): whether it runs, PipeWire's version and rate, the node of
    /// each metered device. Answered with [`Response::AudioStatus`]. Never starts the engine.
    AudioStatus,
    /// Switch the audio engine on again after its breaker switched it off (it crashed too often):
    /// the person clicked "Try again". Answered with [`Response::AudioStatus`]; starts nothing by
    /// itself.
    AudioRetry,
    /// The "Norse Voice Mix" source (D17.54): the switch, whether the node is there, which
    /// devices are in it. Answered with [`Response::VoiceMix`]. Starts nothing.
    VoiceMixStatus,
    /// Turn "Make the mix available to other programs" on or off (D17.54). The service remembers
    /// it across restarts. While on, the service keeps the audio engine running (even with no
    /// window open), every connected microphone is open, and the engine publishes the PipeWire
    /// source `norse_voice.mix` ("Norse Voice Mix") for OBS, Discord or Audacity to choose. The
    /// system's default microphone is never changed. Answered with [`Response::VoiceMix`].
    VoiceMixSet {
        /// The switch.
        on: bool,
    },
    /// Voice effects (D17.56) on every mixer channel, or only `channel`. Answered with
    /// [`Response::VoiceFx`]. Starts nothing.
    VoiceFxStatus {
        /// One mixer channel id; `None` for all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
    },
    /// The voice effects to choose from: the ready-made ones, then the ones the person saved
    /// (`$XDG_CONFIG_HOME/norse-voice/voice-effects/<id>.toml`), with the parameter metadata.
    /// Answered with [`Response::VoiceFxEffects`].
    VoiceFxList,
    /// Changes the voice effect of one channel, or of every channel when `channel` is `None`.
    /// Fields left out stay as they are; the order is `effect`, `amount`, `params`, then `on`.
    /// One undoable mixer step (`studio-mixer-undo`). Switching off is always allowed; the
    /// assistant cannot switch on or change an effect while a recording runs (D17.29), nor
    /// while "Norse Voice Mix" is on unless the person allowed it (D17.56). Answered with
    /// [`Response::VoiceFx`].
    VoiceFxSet {
        /// Mixer channel id; `None` for every channel.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        /// A ready-made id (`"robot"`), a saved effect's id, `"custom"` (keep the current
        /// values as the person's own) or `"off"` (the same as `on: false`; the choice is
        /// kept).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect: Option<String>,
        /// The Simple view's slider, 0 to 100 (50 is the effect's own setting).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<f32>,
        /// Values by parameter id or key (`"voice-fx.pitch"` or `"pitch"`), clamped. Any makes
        /// the effect `"custom"`, starting from the values it has now.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        params: std::collections::BTreeMap<String, f32>,
        /// Switch the effect on or off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        /// Who made the change.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Saves a voice effect of the person's own as `voice-effects/<id>.toml` (`schema = 1`):
    /// the values in `params`, or those of `channel`'s effect now. An id already saved is
    /// replaced only with `overwrite` (never for the assistant: the person confirms that in
    /// the app). Answered with [`Response::VoiceFxEffects`].
    VoiceFxSave {
        /// Lower-case letters, digits and `-`, 1 to 64 characters; not a ready-made id.
        id: String,
        /// What the menu shows, 1 to 64 characters.
        name: String,
        /// Take the values from this channel's effect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel: Option<String>,
        /// Values by parameter id or key; with `channel` they change its values.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        params: std::collections::BTreeMap<String, f32>,
        /// Replace an effect saved with the same id.
        #[serde(default)]
        overwrite: bool,
        /// Who saved it.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Deletes a voice effect the person saved. Refused for the assistant (MCP). Answered with
    /// [`Response::VoiceFxEffects`].
    VoiceFxDelete {
        /// The saved effect's id.
        id: String,
    },
    /// The voice effect settings in Settings. Refused for the assistant (MCP). Answered with
    /// [`Response::VoiceFx`].
    VoiceFxSettings {
        /// "If a voice effect fails": mute the channel or play the normal voice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_fault: Option<VoiceFxOnFault>,
        /// "Allow the assistant to change voice effects live".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allow_assistant_live: Option<bool>,
    },
    /// Lets voice effects be switched on again after the `audio.voice-fx` breaker switched
    /// them off (they failed too often): the person clicked "Try again". Refused for the
    /// assistant (MCP). Answered with [`Response::VoiceFx`].
    VoiceFxRetry,
    /// List available PipeWire audio sources (`name`, `serial`, `description`, `channels`) via a
    /// short-lived engine query (D17.30). Answered with [`Response::AudioSources`]. Starts the
    /// engine only for the duration of the query and shuts it down immediately.
    AudioSources,
    /// Turn this connection into a meter stream for one source: after [`Response::Subscribed`]
    /// the service sends [`Event::Meter`] lines (at most [`MAX_METER_RATE`] a second) and
    /// [`Event::AudioChanged`] when the engine's state changes. The stream holds a lease on the
    /// audio engine: the service starts the engine for the first lease and stops it when the last
    /// connection holding one closes. A refused request is answered with [`Response::Error`] and
    /// the connection stays a normal one. The service ends the stream (closes the connection)
    /// when the source's audio goes away or the engine is switched off; the last
    /// [`Event::AudioChanged`] says why.
    Meters {
        /// Source id: either a device id from [`DeviceSummary::id`] or `"pw:<node.name>"` for any
        /// PipeWire source.
        device: String,
        /// The meter points wanted ([`MeterPoint::id`], for example `"in.1"`); empty for all.
        #[serde(default)]
        points: Vec<String>,
    },

    // ----- Recording Studio (IPC v4, D17) -----
    /// Query the studio recorder's current status, position, LUFS, transmitters, and pending
    /// confirmations. Answered with [`Response::StudioStatus`].
    StudioStatus,
    /// Start a new recording take directly (requires in-app caller or a valid `confirm_token`).
    /// Answered with [`Response::StudioTransport`].
    StudioStart {
        /// Optional take name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Sources to record (`device` id or `"pw:<node.name>"`). Empty uses selected sources.
        #[serde(default)]
        sources: Vec<String>,
        /// Optional count-in duration in seconds (0 to 10).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
        /// Who asked for the action.
        #[serde(default)]
        by: StudioCaller,
        /// In-app confirmation token when confirming a pending agent/CLI request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Request permission to start recording (D17.10, D17.29). Creates a pending confirmation in
    /// the app and tray without starting audio capture. Answered with [`Response::StudioPending`].
    StudioRequestStart {
        /// Optional take name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Sources to record.
        #[serde(default)]
        sources: Vec<String>,
        /// Optional count-in duration in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
    },
    /// Pause the active recording (allowed for both the person and the assistant).
    /// Answered with [`Response::StudioTransport`].
    StudioPause {
        /// Who paused.
        #[serde(default)]
        by: StudioCaller,
        /// Optional pause reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Resume a paused recording directly (requires in-app caller or a valid `confirm_token`).
    /// Answered with [`Response::StudioTransport`].
    StudioResume {
        /// How to resume (`here` or `pick-up`).
        #[serde(default)]
        mode: ResumeMode,
        /// Raw frame to pick up from when `mode` is `pick-up`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick_up_from: Option<u64>,
        /// Pre-roll duration in seconds (0 to 10).
        #[serde(default)]
        preroll_secs: f32,
        /// Who resumed.
        #[serde(default)]
        by: StudioCaller,
        /// In-app confirmation token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Request permission to resume a paused recording (D17.29). Creates a pending confirmation
    /// without resuming capture. Answered with [`Response::StudioPending`].
    StudioRequestResume {
        /// How to resume (`here` or `pick-up`).
        #[serde(default)]
        mode: ResumeMode,
        /// Raw frame to pick up from when `mode` is `pick-up`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pick_up_from: Option<u64>,
        /// Pre-roll duration in seconds (0 to 10).
        #[serde(default)]
        preroll_secs: f32,
    },
    /// Stop the current recording or pause cleanly (allowed for both person and assistant).
    /// Answered with [`Response::StudioTransport`].
    StudioStop {
        /// Who stopped.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Reopen a stopped take to continue recording ("Continue this take", D17.29).
    /// Answered with [`Response::StudioTransport`].
    StudioContinueTake {
        /// Take id to reopen.
        take: String,
        /// Allow continuing a take that was already edited after stopping.
        #[serde(default)]
        allow_edited: bool,
        /// Who asked to continue.
        #[serde(default)]
        by: StudioCaller,
        /// In-app confirmation token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Read one chapter of a stopped take again ("Retake chapter"): the take is continued, the
    /// teleprompter holds the chapter's lines from its first, and the recording stops after the
    /// last of them. The new reading plays in the chapter's place and is chosen; the old one is
    /// cut (undoable). Answered with [`Response::StudioTransport`].
    StudioRetakeChapter {
        /// Take id.
        take: String,
        /// 1-based chapter number in play order.
        chapter: u32,
        /// Optional count-in in seconds (a `handle` cut, like a new take's).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
        /// Who asked.
        #[serde(default)]
        by: StudioCaller,
        /// In-app confirmation token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Ask the person to confirm a chapter retake in the app. Answered with
    /// [`Response::StudioPending`].
    StudioRequestRetakeChapter {
        /// Take id.
        take: String,
        /// 1-based chapter number in play order.
        chapter: u32,
        /// Optional count-in in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count_in_secs: Option<f32>,
    },
    /// The chapters of a take in play order, with their readings. Answered with
    /// [`Response::StudioChapters`].
    StudioListChapters {
        /// Take id.
        take: String,
    },
    /// Choose which reading of a chapter is heard (one undo step): the others are cut as
    /// `chapter-retake`, and in the chosen one the latest take of each line is used. Answered
    /// with [`Response::StudioEditApplied`].
    StudioChooseChapterReading {
        /// Take id.
        take: String,
        /// 1-based chapter number in play order.
        chapter: u32,
        /// 1-based reading number.
        reading: u32,
        /// Who chose.
        #[serde(default)]
        by: StudioCaller,
        /// Optional edit-list version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },
    /// Request permission to reopen a stopped take. Answered with [`Response::StudioPending`].
    StudioRequestContinueTake {
        /// Take id to reopen.
        take: String,
        /// Allow continuing an edited take.
        #[serde(default)]
        allow_edited: bool,
    },
    /// Add a marker at the current recording position (while recording or paused).
    /// Answered with [`Response::StudioMarkerAdded`].
    StudioRecordMarker {
        /// Optional marker label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Marker kind (`user` or `mistake`).
        #[serde(default = "default_user_marker")]
        kind: StudioMarkerKind,
        /// Who placed the marker.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Update auto-pause configuration. Answered with [`Response::StudioStatus`].
    StudioSetAutoPause {
        /// New configuration.
        config: AutoPauseConfig,
    },
    /// List takes in the recordings directory. Answered with [`Response::StudioTakes`].
    StudioListTakes,
    /// Inspect full details of one take. Answered with [`Response::StudioTake`].
    StudioGetTake {
        /// Take id.
        take: String,
    },
    /// Recover an unfinished take whose journal still reports `recording`.
    /// Answered with [`Response::StudioTake`].
    StudioRecoverTake {
        /// Take id.
        take: String,
    },
    /// Give a stopped take a new display name. Non-destructive: only the name in `take.toml`
    /// changes; the folder (the take id), the files and the edits stay as they are.
    /// Answered with [`Response::StudioTake`].
    StudioRenameTake {
        /// Take id.
        take: String,
        /// New display name (1 to 120 characters, no control characters).
        name: String,
    },
    /// The soundboard pads played while a take was recorded (`[[soundboard_hit]]` in
    /// `take.toml`). Read-only. Answered with [`Response::StudioSoundboardHits`].
    StudioListSoundboardHits {
        /// Take id.
        take: String,
    },
    /// Take soundboard hits out of a stopped take's mix after the recording, or put them back
    /// (non-destructive, D17.28). `Mix.wav` and `Soundboard.wav` are never changed: the service
    /// makes a new version of the mix (and of the Soundboard track) without the removed hits,
    /// which playback and the Edited and Enhanced exports use. `remove` and `restore` hold hit
    /// numbers: the place in [`Response::StudioSoundboardHits`], counted from 0. `undo` goes
    /// back to the version before the last change instead (then `remove` and `restore` must be
    /// empty). Runs in the background; answered with [`Response::StudioSoundboardHitsJob`],
    /// followed by [`Event::StudioSoundboardHitsProgress`] and
    /// [`Event::StudioSoundboardHitsDone`]. With `wait`, the answer comes when the job has ended.
    /// Refused while that take is being recorded, and for the assistant while any recording runs.
    StudioSoundboardHitsEdit {
        /// Take id.
        take: String,
        /// Hits to take out of the mix.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remove: Vec<u32>,
        /// Hits to put back into the mix.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        restore: Vec<u32>,
        /// Go back to the version before the last change.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        undo: bool,
        /// Answer only when the job has ended (for the CLI and MCP).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wait: bool,
        /// Who asked.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Move a stopped take folder to the freedesktop Trash (in-app / CLI only; refused for MCP).
    /// Answered with [`Response::StudioTakeRemoved`] or [`Response::StudioTrashUnavailable`].
    StudioTrashTake {
        /// Take id.
        take: String,
        /// Permanently delete ONLY when Trash is unavailable on the filesystem and the user
        /// explicitly chose permanent deletion (`true`). Defaults to `false`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        permanent: bool,
    },
    /// Restore a previously trashed take back from the freedesktop Trash (in-app / CLI only; refused for MCP).
    /// Answered with [`Response::StudioTake`].
    StudioRestoreTake {
        /// Take id.
        take: String,
        /// Optional specific trash entry name returned by [`Response::StudioTakeRemoved`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trash_entry: Option<String>,
    },
    /// Read downsampled waveform bins from a take's peak pyramid.
    /// Answered with [`Response::StudioWaveform`].
    StudioGetWaveform {
        /// Take id.
        take: String,
        /// Track name.
        track: String,
        /// Inclusive start frame.
        from_frame: u64,
        /// Exclusive end frame.
        to_frame: u64,
        /// Requested point count (capped by the service, e.g. 2000).
        points: u32,
    },
    /// Add a marker to an existing take at a given frame.
    /// Answered with [`Response::StudioMarkerAdded`].
    StudioAddTakeMarker {
        /// Take id.
        take: String,
        /// Raw frame position.
        at_frame: u64,
        /// Optional label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Marker kind.
        #[serde(default = "default_user_marker")]
        kind: StudioMarkerKind,
        /// Who placed the marker.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Add multiple markers to a stopped take as a single undoable edit step.
    /// Blocked during recording/pause. Answered with [`Response::StudioEditApplied`].
    StudioAddTakeMarkers {
        /// Take id.
        take: String,
        /// Markers to add.
        markers: Vec<StudioNewMarker>,
        /// Optional undo step label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Who added the markers.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Remove a marker from an existing take. Answered with [`Response::StudioTake`].
    StudioRemoveTakeMarker {
        /// Take id.
        take: String,
        /// Marker id.
        id: String,
        /// Who removed the marker.
        #[serde(default)]
        by: StudioCaller,
    },

    // ----- Pending Confirmations -----
    /// List active pending confirmation requests. Answered with [`Response::StudioPendingList`].
    StudioPendingList,
    /// Confirm and execute a pending request from the app/UI.
    /// Answered with [`Response::StudioPendingResolved`].
    StudioConfirmPending {
        /// Pending confirmation id.
        id: String,
        /// Optional in-app confirmation token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirm_token: Option<String>,
    },
    /// Reject a pending request from the app/UI.
    /// Answered with [`Response::StudioPendingResolved`].
    StudioRejectPending {
        /// Pending confirmation id.
        id: String,
        /// Optional reason shown to the requester.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    // ----- Non-destructive Edit List (klippliste) -----
    /// Apply one or more edit operations (`ops`, including batch) as a single undo step.
    /// Fails if `expect_version` is set and no longer matches.
    /// Answered with [`Response::StudioEditApplied`].
    StudioEditApply {
        /// Take id.
        take: String,
        /// Ordered edit operations applied atomically as one step.
        ops: Vec<StudioEditOp>,
        /// Author of the step (`you` or `assistant`).
        #[serde(default)]
        by: StudioCaller,
        /// Human-readable step label.
        label: String,
        /// Optional optimistic concurrency version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },
    /// Undo the latest applied edit step. When `by` is `Some(Agent)`, only undoes if the top
    /// step was authored by the assistant. Answered with [`Response::StudioEditApplied`].
    StudioEditUndo {
        /// Take id.
        take: String,
        /// Optional caller constraint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<StudioCaller>,
        /// Optional version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },
    /// Redo the next undone edit step. Answered with [`Response::StudioEditApplied`].
    StudioEditRedo {
        /// Take id.
        take: String,
        /// Optional version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },
    /// Read the full edit history and current edit state of a take.
    /// Answered with [`Response::StudioEditHistory`].
    StudioEditHistory {
        /// Take id.
        take: String,
    },
    /// Revert all assistant-authored edit steps from `since_step` onwards as one undoable step.
    /// Answered with [`Response::StudioEditApplied`].
    StudioEditRevertAgentSince {
        /// Take id.
        take: String,
        /// Inclusive starting step id.
        since_step: u64,
        /// Optional version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },

    // ----- Mixer & Voice Presets -----
    /// Read all mixer channel strips, parameters (with `nv-dsp` metadata), and mix limiter state.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerGet,
    /// Read live channel meters, loudness, noise floor, voice activity, and gain reduction.
    /// Answered with [`Response::StudioMixerMeters`].
    StudioMixerMeters {
        /// Optional averaging window in seconds (1 to 30).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u32>,
    },
    /// Set one mixer parameter by `"<stage>.<key>"` id.
    /// Answered with [`Response::StudioMixerParamSet`].
    StudioMixerSet {
        /// Channel id (or `"mix"` for mix limiter).
        channel: String,
        /// Parameter id (`"<stage>.<key>"`).
        param: String,
        /// Target value.
        value: f32,
        /// Who made the change.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Set multiple mixer parameters on one channel atomically as a single undo step.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerSetMany {
        /// Channel id (or `"mix"` for mix limiter).
        channel: String,
        /// Parameter id + value pairs to apply together.
        params: Vec<MixerParamValue>,
        /// Optional undo step label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Who made the change.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Enable or disable a channel-strip stage. Answered with [`Response::StudioMixerParamSet`].
    StudioMixerSetStage {
        /// Channel id.
        channel: String,
        /// Stage to toggle.
        stage: MixerStage,
        /// Desired enabled state.
        enabled: bool,
        /// Who made the change.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Update channel fader, pan, mute, or solo controls.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerSetControl {
        /// Channel id (or `"mix"` for master fader).
        channel: String,
        /// Optional fader level in dB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fader_db: Option<f32>,
        /// Optional stereo pan in `[-1.0, 1.0]`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pan: Option<f32>,
        /// Optional mute flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mute: Option<bool>,
        /// Optional solo flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        solo: Option<bool>,
        /// Who made the change.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Switch a channel strip between A and B slots.
    /// Answered with [`Response::StudioMixerAbChanged`].
    StudioMixerSelectAb {
        /// Channel id.
        channel: String,
        /// Target A/B slot.
        slot: MixerSlot,
        /// Who switched slots.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Copy all strip settings from `from` slot (`a` or `b`) into the other slot as one undo step.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerCopyAb {
        /// Channel id.
        channel: String,
        /// Source A/B slot to copy from.
        from: MixerSlot,
        /// Who copied the slot.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Toggle Compare (audition unprocessed latency-aligned audio) on a channel strip.
    /// Audition-only (never alters recorded audio); refused for MCP.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerCompare {
        /// Channel id.
        channel: String,
        /// True to audition unprocessed audio; false for processed.
        on: bool,
    },
    /// Select or clear "Listen to what is removed" for a stage on a channel strip.
    /// Audition-only (never alters recorded audio); refused for MCP.
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerListen {
        /// Channel id.
        channel: String,
        /// Stage to listen to (`pop-guard`, `noise-reduction`, or `de-esser`), or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<MixerStage>,
    },
    /// Undo the last mixer change (when `by` is `Some(Agent)`, only if top step is assistant's).
    /// Answered with [`Response::StudioMixerState`].
    StudioMixerUndo {
        /// Optional caller filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<StudioCaller>,
    },
    /// Redo the last undone mixer change. Answered with [`Response::StudioMixerState`].
    StudioMixerRedo,
    /// Toggle whether an assistant may adjust the mixer while recording (in-app only, D17.29).
    /// Answered with [`Response::StudioMixerState`].
    StudioSetAgentMixerInRecording {
        /// True to allow assistant mixer edits during active recording.
        allow: bool,
    },
    /// List built-in and user voice presets. Answered with [`Response::StudioVoicePresets`].
    StudioVoicePresets,
    /// Apply a built-in or user voice preset to a channel strip.
    /// Answered with [`Response::StudioMixerState`].
    StudioApplyVoicePreset {
        /// Channel id.
        channel: String,
        /// Preset id or name.
        preset: String,
        /// Who applied the preset.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Save a channel strip's current settings (or explicit `values`) as a voice preset on disk.
    /// Answered with [`Response::StudioVoicePresetSaved`].
    StudioSaveVoicePreset {
        /// Channel id (optional when `values` is provided).
        channel: String,
        /// Display name for the preset.
        name: String,
        /// Refuse overwriting an existing preset when true (always true for MCP).
        #[serde(default)]
        create_only: bool,
        /// Who saved the preset.
        #[serde(default)]
        by: StudioCaller,
        /// Optional explicit parameter values (saves without requiring a live channel strip).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        values: Option<Vec<MixerParamValue>>,
    },
    /// Rename a user voice preset. Answered with [`Response::StudioVoicePresetSaved`].
    StudioRenameVoicePreset {
        /// Existing preset id.
        id: String,
        /// New display name.
        name: String,
    },
    /// Delete a user voice preset (in-app only). Answered with [`Response::StudioVoicePresetDeleted`].
    StudioDeleteVoicePreset {
        /// Preset id.
        id: String,
    },
    /// Restore a recently deleted user voice preset from the soft-delete buffer (in-app only;
    /// refused for MCP). Answered with [`Response::StudioVoicePresets`].
    StudioRestoreVoicePreset {
        /// Preset id (or name) to restore.
        id: String,
    },

    // ----- Export Presets & Jobs -----
    /// List available export presets. Answered with [`Response::StudioExportPresets`].
    StudioExportPresets,
    /// Start a background export job for a take (whole mix, per track, or per part).
    /// Answered with [`Response::StudioExportJob`].
    StudioExportStart {
        /// Take id.
        take: String,
        /// Export preset id, when using a preset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<String>,
        /// Optional explicit format override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<ExportFormatSpec>,
        /// Output scope (`mix`, `tracks`, or `parts`).
        #[serde(default)]
        what: ExportWhat,
        /// Target folder (defaults to `Export/` in the take folder; MCP limited to known folders).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dir: Option<PathBuf>,
        /// Apply the non-destructive edit list (default `true`).
        #[serde(default = "default_true")]
        edited: bool,
        /// Who started the export.
        #[serde(default)]
        by: StudioCaller,
        /// Optional base file name (without extension).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_name: Option<String>,
        /// Optional filename collision policy (`keep-both` or `replace`; `replace` is refused for MCP/agent).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conflict: Option<ExportConflictPolicy>,
        /// Optional track selection (`mix`, `sum`, `track`, or `per-track`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tracks: Option<ExportTrackSelection>,
        /// Optional frame range `[from_frame, to_frame)` to export.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<ExportFrameRange>,
        /// Split the export into separate files at recorded pause seams.
        #[serde(default)]
        split_at_pauses: bool,
        /// Optional loudness target overriding the preset's loudness target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loudness_override: Option<StudioLoudnessTarget>,
        /// Write a YouTube-ready `<name> - chapters.txt` timestamps file alongside exported audio.
        #[serde(default)]
        chapter_timestamps: bool,
        /// Export the Enhanced version: the edited take with the Enhance version of each track
        /// that has one (decision 7). Needs `edited` and a take that has been enhanced. `false`
        /// (the default) exports Edited (edits, no Enhance) or Original (raw) as `edited` says.
        #[serde(default)]
        enhanced: bool,
    },
    /// Query status/progress of an export job. Answered with [`Response::StudioExportJob`].
    StudioExportStatus {
        /// Job id.
        job_id: String,
    },
    /// Cancel a running export job. Answered with [`Response::StudioExportJob`].
    StudioExportCancel {
        /// Job id.
        job_id: String,
    },
    /// List export directories previously chosen by the person (for MCP path checks, D17.29).
    /// Answered with [`Response::StudioExportDirs`].
    StudioExportKnownDirs,
    /// Record a user-selected export directory as permitted for future exports (in-app only).
    /// Answered with [`Response::StudioExportDirs`].
    StudioExportAllowDir {
        /// Directory chosen in the file browser.
        dir: PathBuf,
    },

    // ----- Script, Teleprompter & Line Takes -----
    /// Load a script into the teleprompter from raw text or a file path.
    /// Answered with [`Response::StudioScript`].
    StudioLoadScript {
        /// Inline script text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// File path (`.txt` or `.md`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
        /// Treat each non-empty row as a line without sentence splitting.
        #[serde(default)]
        one_line_per_row: bool,
        /// Who loaded the script.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Read the currently loaded script and prompter state.
    /// Answered with [`Response::StudioScript`].
    StudioGetScript,
    /// Read the current teleprompter position, mode, speed, and take number.
    /// Answered with [`Response::StudioPrompter`].
    StudioPrompterStatus,
    /// Update teleprompter settings or line position (only when not recording/paused).
    /// Answered with [`Response::StudioPrompter`].
    StudioPrompterSet {
        /// Advance mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<PrompterMode>,
        /// Words per minute.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wpm: Option<u16>,
        /// 0-based line index.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
        /// Prompter visibility in the app.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visible: Option<bool>,
        /// Restrict the prompter to lines without usable takes (`true`), or restore all lines (`false`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missing_only: Option<bool>,
        /// Optional take id to inspect for missing lines when enabling `missing_only`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        take: Option<String>,
        /// Who changed the prompter.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Advance to the next line in the teleprompter. Answered with [`Response::StudioPrompter`].
    StudioNextLine {
        /// Who advanced.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Move back to the previous line in the teleprompter. Answered with [`Response::StudioPrompter`].
    StudioPrevLine {
        /// Who moved back.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Mark a retake on the current script line ("Retake line").
    /// Answered with [`Response::StudioPrompter`].
    StudioRetakeLine {
        /// Who triggered the retake.
        #[serde(default)]
        by: StudioCaller,
    },
    /// List recorded takes grouped per script line for a take.
    /// Answered with [`Response::StudioLineTakes`].
    StudioListLineTakes {
        /// Take id.
        take: String,
    },
    /// Choose which recorded attempt is active for a script line (creates one edit undo step).
    /// Answered with [`Response::StudioEditApplied`].
    StudioSelectLineTake {
        /// Take id.
        take: String,
        /// Script line id (`L-...`).
        line: String,
        /// 1-based take number to choose.
        take_no: u32,
        /// Who selected the take.
        #[serde(default)]
        by: StudioCaller,
        /// Optional edit-list version check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },

    // ----- Offline Clean-up & Analysis -----
    /// Run an offline analysis or clean-up tool on a take.
    /// Answered with [`Response::StudioAnalysis`].
    StudioAnalyse {
        /// Take id.
        take: String,
        /// Analysis or clean-up kind and parameters.
        kind: StudioAnalysisKind,
        /// Who ran the analysis.
        #[serde(default)]
        by: StudioCaller,
        /// Optional edit-list version check when applying edits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
    },
    /// Start an offline analysis or clean-up job in the background.
    /// Answered with [`Response::StudioAnalysisJob`], followed by
    /// [`Event::StudioAnalysisProgress`] and [`Event::StudioAnalysisDone`].
    StudioAnalyseStart {
        /// Take id.
        take: String,
        /// Analysis or clean-up kind and parameters.
        kind: StudioAnalysisKind,
        /// Who started the analysis.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Cancel a running background analysis or clean-up job.
    /// Answered with [`Response::StudioAnalysisJob`].
    StudioAnalyseCancel {
        /// Job id returned by [`Request::StudioAnalyseStart`].
        job_id: String,
    },
    /// Where a background analysis or clean-up job is, and its result or error once it has
    /// ended (F14: for clients that do not listen to [`Event::StudioAnalysisDone`], like MCP).
    /// Read-only. Answered with [`Response::StudioAnalysisStatus`].
    StudioAnalyseStatus {
        /// Job id returned by [`Request::StudioAnalyseStart`].
        job_id: String,
    },

    // ----- Live Monitoring & Edited Audition Playback (IPC v4, D17) -----
    /// Start edited-time audition playback for a recorded take.
    /// Answered with [`Response::PlaybackState`].
    StudioPlay {
        /// Take id.
        take: String,
        /// Optional start position in edited frames (`0` when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_frame: Option<u64>,
        /// Optional exclusive end position in edited frames (`None` = end of edited take).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_frame: Option<u64>,
        /// Optional playback speed multiplier (`-4.0..=4.0`, `1.0` when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speed: Option<f32>,
        /// Play in raw recording time (ignoring cuts, e.g. auditioning rejected line retakes).
        #[serde(default)]
        raw: bool,
    },
    /// Scrub edited-time audio at `frame` with varispeed `speed` (40 ms crossfaded slice).
    /// In-app / CLI only; refused for MCP. Answered with [`Response::PlaybackState`].
    StudioScrub {
        /// Take id.
        take: String,
        /// Target position in edited frames.
        frame: u64,
        /// Scrub speed multiplier (`-4.0..=4.0`).
        speed: f32,
    },
    /// Stop active edited-time audition playback.
    /// Answered with [`Response::PlaybackState`].
    StudioPlayStop,
    /// Enable, configure, or disable live monitoring for a source/device.
    /// Answered with [`Response::MonitorStatus`].
    MonitorSet {
        /// Source id (`device` id or `"pw:<node.name>"`).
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
        /// Optional PipeWire sink `node.name` (`None` uses default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
        /// Request lower delay (`128` frames quantum when real-time scheduling is active).
        #[serde(default)]
        lower_delay: bool,
    },
    /// Clear a tripped acoustic feedback guard so monitoring may be re-enabled.
    /// Answered with [`Response::MonitorStatus`].
    MonitorResetFeedback {
        /// Source id.
        device: String,
    },

    // ----- Acoustic Loopback Measurement (IPC v4, L3) -----
    /// Measure round-trip acoustic loopback latency for `device` asynchronously (L3).
    /// Answered with [`Response::StudioLoopback`]; completion emits [`Event::LoopbackResult`].
    StudioMeasureLoopback {
        /// Capture source id (`device` id or `"pw:<node.name>"`).
        device: String,
        /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
        #[serde(default)]
        headphones_confirmed: bool,
        /// Optional PipeWire sink `node.name` (`None` uses default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
    },
    /// Measure round-trip acoustic loopback latency for `device` synchronously (L3).
    /// Answered with [`Response::LoopMeasured`].
    LoopMeasure {
        /// Capture source id (`device` id or `"pw:<node.name>"`).
        device: String,
        /// Optional PipeWire sink `node.name` (`None` uses default output sink).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sink: Option<String>,
        /// User confirmation ("I am wearing headphones") required for speaker/unknown outputs.
        #[serde(default)]
        headphones_confirmed: bool,
        /// Request lower delay (`128` frames quantum when real-time scheduling is active).
        #[serde(default)]
        lower_delay: bool,
    },
    /// Cancel an in-progress loopback latency measurement.
    /// Answered with [`Response::StudioLoopback`].
    StudioCancelLoopback,

    // ----- Soundboard (IPC v4, D17.33, SB4) -----
    /// List soundboard banks (or one bank when `bank_id` is set) and current soundboard status.
    /// Answered with [`Response::SoundboardList`].
    SoundboardList {
        /// Optional bank id filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
    },
    /// Create a new empty soundboard bank.
    /// Answered with [`Response::SoundboardBank`].
    SoundboardCreateBank {
        /// Human-readable display name.
        name: String,
        /// Optional explicit bank id (derived from `name` when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Who created the bank.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Rename an existing soundboard bank (in-app / CLI only).
    /// Answered with [`Response::SoundboardBank`].
    SoundboardRenameBank {
        /// Bank id.
        bank_id: String,
        /// New display name.
        name: String,
    },
    /// Delete a soundboard bank (in-app / CLI only; refused for MCP).
    /// Answered with [`Response::SoundboardBankDeleted`].
    SoundboardDeleteBank {
        /// Bank id.
        bank_id: String,
    },
    /// Create or update a pad's metadata, mode, trim, fades, gain, or routing.
    /// Answered with [`Response::SoundboardPad`].
    SoundboardConfigurePad {
        /// Bank id.
        bank_id: String,
        /// Pad id.
        pad_id: String,
        /// Optional 0-based grid slot (`0..16`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Optional display label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Optional semantic palette tint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tint: Option<SoundboardPadTint>,
        /// Optional trigger mode.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<SoundboardPlayMode>,
        /// Optional trim start offset in ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trim_start_ms: Option<u64>,
        /// Optional trim end offset in ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trim_end_ms: Option<u64>,
        /// Optional fade-in duration in ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_in_ms: Option<u64>,
        /// Optional fade-out duration in ms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_out_ms: Option<u64>,
        /// Optional automatic LUFS normalization toggle.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        normalize: Option<bool>,
        /// Optional manual per-pad gain offset in dB (`-24.0..=+12.0`, MCP ±6 dB/call).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gain_db: Option<f32>,
        /// Optional per-pad virtual source routing flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        send_to_virtual_source: Option<bool>,
        /// Optional per-pad private cue-only flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue_only: Option<bool>,
        /// Optional source audio path when assigning or replacing the clip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio_path: Option<PathBuf>,
        /// When true and `audio_path` is set, link instead of copying into clips storage.
        #[serde(default)]
        link_only: bool,
        /// Who configured the pad.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Create or change a "Voice effect" pad (D17.56, VX8): a pad that switches a voice effect on
    /// and off and makes no sound. A pad that does not exist is made (in `slot`, or the first
    /// free one); one that is a voice effect pad is changed; a pad with a sound is refused
    /// (clear it first). `mode` is `toggle` (the default for a new pad) or `hold`. Refused for the
    /// assistant: the person chooses what a pad does to their voice. Answered with
    /// [`Response::SoundboardPad`].
    SoundboardConfigureVoiceFx {
        /// Bank id.
        bank_id: String,
        /// Pad id.
        pad_id: String,
        /// Optional 0-based grid slot (`0..16`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Optional display label (a new pad is named after the effect).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Optional semantic palette tint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tint: Option<SoundboardPadTint>,
        /// `toggle` or `hold`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<SoundboardPlayMode>,
        /// What the pad does.
        voice_fx: SoundboardVoiceFx,
        /// Who configured the pad.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Import an audio clip into a soundboard pad (copies to XDG data dir unless `link_only`).
    /// Answered with [`Response::SoundboardPad`].
    SoundboardImportClip {
        /// Bank id.
        bank_id: String,
        /// Source audio file path.
        source_path: PathBuf,
        /// Optional pad id (derived from label or filename when omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pad_id: Option<String>,
        /// Optional 0-based grid slot (`0..16`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Optional display label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Link external file instead of copying into `$XDG_DATA_HOME/norse-voice/soundboard/clips/`.
        #[serde(default)]
        link_only: bool,
        /// Whether to apply automatic LUFS normalization (defaults to true).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        normalize: Option<bool>,
        /// Who imported the clip.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Put a sound from the clip library on a pad. The service finds the sound by its SHA-256 in
    /// its own library (so the app never guesses a file path) and puts it, with its license,
    /// author, source and tags, on an empty slot. A pad that is not empty is never overwritten.
    /// One undo step. Answered with [`Response::SoundboardPad`].
    SoundboardPutLibraryClip {
        /// Lowercase SHA-256 of the sound (see the library list).
        sha256: String,
        /// Bank id (default: the selected bank, else the first).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// 0-based grid slot (default: the first empty slot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Who put the sound on the pad.
        #[serde(default)]
        by: StudioCaller,
    },
    /// The recipes of "Generate a sound…" (D17.44) and the limits of their controls. Read-only.
    /// Answered with [`Response::SoundboardRecipes`].
    SoundboardRecipes,
    /// Make a sound from a recipe (code in Norse Voice, no sound files) and store it in the clip
    /// library like an imported sound: measured for -18 LUFS, with its name, the license
    /// `CC0, generated with Norse Voice` and where it came from. Unless `library_only`, it also
    /// goes on an empty pad (a pad that is not empty is never overwritten). One undo step when it
    /// goes on a pad. Answered with [`Response::SoundboardGenerated`].
    SoundboardGenerateSound {
        /// Recipe id (see [`Request::SoundboardRecipes`]).
        recipe: String,
        /// The controls; a field left out takes the recipe's default.
        #[serde(default)]
        params: SoundboardSynthParams,
        /// Bank id (default: the selected bank, else the first).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// 0-based grid slot (default: the first empty slot).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Only add the sound to the library, not to a pad.
        #[serde(default)]
        library_only: bool,
        /// Who made the sound.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Make a sound from a recipe and play it in the headphones only, at the level a pad would
    /// play it, without storing anything. Refused for MCP. Answered with
    /// [`Response::SoundboardPreview`].
    SoundboardPreviewSound {
        /// Recipe id.
        recipe: String,
        /// The controls; a field left out takes the recipe's default.
        #[serde(default)]
        params: SoundboardSynthParams,
    },
    /// Clear/remove a pad from a bank.
    /// Answered with [`Response::SoundboardBank`].
    SoundboardClearPad {
        /// Bank id.
        bank_id: String,
        /// Pad id.
        pad_id: String,
        /// Who cleared the pad.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Trigger playback of a soundboard pad.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardPlay {
        /// Optional bank id (defaults to active or first bank).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// Pad id to trigger.
        pad_id: String,
        /// If true, play only to local headphones (`Monitor`), never to recording or virtual source.
        #[serde(default)]
        cue_only: bool,
        /// Who triggered playback (`you` or `assistant`).
        #[serde(default)]
        by: StudioCaller,
    },
    /// Stop one playing pad with a smooth fade-out (always allowed for both person and assistant).
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardStop {
        /// Pad id to stop.
        pad_id: String,
        /// Optional fade-out duration in milliseconds (defaults to the pad's `fade_out_ms`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_ms: Option<u64>,
        /// Who stopped playback.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Stop all active soundboard pads (always allowed for both person and assistant).
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardStopAll {
        /// Optional fade-out duration in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fade_ms: Option<u64>,
        /// Who stopped playback.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Update soundboard master bus level, mute, ducking, cue-only mode, or virtual source send.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardSetLevel {
        /// Optional master gain in dB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gain_db: Option<f32>,
        /// Optional mute flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mute: Option<bool>,
        /// Optional ducking flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duck: Option<bool>,
        /// Optional global cue-only flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cue_only: Option<bool>,
        /// Optional global send-to-virtual-source (`Norse Voice Mix`) flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        send_to_virtual_source: Option<bool>,
    },
    /// Query current soundboard mixer bus, active pads, lease, and RustGuard status.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardStatus,
    /// Notify the service that the Soundboard tab or popped-out window opened or closed.
    /// Keeps a playback-only engine lease alive (zero capture nodes) while open, and schedules
    /// idle shutdown after 5 s (`SOUNDBOARD_IDLE_SHUTDOWN`) when closed unless recording.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardOpenSurface {
        /// True when visible/open; false when closed/hidden.
        open: bool,
        /// Optional surface identifier (e.g. `"tab"` or `"popout"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        surface: Option<String>,
    },
    /// Acquire or release the soundboard playback-only engine lease explicitly.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardLease {
        /// True to acquire; false to release (triggers 5 s idle shutdown unless recording).
        active: bool,
    },
    /// Toggle `"Allow the assistant to trigger soundboard clips"` (D17.33, false by default).
    /// In-app / CLI only; refused for MCP. Answered with [`Response::SoundboardStatus`].
    SoundboardSetAllowAgent {
        /// True to allow assistant soundboard playback while recording or streaming.
        allow: bool,
    },
    /// Manually reset the `audio.soundboard` RustGuard circuit breaker after failures.
    /// In-app / CLI only; refused for MCP. Answered with [`Response::SoundboardStatus`].
    SoundboardRetry,
    /// Select the active soundboard bank persistently in the service.
    /// Answered with [`Response::SoundboardStatus`].
    SoundboardSelectBank {
        /// Bank identifier to select.
        bank_id: String,
    },
    /// Undo the last soundboard bank, pad, or mixer-level mutation.
    /// When `by` is [`StudioCaller::Agent`], only undoes if the top step belongs to the assistant.
    /// Answered with [`Response::SoundboardList`].
    SoundboardUndo {
        /// Who initiated the undo.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Import every audio file in a folder (recursively, at most `max_files`, default and ceiling
    /// 256) onto free pads. The same sound (SHA-256) is added once and a sound already on a pad is
    /// skipped. Fills the free pads of `bank_id` (default: the selected bank, else the first); with
    /// `new_banks` it makes new banks for the rest. Hidden files and folders and links are skipped.
    /// One undo step. Answered with [`Response::SoundboardImportReport`].
    SoundboardImportFolder {
        /// The folder.
        folder: PathBuf,
        /// Bank to fill first (default: the selected bank, else the first).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// Make new banks when the bank is full (up to 8 banks).
        #[serde(default)]
        new_banks: bool,
        /// Link the files instead of copying them.
        #[serde(default)]
        link_only: bool,
        /// Most files to look at (1..=256, default 256).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_files: Option<u32>,
        /// Info to put on every imported clip (license, author, source, tags).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        info: Option<SoundboardClipInfoPatch>,
        /// Who imported.
        #[serde(default)]
        by: StudioCaller,
    },
    /// The clip library: every clip on the banks plus files in the clips folder no pad uses, with
    /// license, author, source and tags. Read-only. Answered with [`Response::SoundboardLibrary`].
    SoundboardLibraryList {
        /// Only clips matching this text (title, author, license, tags, pad label).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        /// Only clips with this tag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    /// Set license, author, source link or tags of a clip (all pads that use it). One undo step.
    /// Answered with [`Response::SoundboardLibrary`] holding the changed clip.
    SoundboardSetClipInfo {
        /// SHA-256 of the clip (from the library list).
        sha256: String,
        /// What to change.
        info: SoundboardClipInfoPatch,
        /// Who changed it.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Export a bank as a folder (`bank.toml` and `clips/`). The folder must be new or empty.
    /// Answered with [`Response::SoundboardBankExport`].
    SoundboardExportBank {
        /// Bank id.
        bank_id: String,
        /// The folder to write.
        folder: PathBuf,
        /// Who exported.
        #[serde(default)]
        by: StudioCaller,
    },
    /// Import a bank folder made by export as a new bank (at most 8 banks). One undo step.
    /// Answered with [`Response::SoundboardImportReport`].
    SoundboardImportBank {
        /// The bank folder.
        folder: PathBuf,
        /// Who imported.
        #[serde(default)]
        by: StudioCaller,
    },
    /// The credit text for the sounds on a bank (or on all banks). Read-only.
    /// Answered with [`Response::SoundboardCredits`].
    SoundboardCredits {
        /// Bank id; all banks when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
    },
    // ----- Processing: Enhance, transcription and models (jobs.rs, E1, D17.32) -----
    /// Queue an Enhance or transcription job. Answered with [`Response::ProcessingJob`].
    ProcessingStart(ProcessingStartRequest),
    /// Cancel a job. Answered with [`Response::ProcessingJob`].
    ProcessingCancel(ProcessingCancelRequest),
    /// Jobs, worker and downloads. Answered with [`Response::Processing`].
    ProcessingStatus(ProcessingStatusRequest),
    /// The fixed list of models and their state. Answered with [`Response::Models`].
    ModelsList,
    /// Download a model from the list by id. Answered with [`Response::ModelDownload`].
    ModelDownloadStart(ModelIdRequest),
    /// Cancel a model download. Answered with [`Response::ModelDownload`].
    ModelDownloadCancel(ModelIdRequest),
    /// Delete a model's files (the person only). Answered with [`Response::ModelDeleted`].
    ModelDelete(ModelIdRequest),
    /// Import a local model file into the models folder (the person only). Answered with
    /// [`Response::ModelImported`].
    ModelImport(ModelImportRequest),
    /// Check a downloaded model's SHA-256 against the fixed list (the person only). Answered
    /// with [`Response::ModelVerified`].
    ModelVerify(ModelIdRequest),
    /// "Use GPU" and "Try GPU again" (the person only). Answered with [`Response::Processing`].
    ProcessingSetGpu(ProcessingGpuRequest),
}

/// What stands between a detected device and control, when the person (or the app) can act on it.
/// The text in [`DeviceSummary::reason`] says the same for people; this is for buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// This user may not open the device's control node: the udev rule is missing (or the device
    /// has to be plugged in again after it was installed).
    NeedsAccess,
    /// The device runs firmware we have no captures of, so nothing is sent to it, not even a query.
    FirmwareNotVerified,
}

/// What the service did with the settings it keeps for a device that forgets them when it is
/// unplugged (D13 case 2, D17.50), the last time the device connected, the service started or the
/// computer woke up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeptStatus {
    /// Where it stands.
    pub state: KeptState,
    /// For [`KeptState::Conflict`]: the settings that differ. Empty otherwise.
    #[serde(default)]
    pub differences: Vec<KeptDifference>,
    /// What happened, for people (plain English).
    pub message: String,
}

/// See [`KeptStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptState {
    /// Norse Voice had no settings of its own for this device yet, so it wrote nothing and took
    /// the device's.
    Adopted,
    /// The person's settings are on the device (the ones that differed were written).
    Applied,
    /// The device has other settings than the last time it connected (changed in RØDE Central
    /// or on another computer). Nothing was written; the person chooses ([`KeptChoice`]).
    Conflict,
    /// Some settings could not be put back; the message says which and why.
    Failed,
}

/// One setting that differs between Norse Voice and the device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeptDifference {
    /// Parameter id.
    pub param: String,
    /// Label for people.
    pub label: String,
    /// What Norse Voice has for it (the person's setting).
    pub mine: Value,
    /// What the device has now.
    pub on_device: Value,
    /// For a choice setting, its choice names in order (empty otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// The person's choice in a [`KeptState::Conflict`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeptChoice {
    /// "Use my Norse Voice settings": write them to the device.
    UseMine,
    /// "Keep what's on the microphone": write nothing, and keep the device's settings as Norse
    /// Voice's from now on.
    KeepDevice,
}

/// One connected device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceSummary {
    /// Stable id for this run (`"sim-podmic-usb"`, `"usb-3-2"`).
    pub id: String,
    /// Model key.
    pub model: String,
    /// Name shown in the interface.
    pub name: String,
    /// Firmware, when known.
    pub firmware: Option<String>,
    /// True for a simulated device.
    pub simulated: bool,
    /// True when a driver can talk to it; false for a device we only see on the bus.
    pub controllable: bool,
    /// Capabilities the sentinel allows now (the panel is built from these).
    pub allowed: Vec<Capability>,
    /// The profile applied or saved last on this device in this run of the service, if any. All
    /// clients show the same one.
    #[serde(default)]
    pub profile: Option<String>,
    /// True when a setting was changed after [`profile`](Self::profile) was applied or saved.
    #[serde(default)]
    pub edited: bool,
    /// For a device that is detected but not controllable: why, and what the person can do
    /// (plain English). `None` for a controllable device.
    #[serde(default)]
    pub reason: Option<String>,
    /// For a detected device: what blocks control, when it is something the app can offer help
    /// with. `None` otherwise.
    #[serde(default)]
    pub blocker: Option<Blocker>,
    /// For a device that forgets its settings when unplugged (D17.50): what the service did with
    /// the settings it keeps for it. `None` for other devices, or before it has connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<KeptStatus>,
}

/// One parameter and its value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamState {
    /// Parameter id.
    pub id: String,
    /// Capability.
    pub capability: Capability,
    /// Label.
    pub label: String,
    /// Kind and range.
    pub kind: ParamKind,
    /// Choice names.
    pub choices: Vec<String>,
    /// Verification status.
    pub verification: Verification,
    /// Current value, or `None` when it may not be read (unverified on real hardware) or the
    /// device could not give it.
    pub value: Option<Value>,
    /// True when it may be changed now.
    pub writable: bool,
    /// Why the device could not give the value, in plain English, when it answered (for example
    /// "transmitter 1 is not connected (in its case or out of range)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent: Option<String>,
}

/// A profile as listed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    /// Name.
    pub name: String,
    /// Device model key.
    pub device: String,
    /// True when this is the default profile for its model (applied when such a device appears).
    #[serde(default)]
    pub default: bool,
}

/// What kind of output the engine plays to (for listening, later).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    /// Headphones: listening is safe.
    Headphones,
    /// A loudspeaker: listening may feed back.
    Speaker,
    /// Could not tell.
    Unknown,
}

/// One available PipeWire audio source (D17.30), returned by [`Request::AudioSources`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSource {
    /// PipeWire `node.name` (pass `"pw:<name>"` as the source id to [`Request::Meters`]).
    pub name: String,
    /// PipeWire `object.serial`, when the graph gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u64>,
    /// Human-readable description (`node.description`, else `node.nick`, else `name`).
    #[serde(default)]
    pub description: String,
    /// Input channels on this source, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// When this PipeWire source matches a connected Norse Voice device, that device's id (for
    /// example `"usb-3-2"`). `None` for any other microphone or source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// The audio of one source that the engine has open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioNode {
    /// Source id (`"usb-3-2"`, `"sim-podmic-usb"`, or `"pw:<node.name>"`).
    pub device: String,
    /// The PipeWire node it reads from (`node.name`), once found. `None` for the fake backend
    /// and while it is looked up.
    #[serde(default)]
    pub node: Option<String>,
    /// Channels, once the format is known.
    #[serde(default)]
    pub channels: Option<u16>,
    /// Sample rate of the stream, once the format is known.
    #[serde(default)]
    pub rate: Option<u32>,
    /// Why the device's audio could not be opened, or why it stopped, in plain English.
    #[serde(default)]
    pub error: Option<String>,
}

/// The PipeWire node name of the "Norse Voice Mix" source (D17.54).
pub const VOICE_MIX_NODE: &str = "norse_voice.mix";

/// What OBS, Discord and Audacity show for the "Norse Voice Mix" source.
pub const VOICE_MIX_DESCRIPTION: &str = "Norse Voice Mix";

/// The "Norse Voice Mix" source (D17.54).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceMixStatus {
    /// "Make the mix available to other programs" (remembered across restarts; off at first).
    pub on: bool,
    /// The node exists now (the engine published it).
    #[serde(default)]
    pub active: bool,
    /// The node's `node.name` while it exists ([`VOICE_MIX_NODE`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// What programs show for it ([`VOICE_MIX_DESCRIPTION`]).
    #[serde(default)]
    pub description: String,
    /// Device ids whose microphones are in the mix now. Empty: the source gives silence.
    #[serde(default)]
    pub devices: Vec<String>,
    /// Why it is not working, in plain English (the engine is off, PipeWire refused the node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Times a microphone's audio ran dry in the mix since it was switched on (each gives a
    /// moment of silence).
    #[serde(default)]
    pub underruns: u64,
    /// Audio frames thrown away to keep the delay short since it was switched on.
    #[serde(default)]
    pub dropped: u64,
}

/// The audio engine's state (D17).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioStatus {
    /// The engine process runs now (only while a client holds a meter stream).
    pub running: bool,
    /// The engine may be started: its RustGuard feature `audio.engine` is on.
    pub available: bool,
    /// Why it is not available, or what happened last (a crash), in plain English.
    #[serde(default)]
    pub reason: Option<String>,
    /// The engine's backend: `"pipewire"`, or `"fake"` (synthetic signals, for tests and demos).
    #[serde(default)]
    pub backend: Option<String>,
    /// The PipeWire version the engine found (kept after the engine stops).
    #[serde(default)]
    pub pipewire_version: Option<String>,
    /// The audio graph's sample rate, while the engine runs and knows it.
    #[serde(default)]
    pub rate: Option<u32>,
    /// The devices whose audio the engine has open.
    #[serde(default)]
    pub nodes: Vec<AudioNode>,
    /// The output's kind (for listening, later); `None` until it can be read.
    #[serde(default)]
    pub output: Option<OutputKind>,
    /// How often the engine crashed in this run of the service.
    #[serde(default)]
    pub crashes: u32,
    /// Latest live monitoring status per device while the engine runs (IPC v4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<MonitorStatus>,
    /// Latest edited-time audition or pre-roll playback state while the engine runs (IPC v4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<Box<PlaybackState>>,
    /// True when round-trip acoustic loopback latency measurement (L3) is supported.
    #[serde(default)]
    pub loop_measure: bool,
}

/// One meter reading: one channel (later also a mix) over the last frame of at most
/// 1/[`MAX_METER_RATE`] s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeterPoint {
    /// Which point: `"in.1"`, `"in.2"`, ... for the device's input channels (1 is left).
    pub id: String,
    /// Sample peak of the frame in dBFS, never below [`METER_FLOOR_DB`].
    pub peak_db: f32,
    /// True peak (4x oversampled) of the frame in dBTP, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_db: Option<f32>,
    /// RMS over the last 300 ms in dBFS, never below [`METER_FLOOR_DB`].
    pub rms_db: f32,
    /// Momentary loudness (400 ms) in LUFS, when measured (not yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_m: Option<f32>,
    /// Short-term loudness (3 s) in LUFS, when measured (not yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_s: Option<f32>,
    /// A sample reached -0.1 dBFS or more in this frame.
    #[serde(default)]
    pub clip: bool,
}

/// Unfinished parts of Norse Voice that are hidden until the service's `config.toml` switches them
/// on (`[experimental]`, D17.58). The service decides and says so in its [`Response::Hello`]; every
/// client shows only what is on here. Read once, when the service starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experimental {
    /// Voice effects (D17.56): the Live tab, the soundboard's effect pads, "Apply voice effect…",
    /// and their commands and tools.
    #[serde(default)]
    pub voice_fx: bool,
}

impl Experimental {
    /// Nothing is switched on.
    pub fn is_none(&self) -> bool {
        *self == Experimental::default()
    }
}

/// What a voice effect request is answered with while voice effects are switched off (D17.58).
pub const VOICE_FX_OFF: &str = "Voice effects are not part of this version of Norse Voice yet, so \
     nothing was changed.";

/// Why a soundboard pad that switches a voice effect does nothing while they are switched off.
pub const VOICE_FX_PAD_OFF: &str = "This pad switches a voice effect, and voice effects are not \
     part of this version of Norse Voice yet. The pad is kept.";

impl Request {
    /// The request is about voice effects: refused with [`VOICE_FX_OFF`] while they are switched
    /// off ([`Experimental::voice_fx`]). A press of a voice effect pad is a `soundboard-play` and
    /// is answered by the soundboard.
    pub fn is_voice_fx(&self) -> bool {
        match self {
            Request::VoiceFxStatus { .. }
            | Request::VoiceFxList
            | Request::VoiceFxSet { .. }
            | Request::VoiceFxSave { .. }
            | Request::VoiceFxDelete { .. }
            | Request::VoiceFxSettings { .. }
            | Request::VoiceFxRetry
            | Request::SoundboardConfigureVoiceFx { .. } => true,
            Request::ProcessingStart(r) => matches!(r.job, ProcessingJobSpec::VoiceFx(_)),
            _ => false,
        }
    }
}

/// The answer to a request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ok", rename_all = "kebab-case")]
pub enum Response {
    /// Handshake answer.
    Hello {
        /// The service's protocol version.
        version: u32,
        /// What the service has switched on that is hidden otherwise. A service that does not say
        /// (an older one) has none of it.
        #[serde(default, skip_serializing_if = "Experimental::is_none")]
        experimental: Experimental,
    },
    /// Device list.
    Devices {
        /// The devices.
        devices: Vec<DeviceSummary>,
    },
    /// One device's parameters.
    State {
        /// The device.
        device: DeviceSummary,
        /// Its parameters.
        params: Vec<ParamState>,
    },
    /// A setting was changed; this is the value the device reports back.
    Set {
        /// The value read back.
        value: Value,
    },
    /// Profile list.
    Profiles {
        /// The profiles.
        profiles: Vec<ProfileSummary>,
    },
    /// The person chose in a settings conflict ([`Request::ResolveSettings`]).
    SettingsResolved {
        /// The device as it is now, with its [`DeviceSummary::kept`] status.
        device: DeviceSummary,
    },
    /// A profile was applied.
    Applied {
        /// Settings that were set.
        applied: usize,
        /// Settings that were skipped, with the reason (plain English).
        skipped: Vec<(String, String)>,
    },
    /// The connection is now an event stream.
    Subscribed,
    /// A profile was saved.
    Saved {
        /// Profile name.
        name: String,
    },
    /// A profile was deleted.
    Deleted {
        /// Profile name.
        name: String,
    },
    /// The default profile of a model was set or cleared.
    DefaultSet {
        /// Device model key.
        model: String,
        /// The default profile now, or `None`.
        name: Option<String>,
    },
    /// The audio engine's state.
    AudioStatus {
        /// The state.
        status: AudioStatus,
    },
    /// Available PipeWire audio sources.
    AudioSources {
        /// The sources.
        sources: Vec<AudioSource>,
    },
    /// The "Norse Voice Mix" source.
    VoiceMix {
        /// Its state.
        status: VoiceMixStatus,
    },
    /// Voice effects (D17.56).
    VoiceFx {
        /// The state now.
        status: VoiceFxStatus,
        /// The mixer undo step a change made, if it changed anything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<u64>,
    },
    /// The voice effects to choose from.
    VoiceFxEffects {
        /// Ready-made first (menu order), then the saved ones by name.
        effects: Vec<VoiceFxEffectInfo>,
        /// Every parameter, in the order of the Advanced view.
        params: Vec<VoiceFxParamInfo>,
    },

    // ----- Recording Studio responses (IPC v4, D17) -----
    /// Current Recording Studio status snapshot.
    StudioStatus {
        /// Studio status.
        status: StudioStatus,
    },
    /// Result of a transport state transition (`start`, `pause`, `resume`, `stop`, `continue`).
    StudioTransport {
        /// Updated studio status.
        status: StudioStatus,
    },
    /// A confirmation request was queued for in-app approval.
    StudioPending {
        /// Created pending confirmation.
        pending: PendingConfirmation,
    },
    /// All active pending confirmation requests.
    StudioPendingList {
        /// Pending confirmations.
        pending: Vec<PendingConfirmation>,
    },
    /// Outcome of confirming or rejecting a pending confirmation request.
    StudioPendingResolved {
        /// Resolved confirmation item.
        pending: PendingConfirmation,
        /// Updated studio status when confirming started/resumed recording.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<StudioStatus>,
    },
    /// A marker was added.
    StudioMarkerAdded {
        /// Added marker.
        marker: StudioMarker,
    },
    /// List of takes in the recordings directory.
    StudioTakes {
        /// Recorded takes, newest first.
        takes: Vec<StudioTakeSummary>,
    },
    /// Full details of one take.
    StudioTake {
        /// Take details.
        take: StudioTakeDetail,
    },
    /// The soundboard pads played while a take was recorded.
    StudioSoundboardHits {
        /// Take id.
        take: String,
        /// Sample rate of the take in Hz (to turn frames into seconds).
        rate: u32,
        /// The hits in the order they were played.
        hits: Vec<StudioSoundboardHit>,
        /// True when the mix has an earlier version to go back to
        /// (`StudioSoundboardHitsEdit { undo: true }`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        can_undo: bool,
    },
    /// A `StudioSoundboardHitsEdit` job was started, or (with `wait`) has ended.
    StudioSoundboardHitsJob {
        /// Job id.
        job_id: String,
        /// Take id.
        take: String,
        /// True when the job has ended (only with `wait`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        done: bool,
        /// What was done, in plain English, once it has ended: how each hit was taken out and
        /// anything that could not be done exactly.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// A take folder was moved to the trash (or permanently deleted when Trash was unavailable).
    StudioTakeRemoved {
        /// Take id.
        take: String,
        /// Destination path inside the Trash (`<trash>/files/<entry>`), when moved to Trash.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trash_path: Option<PathBuf>,
        /// Entry name inside `<trash>/files` and `<trash>/info/<entry>.trashinfo`, for Undo/Restore.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trash_entry: Option<String>,
        /// True when permanently deleted because Trash was unavailable and `permanent: true` was passed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        permanent: bool,
    },
    /// Trash is unavailable on the take's filesystem/environment; the take was NOT deleted.
    /// The UI may offer an explicit permanent-delete confirmation (`permanent: true`).
    StudioTrashUnavailable {
        /// Take id.
        take: String,
        /// Plain English explanation of why Trash cannot be used.
        reason: String,
    },
    /// Downsampled waveform bins for a track range.
    StudioWaveform {
        /// Take id.
        take: String,
        /// Track name.
        track: String,
        /// Start frame.
        from_frame: u64,
        /// End frame.
        to_frame: u64,
        /// Peak/RMS bins.
        bins: Vec<WaveformBin>,
    },
    /// An edit step was applied, undone, redone, or reverted.
    StudioEditApplied {
        /// Take id.
        take: String,
        /// Step outcome and new version.
        applied: StudioEditApplied,
    },
    /// Full edit history and current state for a take.
    StudioEditHistory {
        /// Take id.
        take: String,
        /// Current edit-list version.
        version: u64,
        /// Applied step cursor.
        cursor: usize,
        /// History steps, oldest first.
        steps: Vec<StudioEditStep>,
        /// Current edit state.
        state: StudioEditState,
    },
    /// Full mixer state with `nv-dsp` parameter metadata.
    StudioMixerState {
        /// Mixer state.
        state: MixerState,
    },
    /// Live mixer channel meters and gain reduction readings.
    StudioMixerMeters {
        /// Per-channel meter snapshots.
        channels: Vec<MixerChannelMeters>,
    },
    /// A mixer parameter or stage toggle was applied.
    StudioMixerParamSet {
        /// Channel id.
        channel: String,
        /// Parameter id (`"<stage>.<key>"`).
        param: String,
        /// Clamped value stored.
        value: f32,
        /// Undo step id if recorded in mixer history.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<u64>,
    },
    /// A channel's A/B slot was switched.
    StudioMixerAbChanged {
        /// Channel id.
        channel: String,
        /// Active slot after switch.
        slot: MixerSlot,
    },
    /// Built-in and user voice presets.
    StudioVoicePresets {
        /// Available voice presets.
        presets: Vec<VoicePresetSummary>,
    },
    /// A user voice preset was saved or renamed.
    StudioVoicePresetSaved {
        /// Saved preset summary.
        preset: VoicePresetSummary,
    },
    /// A user voice preset was deleted.
    StudioVoicePresetDeleted {
        /// Deleted preset id.
        id: String,
    },
    /// Available export presets.
    StudioExportPresets {
        /// Export presets.
        presets: Vec<ExportPresetSummary>,
    },
    /// Export job created, queried, or cancelled.
    StudioExportJob {
        /// Export job status.
        job: ExportJobStatus,
    },
    /// Known user-approved export directories.
    StudioExportDirs {
        /// Export directories.
        dirs: Vec<PathBuf>,
    },
    /// Loaded teleprompter script and prompter state.
    StudioScript {
        /// Script content, or `None` if no script is loaded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script: Option<StudioScript>,
        /// Current prompter state.
        prompter: PrompterState,
    },
    /// Current teleprompter state.
    StudioPrompter {
        /// Prompter state.
        state: PrompterState,
    },
    /// Line-grouped takes for a take.
    StudioLineTakes {
        /// Take id.
        take: String,
        /// Takes grouped by script line.
        lines: Vec<LineTakesGroup>,
    },
    /// The chapters of a take in play order.
    StudioChapters {
        /// Take id.
        take: String,
        /// Chapters with their readings.
        chapters: Vec<StudioChapter>,
    },
    /// Result of an offline analysis or clean-up operation.
    StudioAnalysis {
        /// Analysis result.
        result: StudioAnalysisResult,
    },
    /// Background analysis or clean-up job created or cancelled.
    StudioAnalysisJob {
        /// Unique job identifier.
        job_id: String,
        /// Current progress fraction in `[0.0, 1.0]`.
        fraction: f32,
    },
    /// Status of a background analysis or clean-up job ([`Request::StudioAnalyseStatus`]).
    StudioAnalysisStatus {
        /// The job.
        status: Box<StudioAnalysisJobStatus>,
    },
    /// Acoustic loopback latency measurement status or cancellation outcome (L3).
    StudioLoopback {
        /// Target source id, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// Current or final measurement state.
        state: LoopbackState,
        /// Measured result when completed synchronously.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<LoopbackResult>,
        /// Plain-English error or block reason when failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Synchronous round-trip acoustic loopback latency result (L3).
    LoopMeasured {
        /// Measured round-trip delay in milliseconds.
        latency_ms: f64,
        /// Sample rate in Hz.
        sample_rate: u32,
        /// Actual graph buffer quantum observed during the measurement, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actual_quantum: Option<u32>,
        /// Normalized cross-correlation peak magnitude in `[0.0, 1.0]`.
        confidence: f64,
        /// Matched-filter correlation peak-to-noise-floor ratio in dB.
        peak_snr_db: f64,
        /// Plain-English output warnings.
        #[serde(default)]
        warnings: Vec<String>,
    },
    /// Live monitoring status for one device.
    MonitorStatus {
        /// Monitor status.
        status: MonitorStatus,
    },
    /// Edited-time audition playback state.
    PlaybackState {
        /// Playback state.
        state: PlaybackState,
    },

    // ----- Soundboard responses (IPC v4, D17.33, SB4) -----
    /// List of soundboard banks and current soundboard status.
    SoundboardList {
        /// Matching soundboard banks.
        banks: Vec<SoundboardBank>,
        /// Current soundboard status.
        status: SoundboardStatus,
    },
    /// A soundboard bank was created, renamed, or updated.
    SoundboardBank {
        /// Updated bank.
        bank: SoundboardBank,
    },
    /// A soundboard bank was deleted.
    SoundboardBankDeleted {
        /// Deleted bank id.
        bank_id: String,
    },
    /// A soundboard pad was configured or had a clip imported.
    SoundboardPad {
        /// Owning bank id.
        bank_id: String,
        /// Updated pad.
        pad: SoundboardPad,
    },
    /// Current soundboard mixer, playback, lease, and RustGuard status.
    SoundboardStatus {
        /// Soundboard status.
        status: SoundboardStatus,
    },
    /// The clip library (or the clips a clip-info change touched).
    SoundboardLibrary {
        /// The clips.
        clips: Vec<SoundboardLibraryClip>,
    },
    /// What a folder or bank-folder import added and left out.
    SoundboardImportReport {
        /// The report.
        report: SoundboardImportReport,
    },
    /// A bank was exported as a folder.
    SoundboardBankExport {
        /// What was written.
        export: SoundboardBankExport,
    },
    /// Credit text for the sounds on a board.
    SoundboardCredits {
        /// The credits.
        credits: SoundboardCreditsInfo,
    },
    /// The recipes of "Generate a sound…".
    SoundboardRecipes {
        /// Every recipe, in the order the app lists them.
        recipes: Vec<SoundboardRecipe>,
    },
    /// A sound was generated and stored (and put on a pad unless it went to the library only).
    SoundboardGenerated {
        /// The stored sound.
        sound: SoundboardGeneratedSound,
        /// The bank of the pad, when it went on a pad.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bank_id: Option<String>,
        /// The new pad, when it went on a pad.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pad: Option<Box<SoundboardPad>>,
    },
    /// A generated sound is playing in the headphones (nothing was stored).
    SoundboardPreview {
        /// Its length in milliseconds.
        duration_ms: u64,
    },
    // ----- Processing responses (jobs.rs, E1) -----
    /// One processing job.
    ProcessingJob(ProcessingJobResponse),
    /// Jobs, worker and downloads.
    Processing(ProcessingStatusResponse),
    /// The models on the fixed list.
    Models(ModelsResponse),
    /// One model download.
    ModelDownload(ModelDownloadResponse),
    /// A model was deleted.
    ModelDeleted(ModelDeletedResponse),
    /// A local model file was imported.
    ModelImported(ModelImportedResponse),
    /// A model's SHA-256 was checked.
    ModelVerified(ModelVerifiedResponse),

    /// The request failed; the message says what, why and what next.
    Error {
        /// Plain English message.
        message: String,
    },
}

/// Something changed in the service. Sent only on a subscribed connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    /// A device was connected (or a simulated one added).
    DeviceAdded {
        /// The device.
        device: DeviceSummary,
    },
    /// A device was disconnected.
    DeviceRemoved {
        /// Device id.
        id: String,
    },
    /// A setting changed (by any client, or by applying a profile).
    ParamChanged {
        /// Device id.
        device: String,
        /// Parameter id.
        param: String,
        /// The value the device reports.
        value: Value,
    },
    /// The device can no longer give a setting's value (a transmitter went into its case or out
    /// of range). A [`Event::ParamChanged`] follows when it can again.
    ParamAbsent {
        /// Device id.
        device: String,
        /// Parameter id.
        param: String,
        /// Why, in plain English.
        reason: String,
    },
    /// What the sentinel allows on a device changed (a capability failed and was switched off).
    AllowedChanged {
        /// The device, with its new allowed list.
        device: DeviceSummary,
    },
    /// The saved profiles changed (saved, deleted, or a different default).
    ProfilesChanged,
    /// Something in a device's summary changed other than its allowed list (for example
    /// [`DeviceSummary::profile`] or [`DeviceSummary::edited`]).
    DeviceChanged {
        /// The device, as it is now.
        device: DeviceSummary,
    },
    /// A device that forgets its settings (D17.50) connected with other settings than last time
    /// (changed in RØDE Central or on another computer). Nothing was written; the person chooses
    /// with [`Request::ResolveSettings`]. A [`Event::DeviceChanged`] with the same status follows.
    SettingsConflict {
        /// Device id.
        device: String,
        /// The settings that differ.
        differences: Vec<KeptDifference>,
    },
    /// The audio engine's state changed: it started or stopped, crashed, was switched off, or a
    /// device's node or rate changed. Sent to subscribers and to every meter stream.
    AudioChanged {
        /// The state now.
        status: AudioStatus,
    },
    /// The "Norse Voice Mix" source changed: switched on or off, its node came or went, or a
    /// microphone joined or left it.
    VoiceMixChanged {
        /// The state now.
        status: VoiceMixStatus,
    },
    /// A voice effect changed (D17.56): chosen, switched on or off, a setting, a fault, or the
    /// engine finished fading one out.
    VoiceFxChanged {
        /// The state now.
        status: VoiceFxStatus,
        /// Who changed it (`None`: the service or the engine).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<StudioCaller>,
        /// The mixer undo step, when the change made one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<u64>,
    },
    /// A voice effect failed while on. It is off now; the channel is muted unless the person
    /// chose "Play my normal voice".
    VoiceFxFault {
        /// Mixer channel id.
        channel: String,
        /// What happened.
        fault: VoiceFxFault,
    },
    /// A saved voice effect was added, replaced or deleted.
    VoiceFxEffectsChanged {
        /// Ready-made first, then the saved ones.
        effects: Vec<VoiceFxEffectInfo>,
    },
    /// One meter reading of a device. Only on the meter stream that asked for it
    /// ([`Request::Meters`]), never broadcast.
    Meter {
        /// Device id.
        device: String,
        /// Seconds of audio since the engine opened the device (counted in samples, so it is the
        /// audio clock, not the wall clock).
        t: f64,
        /// The readings.
        points: Vec<MeterPoint>,
    },

    // ----- Recording Studio events (IPC v4, D17) -----
    /// Studio transport state, position, disk space, or pause status changed.
    StudioTransportChanged {
        /// Updated status.
        status: Box<StudioStatus>,
    },
    /// The list of pending in-app confirmations changed.
    StudioPendingChanged {
        /// Active pending confirmations.
        pending: Vec<PendingConfirmation>,
    },
    /// A pending confirmation was resolved (confirmed, rejected, expired, or cancelled).
    StudioPendingResolved {
        /// Resolved confirmation item.
        pending: Box<PendingConfirmation>,
    },
    /// A new take folder was created.
    StudioTakeAdded {
        /// New take summary.
        take: Box<StudioTakeSummary>,
    },
    /// An existing take's metadata or recovery state changed.
    StudioTakeChanged {
        /// Updated take summary.
        take: Box<StudioTakeSummary>,
    },
    /// A take folder was removed or moved to the trash.
    StudioTakeRemoved {
        /// Take id.
        take: String,
    },
    /// Live mixer channel meters (~10 Hz) pushed only while a recording or capture is open.
    StudioMixerMeters {
        /// Per-channel meter snapshots (including `"mix"`).
        channels: Vec<MixerChannelMeters>,
    },
    /// Something the person should know that is not an error of a request, such as a
    /// sidecar that could not be saved (F37). Shown as a short note in the app.
    StudioNote {
        /// Plain English message for the person.
        message: String,
    },
    /// Peak data grew during an active recording (throttled at most 1 Hz).
    StudioPeaksGrew {
        /// Take id.
        take: String,
        /// Total recorded frames available.
        frames: u64,
    },
    /// A marker was added to a take.
    StudioMarkerAdded {
        /// Take id.
        take: String,
        /// Added marker.
        marker: Box<StudioMarker>,
    },
    /// A take's non-destructive edit list changed (applied, undone, redone, or reverted).
    StudioTakeEdited {
        /// Take id.
        take: String,
        /// New edit-list version.
        version: u64,
        /// Step summary.
        step: Box<StudioEditStep>,
        /// Effective edited frame count after the change.
        edited_frames: u64,
    },
    /// Mixer channel strips, A/B slot, presets, or recording-lock setting changed.
    StudioMixerChanged {
        /// Updated mixer state.
        state: Box<MixerState>,
        /// Who made the change, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<StudioCaller>,
        /// Undo step id created or undone/redone, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<u64>,
    },
    /// One mixer parameter changed.
    StudioMixerParamChanged {
        /// Channel id.
        channel: String,
        /// Parameter id (`"<stage>.<key>"`).
        param: String,
        /// New parameter value.
        value: f32,
        /// Who made the change, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<StudioCaller>,
        /// Undo step id created, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<u64>,
    },
    /// Saved voice presets changed (saved, renamed, or deleted).
    StudioVoicePresetsChanged,
    /// Background export job progress update (at most 4 times per second).
    StudioExportProgress {
        /// Job id.
        job_id: String,
        /// Current pipeline stage.
        stage: ExportStage,
        /// Progress fraction in `[0.0, 1.0]`.
        fraction: f32,
    },
    /// Background export job completed, cancelled, or failed.
    StudioExportDone {
        /// Final job status.
        job: Box<ExportJobStatus>,
    },
    /// Background analysis or clean-up job progress update (at most 4 times per second).
    StudioAnalysisProgress {
        /// Job id.
        job_id: String,
        /// Progress fraction in `[0.0, 1.0]`.
        fraction: f32,
    },
    /// Background analysis or clean-up job completed, cancelled, or failed.
    StudioAnalysisDone {
        /// Job id.
        job_id: String,
        /// Take id.
        take: String,
        /// Analysis result when completed successfully.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Box<StudioAnalysisResult>>,
        /// Plain-English error message when failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// True when cancelled before completion.
        #[serde(default)]
        cancelled: bool,
    },
    /// Progress of a `StudioSoundboardHitsEdit` job (at most 4 times per second).
    StudioSoundboardHitsProgress {
        /// Job id.
        job_id: String,
        /// Take id.
        take: String,
        /// Progress fraction in `[0.0, 1.0]`.
        fraction: f32,
    },
    /// A `StudioSoundboardHitsEdit` job ended. The take's hits have changed when `error` is
    /// `None`; ask `StudioListSoundboardHits` again.
    StudioSoundboardHitsDone {
        /// Job id.
        job_id: String,
        /// Take id.
        take: String,
        /// Plain-English error when it failed (nothing was changed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// What was done, in plain English.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// A teleprompter script was loaded.
    StudioScriptLoaded {
        /// Loaded script.
        script: Box<StudioScript>,
    },
    /// Teleprompter mode, speed, line position, or take counter changed (not sent per word).
    StudioPrompterChanged {
        /// Updated prompter state.
        state: Box<PrompterState>,
    },
    /// Live monitoring state, output warnings (Bluetooth/speaker), or feedback-guard trip changed.
    MonitorStatus {
        /// Updated monitor status for one device.
        status: Box<MonitorStatus>,
    },
    /// Edited-time audition or pre-roll playback state transitioned.
    PlaybackState {
        /// Updated playback state.
        state: Box<PlaybackState>,
    },
    /// Acoustic loopback latency measurement finished, cancelled, or failed (L3).
    LoopbackResult {
        /// Source id measured.
        device: String,
        /// Final measurement state.
        state: LoopbackState,
        /// Measured latency and SNR metrics when `state` is [`LoopbackState::Completed`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Box<LoopbackResult>>,
        /// Plain-English error or cancellation note.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Soundboard banks or pads changed (created, renamed, deleted, configured, imported, or cleared).
    SoundboardChanged {
        /// Current soundboard banks.
        banks: Vec<SoundboardBank>,
        /// Current soundboard status.
        status: Box<SoundboardStatus>,
    },
    /// Soundboard playback, mixer bus, lease, or RustGuard state changed.
    SoundboardState {
        /// Current soundboard status.
        status: Box<SoundboardStatus>,
    },
    /// A triggered one-shot soundboard pad finished playing.
    SoundboardPadFinished {
        /// Bank id owning the pad.
        bank_id: String,
        /// Pad id that finished.
        pad_id: String,
        /// Updated soundboard status after the voice ended.
        status: Box<SoundboardStatus>,
    },
    // ----- Processing events (jobs.rs, E1) -----
    /// A job was queued, waits, runs (at most 4 per second) or changed otherwise.
    ProcessingProgress(ProcessingJobEvent),
    /// A job finished.
    ProcessingDone(ProcessingJobEvent),
    /// A job failed or was cancelled.
    ProcessingFailed(ProcessingJobEvent),
    /// A model download progressed or ended (with who started it).
    ModelProgress(ModelProgressEvent),
}

/// Writes one message as a line.
pub fn send<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// Reads one message line of at most [`MAX_RESPONSE_LINE`] bytes. `Ok(None)` at the end of the
/// stream.
pub fn recv<T: for<'de> Deserialize<'de>>(r: &mut impl BufRead) -> io::Result<Option<T>> {
    recv_limited(r, MAX_RESPONSE_LINE)
}

/// Reads one message line of at most `max` bytes. `Ok(None)` at the end of the stream; a longer
/// line is an [`io::ErrorKind::InvalidData`] error (the rest of the stream is not usable then).
pub fn recv_limited<T: for<'de> Deserialize<'de>>(
    r: &mut impl BufRead,
    max: usize,
) -> io::Result<Option<T>> {
    let mut line = String::new();
    if read_line_limited(r, &mut line, max)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Reads one line (with its `\n`) of at most `max` bytes into `line`, which is cleared first.
/// Returns the bytes read, 0 at the end of the stream. A longer line is an
/// [`io::ErrorKind::InvalidData`] error; at most `max` bytes are ever held.
pub fn read_line_limited(r: &mut impl BufRead, line: &mut String, max: usize) -> io::Result<usize> {
    line.clear();
    let limit = u64::try_from(max).unwrap_or(u64::MAX);
    let n = r.by_ref().take(limit).read_line(line)?;
    if n >= max && !line.ends_with('\n') {
        line.clear();
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a message line is longer than {max} bytes"),
        ));
    }
    Ok(n)
}

/// A connection to the service.
pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    /// A call timed out or broke: a late answer could be taken for the next one, so the
    /// connection is not used again.
    broken: bool,
    experimental: Experimental,
}

impl Client {
    /// Connects to the standard socket ([`socket_path`]) and shakes hands.
    pub fn connect(client: &str) -> io::Result<Client> {
        let path = socket_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
        Client::connect_to(&path, client)
    }

    /// Connects to the socket at `path` (the service's `--socket`) and shakes hands. Every call
    /// waits at most [`CALL_TIMEOUT`]; see [`Client::set_timeout`].
    pub fn connect_to(path: &std::path::Path, client: &str) -> io::Result<Client> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(CALL_TIMEOUT))?;
        stream.set_write_timeout(Some(CALL_TIMEOUT))?;
        let mut c = Client {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            broken: false,
            experimental: Experimental::default(),
        };
        match c.call(&Request::Hello {
            version: VERSION,
            client: client.into(),
        })? {
            Response::Hello {
                version,
                experimental,
            } if version == VERSION => {
                c.experimental = experimental;
                Ok(c)
            }
            Response::Hello { version, .. } => Err(version_mismatch(version)),
            other => Err(io::Error::other(format!(
                "the program at {} answered the handshake with something else ({other:?}); it is \
                 probably not norse-voiced",
                path.display()
            ))),
        }
    }

    /// What the service said is switched on when this connection was made.
    pub fn experimental(&self) -> Experimental {
        self.experimental
    }

    /// How long [`Client::call`] waits for an answer (`None` waits forever). The default is
    /// [`CALL_TIMEOUT`].
    pub fn set_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        // The read and write halves are the same socket, so this covers both.
        self.writer.set_read_timeout(timeout)?;
        self.writer.set_write_timeout(timeout)
    }

    /// Turns this connection into an event stream ([`Request::Subscribe`]). Use another
    /// connection for requests. The stream waits for events without a timeout.
    pub fn into_events(mut self) -> io::Result<Events> {
        match self.call(&Request::Subscribe)? {
            Response::Subscribed => {
                self.writer.set_read_timeout(None)?;
                Ok(Events {
                    reader: self.reader,
                    stream: self.writer,
                })
            }
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("unexpected answer: {other:?}"))),
        }
    }

    /// Turns this connection into a meter stream for `device` ([`Request::Meters`]; empty
    /// `points` means all). The stream yields [`Event::Meter`] and [`Event::AudioChanged`] and
    /// waits without a timeout. Dropping it ends the lease, so the engine stops when no one else
    /// needs it.
    pub fn into_meters(mut self, device: &str, points: Vec<String>) -> io::Result<Events> {
        match self.call(&Request::Meters {
            device: device.to_owned(),
            points,
        })? {
            Response::Subscribed => {
                self.writer.set_read_timeout(None)?;
                Ok(Events {
                    reader: self.reader,
                    stream: self.writer,
                })
            }
            Response::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!("unexpected answer: {other:?}"))),
        }
    }

    /// Sends a request and waits for the answer, at most the timeout ([`CALL_TIMEOUT`] unless
    /// changed). After a timeout or a broken connection every further call fails at once (a late
    /// answer could otherwise be taken for the next one): connect again.
    pub fn call(&mut self, req: &Request) -> io::Result<Response> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "an earlier request on this connection failed; connect to the service again",
            ));
        }
        let r = self.call_once(req);
        if r.is_err() {
            self.broken = true;
            let _ = self.writer.shutdown(Shutdown::Both);
        }
        r
    }

    fn call_once(&mut self, req: &Request) -> io::Result<Response> {
        send(&mut self.writer, req).map_err(timed_out)?;
        recv(&mut self.reader).map_err(timed_out)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the service closed the connection",
            )
        })
    }
}

/// The handshake error when the versions differ: what, why, and what to do.
fn version_mismatch(theirs: u32) -> io::Error {
    let which = if theirs < VERSION {
        "the service is older than this program"
    } else {
        "this program is older than the service"
    };
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "the Norse Voice service speaks protocol version {theirs} and this program speaks \
             version {VERSION} ({which}). Install the same Norse Voice version for both, then \
             restart the service (systemctl --user restart norse-voiced)"
        ),
    )
}

/// A read or write that ran out of time says so, and what to do.
fn timed_out(e: io::Error) -> io::Error {
    if matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the service did not answer within {} seconds; it may be busy or stuck. Check it \
                 with 'systemctl --user status norse-voiced' (or restart it), then try again",
                CALL_TIMEOUT.as_secs()
            ),
        )
    } else {
        e
    }
}

/// An event stream from [`Client::into_events`]. Dropping it closes the connection.
pub struct Events {
    reader: BufReader<UnixStream>,
    stream: UnixStream,
}

impl Events {
    /// Waits for the next event. `Ok(None)` when the service closed the stream, or it was closed
    /// with [`Events::shutdown`] or an [`EventsStop`]. Blocks; run it on its own thread.
    pub fn next_event(&mut self) -> io::Result<Option<Event>> {
        recv(&mut self.reader)
    }

    /// Closes the stream: a [`Events::next_event`] waiting on another thread returns `Ok(None)`.
    pub fn shutdown(&self) -> io::Result<()> {
        shutdown_quietly(&self.stream)
    }

    /// A handle that closes this stream from another thread (the stream itself usually lives on
    /// the thread that waits for events, so that thread ends). The stream is closed by
    /// [`EventsStop::stop`] or when the handle is dropped: keep it as long as the stream should run.
    pub fn stopper(&self) -> io::Result<EventsStop> {
        Ok(EventsStop {
            stream: self.stream.try_clone()?,
        })
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        let _ = shutdown_quietly(&self.stream);
    }
}

/// Closes an [`Events`] stream from another thread; see [`Events::stopper`].
pub struct EventsStop {
    stream: UnixStream,
}

impl EventsStop {
    /// Closes the stream now.
    pub fn stop(&self) {
        let _ = shutdown_quietly(&self.stream);
    }
}

impl Drop for EventsStop {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Shuts a socket down; one that is already closed is fine.
fn shutdown_quietly(s: &UnixStream) -> io::Result<()> {
    match s.shutdown(Shutdown::Both) {
        Err(e) if e.kind() != io::ErrorKind::NotConnected => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn requests_round_trip_as_one_line() {
        let req = Request::Set {
            device: "sim-podmic-usb".into(),
            param: "input.gain".into(),
            value: Value::Number(40.0),
        };
        let mut buf = Vec::new();
        send(&mut buf, &req).unwrap();
        assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
        let back: Request = recv(&mut &buf[..]).unwrap().unwrap();
        assert_eq!(back, req);
    }

    #[test]
    fn the_voice_mix_requests_and_status_have_their_wire_names() {
        let r: Request = serde_json::from_str(r#"{"op":"voice-mix-set","on":true}"#).unwrap();
        assert_eq!(r, Request::VoiceMixSet { on: true });
        let r: Request = serde_json::from_str(r#"{"op":"voice-mix-status"}"#).unwrap();
        assert_eq!(r, Request::VoiceMixStatus);
        // An older service's answer without the newer fields still reads.
        let s: VoiceMixStatus = serde_json::from_str(r#"{"on":true}"#).unwrap();
        assert!(s.on && !s.active && s.devices.is_empty() && s.node.is_none());
        let status = VoiceMixStatus {
            on: true,
            active: true,
            node: Some(VOICE_MIX_NODE.into()),
            description: VOICE_MIX_DESCRIPTION.into(),
            devices: vec!["sim-podmic-usb".into()],
            ..VoiceMixStatus::default()
        };
        let ev = Event::VoiceMixChanged {
            status: status.clone(),
        };
        let back: Event = serde_json::from_str(&serde_json::to_string(&ev).unwrap()).unwrap();
        assert_eq!(back, ev);
        let resp = Response::VoiceMix { status };
        let back: Response = serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(back, resp);
    }

    #[test]
    fn new_fields_have_defaults_for_older_peers() {
        let r: Request =
            serde_json::from_str(r#"{"op":"save-profile","device":"d","name":"n"}"#).unwrap();
        assert_eq!(
            r,
            Request::SaveProfile {
                device: "d".into(),
                name: "n".into(),
                create_only: false
            }
        );
        let d: DeviceSummary = serde_json::from_str(
            r#"{"id":"x","model":"m","name":"N","firmware":null,"simulated":false,
                "controllable":false,"allowed":[]}"#,
        )
        .unwrap();
        assert_eq!((d.reason, d.profile, d.edited), (None, None, false));
        let p: ProfileSummary = serde_json::from_str(r#"{"name":"a","device":"m"}"#).unwrap();
        assert!(!p.default);
        let r: Request =
            serde_json::from_str(r#"{"op":"set-default-profile","model":"m","name":null}"#)
                .unwrap();
        assert_eq!(
            r,
            Request::SetDefaultProfile {
                model: "m".into(),
                name: None
            }
        );
    }

    #[test]
    fn audio_messages_have_their_wire_names() {
        let r: Request = serde_json::from_str(r#"{"op":"meters","device":"d"}"#).unwrap();
        assert_eq!(
            r,
            Request::Meters {
                device: "d".into(),
                points: Vec::new()
            }
        );
        let r: Request = serde_json::from_str(r#"{"op":"audio-status"}"#).unwrap();
        assert_eq!(r, Request::AudioStatus);
        let ev = Event::Meter {
            device: "d".into(),
            t: 0.5,
            points: vec![MeterPoint {
                id: "in.1".into(),
                peak_db: -20.0,
                true_peak_db: None,
                rms_db: -23.0,
                lufs_m: None,
                lufs_s: None,
                clip: false,
            }],
        };
        let text = serde_json::to_string(&ev).unwrap();
        assert!(text.starts_with(r#"{"event":"meter""#), "{text}");
        assert!(
            !text.contains("lufs"),
            "room for LUFS, not sent yet: {text}"
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), ev);
        let s: AudioStatus = serde_json::from_str(r#"{"running":false,"available":true}"#).unwrap();
        assert_eq!(
            s,
            AudioStatus {
                available: true,
                ..AudioStatus::default()
            }
        );
        let req: Request = serde_json::from_str(r#"{"op":"audio-sources"}"#).unwrap();
        assert_eq!(req, Request::AudioSources);
        let resp = Response::AudioSources {
            sources: vec![AudioSource {
                name: "alsa_input.usb-mic".into(),
                serial: Some(42),
                description: "USB Mic".into(),
                channels: Some(2),
                device: None,
            }],
        };
        let wire = serde_json::to_string(&resp).unwrap();
        assert!(wire.starts_with(r#"{"ok":"audio-sources""#), "{wire}");
        assert!(!wire.contains("\"device\""), "{wire}");
        assert_eq!(serde_json::from_str::<Response>(&wire).unwrap(), resp);
        assert_eq!(
            pipewire_source_name("pw:alsa_input.usb-mic"),
            Some("alsa_input.usb-mic")
        );
        assert_eq!(pipewire_source_name("pw:"), None);
        assert_eq!(pipewire_source_name("usb-3-2"), None);
        assert_eq!(
            pipewire_source_id("alsa_input.usb-mic"),
            "pw:alsa_input.usb-mic"
        );
    }

    #[test]
    fn long_lines_are_refused_without_holding_them() {
        let mut long = vec![b'x'; 100];
        long.push(b'\n');
        let mut line = String::new();
        let err = read_line_limited(&mut &long[..], &mut line, 50).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(line.is_empty());
        // Exactly at the limit, with its newline, is fine.
        let mut ok = vec![b'x'; 49];
        ok.push(b'\n');
        assert_eq!(read_line_limited(&mut &ok[..], &mut line, 50).unwrap(), 50);
        assert_eq!(read_line_limited(&mut &b""[..], &mut line, 50).unwrap(), 0);
    }

    /// A socket path in a fresh private folder, removed by the returned guard.
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir() -> Dir {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "nv-ipc-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    /// Accepts one connection and answers the hello with `version`; then runs `then`.
    fn fake(
        listener: UnixListener,
        version: u32,
        then: impl FnOnce(&mut BufReader<UnixStream>, &mut UnixStream) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            let _: Request = recv(&mut r).unwrap().unwrap();
            send(
                &mut w,
                &Response::Hello {
                    version,
                    experimental: Default::default(),
                },
            )
            .unwrap();
            then(&mut r, &mut w);
        })
    }

    #[test]
    fn a_different_version_is_refused_with_what_to_do() {
        let d = dir();
        let path = d.0.join("s.sock");
        let t = fake(UnixListener::bind(&path).unwrap(), VERSION + 1, |_, _| {});
        let err = Client::connect_to(&path, "test").err().unwrap();
        t.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        let text = err.to_string();
        assert!(text.contains("same Norse Voice version"), "{text}");
        assert!(text.contains("older than the service"), "{text}");
    }

    #[test]
    fn a_call_times_out_and_the_connection_is_not_reused() {
        let d = dir();
        let path = d.0.join("s.sock");
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        // Reads the request but never answers, until the test is done.
        let t = fake(UnixListener::bind(&path).unwrap(), VERSION, move |r, _| {
            let _: Option<Request> = recv(r).unwrap();
            let _ = done_rx.recv();
        });
        let mut c = Client::connect_to(&path, "test").unwrap();
        c.set_timeout(Some(Duration::from_millis(100))).unwrap();
        let err = c.call(&Request::Devices).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("did not answer"), "{err}");
        let again = c.call(&Request::Devices).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotConnected);
        done_tx.send(()).unwrap();
        t.join().unwrap();
    }

    #[test]
    fn an_event_stream_can_be_stopped_from_another_thread() {
        let d = dir();
        let path = d.0.join("s.sock");
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t = fake(UnixListener::bind(&path).unwrap(), VERSION, move |r, w| {
            let sub: Request = recv(r).unwrap().unwrap();
            assert_eq!(sub, Request::Subscribe);
            send(w, &Response::Subscribed).unwrap();
            // Keeps the stream open (and silent) until the test is done.
            let _ = done_rx.recv();
        });
        let mut events = Client::connect_to(&path, "test")
            .and_then(Client::into_events)
            .unwrap();
        let stop = events.stopper().unwrap();
        let waiter = std::thread::spawn(move || events.next_event().unwrap());
        // The stream waits without a timeout: nothing ends it but the stop.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiter.is_finished());
        stop.stop();
        assert_eq!(waiter.join().unwrap(), None);
        done_tx.send(()).unwrap();
        t.join().unwrap();
    }
}
