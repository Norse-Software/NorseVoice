//! What the Recording studio knows, and what it asks for.
//!
//! [`StudioView`] mirrors the service's studio (IPC v4): transport, takes, markers, pending
//! confirmations, the mixer and its meters, the edit state, the script and teleprompter, and export
//! jobs. It is filled from `Studio*` responses ([`StudioView::apply`]) and events
//! ([`StudioView::on_event`]); nothing here polls. Next to that it keeps what only this window
//! knows: the arrangement, Simple or Advanced, the open sheet.
//!
//! Panels never send requests themselves. They push a [`StudioAction`], and
//! [`StudioView::requests_for`] turns it into IPC requests, all in this one place, always as the
//! person in the app ([`StudioCaller::User`]).
//!
//! The microphone test's meter stream is no request: [`StudioView::sync_meters`] says which
//! stream should be open (only while the test is shown), and the app hands that to the backend.

use super::layout::{Arrangement, Breakpoint};
use crate::backend::{BackendError, MeterStream, WaveformAsk};
use crate::look_pro::Readout;
use nv_ipc::{
    AudioSource, AudioStatus, DeviceSummary, METER_FLOOR_DB, MeterPoint, MonitorMode, MonitorStatus,
};
use nv_ipc::{
    AutoPauseConfig, Event, ExportConflictPolicy, ExportFormatSpec, ExportFrameRange,
    ExportJobState, ExportJobStatus, ExportPresetSummary, ExportTrackSelection, ExportWhat,
    LineTakesGroup, MixerChannelMeters, MixerParam, MixerSlot, MixerStage, MixerState,
    PendingConfirmation, PlaybackStatus, PrompterMode, PrompterState, Request, Response,
    ResumeMode, StudioAnalysisKind, StudioAnalysisResult, StudioCaller, StudioEditOp,
    StudioEditState, StudioEditStep, StudioLoudnessTarget, StudioMarker, StudioMarkerKind,
    StudioScript, StudioStatus, StudioTakeDetail, StudioTakeSummary, StudioTransportState,
    VoicePresetSummary,
};
use std::path::PathBuf;

/// How often the window draws while a take is open (recording, paused or counting in), in
/// seconds. D17.13 allows a timer only then; in idle nothing is scheduled.
pub const LIVE_INTERVAL: f64 = 0.1;

/// What is drawn over the tracks or the window: one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sheet {
    /// The microphone test (`tester.rs`).
    Tester,
    /// The Clean up drawer (`cleanup.rs`).
    Cleanup,
    /// The export dialog (`export.rs`).
    Export,
    /// The saved takes drawer (`takes.rs`).
    Takes,
}

/// The edit history of the shown take, as last read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditHistory {
    /// Take id.
    pub take: String,
    /// The applied step cursor.
    pub cursor: usize,
    /// Steps, oldest first.
    pub steps: Vec<StudioEditStep>,
}

/// A strip's voice effect badge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StripFx {
    /// Mixer channel id.
    pub channel: String,
    /// The effect's name.
    pub effect: String,
    /// The effect failed and the channel is silent.
    pub muted: bool,
}

/// Everything the Recording studio shows.
#[derive(Clone, Debug, Default)]
pub struct StudioView {
    // ---- from the service (IPC v4) -----------------------------------------------------------
    /// Transport, position, disk, transmitters, loudness and pending confirmations.
    pub status: StudioStatus,
    /// When `status` arrived, in egui time (seconds): the clock runs on from here while recording.
    pub status_at: f64,
    /// Takes in the recordings folder, newest first.
    pub takes: Vec<StudioTakeSummary>,
    /// The take shown in the tracks: markers, pauses, edits and line takes.
    pub take: Option<StudioTakeDetail>,
    /// The shown take's edit history, once asked for.
    pub history: Option<EditHistory>,
    /// Channel strips and the mix bus.
    pub mixer: MixerState,
    /// "Make the mix available to other programs": the Norse Voice Mix source (D17.54).
    pub voice_mix: nv_ipc::VoiceMixStatus,
    /// The service has voice effects switched on (D17.58): the Live tab is there, and Clean up can
    /// apply one. Off: neither, and Norse Voice Mix is in the mixer's heading.
    pub voice_fx_on: bool,
    /// The channels with a voice effect on, or muted by a failed one (D17.57): each strip gets a
    /// badge. The window fills it from what the Live tab knows.
    pub voice_fx: Vec<StripFx>,
    /// The latest meter readings, per channel and `"mix"`.
    pub meters: Vec<MixerChannelMeters>,
    /// Built-in and saved voice presets.
    pub presets: Vec<VoicePresetSummary>,
    /// The loaded script, if any.
    pub script: Option<StudioScript>,
    /// The teleprompter.
    pub prompter: PrompterState,
    /// Export presets.
    pub export_presets: Vec<ExportPresetSummary>,
    /// Folders the person exported to before (the agent may use these, D17.29).
    pub export_dirs: Vec<PathBuf>,
    /// Export jobs this window has seen, oldest first.
    pub exports: Vec<ExportJobStatus>,
    /// The result of the last analysis or clean-up run.
    pub analysis: Option<StudioAnalysisResult>,

    // ---- this window only ----------------------------------------------------------------------
    /// Folding, heights, teleprompter and lines panel.
    pub layout: Arrangement,
    /// Set when the person changes remembered studio layout heights (`config.toml` save hook).
    pub prefs_dirty: bool,
    /// The window class this frame (set before the panels draw).
    pub breakpoint: Option<Breakpoint>,
    /// Simple (false) or Advanced (true) for the whole tab (research 05, 3.3).
    pub advanced: bool,
    /// The sheet that is open.
    pub sheet: Option<Sheet>,
    /// The state was asked for since the tab opened or the service came back.
    pub loaded: bool,
    /// When the live requests last went out (egui time).
    pub live_at: f64,

    // --- keys ---
    /// The person's keymap (S4, D17.27) and the key editor; kept when the service goes away.
    pub keys: super::keymap::Keys,
    // --- tester ---
    /// The microphone test: sources, meters, listening and delay.
    pub tester: TesterView,
    // --- transport ---
    /// The transport's own state in this window: count-in, waiting requests, the last note.
    pub transport: TransportLocal,
    // --- export ---
    /// The export dialog's choices, its file browser and the exports it started (`export.rs`).
    pub export_ui: super::export::ExportUi,
    // --- timeline ---
    /// The timeline's own state: zoom, scroll, playhead, follow, track heights and the peak cache
    /// (`timeline.rs`).
    pub timeline: super::timeline::TimelineView,
    /// --- soundboard --- The pads played into the shown take, as blocks on its Soundboard track
    /// (`timeline.rs`, from `StudioListSoundboardHits`).
    pub soundboard_hits: super::timeline::SoundboardHits,
    /// The selection on the shared time axis, in raw frames; wave C3 cuts it.
    pub selection: Option<Selection>,
    // --- cleanup ---
    /// Clean up's tools, settings, the running tool, what each found, and the outlines for the
    /// tracks (`cleanup.rs`).
    pub cleanup: super::cleanup::CleanupUi,
    // --- enhance ---
    /// Enhance voice and per-track version choices (`cleanup/enhance.rs`, `versions.rs`).
    pub enhance: super::versions::EnhanceUi,
    /// Whether live "Listen enhanced" auditioning is enabled for playback (D17.37).
    pub listen_enhanced: bool,
    /// Take id configured for live "Listen enhanced", when enabled.
    pub listen_enhanced_take: Option<String>,
    /// Short warning when live "Listen enhanced" falls back to original audio.
    pub listen_enhanced_warning: Option<String>,
    // --- prompter ---
    /// The teleprompter in this window: text sizes, the own window and its mirrors, motion, the
    /// options, "Load script…" and how far the current line has been read (`prompter.rs`,
    /// `crate::prompter_window`).
    pub prompter_ui: crate::prompter_window::PrompterUi,
    // --- mixer ---
    /// The mixer's own state in this window: the picked strip, a drag in progress, Compare and
    /// Listen, the assistant's marks, preset naming and a deletion that can still be undone.
    pub mixer_ui: super::mixer::MixerUi,
    // --- edit ---
    /// Cutting and the history drawer: what is picked, playback, the note in the bar and where
    /// Ctrl+Z goes (`edit.rs`, `history.rs`).
    pub edit: super::edit::EditUi,
    // --- lines ---
    /// The lines panel in this window: the filter, the line picked, what plays (`lines.rs`).
    pub lines_ui: super::lines::LinesUi,
    // --- transcript ---
    /// The transcription pane: loaded transcript, word selection, search and job state
    /// (`transcript.rs`).
    pub transcript: super::transcript::TranscriptUi,
    // --- chapters ---
    /// The Chapters UI state (`chapters.rs`).
    pub chapters: super::chapters::ChaptersUi,
    // --- takes ---
    /// Takes drawer, `"Delete take…"` dialog, and `"Moved to Trash · Undo"` banner (`takes.rs`).
    pub takes_ui: super::takes::TakesUi,
    // --- new recording ---
    /// "New recording": the empty studio and its dialog (`fresh.rs`, D17.47).
    pub fresh: super::fresh::FreshUi,
    // --- apply voice effect ---
    /// "Apply voice effect…" (`apply_fx.rs`, VX7).
    pub apply_fx: super::apply_fx::ApplyFxUi,
}

// --- transport ---
/// Saved playback pause point so Play/Space can resume and Stop can return to origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackPause {
    /// Take id that was playing.
    pub take: String,
    /// Raw playhead frame at pause (used to detect manual playhead moves).
    pub raw_frame: u64,
    /// Edited frame where playback was paused.
    pub at_frame: u64,
    /// Edited end frame (`None` = end of take, `Some(end)` = selection end).
    pub to_frame: Option<u64>,
    /// Selection active when paused, so changing the selection starts fresh.
    pub selection: Option<Selection>,
}

/// What only this window knows about the transport (`transport.rs`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TransportLocal {
    /// No count-in before Record. The count-in is on by default (research 05, 4.4: 3 s).
    pub count_in_off: bool,
    /// When each waiting request was first drawn (egui time), so its time left can be shown.
    pub pending_seen: Vec<(String, f64)>,
    /// Requests whose time ran out here before the service said so: shown as expired, then
    /// dismissed by the person.
    pub pending_hidden: Vec<String>,
    /// What the service said about a request the person did not answer here (it expired or was
    /// withdrawn), shown in the transport until the take changes state.
    pub note: Option<String>,
    /// Latest egui frame time seen by the studio tab (used to snapshot playback position on pause).
    pub clock_now: f64,
    /// Raw frame where playback originally started, so Transport Stop returns the playhead here.
    pub play_start_frame: Option<u64>,
    /// Edited end frame of the active transport playback (`Some` when playing a selection).
    pub play_to_frame: Option<u64>,
    /// Paused playback state so Play/Space resumes from the pause point.
    pub play_paused: Option<PlaybackPause>,
    /// Takes recorded while this window was open: only these are asked about an early start.
    pub recorded: Vec<String>,
    /// Takes whose early start was dismissed.
    pub early_dismissed: Vec<String>,
    /// The take and the seconds of lost sound the person has dismissed. More loss shows again.
    pub sound_lost_dismissed: Option<(String, f64)>,
    /// The take that started with a count-in, and its seconds (see [`StudioView::count_in_cut`]).
    pub count_in: Option<(String, f64)>,
}

impl StudioView {
    /// Clears transport playback tracking (on take change, recording start, or natural stop).
    fn clear_transport_playback(&mut self) {
        self.transport.play_start_frame = None;
        self.transport.play_to_frame = None;
        self.transport.play_paused = None;
    }

    /// The transport hears an event before the rest of the view: a request that expired or was
    /// withdrawn leaves a note; a new state clears it.
    fn transport_heard(&mut self, ev: &Event) {
        use nv_ipc::{PendingAction, PendingState};
        match ev {
            Event::StudioPendingResolved { pending } => {
                let what = match pending.action {
                    PendingAction::StartRecording { .. } => "start recording",
                    PendingAction::ResumeRecording { .. } => "resume the recording",
                    PendingAction::ContinueTake { .. } => "continue the take",
                    PendingAction::RetakeChapter { .. } => "read a chapter again",
                    _ => return,
                };
                let how = match pending.state {
                    PendingState::Expired => "expired",
                    PendingState::Cancelled => "was withdrawn",
                    _ => return,
                };
                self.transport.note = Some(format!("The request to {what} {how}."));
            }
            Event::StudioTransportChanged { status } if status.state != self.status.state => {
                self.transport.note = None;
            }
            Event::PlaybackState { state }
                if state.state == PlaybackStatus::Stopped
                    && self.transport.play_paused.is_none() =>
            {
                self.clear_transport_playback();
            }
            _ => {}
        }
    }

    /// The length of the last take, for the time field after Stop. While it is shown, as it is
    /// shown: without its cuts in Edited, so it is where the playback ends. Else the service's
    /// position when it says, else the take's own length.
    pub fn last_take_secs(&self) -> f64 {
        if self.timeline.edited
            && let Some(t) = &self.take
            && self.status.take_id.as_deref() == Some(t.summary.id.as_str())
            && !t.edits.cuts.is_empty()
        {
            let rate = f64::from(t.summary.rate.max(1));
            let all = super::edit::editable_frames(self);
            return super::waveform::Axis::for_take(&t.edits, all, true).len() as f64 / rate;
        }
        if self.status.position_secs > 0.0 {
            return self.status.position_secs;
        }
        let Some(id) = self.status.take_id.as_deref() else {
            return 0.0;
        };
        self.takes
            .iter()
            .find(|t| t.id == id)
            .or_else(|| {
                self.take
                    .as_ref()
                    .map(|t| &t.summary)
                    .filter(|t| t.id == id)
            })
            .map_or(0.0, |t| t.duration_secs)
    }

    /// Where "Pick up" goes back to in the open take: the start of the current line's last take
    /// when the teleprompter has a script, else the last marker before the recording position.
    /// `None` when there is nothing to go back to.
    pub fn pick_up_point(&self) -> Option<(u64, &'static str)> {
        let take = self.take.as_ref()?;
        if self.status.take_id.as_deref() != Some(take.summary.id.as_str()) {
            return None;
        }
        // While recording, the position known here is up to a second old; a marker set since is
        // still the last one.
        let at = if self.status.state == StudioTransportState::Recording {
            u64::MAX
        } else {
            self.status.position_frames
        };
        if let Some(line) = self.prompter.line_id.as_deref()
            && let Some(start) = take
                .line_takes
                .iter()
                .find(|g| g.line_id == line)
                .and_then(|g| g.takes.last())
                .map(|t| t.from_frame)
                .filter(|&f| f < at)
        {
            return Some((start, "line start"));
        }
        take.markers
            .iter()
            .filter(|m| m.kind != nv_ipc::StudioMarkerKind::Split)
            .map(|m| m.frame)
            .filter(|&f| f < at)
            .max()
            .map(|f| (f, "last marker"))
    }
}

/// What a panel asks for. Turned into IPC requests by [`StudioView::requests_for`].
// The skeleton sends only a few of these; the panels of wave C1 pulje 2 and later send the rest.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum StudioAction {
    /// Read everything again (the tab opened, or the service came back).
    Refresh,

    // ---- transport (`transport.rs`) ----
    /// "Make the mix available to other programs" on or off (D17.54).
    SetVoiceMix(bool),
    /// Open the Live tab (D17.57): the transport's "Live" badge. The window does it; nothing is
    /// sent.
    OpenLive,
    /// Start a new take. The app is the person, so no confirmation is needed (D17.10).
    Record {
        /// Take name; the service picks one when `None`.
        name: Option<String>,
        /// Count-in in seconds.
        count_in_secs: Option<f32>,
    },
    /// Pause the take.
    Pause,
    /// Resume the paused take.
    Resume {
        /// Here, or pick up from an earlier frame.
        mode: ResumeMode,
        /// The frame to pick up from.
        pick_up_from: Option<u64>,
        /// Pre-roll in seconds.
        preroll_secs: f32,
    },
    /// Stop the take.
    Stop,
    /// Start, pause, or resume take playback from the transport (idle only).
    TransportPlayPause,
    /// Stop take playback from the transport and return the playhead to where playback started.
    TransportPlayStop,
    /// Reopen a stopped take ("Continue this take").
    ContinueTake {
        /// Take id.
        take: String,
        /// Allow it after edits.
        allow_edited: bool,
    },
    /// A marker at the recording position (while a take is open).
    Marker {
        /// Label.
        label: Option<String>,
        /// Kind (`user` or `mistake`).
        kind: StudioMarkerKind,
    },
    /// Approve a request from the assistant or the command line (D17.29).
    ConfirmPending(String),
    /// Turn such a request down.
    RejectPending(String),
    /// Change the automatic pause rules.
    SetAutoPause(AutoPauseConfig),

    // ---- takes and editing (`timeline.rs`, later `edit.rs`) ----
    /// Show another take in the tracks.
    OpenTake(String),
    /// Repair an unfinished take.
    RecoverTake(String),
    /// Waveform bins for a track of the shown take. Sent on the backend's waveform connection,
    /// never waited for: the answer comes to [`StudioView::on_waveform`].
    Waveform(WaveformAsk),
    /// --- soundboard --- The soundboard pads played into a take (blocks on its Soundboard track).
    SoundboardHits(String),
    /// --- soundboard --- Take hits out of a take's mix, put them back, or go back one version
    /// (`StudioSoundboardHitsEdit`; places from 0).
    SoundboardHitsEdit {
        /// Take id.
        take: String,
        /// Hits to take out.
        remove: Vec<u32>,
        /// Hits to put back.
        restore: Vec<u32>,
        /// Go back to the version before the last change.
        undo: bool,
    },
    /// A marker on the shown take at a frame.
    TakeMarker {
        /// Frame.
        at_frame: u64,
        /// Label.
        label: Option<String>,
        /// Kind.
        kind: StudioMarkerKind,
    },
    /// Remove a marker from the shown take.
    RemoveMarker(String),
    /// Edits on the shown take, as one undo step.
    Edit {
        /// The operations.
        ops: Vec<StudioEditOp>,
        /// The step's name in the history.
        label: String,
    },
    /// Undo the last edit step.
    Undo,
    /// Redo.
    Redo,
    /// Read the edit history.
    History,
    /// Undo every assistant step since `step`.
    RevertAgentSince(u64),

    // ---- mixer (`mixer.rs`) ----
    /// Set one parameter.
    MixerSet {
        /// Channel id, or `"mix"`.
        channel: String,
        /// `"<stage>.<key>"`.
        param: String,
        /// Value.
        value: f32,
    },
    /// Turn a stage on or off.
    MixerStage {
        /// Channel id.
        channel: String,
        /// Stage.
        stage: MixerStage,
        /// On.
        enabled: bool,
    },
    /// Fader, pan, mute or solo.
    MixerControl {
        /// Channel id, or `"mix"` for the master fader.
        channel: String,
        /// Fader in dB.
        fader_db: Option<f32>,
        /// Pan.
        pan: Option<f32>,
        /// Mute.
        mute: Option<bool>,
        /// Solo.
        solo: Option<bool>,
    },
    /// A or B.
    MixerAb {
        /// Channel id.
        channel: String,
        /// Slot.
        slot: MixerSlot,
    },
    /// Undo the last mixer change.
    MixerUndo,
    /// Redo it.
    MixerRedo,
    /// May the assistant change the mixer while recording (D17.29, off by default).
    AllowAgentMixer(bool),
    /// Apply a voice preset.
    ApplyVoicePreset {
        /// Channel id.
        channel: String,
        /// Preset id.
        preset: String,
    },
    /// Save a channel as a voice preset.
    SaveVoicePreset {
        /// Channel id.
        channel: String,
        /// Name.
        name: String,
        /// Refuse to overwrite.
        create_only: bool,
    },
    /// Rename a saved voice preset.
    RenameVoicePreset {
        /// Preset id.
        id: String,
        /// New name.
        name: String,
    },
    /// Delete a saved voice preset.
    DeleteVoicePreset(String),

    // ---- export (`export.rs`) ----
    /// Export the shown take.
    Export {
        /// Preset id.
        preset: Option<String>,
        /// Format instead of the preset's.
        format: Option<ExportFormatSpec>,
        /// Mix, tracks or parts.
        what: ExportWhat,
        /// Folder; `None` is `Export/` in the take folder.
        target_dir: Option<PathBuf>,
        /// Use the edits.
        edited: bool,
        /// Use the Enhance version (Enhanced: the edits with Enhance; decision 7).
        enhanced: bool,
        /// Optional custom base file name (without extension).
        base_name: Option<String>,
        /// Filename collision policy (`keep-both` or `replace`).
        conflict: ExportConflictPolicy,
        /// Which track(s) to include.
        tracks: ExportTrackSelection,
        /// Optional frame range `[from_frame, to_frame)` when exporting a selection.
        range: Option<ExportFrameRange>,
        /// Split at pauses.
        split_at_pauses: bool,
        /// Write a YouTube-ready `<name> - chapters.txt` timestamps file alongside exported audio.
        chapter_timestamps: bool,
        /// Optional loudness override.
        loudness_override: Option<StudioLoudnessTarget>,
    },
    /// Cancel an export job.
    CancelExport(String),
    /// Remember a folder the person picked, so the assistant may export there too.
    AllowExportDir(PathBuf),

    // ---- teleprompter (`prompter.rs`) ----
    /// Show or hide the teleprompter in the mixer's place.
    ShowPrompter(bool),
    /// Load a script from text or a file.
    LoadScript {
        /// The text.
        text: Option<String>,
        /// The file.
        path: Option<PathBuf>,
        /// One line per row, no sentence splitting.
        one_line_per_row: bool,
    },
    /// Mode, speed or line.
    PrompterSet {
        /// Mode.
        mode: Option<PrompterMode>,
        /// Words per minute.
        wpm: Option<u16>,
        /// Line index.
        line: Option<usize>,
    },
    /// The next line.
    NextLine,
    /// A new take of the current line.
    RetakeLine,
    /// Read the takes per line of the shown take.
    LineTakes,
    /// Choose a take for a line (one undo step).
    SelectLineTake {
        /// Line id.
        line: String,
        /// Take number, from 1.
        take_no: u32,
    },

    // ---- clean up (`cleanup.rs`) ----
    /// Run an analysis or clean-up tool on the shown take.
    Analyse(StudioAnalysisKind),

    // --- keys ---
    /// Open the key editor (from Settings, or "Keys…" in the studio). Only this window.
    OpenKeys,
    // --- tester ---
    /// Read the audio sources, the devices and the engine's state for the microphone test.
    TesterSources,
    /// Test another source (a device id or `"pw:<node.name>"`, D17.30); the meter stream
    /// follows. Never changes the system's default source or its volume (D17.9).
    TesterSource(String),
    /// Open the meter stream again after it ended ("Try again").
    TesterRetry,
    /// Listening: off, direct or processed with low delay, and Lower delay (D17.32 point 7).
    TesterListen {
        /// What to hear.
        listen: Listen,
        /// Ask for 128 samples instead of 256 (only offered with real-time priority).
        lower_delay: bool,
    },
    /// Clear a tripped acoustic feedback guard on the selected source.
    TesterResetFeedback,
    /// Measure the delay from mouth to ear with a chirp (research 06, 1.6; L3).
    TesterMeasureDelay,
    // --- export ---
    /// Open a folder in the file manager ("Show in folder" after an export).
    ShowInFolder(PathBuf),
    // --- timeline ---
    /// Zoom, scroll, playhead or selection: only this window changes, nothing is sent (except
    /// J/K/L shuttle which sends `StudioPlay` / `StudioPlayStop`).
    Timeline(TimelineCmd),
    /// Audible varispeed scrub while dragging the ruler / playhead (`StudioScrub`).
    Scrub {
        /// Target position in edited frames.
        frame: u64,
        /// Scrub speed multiplier (`-4.0..=4.0`).
        speed: f32,
    },
    // --- cleanup ---
    /// Find, apply or cancel with a Clean up tool (`cleanup.rs`).
    Cleanup(super::cleanup::CleanupAction),
    // --- prompter ---
    /// Go back one line (or leave a waiting manual pause).
    PrevLine,
    /// Open or close the teleprompter's own window (S15). Opening it shows the prompter. Only
    /// this window.
    PrompterWindow(bool),
    /// Fullscreen on or off in that window. Only this window.
    PrompterFullscreen(bool),
    // --- mixer ---
    /// Hold to hear a channel without its processing (research 05, 5.5): only what you hear, the
    /// recording never changes.
    MixerCompare {
        /// Channel id.
        channel: String,
        /// Held down or toggled on.
        on: bool,
    },
    /// Hear only what a stage removes (de-esser, Pop guard, noise reduction), or stop with
    /// `None`. Only what you hear.
    MixerListen {
        /// Channel id.
        channel: String,
        /// The stage, or `None` to stop.
        stage: Option<MixerStage>,
    },
    /// Copy one slot (A or B) to the other as a single undo step.
    MixerCopyAb {
        /// Channel id.
        channel: String,
        /// Source slot to copy from.
        from: MixerSlot,
    },
    /// Save a voice preset from explicit parameter values.
    SaveVoicePresetValues {
        /// Channel id to bind to, or empty for an unbound preset.
        channel: String,
        /// Preset name.
        name: String,
        /// Refuse to overwrite an existing preset.
        create_only: bool,
        /// Parameter values to save.
        values: Vec<nv_ipc::MixerParamValue>,
    },
    /// Restore a recently deleted voice preset from the service.
    RestoreVoicePreset(String),
    // --- edit ---
    /// Cut, split, restore, undo, the history and playback (`edit.rs`).
    EditCmd(super::edit::EditCmd),
    // --- lines ---
    /// Listen to a line's take, stop, show it in the timeline or record the missing lines
    /// (`lines.rs`).
    Lines(super::lines::LinesAction),
    // --- transcript ---
    /// Transcribe, cancel transcription, strike words or restore struck words (`transcript.rs`).
    Transcript(super::transcript::TranscriptAction),
    // --- enhance ---
    /// Enhance voice, preview 10 s, A/B loudness match, strength, and version choice
    /// (`cleanup/enhance.rs`, `versions.rs`).
    Enhance(super::versions::EnhanceAction),
    /// "Apply voice effect…" on the shown take (`apply_fx.rs`).
    ApplyFx(super::apply_fx::ApplyFxAction),
    /// Toggle live "Listen enhanced" auditioning during playback (D17.37).
    ListenEnhanced(bool),
    /// Update live "Listen enhanced" strength immediately during playback.
    ListenEnhancedStrength(f32),
    /// Save a permanent non-destructive enhanced version ("Keep enhanced version").
    KeepEnhancedVersion,
    /// Toggle missing-lines-only mode in the teleprompter.
    PrompterMissingOnly {
        /// Whether to queue only missing lines.
        missing_only: bool,
        /// Optional line index to jump to.
        line: Option<usize>,
        /// Optional take id for missing-lines calculation.
        take: Option<String>,
    },
    // --- chapters ---
    /// Chapter bands and drawer actions (`chapters.rs`).
    Chapters(super::chapters::ChapterAction),
    // --- takes ---
    /// Move a stopped take folder to the freedesktop Trash (`permanent: false`).
    TrashTake(String),
    /// Permanently delete a take ONLY when Trash is unavailable (`permanent: true`).
    TrashTakePermanent(String),
    /// Restore a trashed take back from the freedesktop Trash (Undo).
    RestoreTake {
        /// Take id.
        take: String,
        /// Trash entry name returned by `Response::StudioTakeRemoved`.
        trash_entry: Option<String>,
    },
    // --- new recording ---
    /// "New recording": asks what happens to the shown take, or goes straight to an empty
    /// studio when none is shown (`fresh.rs`). Nothing while a take is open.
    NewRecording,
    /// Put the shown take away (it stays saved) and show an empty studio, ready for Record. No
    /// take is made until Record is pressed.
    CloseTake,
}

impl StudioAction {
    /// What it does, for "Couldn't …" when it is refused.
    pub fn doing(&self) -> &'static str {
        use StudioAction as A;
        match self {
            A::Refresh => "read the studio",
            A::SetVoiceMix(_) => "switch Norse Voice Mix",
            A::OpenLive => "open the Live tab",
            A::Record { .. } => "start recording",
            A::Pause => "pause the recording",
            A::Resume { .. } => "resume the recording",
            A::Stop => "stop the recording",
            A::TransportPlayPause => "play or pause the take",
            A::TransportPlayStop => "stop playback",
            A::ContinueTake { .. } => "continue the take",
            A::Marker { .. } | A::TakeMarker { .. } => "add the marker",
            A::RemoveMarker(_) => "remove the marker",
            A::ConfirmPending(_) => "confirm the request",
            A::RejectPending(_) => "turn the request down",
            A::SetAutoPause(_) => "change automatic pause",
            A::OpenTake(_) => "open the take",
            A::RecoverTake(_) => "repair the take",
            A::Waveform(_) => "read the waveform",
            A::SoundboardHits(_) => "read the soundboard sounds of the take",
            A::SoundboardHitsEdit { .. } => "change the take's mix",
            A::Edit { .. } => "edit the take",
            A::Undo => "undo",
            A::Redo => "redo",
            A::History => "read the history",
            A::RevertAgentSince(_) => "undo the assistant's edits",
            A::MixerSet { .. } | A::MixerStage { .. } | A::MixerControl { .. } => {
                "change the mixer"
            }
            A::MixerAb { .. } => "switch A and B",
            A::MixerUndo => "undo the mixer change",
            A::MixerRedo => "redo the mixer change",
            A::AllowAgentMixer(_) => "change who may use the mixer",
            A::ApplyVoicePreset { .. } => "apply the voice",
            A::SaveVoicePreset { .. } => "save the voice",
            A::RenameVoicePreset { .. } => "rename the voice",
            A::DeleteVoicePreset(_) => "delete the voice",
            A::Export { .. } => "start the export",
            A::CancelExport(_) => "cancel the export",
            A::AllowExportDir(_) => "remember the folder",
            A::ShowPrompter(_) => "show the teleprompter",
            A::LoadScript { .. } => "load the script",
            A::PrompterSet { .. } => "change the teleprompter",
            A::NextLine => "go to the next line",
            A::RetakeLine => "retake the line",
            A::LineTakes => "read the line takes",
            A::SelectLineTake { .. } => "choose the take",
            A::Analyse(_) => "run the tool",
            // --- keys ---
            A::OpenKeys => "open the keys",
            // --- tester ---
            A::TesterSources => "read the microphones",
            A::TesterSource(_) | A::TesterRetry => "test the microphone",
            A::TesterListen { .. } => "change listening",
            A::TesterResetFeedback => "reset the feedback guard",
            A::TesterMeasureDelay => "measure the delay",
            // --- export ---
            A::ShowInFolder(_) => "show the folder",
            // --- timeline ---
            A::Timeline(_) => "move in the timeline",
            A::Scrub { .. } => "scrub the take",
            // --- cleanup ---
            A::Cleanup(c) => c.doing(),
            // --- prompter ---
            A::PrevLine => "go to the previous line",
            A::PrompterWindow(_) => "open the prompter window",
            A::PrompterFullscreen(_) => "switch fullscreen",
            // --- mixer ---
            A::MixerCompare { .. } => "compare",
            A::MixerListen { .. } => "listen to the stage",
            A::MixerCopyAb { .. } => "copy A and B",
            A::SaveVoicePresetValues { .. } => "save the voice",
            A::RestoreVoicePreset(_) => "restore the voice",
            // --- edit ---
            A::EditCmd(c) => c.doing(),
            // --- lines ---
            A::Lines(l) => l.doing(),
            // --- transcript ---
            A::Transcript(t) => t.doing(),
            // --- enhance ---
            A::Enhance(e) => e.doing(),
            A::ApplyFx(a) => a.doing(),
            A::ListenEnhanced(_) => "toggle Listen enhanced",
            A::ListenEnhancedStrength(_) => "update Listen enhanced strength",
            A::KeepEnhancedVersion => "keep enhanced version",
            A::PrompterMissingOnly { .. } => "set the prompter to the missing lines",
            // --- chapters ---
            A::Chapters(c) => c.doing(),
            // --- takes ---
            A::TrashTake(_) | A::TrashTakePermanent(_) => "delete the take",
            A::RestoreTake { .. } => "restore the take",
            // --- new recording ---
            A::NewRecording | A::CloseTake => "start a new recording",
        }
    }

    /// Asked for without the person pressing anything, or harmless when it fails: a refusal is
    /// not shown as a problem.
    pub fn quiet(&self) -> bool {
        matches!(
            self,
            StudioAction::Refresh
                | StudioAction::OpenLive
                | StudioAction::Waveform(_)
                | StudioAction::SoundboardHits(_)
                | StudioAction::ShowPrompter(_)
                | StudioAction::History
                | StudioAction::LineTakes
                | StudioAction::TesterSources
        )
        // --- timeline --- (drag scrub never shows a refusal banner)
        || matches!(self, StudioAction::Scrub { .. })
        // --- edit --- (a refused edit gets one line in the timeline bar, not a notice)
        || matches!(self, StudioAction::EditCmd(c) if c.quiet())
        // --- enhance --- (quiet status refresh and live strength drag)
        || matches!(self, StudioAction::Enhance(e) if e.quiet())
        || matches!(self, StudioAction::ListenEnhancedStrength(_))
        // --- chapters --- (opening drawer or jumping playhead never shows a refusal banner)
        || matches!(self, StudioAction::Chapters(c) if c.quiet())
    }
}

/// The person in the app.
const YOU: StudioCaller = StudioCaller::User;

/// How much later than the live sound every recorded channel comes out: the longest the chain
/// can take, the same for every channel whatever is switched on (the audio engine pads all of
/// them to it). Listening on the low-delay path is not delayed by it (F9).
pub fn recording_delay_ms() -> f32 {
    static MS: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let rate = 48_000u32; // the audio engine's rate (`nv_audio::SAMPLE_RATE`)
        let chain = nv_dsp::Chain::new(rate, &nv_dsp::ChainSettings::bypass_all());
        chain.max_latency() as f32 * 1000.0 / rate as f32
    })
}

impl StudioView {
    /// The take shown in the tracks.
    pub fn shown_take(&self) -> Option<&str> {
        self.take.as_ref().map(|t| t.summary.id.as_str())
    }

    /// The shown take's edit version, for `expect_version`.
    fn version(&self) -> Option<u64> {
        self.take.as_ref().map(|t| t.edits.version)
    }

    /// A take is open: recording, paused or counting in. Only then may the window draw on a timer
    /// (D17.13); the meters keep running while paused (D17.20).
    pub fn is_live(&self) -> bool {
        matches!(
            self.status.state,
            StudioTransportState::CountIn
                | StudioTransportState::Recording
                | StudioTransportState::Paused
        )
    }

    /// True while take playback is actively running in idle.
    pub fn is_playing(&self) -> bool {
        !self.is_live() && self.edit.play.as_ref().is_some_and(|p| !p.paused)
    }

    /// True while playback (playing or engine-paused) is open for `take_id`.
    pub fn is_playing_take(&self, take_id: &str) -> bool {
        !self.is_live() && self.edit.play.as_ref().is_some_and(|p| p.take == take_id)
    }

    /// True while take playback is paused at a valid position in idle.
    pub fn is_playback_paused(&self) -> bool {
        !self.is_live()
            && (self.edit.play.as_ref().is_some_and(|p| p.paused)
                || self.transport.play_paused.as_ref().is_some_and(|p| {
                    self.shown_take() == Some(p.take.as_str())
                        && self.timeline.playhead == p.raw_frame
                        && p.selection == self.selection
                }))
    }

    fn transport_play_pause(&mut self) -> Vec<Request> {
        if let Some(why) = super::edit::play_blocked(self) {
            super::edit::refuse(self, why);
            return Vec::new();
        }
        if self.is_live() {
            return Vec::new();
        }
        let Some(take) = self.take.as_ref() else {
            return Vec::new();
        };
        let take_id = take.summary.id.clone();
        let limit = super::edit::editable_frames(self);
        let axis = super::waveform::Axis::for_take(&take.edits, limit, true);
        let len = axis.len();
        let out = |raw: u64| (axis.to_axis(raw as f64).round() as u64).min(len);

        if let Some(p) = self.edit.play.clone() {
            if !p.paused {
                let now = self.transport.clock_now.max(p.at);
                let at = p.frame(now);
                // What plays goes by the edits it started with; from here on the take's own count.
                let raw = p.raw_frame(at).min(limit);
                let at_ed = out(raw);
                let to_frame = self
                    .transport
                    .play_to_frame
                    .or_else(|| (!p.raw && p.to < p.axis.len()).then_some(p.to))
                    .map(|to| out(p.raw_frame(to)));
                self.timeline.playhead = raw;
                if self.transport.play_start_frame.is_none() {
                    self.transport.play_start_frame = Some(p.raw_frame(p.from).min(limit));
                }
                self.transport.play_paused = Some(PlaybackPause {
                    take: p.take,
                    raw_frame: raw,
                    at_frame: at_ed,
                    to_frame,
                    selection: self.selection.clone(),
                });
                self.edit.play = None;
                self.timeline.shuttle = 0;
                self.timeline.shuttle_jog = false;
                self.timeline.note = None;
                return vec![Request::StudioPlayStop];
            }
            let to_frame = self
                .transport
                .play_to_frame
                .or_else(|| (!p.raw && p.to < p.axis.len()).then_some(p.to))
                .map(|to| out(p.raw_frame(to)));
            self.transport.play_paused = None;
            let from = out(p.raw_frame(p.from));
            return super::edit::play_at_speed(self, from, to_frame, 1.0);
        }

        if let Some(paused) = self.transport.play_paused.take()
            && paused.take == take_id
            && self.timeline.playhead == paused.raw_frame
            && paused.selection == self.selection
            && out(paused.raw_frame) < len
        {
            // By the edits as they are now: someone may have cut before it meanwhile.
            let to = match &self.selection {
                Some(sel) => paused.to_frame.map(|_| out(sel.to)),
                None => paused.to_frame,
            };
            let from = out(paused.raw_frame);
            if to.is_none_or(|to| from < to) {
                self.transport.play_to_frame = to;
                return super::edit::play_at_speed(self, from, to, 1.0);
            }
        }

        let (start_raw, from_ed, to_ed) = if let Some(sel) = self.selection.as_ref() {
            let from_ed = out(sel.from);
            let to_ed = out(sel.to);
            if to_ed <= from_ed || from_ed >= len {
                super::edit::refuse(self, "There is nothing left to play there: it is all cut.");
                return Vec::new();
            }
            (sel.from.min(limit), from_ed, Some(to_ed))
        } else {
            if len == 0 {
                super::edit::refuse(self, "There is nothing left to play there: it is all cut.");
                return Vec::new();
            }
            let at_ed = out(self.timeline.playhead);
            if at_ed >= len {
                (0, 0, None)
            } else {
                (self.timeline.playhead.min(limit), at_ed, None)
            }
        };
        self.transport.play_start_frame = Some(start_raw);
        self.transport.play_to_frame = to_ed;
        super::edit::play_at_speed(self, from_ed, to_ed, 1.0)
    }

    fn transport_play_stop(&mut self) -> Vec<Request> {
        if self.is_live() {
            return Vec::new();
        }
        let origin = self.transport.play_start_frame.take();
        self.transport.play_to_frame = None;
        self.transport.play_paused = None;
        let reqs = if self.edit.play.is_some() {
            super::edit::requests(self, super::edit::EditCmd::Stop)
        } else {
            self.timeline.shuttle = 0;
            self.timeline.shuttle_jog = false;
            self.timeline.note = None;
            Vec::new()
        };
        if let Some(start) = origin {
            let limit = super::edit::editable_frames(self);
            self.timeline.playhead = start.min(limit);
        }
        reqs
    }

    /// The recording position at egui time `now`: the service's position, run on by the clock
    /// while recording (the service sends it about once a second).
    pub fn position_secs(&self, now: f64) -> f64 {
        let base = self.status.position_secs;
        if self.status.state == StudioTransportState::Recording {
            base + (now - self.status_at).max(0.0)
        } else {
            base
        }
    }

    /// The count-in of the open take in seconds, from when it is over until the service has cut it
    /// (at the first pause or stop): it is as good as cut, and must not be counted until then.
    pub(super) fn count_in_cut(&self) -> Option<f64> {
        let id = self.status.take_id.as_deref()?;
        let known = self
            .take
            .as_ref()
            .is_some_and(|t| t.summary.id == id && t.edits.version > 0);
        let recorded = self.is_live() && self.status.state != StudioTransportState::CountIn;
        self.transport
            .count_in
            .as_ref()
            .filter(|(take, _)| recorded && !known && take == id)
            .map(|(_, secs)| *secs)
    }

    /// The time of the open take at egui time `now`, as the tracks show it: in Edited without the
    /// count-in and what else is cut, so the clock and the ruler say the same.
    pub fn recording_secs(&self, now: f64) -> f64 {
        let at = self.position_secs(now);
        if !self.timeline.edited {
            return at;
        }
        if let Some(secs) = super::timeline::head_shown(self, now) {
            return secs;
        }
        (at - self.count_in_cut().unwrap_or(0.0)).max(0.0)
    }

    /// The meter readings of a channel (or `"mix"`).
    pub fn meter(&self, channel: &str) -> Option<&MixerChannelMeters> {
        self.meters.iter().find(|m| m.channel == channel)
    }

    /// The requests that read everything (the tab opened).
    pub fn refresh_requests() -> Vec<Request> {
        vec![
            Request::StudioStatus,
            Request::StudioListTakes,
            Request::StudioMixerGet,
            Request::StudioMixerMeters { seconds: None },
            Request::StudioVoicePresets,
            Request::StudioGetScript,
            Request::StudioExportPresets,
            Request::StudioExportKnownDirs,
            Request::VoiceMixStatus,
        ]
    }

    /// What goes out on each live frame ([`LIVE_INTERVAL`]) while a take is open.
    pub fn live_requests(&self) -> Vec<Request> {
        vec![Request::StudioMixerMeters { seconds: None }]
    }

    /// The requests for an action, after its local part is done (the teleprompter shows at once,
    /// before the service answers). Empty when there is nothing to send, for example an edit
    /// with no take shown.
    pub fn requests_for(&mut self, action: StudioAction) -> Vec<Request> {
        use StudioAction as A;
        let take = self.shown_take().map(str::to_owned);
        let version = self.version();
        let on_take = |make: &dyn Fn(String) -> Request| -> Vec<Request> {
            take.clone().map(make).into_iter().collect()
        };
        // --- mixer --- (remembers what this window asked to change, so it is not marked as
        // the assistant's)
        self.mixer_asked(&action);
        // --- edit --- (where Ctrl+Z goes: the region used last)
        super::edit::noted(self, &action);
        match action {
            A::Refresh => Self::refresh_requests(),
            A::SetVoiceMix(on) => vec![Request::VoiceMixSet { on }],
            A::OpenLive => Vec::new(),
            A::Record {
                name,
                count_in_secs,
            } => vec![Request::StudioStart {
                name,
                sources: Vec::new(),
                count_in_secs,
                by: YOU,
                confirm_token: None,
            }],
            A::Pause => vec![Request::StudioPause {
                by: YOU,
                reason: None,
            }],
            A::Resume {
                mode,
                pick_up_from,
                preroll_secs,
            } => vec![Request::StudioResume {
                mode,
                pick_up_from,
                preroll_secs,
                by: YOU,
                confirm_token: None,
            }],
            A::Stop => vec![Request::StudioStop { by: YOU }],
            A::TransportPlayPause => self.transport_play_pause(),
            A::TransportPlayStop => self.transport_play_stop(),
            A::ContinueTake { take, allow_edited } => vec![Request::StudioContinueTake {
                take,
                allow_edited,
                by: YOU,
                confirm_token: None,
            }],
            A::Marker { label, kind } => vec![Request::StudioRecordMarker {
                label,
                kind,
                by: YOU,
            }],
            A::ConfirmPending(id) => vec![Request::StudioConfirmPending {
                id,
                confirm_token: None,
            }],
            A::RejectPending(id) => vec![Request::StudioRejectPending { id, reason: None }],
            A::SetAutoPause(config) => vec![Request::StudioSetAutoPause { config }],
            A::OpenTake(take) => {
                self.fresh.blank = false;
                vec![Request::StudioGetTake { take }]
            }
            A::RecoverTake(take) => {
                self.fresh.blank = false;
                vec![Request::StudioRecoverTake { take }]
            }
            A::Waveform(ask) => vec![ask.request()],
            A::SoundboardHits(take) => vec![Request::StudioListSoundboardHits { take }],
            A::SoundboardHitsEdit {
                take,
                remove,
                restore,
                undo,
            } => {
                self.soundboard_hits.started(&take);
                vec![Request::StudioSoundboardHitsEdit {
                    take,
                    remove,
                    restore,
                    undo,
                    wait: false,
                    by: YOU,
                }]
            }
            A::TakeMarker {
                at_frame,
                label,
                kind,
            } => on_take(&|take| Request::StudioAddTakeMarker {
                take,
                at_frame,
                label: label.clone(),
                kind,
                by: YOU,
            }),
            A::RemoveMarker(id) => on_take(&|take| Request::StudioRemoveTakeMarker {
                take,
                id: id.clone(),
                by: YOU,
            }),
            A::Edit { ops, label } => on_take(&|take| Request::StudioEditApply {
                take,
                ops: ops.clone(),
                by: YOU,
                label: label.clone(),
                expect_version: version,
            }),
            A::Undo => on_take(&|take| Request::StudioEditUndo {
                take,
                by: None,
                expect_version: version,
            }),
            A::Redo => on_take(&|take| Request::StudioEditRedo {
                take,
                expect_version: version,
            }),
            A::History => on_take(&|take| Request::StudioEditHistory { take }),
            A::RevertAgentSince(since_step) => {
                on_take(&|take| Request::StudioEditRevertAgentSince {
                    take,
                    since_step,
                    expect_version: version,
                })
            }
            A::MixerSet {
                channel,
                param,
                value,
            } => vec![Request::StudioMixerSet {
                channel,
                param,
                value,
                by: YOU,
            }],
            A::MixerStage {
                channel,
                stage,
                enabled,
            } => vec![Request::StudioMixerSetStage {
                channel,
                stage,
                enabled,
                by: YOU,
            }],
            A::MixerControl {
                channel,
                fader_db,
                pan,
                mute,
                solo,
            } => vec![Request::StudioMixerSetControl {
                channel,
                fader_db,
                pan,
                mute,
                solo,
                by: YOU,
            }],
            A::MixerAb { channel, slot } => vec![Request::StudioMixerSelectAb {
                channel,
                slot,
                by: YOU,
            }],
            A::MixerUndo => vec![Request::StudioMixerUndo { by: None }],
            A::MixerRedo => vec![Request::StudioMixerRedo],
            A::AllowAgentMixer(allow) => vec![Request::StudioSetAgentMixerInRecording { allow }],
            A::ApplyVoicePreset { channel, preset } => vec![Request::StudioApplyVoicePreset {
                channel,
                preset,
                by: YOU,
            }],
            A::SaveVoicePreset {
                channel,
                name,
                create_only,
            } => vec![Request::StudioSaveVoicePreset {
                channel,
                name,
                create_only,
                by: YOU,
                values: None,
            }],
            A::RenameVoicePreset { id, name } => {
                vec![Request::StudioRenameVoicePreset { id, name }]
            }
            A::DeleteVoicePreset(id) => vec![Request::StudioDeleteVoicePreset { id }],
            A::Export {
                preset,
                format,
                what,
                target_dir,
                edited,
                base_name,
                conflict,
                tracks,
                range,
                split_at_pauses,
                chapter_timestamps,
                loudness_override,
                enhanced,
            } => on_take(&|take| Request::StudioExportStart {
                take,
                preset: preset.clone(),
                format,
                what,
                target_dir: target_dir.clone(),
                edited,
                by: YOU,
                base_name: base_name.clone(),
                conflict: Some(conflict),
                tracks: Some(tracks.clone()),
                range,
                split_at_pauses,
                loudness_override,
                chapter_timestamps,
                enhanced,
            }),
            A::CancelExport(job_id) => vec![Request::StudioExportCancel { job_id }],
            A::AllowExportDir(dir) => vec![Request::StudioExportAllowDir { dir }],
            A::ShowPrompter(visible) => {
                self.layout.prompter = visible;
                self.prompter.visible = visible;
                vec![Request::StudioPrompterSet {
                    mode: None,
                    wpm: None,
                    line: None,
                    visible: Some(visible),
                    missing_only: None,
                    take: None,
                    by: YOU,
                }]
            }
            A::LoadScript {
                text,
                path,
                one_line_per_row,
            } => vec![Request::StudioLoadScript {
                text,
                path,
                one_line_per_row,
                by: YOU,
            }],
            A::PrompterSet { mode, wpm, line } => vec![Request::StudioPrompterSet {
                mode,
                wpm,
                line,
                visible: None,
                missing_only: None,
                take: None,
                by: YOU,
            }],
            A::NextLine => vec![Request::StudioNextLine { by: YOU }],
            A::RetakeLine => vec![Request::StudioRetakeLine { by: YOU }],
            A::LineTakes => on_take(&|take| Request::StudioListLineTakes { take }),
            A::SelectLineTake { line, take_no } => on_take(&|take| Request::StudioSelectLineTake {
                take,
                line: line.clone(),
                take_no,
                by: YOU,
                expect_version: version,
            }),
            A::Analyse(kind) => on_take(&|take| Request::StudioAnalyse {
                take,
                kind: kind.clone(),
                by: YOU,
                expect_version: version,
            }),
            // --- keys ---
            A::OpenKeys => {
                self.keys.editor.open();
                Vec::new()
            }
            // --- tester ---
            A::TesterSources => {
                self.tester.loaded = true;
                vec![
                    Request::AudioSources,
                    Request::AudioStatus,
                    Request::Devices,
                ]
            }
            A::TesterSource(source) => {
                if self.tester.selected.as_deref() != Some(source.as_str()) {
                    self.tester.meters.clear();
                    self.tester.loop_state = LoopState::Idle;
                }
                self.tester.selected = Some(source);
                self.tester.ended = None;
                Vec::new()
            }
            A::TesterRetry => {
                self.tester.ended = None;
                Vec::new()
            }
            A::TesterListen {
                listen,
                lower_delay,
            } => {
                let Some(device) = self.tester.selected.clone() else {
                    return Vec::new();
                };
                let mon = self.tester.monitor(&device);
                let (enabled, mode) = match listen {
                    Listen::Off => (false, mon.map_or(MonitorMode::Direct, |m| m.mode)),
                    Listen::Direct => (true, MonitorMode::Direct),
                    Listen::ProcessedLowDelay => (true, MonitorMode::ProcessedLowLatency),
                };
                let level_db = mon.map_or(-20.0, |m| m.level_db);
                let headphones_confirmed =
                    self.tester.headphones_confirmed || mon.is_some_and(|m| m.headphones_confirmed);
                vec![Request::MonitorSet {
                    device,
                    enabled,
                    mode,
                    level_db,
                    headphones_confirmed,
                    sink: None,
                    lower_delay,
                }]
            }
            A::TesterResetFeedback => match self.tester.selected.clone() {
                Some(device) => vec![Request::MonitorResetFeedback { device }],
                None => Vec::new(),
            },
            A::TesterMeasureDelay => {
                let Some(device) = self.tester.selected.clone() else {
                    return Vec::new();
                };
                let mon = self.tester.monitor(&device);
                let headphones_confirmed =
                    self.tester.headphones_confirmed || mon.is_some_and(|m| m.headphones_confirmed);
                let lower_delay = mon
                    .and_then(|m| m.requested_quantum)
                    .or(self.tester.timing.quantum)
                    == Some(128);
                vec![Request::LoopMeasure {
                    device,
                    sink: None,
                    headphones_confirmed,
                    lower_delay,
                }]
            }
            // --- export ---
            A::ShowInFolder(dir) => {
                super::export::reveal(&dir);
                Vec::new()
            }
            // --- timeline ---
            A::Timeline(cmd) => super::timeline::requests(self, cmd),
            A::Scrub { frame, speed } => super::timeline::scrub_requests(self, frame, speed),
            // --- cleanup ---
            A::Cleanup(c) => super::cleanup::requests(self, c),
            // --- prompter ---
            A::PrevLine => vec![Request::StudioPrevLine { by: YOU }],
            A::PrompterWindow(open) => {
                self.prompter_ui.window = open;
                self.prompter_ui.fullscreen &= open;
                if open && !self.layout.prompter {
                    return self.requests_for(A::ShowPrompter(true));
                }
                Vec::new()
            }
            A::PrompterFullscreen(on) => {
                self.prompter_ui.fullscreen = on && self.prompter_ui.window;
                Vec::new()
            }
            // --- mixer ---
            A::MixerCompare { channel, on } => vec![Request::StudioMixerCompare { channel, on }],
            A::MixerListen { channel, stage } => {
                vec![Request::StudioMixerListen { channel, stage }]
            }
            A::MixerCopyAb { channel, from } => vec![Request::StudioMixerCopyAb {
                channel,
                from,
                by: YOU,
            }],
            A::SaveVoicePresetValues {
                channel,
                name,
                create_only,
                values,
            } => vec![Request::StudioSaveVoicePreset {
                channel,
                name,
                create_only,
                by: YOU,
                values: Some(values),
            }],
            A::RestoreVoicePreset(id) => vec![Request::StudioRestoreVoicePreset { id }],
            // --- edit ---
            A::EditCmd(c) => {
                let limit = super::edit::editable_frames(self);
                match &c {
                    super::edit::EditCmd::Stop => self.clear_transport_playback(),
                    super::edit::EditCmd::PlaySelection => {
                        if let Some(sel) = self.selection.as_ref() {
                            self.transport.play_start_frame = Some(sel.from.min(limit));
                            self.transport.play_paused = None;
                        }
                    }
                    super::edit::EditCmd::PlayStop if self.edit.play.is_none() => {
                        self.transport.play_start_frame = Some(self.timeline.playhead.min(limit));
                        self.transport.play_to_frame = None;
                        self.transport.play_paused = None;
                    }
                    super::edit::EditCmd::PlayAround { from, .. } => {
                        self.transport.play_start_frame = Some((*from).min(limit));
                        self.transport.play_paused = None;
                    }
                    _ => {}
                }
                super::edit::requests(self, c)
            }
            // --- lines ---
            A::Lines(l) => super::lines::requests(self, l),
            // --- transcript ---
            A::Transcript(t) => super::transcript::requests(self, t),
            // --- enhance ---
            A::ApplyFx(a) => super::apply_fx::requests(self, a),
            A::Enhance(e) => {
                let is_strength = match &e {
                    super::versions::EnhanceAction::SetStrength(s) => Some(*s),
                    _ => None,
                };
                let mut out = super::versions::requests(self, e);
                if let Some(s) = is_strength
                    && self.listen_enhanced
                    && let Some(t) = take
                {
                    out.push(Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                        job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                            take: t,
                            enabled: true,
                            strength: Some(s.clamp(0.0, 1.0)),
                        },
                        by: YOU,
                    }));
                }
                out
            }
            A::ListenEnhanced(on) => {
                self.listen_enhanced = on;
                if !on {
                    self.listen_enhanced_warning = None;
                }
                if on {
                    let Some(t) = take else {
                        self.listen_enhanced = false;
                        self.listen_enhanced_take = None;
                        return Vec::new();
                    };
                    self.listen_enhanced_take = Some(t.clone());
                    vec![Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                        job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                            take: t,
                            enabled: true,
                            strength: Some(self.enhance.strength.clamp(0.0, 1.0)),
                        },
                        by: YOU,
                    })]
                } else {
                    let prev_take = self
                        .listen_enhanced_take
                        .take()
                        .or(take)
                        .unwrap_or_default();
                    vec![Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                        job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                            take: prev_take,
                            enabled: false,
                            strength: Some(self.enhance.strength.clamp(0.0, 1.0)),
                        },
                        by: YOU,
                    })]
                }
            }
            A::ListenEnhancedStrength(s) => {
                let s = if s.is_finite() {
                    s.clamp(0.0, 1.0)
                } else {
                    super::versions::DEFAULT_ENHANCE_STRENGTH
                };
                self.enhance.strength = s;
                if !self.listen_enhanced {
                    return Vec::new();
                }
                let Some(t) = take else {
                    return Vec::new();
                };
                vec![Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                    job: nv_ipc::ProcessingJobSpec::ListenEnhanced {
                        take: t,
                        enabled: true,
                        strength: Some(s),
                    },
                    by: YOU,
                })]
            }
            A::KeepEnhancedVersion => {
                super::versions::requests(self, super::versions::EnhanceAction::EnhanceTake)
            }
            A::PrompterMissingOnly {
                missing_only,
                line,
                take,
            } => vec![Request::StudioPrompterSet {
                mode: None,
                wpm: None,
                line,
                visible: None,
                missing_only: Some(missing_only),
                take,
                by: YOU,
            }],
            // --- chapters ---
            A::Chapters(c) => super::chapters::requests(self, c),
            // --- takes ---
            A::TrashTake(take) => vec![Request::StudioTrashTake {
                take,
                permanent: false,
            }],
            A::TrashTakePermanent(take) => vec![Request::StudioTrashTake {
                take,
                permanent: true,
            }],
            A::RestoreTake { take, trash_entry } => {
                self.fresh.blank = false;
                vec![Request::StudioRestoreTake { take, trash_entry }]
            }
            // --- new recording ---
            A::NewRecording => super::fresh::ask(self),
            A::CloseTake => self.close_take(),
        }
    }

    /// "New recording": the shown take goes out of view (it stays saved, and under Takes…),
    /// what plays stops, and the studio stays empty until Record or another take is opened.
    /// The script and the teleprompter stay as they are.
    pub(super) fn close_take(&mut self) -> Vec<Request> {
        if self.is_live() {
            return Vec::new();
        }
        let out = if self.edit.play.is_some() {
            super::edit::stop(self)
        } else {
            Vec::new()
        };
        self.take = None;
        self.history = None;
        self.analysis = None;
        self.selection = None;
        self.clear_transport_playback();
        self.fresh.blank = true;
        self.fresh.dialog = None;
        if self.sheet == Some(Sheet::Export) {
            self.sheet = None;
        }
        out
    }

    /// A new status. Returns what to read next: the take, when another one is open now.
    fn set_status(&mut self, status: StudioStatus, now: f64) -> Vec<Request> {
        let old = std::mem::replace(&mut self.status, status);
        let was = old.state;
        self.status_at = now;
        if self.is_live() {
            // --- new recording --- (Record ends the empty studio: the new take is shown)
            self.fresh.blank = false;
            self.clear_transport_playback();
            if was != StudioTransportState::CountIn
                && let (StudioTransportState::CountIn, Some(id), Some(left)) = (
                    self.status.state,
                    &self.status.take_id,
                    self.status.count_in_left_secs,
                )
            {
                // Where the count-in ends in the take, to a tenth: the news is a moment old.
                let ends = self.status.position_secs + f64::from(left);
                self.transport.count_in = Some((id.clone(), (ends * 10.0).round() / 10.0));
            }
            if let Some(id) = &self.status.take_id
                && !self.transport.recorded.contains(id)
            {
                self.transport.recorded.push(id.clone());
            }
        }
        // --- mixer --- (a recording started from the command line or by the assistant can use a
        // microphone that had no strip; the service makes one, but only answers with it)
        let mut ask = Vec::new();
        if old.sources != self.status.sources && self.source_without_strip() {
            ask.push(Request::StudioMixerGet);
        }
        // Recording makes cuts of its own (the count-in, a pre-roll, a retake) without an edit
        // event; whoever paused or stopped it, they are in the take now.
        let settled = was != self.status.state
            && matches!(
                self.status.state,
                StudioTransportState::Paused | StudioTransportState::Stopped
            );
        // Another take is shown only when the service has another take: the same news again must
        // not take the person away from the take they opened since.
        let another = self.take.is_none() || self.is_live() || old.take_id != self.status.take_id;
        if self.fresh.blank {
            return ask;
        }
        if let Some(id) = &self.status.take_id
            && (settled || (another && self.shown_take() != Some(id.as_str())))
        {
            ask.push(Request::StudioGetTake { take: id.clone() });
        }
        ask
    }

    /// Whether a microphone in use has no mixer strip here (a receiver in Split has two, named
    /// after it).
    fn source_without_strip(&self) -> bool {
        self.status.sources.iter().any(|source| {
            !self.mixer.channels.iter().any(|c| {
                let rest = c.channel.strip_prefix(source.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        })
    }

    fn add_pending(&mut self, p: PendingConfirmation) {
        match self.status.pending.iter_mut().find(|x| x.id == p.id) {
            Some(x) => *x = p,
            None => self.status.pending.push(p),
        }
    }

    fn resolve_pending(&mut self, id: &str) {
        self.status.pending.retain(|p| p.id != id);
    }

    fn add_marker(&mut self, take: Option<&str>, marker: StudioMarker) {
        let Some(t) = self.take.as_mut() else { return };
        if take.is_some_and(|id| id != t.summary.id) {
            return;
        }
        if !t.markers.iter().any(|m| m.id == marker.id) {
            t.markers.push(marker);
            t.markers.sort_by_key(|m| m.frame);
            t.summary.marker_count = t.markers.len();
        }
    }

    fn upsert_take(&mut self, take: StudioTakeSummary) {
        if let Some(t) = self.take.as_mut()
            && t.summary.id == take.id
        {
            t.summary = take.clone();
        }
        match self.takes.iter_mut().find(|t| t.id == take.id) {
            Some(t) => *t = take,
            None => {
                self.takes.insert(0, take);
                self.takes.sort_by(|a, b| {
                    b.started_iso
                        .cmp(&a.started_iso)
                        .then_with(|| b.id.cmp(&a.id))
                });
            }
        }
    }

    fn remove_take(&mut self, take: &str) -> Vec<Request> {
        self.takes.retain(|t| t.id != take);
        if self
            .takes_ui
            .confirm
            .as_ref()
            .is_some_and(|c| c.take_id == take)
        {
            self.takes_ui.confirm = None;
        }
        if self.status.take_id.as_deref() == Some(take) {
            self.status.take_id = None;
            self.status.take_name = None;
            self.status.take_dir = None;
            self.status.position_frames = 0;
            self.status.position_secs = 0.0;
            if self.status.state == StudioTransportState::Stopped {
                self.status.state = StudioTransportState::Idle;
            }
        }
        if self.shown_take() == Some(take) {
            self.take = None;
            self.history = None;
            self.analysis = None;
            self.selection = None;
            self.clear_transport_playback();
            if let Some(next) = self.takes.first().filter(|_| !self.fresh.blank) {
                return vec![Request::StudioGetTake {
                    take: next.id.clone(),
                }];
            }
        }
        Vec::new()
    }

    fn upsert_job(&mut self, job: ExportJobStatus) {
        // --- export --- (which job is the dialog's)
        self.export_ui.job_updated(&job);
        match self.exports.iter_mut().find(|j| j.job_id == job.job_id) {
            Some(j) => *j = job,
            None => self.exports.push(job),
        }
    }

    fn param_mut(&mut self, channel: &str, param: &str) -> Option<&mut MixerParam> {
        let params = if channel == "mix" {
            &mut self.mixer.mix_params
        } else {
            &mut self
                .mixer
                .channels
                .iter_mut()
                .find(|c| c.channel == channel)?
                .params
        };
        params.iter_mut().find(|p| p.id == param)
    }

    fn set_script(&mut self, script: Option<StudioScript>) {
        self.layout.lines = script.is_some();
        self.prompter.loaded = script.is_some();
        self.script = script;
    }

    fn set_prompter(&mut self, state: PrompterState) {
        self.layout.prompter = state.visible;
        self.prompter = state;
    }

    fn apply_listen_enhanced_resp(&mut self, resp: &Response) {
        match resp {
            Response::Processing(r) => {
                self.listen_enhanced = r.status.listen_enhanced;
                self.listen_enhanced_take = r.status.listen_enhanced_take.clone();
                if let Some(s) = r.status.listen_enhanced_strength {
                    self.enhance.strength = s.clamp(0.0, 1.0);
                }
                self.listen_enhanced_warning = r.status.listen_enhanced_warning.clone();
            }
            Response::ProcessingJob(r) if r.job.kind == nv_ipc::ProcessingKind::ListenEnhanced => {
                self.apply_listen_job(&r.job);
            }
            Response::Error { .. } if self.listen_enhanced => {
                // Only clear if not playing (refusal of ListenEnhanced handled by banner).
            }
            _ => {}
        }
    }

    fn apply_listen_enhanced_event(&mut self, ev: &Event) {
        match ev {
            Event::ProcessingProgress(e)
            | Event::ProcessingDone(e)
            | Event::ProcessingFailed(e)
                if e.job.kind == nv_ipc::ProcessingKind::ListenEnhanced =>
            {
                self.apply_listen_job(&e.job);
            }
            _ => {}
        }
    }

    fn apply_listen_job(&mut self, job: &nv_ipc::ProcessingJobStatus) {
        let on = job.version.as_deref() == Some("enhanced")
            && !matches!(
                job.state,
                nv_ipc::ProcessingState::Cancelled | nv_ipc::ProcessingState::Failed
            );
        self.listen_enhanced = on;
        self.listen_enhanced_take = on.then(|| job.take.clone());
        if let Some(s) = job.strength {
            self.enhance.strength = s.clamp(0.0, 1.0);
        }
        self.listen_enhanced_warning = if on {
            job.note.clone().or_else(|| job.error.clone())
        } else {
            None
        };
    }

    fn sync_listen_playback_state(&mut self, state: &nv_ipc::PlaybackState) {
        if state.state == PlaybackStatus::Stopped {
            if self.listen_enhanced_warning.as_deref() == Some(nv_ipc::worker::LISTEN_LAG_WARNING) {
                self.listen_enhanced_warning = None;
            }
            return;
        }
        if self.listen_enhanced {
            let lag = state
                .warnings
                .iter()
                .find(|w| w.as_str() == nv_ipc::worker::LISTEN_LAG_WARNING)
                .cloned();
            if lag.is_some() {
                self.listen_enhanced_warning = lag;
            } else if self.listen_enhanced_warning.as_deref()
                == Some(nv_ipc::worker::LISTEN_LAG_WARNING)
            {
                self.listen_enhanced_warning = None;
            }
        }
    }

    fn set_edits(&mut self, take: &str, edits: StudioEditState) {
        if let Some(t) = self.take.as_mut()
            && t.summary.id == take
        {
            t.summary.edited_frames = edits.edited_frames;
            t.summary.edits_version = Some(edits.version);
            t.edits = edits;
        }
    }

    /// The service answered. Returns follow-up requests (for example the take, once the list is
    /// in and none is shown yet).
    pub fn apply(&mut self, resp: Response, now: f64) -> Vec<Request> {
        // --- cleanup --- (what a tool found, and its Apply's outcome)
        self.cleanup.heard(&resp, self.version());
        // --- lines --- (what plays)
        super::lines::heard(self, &resp);
        // --- transcript --- (transcription jobs and reloading transcript.json)
        super::transcript::heard(self, &resp);
        // --- enhance --- (Enhance jobs, preview playback, and track versions)
        let mut enhance_follow = super::versions::heard(self, &resp);
        enhance_follow.extend(super::apply_fx::heard(self, &resp));
        self.apply_listen_enhanced_resp(&resp);
        if let Response::PlaybackState { state } = &resp {
            self.sync_listen_playback_state(state);
            if state.state == PlaybackStatus::Stopped && self.transport.play_paused.is_none() {
                self.clear_transport_playback();
            }
        }
        // --- edit --- (playback, a refused edit, and stepping through the history)
        if let Some(mut more) = super::edit::heard(self, &resp, now) {
            more.extend(enhance_follow);
            return more;
        }
        match resp {
            Response::StudioStatus { status } | Response::StudioTransport { status } => {
                return self.set_status(status, now);
            }
            Response::StudioPending { pending } => self.add_pending(pending),
            Response::StudioPendingList { pending } => self.status.pending = pending,
            // --- soundboard ---
            Response::StudioSoundboardHits {
                take,
                rate,
                hits,
                can_undo,
            } => {
                self.soundboard_hits.arrived(take, rate, hits, can_undo);
            }
            Response::StudioSoundboardHitsJob { job_id, .. } => {
                self.soundboard_hits.job_started(job_id);
            }
            Response::StudioPendingResolved { pending, status } => {
                self.resolve_pending(&pending.id);
                if let Some(s) = status {
                    return self.set_status(s, now);
                }
            }
            Response::StudioMarkerAdded { marker } => {
                let live = self.status.take_id.clone();
                self.add_marker(live.as_deref(), marker);
            }
            Response::StudioTakes { takes } => {
                self.takes = takes;
                if self.take.is_none() && !self.fresh.blank {
                    let pick = self
                        .status
                        .take_id
                        .clone()
                        .or_else(|| self.takes.first().map(|t| t.id.clone()));
                    if let Some(take) = pick {
                        return vec![Request::StudioGetTake { take }];
                    }
                }
            }
            Response::StudioTake { take } => {
                // --- new recording --- (a late answer, a rename, keeps the studio empty)
                if self.fresh.blank {
                    self.upsert_take(take.summary.clone());
                    return enhance_follow;
                }
                let mut follow = enhance_follow;
                if self.shown_take() != Some(take.summary.id.as_str()) {
                    // What plays belongs to the take that goes away.
                    if self.edit.play.is_some() {
                        follow.extend(super::edit::stop(self));
                    }
                    self.history = None;
                    self.analysis = None;
                    self.clear_transport_playback();
                }
                self.upsert_take(take.summary.clone());
                self.take = Some(take);
                return follow;
            }
            Response::StudioTakeRemoved {
                take,
                trash_path,
                trash_entry,
                permanent,
            } => {
                let name = self
                    .takes
                    .iter()
                    .find(|t| t.id == take)
                    .map(|t| t.name.clone())
                    .or_else(|| {
                        self.take
                            .as_ref()
                            .filter(|t| t.summary.id == take)
                            .map(|t| t.summary.name.clone())
                    })
                    .unwrap_or_else(|| take.clone());
                let follow = self.remove_take(&take);
                if !permanent {
                    self.takes_ui.trashed = Some(super::takes::TrashedBanner {
                        take_id: take,
                        name,
                        trash_path,
                        trash_entry,
                        at: now,
                    });
                }
                return follow;
            }
            Response::StudioTrashUnavailable { take, reason } => {
                if let Some(d) = self.takes_ui.confirm.as_mut()
                    && d.take_id == take
                {
                    d.trash_unavailable = Some(reason);
                    d.confirm_permanent = false;
                    d.error = None;
                } else if let Some(summary) = self
                    .takes
                    .iter()
                    .find(|t| t.id == take)
                    .cloned()
                    .or_else(|| {
                        self.take
                            .as_ref()
                            .filter(|t| t.summary.id == take)
                            .map(|t| t.summary.clone())
                    })
                {
                    self.takes_ui.open_confirm(&summary);
                    if let Some(d) = self.takes_ui.confirm.as_mut() {
                        d.trash_unavailable = Some(reason);
                    }
                }
            }
            Response::StudioWaveform {
                take,
                track,
                from_frame,
                to_frame,
                bins,
            } => {
                // --- timeline --- (the peak cache keeps what it asked for; the answers normally
                // come to `on_waveform`)
                self.timeline
                    .cache
                    .arrived(&take, &track, from_frame, to_frame, &bins);
            }
            Response::StudioEditApplied { take, applied } => {
                if self.shown_take() == Some(take.as_str()) {
                    if let Some(t) = self.take.as_mut() {
                        t.edits.version = applied.version;
                        t.edits.edited_frames = applied.edited_frames;
                    }
                    // The cuts and parts themselves come with the take.
                    return vec![Request::StudioGetTake { take }];
                }
            }
            Response::StudioEditHistory {
                take,
                version: _,
                cursor,
                steps,
                state,
            } => {
                self.set_edits(&take, state);
                self.history = Some(EditHistory {
                    take,
                    cursor,
                    steps,
                });
            }
            Response::StudioMixerState { state } => {
                self.mixer = state;
                self.mixer_ui.sync(&self.mixer, now);
            }
            Response::StudioMixerMeters { channels } => self.meters = channels,
            Response::StudioMixerParamSet {
                channel,
                param,
                value,
                step_id: _,
            } => {
                if let Some(p) = self.param_mut(&channel, &param) {
                    p.value = value;
                }
            }
            Response::StudioMixerAbChanged { channel, slot } => {
                if let Some(c) = self
                    .mixer
                    .channels
                    .iter_mut()
                    .find(|c| c.channel == channel)
                {
                    c.slot = slot;
                }
            }
            Response::StudioVoicePresets { presets } => self.presets = presets,
            Response::StudioVoicePresetSaved { preset } => {
                match self.presets.iter_mut().find(|p| p.id == preset.id) {
                    Some(p) => *p = preset,
                    None => self.presets.push(preset),
                }
            }
            Response::StudioVoicePresetDeleted { id } => self.presets.retain(|p| p.id != id),
            Response::StudioExportPresets { presets } => self.export_presets = presets,
            Response::StudioExportJob { job } => self.upsert_job(job),
            Response::StudioExportDirs { dirs } => self.export_dirs = dirs,
            Response::StudioScript { script, prompter } => {
                self.set_script(script);
                self.set_prompter(prompter);
            }
            Response::StudioPrompter { state } => self.set_prompter(state),
            Response::StudioLineTakes { take, lines } => self.set_line_takes(&take, lines),
            Response::StudioAnalysis { result } => {
                let reload = result.applied.is_some()
                    || result.findings.iter().any(|f| f.id == "rt-capture");
                let take = result.take.clone();
                self.analysis = Some(result);
                if reload && self.shown_take() == Some(take.as_str()) {
                    return vec![Request::StudioGetTake { take }];
                }
            }
            // --- tester ---
            Response::AudioSources { sources } => {
                self.tester.sources = sources;
                self.tester.pick_default();
            }
            Response::AudioStatus { status } => self.tester.set_audio(status),
            Response::VoiceMix { status } => self.voice_mix = status,
            Response::MonitorStatus { status } => self.tester.set_monitor(status),
            Response::LoopMeasured {
                latency_ms,
                sample_rate,
                actual_quantum,
                confidence,
                peak_snr_db,
                warnings,
            } => {
                self.tester.loop_state = LoopState::Done(LoopResult {
                    latency_ms,
                    sample_rate,
                    quantum: actual_quantum,
                    confidence,
                    peak_snr_db,
                    warnings,
                });
            }
            Response::Devices { devices } => {
                self.tester.devices = devices;
                self.tester.pick_default();
            }
            _ => {}
        }
        enhance_follow
    }

    fn set_line_takes(&mut self, take: &str, lines: Vec<LineTakesGroup>) {
        if let Some(t) = self.take.as_mut()
            && t.summary.id == take
        {
            t.line_takes = lines;
        }
    }

    /// Waveform bins came (or could not come) for `ask`. An answer for a peak cache that has
    /// started over since (another take, a reconnect) is dropped; one with no bins for a range
    /// that has frames means the service is still building that overview, and the slot is asked
    /// again when `StudioPeaksGrew` comes for the take.
    pub fn on_waveform(&mut self, ask: WaveformAsk, answer: Result<Response, BackendError>) {
        let cache = &mut self.timeline.cache;
        match answer {
            Ok(Response::StudioWaveform {
                take,
                track,
                from_frame,
                to_frame,
                bins,
            }) => cache.answered(ask.generation, &take, &track, from_frame, to_frame, &bins),
            _ => cache.failed(&ask),
        }
    }

    /// Something changed in the service. Returns follow-up requests. Events that are not about
    /// the studio are left alone.
    pub fn on_event(&mut self, ev: Event, now: f64) -> Vec<Request> {
        self.transport_heard(&ev);
        // --- cleanup --- (async analysis progress/done and finding playback state)
        self.cleanup.heard_event(&ev, self.version());
        // --- mixer --- (marks what the assistant changed, before the view takes it in)
        self.mixer_heard(&ev, now);
        // --- edit --- (playback)
        super::edit::heard_event(self, &ev, now);
        // --- lines --- (what plays, and when the takes per line must be read again)
        super::lines::heard_event(self, &ev);
        // --- transcript --- (transcription job progress and completion)
        super::transcript::heard_event(self, &ev);
        // --- enhance --- (Enhance progress/done and preview playback)
        let mut enhance_follow = super::versions::heard_event(self, &ev);
        enhance_follow.extend(super::apply_fx::heard_event(self, &ev));
        self.apply_listen_enhanced_event(&ev);
        match ev {
            Event::StudioTransportChanged { status } => return self.set_status(*status, now),
            Event::StudioPendingChanged { pending } => self.status.pending = pending,
            Event::StudioPendingResolved { pending } => self.resolve_pending(&pending.id),
            Event::StudioTakeAdded { take } | Event::StudioTakeChanged { take } => {
                // The summary says which edits the take has now; the cuts come with the take.
                let newer = self.shown_take() == Some(take.id.as_str())
                    && take.edits_version.is_some()
                    && take.edits_version != self.version();
                let id = take.id.clone();
                self.upsert_take(*take);
                if newer {
                    return vec![Request::StudioGetTake { take: id }];
                }
            }
            Event::StudioTakeRemoved { take } => return self.remove_take(&take),
            // The service could not save something about the takes (F37): say so where the
            // person records.
            Event::StudioNote { message } => self.transport.note = Some(message),
            // --- soundboard --- (a hit taken out of the mix or put back)
            Event::StudioSoundboardHitsProgress {
                job_id, fraction, ..
            } => self.soundboard_hits.progress(&job_id, fraction),
            Event::StudioSoundboardHitsDone {
                job_id,
                take,
                error,
                note,
            } => {
                self.soundboard_hits.done(&job_id);
                if let Some(text) = error.or(note) {
                    self.transport.note = Some(text);
                }
                return vec![Request::StudioListSoundboardHits { take }];
            }
            Event::StudioPeaksGrew { take, frames } => {
                if let Some(t) = self.takes.iter_mut().find(|t| t.id == take) {
                    t.frames = t.frames.max(frames);
                }
                if let Some(t) = self.take.as_mut()
                    && t.summary.id == take
                {
                    t.summary.frames = t.summary.frames.max(frames);
                }
                self.timeline.cache.peaks_grew(&take, frames);
            }
            Event::StudioMarkerAdded { take, marker } => self.add_marker(Some(&take), *marker),
            Event::StudioTakeEdited {
                take,
                version,
                step: _,
                edited_frames,
            } => {
                if let Some(t) = self.takes.iter_mut().find(|t| t.id == take) {
                    t.edited_frames = edited_frames;
                    t.edits_version = Some(version);
                }
                if self.shown_take() == Some(take.as_str()) && self.version() != Some(version) {
                    return vec![Request::StudioGetTake { take }];
                }
            }
            Event::StudioMixerChanged { state, .. } => {
                self.mixer = *state;
                self.mixer_ui.sync(&self.mixer, now);
            }
            Event::StudioMixerParamChanged {
                channel,
                param,
                value,
                ..
            } => {
                if let Some(p) = self.param_mut(&channel, &param) {
                    p.value = value;
                }
            }
            Event::StudioVoicePresetsChanged => return vec![Request::StudioVoicePresets],
            Event::StudioExportProgress {
                job_id,
                stage,
                fraction,
            } => {
                if let Some(j) = self.exports.iter_mut().find(|j| j.job_id == job_id) {
                    j.stage = Some(stage);
                    j.fraction = fraction;
                    j.state = ExportJobState::Running;
                }
            }
            Event::StudioExportDone { job } => self.upsert_job(*job),
            // --- cleanup ---
            Event::StudioAnalysisDone {
                result: Some(result),
                ..
            } => {
                let reload = result.applied.is_some()
                    || result.findings.iter().any(|f| f.id == "rt-capture");
                let take = result.take.clone();
                self.analysis = Some(*result);
                if reload && self.shown_take() == Some(take.as_str()) {
                    return vec![Request::StudioGetTake { take }];
                }
            }
            Event::StudioScriptLoaded { script } => self.set_script(Some(*script)),
            Event::StudioPrompterChanged { state } => self.set_prompter(*state),
            Event::PlaybackState { state } => self.sync_listen_playback_state(&state),
            // --- tester ---
            Event::Meter { device, t, points } => {
                if self.tester.stream.as_deref() == Some(device.as_str()) {
                    self.tester.on_meter(t, &points);
                }
            }
            Event::AudioChanged { status } => self.tester.set_audio(status),
            Event::VoiceMixChanged { status } => self.voice_mix = status,
            Event::MonitorStatus { status } => self.tester.set_monitor(*status),
            // --- mixer ---
            Event::StudioMixerMeters { channels } => self.meters = channels,
            _ => {}
        }
        enhance_follow
    }

    /// The connection was lost: forget what the service said, keep what the person chose.
    pub fn forget(&mut self) {
        let row_height = self.timeline.row_height;
        *self = StudioView {
            voice_fx_on: self.voice_fx_on,
            layout: self.layout,
            prefs_dirty: self.prefs_dirty,
            advanced: self.advanced,
            // --- keys ---
            keys: std::mem::take(&mut self.keys),
            tester: TesterView {
                selected: self.tester.selected.take(),
                ..TesterView::default()
            },
            // --- prompter ---
            prompter_ui: self.prompter_ui.after_loss(),
            ..StudioView::default()
        };
        self.timeline.row_height = row_height;
    }

    /// Applies remembered studio heights loaded from `config.toml`.
    pub fn apply_prefs(&mut self, prefs: StudioPrefs) {
        self.layout.mixer_simple_h = prefs
            .simple_mixer_height
            .map(|h| h.max(super::layout::MIXER_MIN));
        self.layout.mixer_advanced_h = prefs
            .advanced_mixer_height
            .map(|h| h.max(super::layout::MIXER_MIN));
        self.layout.mixer_height = self.layout.active_mixer_height();
        if let Some(on) = prefs.pad_row {
            self.layout.pad_row = on;
        }
        if let Some(h) = prefs.track_row_height {
            self.timeline.row_height = h.clamp(
                super::timeline::TRACK_ROW_MIN,
                super::timeline::TRACK_ROW_MAX,
            );
        }
    }

    /// Current remembered studio heights for `config.toml`.
    pub fn prefs(&self) -> StudioPrefs {
        StudioPrefs {
            simple_mixer_height: self.layout.mixer_simple_h,
            advanced_mixer_height: self.layout.mixer_advanced_h,
            track_row_height: Some(self.timeline.row_height),
            pad_row: Some(self.layout.pad_row),
        }
    }
}

/// Studio layout heights persisted in `$XDG_CONFIG_HOME/norse-voice/config.toml`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StudioPrefs {
    /// Remembered mixer height in Simple mode.
    pub simple_mixer_height: Option<f32>,
    /// Remembered mixer height in Advanced mode.
    pub advanced_mixer_height: Option<f32>,
    /// Remembered track row height zoom (`64..=160 px`).
    pub track_row_height: Option<f32>,
    /// The soundboard's pad row is on (`None`: never chosen, off).
    pub pad_row: Option<bool>,
}

const KEY_SIMPLE_MIXER_HEIGHT: &str = "simple_mixer_height";
const KEY_ADVANCED_MIXER_HEIGHT: &str = "advanced_mixer_height";
const KEY_TRACK_ROW_HEIGHT: &str = "track_row_height";
const KEY_PAD_ROW: &str = "pad_row";

fn toml_f32(table: &toml::Table, key: &str) -> Option<f32> {
    let v = match table.get(key)? {
        toml::Value::Float(f) => *f as f32,
        toml::Value::Integer(i) => *i as f32,
        _ => return None,
    };
    (v.is_finite() && v > 0.0).then_some(v)
}

/// Reads remembered studio heights from `config.toml`. Missing or invalid files return defaults.
pub fn load_studio_prefs(path: &std::path::Path) -> StudioPrefs {
    let Ok(text) = std::fs::read_to_string(path) else {
        return StudioPrefs::default();
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return StudioPrefs::default();
    };
    StudioPrefs {
        simple_mixer_height: toml_f32(&table, KEY_SIMPLE_MIXER_HEIGHT),
        advanced_mixer_height: toml_f32(&table, KEY_ADVANCED_MIXER_HEIGHT),
        track_row_height: toml_f32(&table, KEY_TRACK_ROW_HEIGHT),
        pad_row: table.get(KEY_PAD_ROW).and_then(toml::Value::as_bool),
    }
}

/// Atomically writes remembered studio heights to `config.toml`, preserving existing keys and
/// tables (such as `[default-profile]`). Refuses to overwrite an unparseable existing file.
pub fn save_studio_prefs(path: &std::path::Path, prefs: &StudioPrefs) -> Result<(), String> {
    let mut table = match std::fs::read_to_string(path) {
        Ok(text) => text
            .parse::<toml::Table>()
            .map_err(|e| format!("{} could not be parsed: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
    };
    if let Some(h) = prefs.simple_mixer_height
        && h.is_finite()
        && h > 0.0
    {
        table.insert(
            KEY_SIMPLE_MIXER_HEIGHT.into(),
            toml::Value::Float(f64::from((h * 10.0).round() / 10.0)),
        );
    }
    if let Some(h) = prefs.advanced_mixer_height
        && h.is_finite()
        && h > 0.0
    {
        table.insert(
            KEY_ADVANCED_MIXER_HEIGHT.into(),
            toml::Value::Float(f64::from((h * 10.0).round() / 10.0)),
        );
    }
    if let Some(h) = prefs.track_row_height
        && h.is_finite()
        && h > 0.0
    {
        table.insert(
            KEY_TRACK_ROW_HEIGHT.into(),
            toml::Value::Float(f64::from((h * 10.0).round() / 10.0)),
        );
    }
    if let Some(on) = prefs.pad_row {
        table.insert(KEY_PAD_ROW.into(), toml::Value::Boolean(on));
    }
    let text = toml::to_string(&table).map_err(|e| e.to_string())?;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".config.toml.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

// --- timeline ---------------------------------------------------------------------------------

/// A range on the shared time axis, in raw frames (the WAV files' own time), on every track or
/// on one. The timeline makes it (drag, Shift+click, Ctrl+A) and draws it; wave C3 cuts,
/// silences and exports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    /// First frame.
    pub from: u64,
    /// End frame (exclusive); more than `from`.
    pub to: u64,
    /// One track only (`None`: all tracks, so cuts stay aligned).
    pub track: Option<String>,
    /// Where it started: Shift+click extends from here.
    pub anchor: u64,
}

impl Selection {
    /// From `anchor` to `at`, either way round. `None` when they are the same frame.
    pub fn span(anchor: u64, at: u64, track: Option<String>) -> Option<Selection> {
        (anchor != at).then(|| Selection {
            from: anchor.min(at),
            to: anchor.max(at),
            track,
            anchor,
        })
    }

    /// True when it covers `track` (a selection on all tracks covers every one).
    pub fn covers(&self, track: &str) -> bool {
        self.track.as_deref().is_none_or(|t| t == track)
    }
}

/// What the timeline does without the service: from its keys (`keymap.rs`) and buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineCmd {
    /// Twice as close, around the playhead (or the middle when it is not shown).
    ZoomIn,
    /// Half as close.
    ZoomOut,
    /// The whole take across the width.
    ZoomFit,
    /// The selection across the width.
    ZoomSelection,
    /// Follow the recording head (or the playhead) again.
    Follow,
    /// Playhead to the start.
    GoStart,
    /// Playhead to the end.
    GoEnd,
    /// Playhead by this many milliseconds.
    MovePlayhead(i32),
    /// Playhead to the previous marker, part or seam.
    PrevMarker,
    /// Playhead to the next one.
    NextMarker,
    /// Playhead to the previous script line's take.
    PrevLine,
    /// Playhead to the next one.
    NextLine,
    /// One screen back (`-1`) or on (`1`).
    Page(i8),
    /// J (`-1`), K (`0`) or L (`1`).
    Shuttle(i8),
    /// The whole take.
    SelectAll,
    /// No selection (Esc).
    ClearSelection,
}

// --- tester ---------------------------------------------------------------------------------

/// How fast a meter's bar falls after a peak, in dB per second (research 04, 3.3).
pub const METER_FALL_DB_PER_SEC: f32 = 24.0;
/// How long the peak hold line stays, in seconds of audio.
pub const METER_HOLD_SECS: f64 = 1.5;
/// How long "Clipping" stays after the last clipped sample, in seconds of audio (no blinking).
pub const CLIP_HOLD_SECS: f64 = 3.0;
/// The window over which the loudest peak is kept for the verdict, in seconds of audio.
pub const LOUDEST_SECS: f64 = 3.0;

/// What the person hears of themselves (research 06, 1.5; D17.32 point 7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Listen {
    /// Not at all.
    #[default]
    Off,
    /// The raw source, no processing.
    Direct,
    /// The channel strip without the stages that add delay; the recording keeps them.
    ProcessedLowDelay,
}

/// The engine's buffer and scheduling, as far as the service says. IPC v4 has none of it yet
/// (plan D17b, chapter 5): while unknown, the test says so and offers no Lower delay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineTiming {
    /// The graph's quantum in samples, as it runs.
    pub quantum: Option<u32>,
    /// The engine's audio thread got real-time priority.
    pub realtime: Option<bool>,
}

/// A loop measurement's result (research 06, 1.6), as `Response::LoopMeasured` has it.
#[derive(Clone, Debug, PartialEq)]
pub struct LoopResult {
    /// Mouth to ear, in milliseconds.
    pub latency_ms: f64,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// The quantum during the measurement, when known.
    pub quantum: Option<u32>,
    /// How clearly the chirp was found, 0 to 1.
    pub confidence: f64,
    /// Matched-filter correlation peak-to-noise-floor ratio in dB.
    pub peak_snr_db: f64,
    /// Plain-English warnings (Bluetooth, a higher quantum).
    pub warnings: Vec<String>,
}

/// Where the loop measurement is.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq)]
pub enum LoopState {
    /// Not started.
    #[default]
    Idle,
    /// The chirp plays.
    Measuring,
    /// Done.
    Done(LoopResult),
    /// It did not work, and why.
    Failed(String),
}

/// One source the test offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// What [`MeterStream::device`] gets: a device id or `"pw:<node.name>"`.
    pub id: String,
    /// The name people know it by.
    pub name: String,
    /// One quiet line: channels, and whether it is a Norse Voice device or Bluetooth.
    pub detail: String,
    /// The device model key, for a Norse Voice device.
    pub model: Option<String>,
}

/// One meter channel with its ballistics, kept against the audio clock of the readings, so
/// nothing moves between readings and nothing needs a timer (research 04, 3.3).
#[derive(Clone, Debug)]
pub struct TesterMeter {
    /// The meter point (`"in.1"`, ...).
    pub id: String,
    /// Audio seconds of the latest reading.
    pub t: f64,
    /// Sample peak of the latest reading, dBFS.
    pub peak_db: f32,
    /// RMS over 300 ms, dBFS.
    pub rms_db: f32,
    /// Short-term loudness (3 s), when the engine sends it.
    pub lufs_s: Option<f32>,
    /// True peak, when the engine sends it.
    pub true_peak_db: Option<f32>,
    /// The bar: the peak, falling at [`METER_FALL_DB_PER_SEC`].
    pub bar_db: f32,
    /// The peak hold line.
    pub hold_db: f32,
    hold_t: f64,
    /// The loudest peak of the last [`LOUDEST_SECS`], for the verdict.
    pub loudest_db: f32,
    loudest_t: f64,
    /// Audio seconds of the last clipped sample.
    pub clip_t: Option<f64>,
    /// The numbers beside the meter at 4 Hz (research 05, 3.9): peak, RMS, short-term, true peak.
    pub readouts: [Readout; 4],
}

impl TesterMeter {
    /// A meter that has heard nothing yet.
    pub fn new(id: &str) -> Self {
        TesterMeter {
            id: id.to_owned(),
            t: 0.0,
            peak_db: METER_FLOOR_DB,
            rms_db: METER_FLOOR_DB,
            lufs_s: None,
            true_peak_db: None,
            bar_db: METER_FLOOR_DB,
            hold_db: METER_FLOOR_DB,
            hold_t: 0.0,
            loudest_db: METER_FLOOR_DB,
            loudest_t: 0.0,
            clip_t: None,
            readouts: Default::default(),
        }
    }

    /// A new reading at audio time `t`.
    pub fn update(&mut self, t: f64, p: &MeterPoint) {
        let dt = (t - self.t).max(0.0);
        let peak = p.peak_db.max(METER_FLOOR_DB);
        self.bar_db = peak
            .max(self.bar_db - METER_FALL_DB_PER_SEC * dt as f32)
            .max(METER_FLOOR_DB);
        if peak >= self.hold_db || t - self.hold_t > METER_HOLD_SECS {
            self.hold_db = peak;
            self.hold_t = t;
        }
        if peak >= self.loudest_db || t - self.loudest_t > LOUDEST_SECS {
            self.loudest_db = peak;
            self.loudest_t = t;
        }
        if p.clip {
            self.clip_t = Some(t);
        }
        self.t = t;
        self.peak_db = peak;
        self.rms_db = p.rms_db.max(METER_FLOOR_DB);
        self.lufs_s = p.lufs_s;
        self.true_peak_db = p.true_peak_db.map(|tp| tp.max(METER_FLOOR_DB));
    }

    /// A sample clipped in the last [`CLIP_HOLD_SECS`].
    pub fn clipped(&self) -> bool {
        self.clip_t.is_some_and(|c| self.t - c <= CLIP_HOLD_SECS)
    }
}

/// The microphone test's part of the view.
#[derive(Clone, Debug, Default)]
pub struct TesterView {
    /// The sources were asked for since the test opened.
    pub loaded: bool,
    /// Norse Voice devices, as last read.
    pub devices: Vec<DeviceSummary>,
    /// PipeWire sources (D17.30), as last read.
    pub sources: Vec<AudioSource>,
    /// The audio engine's state, as last read or announced.
    pub audio: Option<AudioStatus>,
    /// Listening per source, from the engine's state and [`nv_ipc::Event::MonitorStatus`].
    pub monitors: Vec<MonitorStatus>,
    /// Hardware `monitor.direct` toggle state per device id, when read by the service.
    pub direct_monitors: Vec<(String, bool)>,
    /// The source being tested.
    pub selected: Option<String>,
    /// The source whose meter stream is open (what the backend was asked for).
    pub stream: Option<String>,
    /// Why the stream ended. It is not opened again until the person asks.
    pub ended: Option<String>,
    /// The meters of the open stream, in point order.
    pub meters: Vec<TesterMeter>,
    /// Buffer and real-time priority, when the service says.
    pub timing: EngineTiming,
    /// The service can switch listening (`AudioStatus::available`).
    pub can_listen: bool,
    /// The service can measure the delay with a loop (`AudioStatus::loop_measure`).
    pub can_measure: bool,
    /// The person confirmed wearing headphones (required for speaker/unknown outputs).
    pub headphones_confirmed: bool,
    /// The loop measurement.
    pub loop_state: LoopState,
}

impl TesterView {
    /// The sources to offer: Norse Voice devices first, then every other PipeWire source.
    pub fn entries(&self) -> Vec<SourceEntry> {
        let channels = |n: Option<u16>| match n {
            Some(1) => "1 channel".to_owned(),
            Some(n) => format!("{n} channels"),
            None => String::new(),
        };
        let join = |a: String, b: &str| match (a.is_empty(), b.is_empty()) {
            (true, _) => b.to_owned(),
            (_, true) => a,
            _ => format!("{a} \u{b7} {b}"),
        };
        let mut out: Vec<SourceEntry> = self
            .devices
            .iter()
            .map(|d| {
                let pw = self
                    .sources
                    .iter()
                    .find(|s| s.device.as_deref() == Some(d.id.as_str()));
                SourceEntry {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    detail: join(channels(pw.and_then(|s| s.channels)), "Voice device"),
                    model: Some(d.model.clone()),
                }
            })
            .collect();
        for s in &self.sources {
            let ours = s
                .device
                .as_ref()
                .is_some_and(|id| self.devices.iter().any(|d| &d.id == id));
            if ours {
                continue;
            }
            let bluetooth = s.name.starts_with("bluez_");
            out.push(SourceEntry {
                id: format!("{}{}", nv_ipc::PW_SOURCE_PREFIX, s.name),
                name: if s.description.trim().is_empty() {
                    s.name.clone()
                } else {
                    s.description.clone()
                },
                detail: join(
                    channels(s.channels),
                    if bluetooth { "Bluetooth" } else { "" },
                ),
                model: None,
            });
        }
        out
    }

    /// Keeps the chosen source while it is there; otherwise the first one.
    fn pick_default(&mut self) {
        let entries = self.entries();
        let keep = self
            .selected
            .as_ref()
            .is_some_and(|s| entries.iter().any(|e| &e.id == s));
        if !keep && !entries.is_empty() {
            self.selected = entries.first().map(|e| e.id.clone());
            self.meters.clear();
        }
    }

    /// The entry being tested.
    pub fn selected_entry(&self) -> Option<SourceEntry> {
        let id = self.selected.as_ref()?;
        self.entries().into_iter().find(|e| &e.id == id)
    }

    fn set_audio(&mut self, status: AudioStatus) {
        self.monitors = status.monitors.clone();
        self.can_listen = status.available;
        self.can_measure = status.loop_measure;
        self.audio = Some(status);
    }

    fn set_monitor(&mut self, status: MonitorStatus) {
        if status.headphones_confirmed {
            self.headphones_confirmed = true;
        }
        match self.monitors.iter_mut().find(|m| m.device == status.device) {
            Some(m) => *m = status,
            None => self.monitors.push(status),
        }
    }

    /// Listening for `source`, when the service said.
    pub fn monitor(&self, source: &str) -> Option<&MonitorStatus> {
        self.monitors.iter().find(|m| m.device == source)
    }

    /// Hardware `monitor.direct` state for `source`, when known.
    pub fn direct_monitor(&self, source: &str) -> Option<bool> {
        self.direct_monitors
            .iter()
            .find(|(d, _)| d == source)
            .map(|(_, on)| *on)
    }

    /// Updates hardware `monitor.direct` state for `device`.
    pub fn set_direct_monitor(&mut self, device: &str, on: bool) {
        match self.direct_monitors.iter_mut().find(|(d, _)| d == device) {
            Some((_, cur)) => *cur = on,
            None => self.direct_monitors.push((device.to_owned(), on)),
        }
    }

    /// Clears cached hardware `monitor.direct` state for a removed device.
    pub fn remove_direct_monitor(&mut self, device: &str) {
        self.direct_monitors.retain(|(d, _)| d != device);
    }

    /// Readings of the open stream at audio time `t`. A clock that went back is a new stream.
    fn on_meter(&mut self, t: f64, points: &[MeterPoint]) {
        if self.meters.first().is_some_and(|m| t < m.t) {
            self.meters.clear();
        }
        for p in points {
            if !self.meters.iter().any(|m| m.id == p.id) {
                self.meters.push(TesterMeter::new(&p.id));
                self.meters.sort_by(|a, b| a.id.cmp(&b.id));
            }
            if let Some(m) = self.meters.iter_mut().find(|m| m.id == p.id) {
                m.update(t, p);
            }
        }
    }
}

impl StudioView {
    /// Which meter stream should be open now, given whether one may run at all (the studio tab
    /// shows, the service runs, the window is not minimised): only while the microphone test is
    /// open, a source is chosen and the last stream did not end by itself. Returns the change for
    /// the backend (`Some(None)` closes), or `None` when nothing changes. Closing the test forgets
    /// that the sources were read, so they are read again when it opens.
    pub fn sync_meters(&mut self, may_run: bool) -> Option<Option<MeterStream>> {
        let open = self.sheet == Some(Sheet::Tester);
        if !open {
            self.tester.loaded = false;
            self.tester.ended = None;
        }
        let want = if open && may_run && self.tester.ended.is_none() {
            self.tester.selected.clone()
        } else {
            None
        };
        if want == self.tester.stream {
            return None;
        }
        self.tester.meters.clear();
        self.tester.stream = want.clone();
        Some(want.map(|device| MeterStream {
            device,
            points: Vec::new(),
        }))
    }

    /// Records read device parameters (such as `monitor.direct`) for dual-monitoring warnings.
    pub fn sync_device_params(&mut self, device: &str, params: &[nv_ipc::ParamState]) {
        if let Some(p) = params.iter().find(|p| p.id == "monitor.direct")
            && let Some(nv_core::Value::Bool(on)) = p.value
        {
            self.tester.set_direct_monitor(device, on);
        }
    }

    /// Updates cached device parameters from `Set` or `Event::ParamChanged`.
    pub fn on_device_param_changed(&mut self, device: &str, param: &str, value: nv_core::Value) {
        if param == "monitor.direct"
            && let nv_core::Value::Bool(on) = value
        {
            self.tester.set_direct_monitor(device, on);
        }
    }

    /// Clears cached device state when a device disconnects.
    pub fn on_device_removed(&mut self, device: &str) {
        self.tester.remove_direct_monitor(device);
    }

    /// The meter stream of `device` ended by itself or did not start.
    pub fn meters_ended(&mut self, device: &str, why: String) {
        if self.tester.stream.as_deref() == Some(device) {
            self.tester.ended = Some(why);
        }
    }

    /// What the channel strips of `source` add (`Chain::latency_ms`; the largest when a device
    /// has several strips, like the Wireless Micro's transmitters), and whether software
    /// processing is allowed on any of them (D17.6). `None` when no strip belongs to the source.
    pub fn chain_latency(&self, source: &str) -> Option<(f32, bool)> {
        let prefix = format!("{source}/");
        self.mixer
            .channels
            .iter()
            .filter(|c| c.channel == source || c.channel.starts_with(&prefix))
            .fold(None, |acc, c| {
                let (ms, sw) = acc.unwrap_or((0.0, false));
                Some((ms.max(c.latency_ms), sw || c.software_processing_allowed))
            })
    }
}

#[cfg(test)]
mod tester_tests {
    use super::*;
    use nv_ipc::{MixerChannelState, MixerSlot, MonitorMode};

    fn point(peak: f32, clip: bool) -> MeterPoint {
        MeterPoint {
            id: "in.1".into(),
            peak_db: peak,
            true_peak_db: None,
            rms_db: peak - 8.0,
            lufs_m: None,
            lufs_s: Some(peak - 10.0),
            clip,
        }
    }

    fn device(id: &str, model: &str, name: &str) -> DeviceSummary {
        DeviceSummary {
            id: id.into(),
            model: model.into(),
            name: name.into(),
            firmware: None,
            simulated: true,
            controllable: true,
            allowed: Vec::new(),
            profile: None,
            edited: false,
            reason: None,
            blocker: None,
            kept: None,
        }
    }

    fn source(name: &str, description: &str, device: Option<&str>) -> AudioSource {
        AudioSource {
            name: name.into(),
            serial: None,
            description: description.into(),
            channels: Some(2),
            device: device.map(str::to_owned),
        }
    }

    #[test]
    fn the_bar_falls_the_hold_waits_and_clipping_stays_three_seconds() {
        let mut m = TesterMeter::new("in.1");
        m.update(0.0, &point(-6.0, true));
        assert_eq!((m.bar_db, m.hold_db), (-6.0, -6.0));
        assert!(m.clipped());
        // Half a second of silence: the bar falls 12 dB, the hold stays.
        m.update(0.5, &point(-60.0, false));
        assert!((m.bar_db - -18.0).abs() < 1e-4, "{}", m.bar_db);
        assert_eq!(m.hold_db, -6.0);
        // After the hold time it follows the level again.
        m.update(1.6, &point(-40.0, false));
        assert_eq!(m.hold_db, -40.0);
        assert!(m.clipped(), "still within 3 s of the clip");
        m.update(3.1, &point(-40.0, false));
        assert!(!m.clipped(), "no clip light after 3 s");
        // The loudest peak is kept for the verdict, then forgotten.
        assert_eq!(m.loudest_db, -40.0, "-6 dB at 0 s is older than 3 s");
        // Silence below the floor stays at the floor.
        m.update(3.2, &point(-500.0, false));
        assert_eq!(m.peak_db, METER_FLOOR_DB);
    }

    #[test]
    fn the_stream_is_open_only_while_the_test_shows() {
        let mut v = StudioView::default();
        v.tester.selected = Some("dev".into());
        assert_eq!(v.sync_meters(true), None, "the test is closed");
        v.sheet = Some(Sheet::Tester);
        assert_eq!(v.sync_meters(false), None, "the window may not run one");
        let open = v.sync_meters(true);
        assert_eq!(
            open,
            Some(Some(MeterStream {
                device: "dev".into(),
                points: Vec::new()
            }))
        );
        assert_eq!(v.sync_meters(true), None, "nothing changes");
        // Another source replaces it.
        v.requests_for(StudioAction::TesterSource("pw:other".into()));
        assert!(matches!(v.sync_meters(true), Some(Some(s)) if s.device == "pw:other"));
        // A stream that ended stays closed until Try again.
        v.meters_ended("pw:other", "Gone.".into());
        assert_eq!(v.sync_meters(true), Some(None));
        assert_eq!(v.sync_meters(true), None, "not opened again by itself");
        v.requests_for(StudioAction::TesterRetry);
        assert!(matches!(v.sync_meters(true), Some(Some(_))));
        // Closing the test closes it and forgets the sources were read.
        v.tester.loaded = true;
        v.sheet = None;
        assert_eq!(v.sync_meters(true), Some(None));
        assert!(!v.tester.loaded && v.tester.stream.is_none());
    }

    #[test]
    fn readings_of_another_source_are_left_alone() {
        let mut v = StudioView::default();
        v.tester.stream = Some("a".into());
        let meter = |device: &str, t: f64| Event::Meter {
            device: device.into(),
            t,
            points: vec![point(-12.0, false)],
        };
        v.on_event(meter("b", 1.0), 0.0);
        assert!(v.tester.meters.is_empty());
        v.on_event(meter("a", 1.0), 0.0);
        assert_eq!(v.tester.meters.len(), 1);
        // A clock that starts again is a new stream: the old ballistics go.
        v.tester.meters[0].hold_db = 0.0;
        v.on_event(meter("a", 0.1), 0.0);
        assert_eq!(v.tester.meters[0].hold_db, -12.0);
    }

    #[test]
    fn devices_come_first_and_other_sources_by_their_pipewire_name() {
        let mut v = StudioView::default();
        v.apply(
            Response::AudioSources {
                sources: vec![
                    source("usb-podmic", "PodMic USB (PipeWire)", Some("dev1")),
                    source("alsa_input.pci.analog-stereo", "Built-in Audio", None),
                    source("bluez_input.headset", "", None),
                ],
            },
            0.0,
        );
        v.apply(
            Response::Devices {
                devices: vec![device("dev1", "podmic-usb", "PodMic USB")],
            },
            0.0,
        );
        let e = v.tester.entries();
        let ids: Vec<&str> = e.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "dev1",
                "pw:alsa_input.pci.analog-stereo",
                "pw:bluez_input.headset"
            ]
        );
        assert_eq!(e[0].name, "PodMic USB", "the device's own name");
        assert_eq!(e[0].detail, "2 channels \u{b7} Voice device");
        assert_eq!(e[1].name, "Built-in Audio", "the description");
        assert_eq!(
            e[2].name, "bluez_input.headset",
            "the node name without one"
        );
        assert!(e[2].detail.ends_with("Bluetooth"));
        assert_eq!(v.tester.selected.as_deref(), Some("dev1"), "the first one");
        // The person's pick stays while it is there, also when the service comes back.
        v.requests_for(StudioAction::TesterSource(
            "pw:alsa_input.pci.analog-stereo".into(),
        ));
        v.forget();
        assert_eq!(
            v.tester.selected.as_deref(),
            Some("pw:alsa_input.pci.analog-stereo")
        );
    }

    #[test]
    fn the_test_reads_sources_quietly_and_sends_monitor_and_loop_requests() {
        let mut v = StudioView::default();
        let reqs = v.requests_for(StudioAction::TesterSources);
        assert_eq!(
            reqs,
            vec![
                Request::AudioSources,
                Request::AudioStatus,
                Request::Devices
            ]
        );
        assert!(StudioAction::TesterSources.quiet());
        // Nothing is sent when no source is selected.
        assert!(
            v.requests_for(StudioAction::TesterListen {
                listen: Listen::Direct,
                lower_delay: false
            })
            .is_empty()
        );
        assert!(v.requests_for(StudioAction::TesterResetFeedback).is_empty());
        assert!(v.requests_for(StudioAction::TesterMeasureDelay).is_empty());

        v.tester.selected = Some("dev".into());
        v.tester.headphones_confirmed = true;
        assert_eq!(
            v.requests_for(StudioAction::TesterListen {
                listen: Listen::ProcessedLowDelay,
                lower_delay: true,
            }),
            vec![Request::MonitorSet {
                device: "dev".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -20.0,
                headphones_confirmed: true,
                sink: None,
                lower_delay: true,
            }]
        );
        assert_eq!(
            v.requests_for(StudioAction::TesterResetFeedback),
            vec![Request::MonitorResetFeedback {
                device: "dev".into(),
            }]
        );
        assert_eq!(
            v.requests_for(StudioAction::TesterMeasureDelay),
            vec![Request::LoopMeasure {
                device: "dev".into(),
                sink: None,
                headphones_confirmed: true,
                lower_delay: false,
            }]
        );
    }

    #[test]
    fn listening_comes_from_the_engine_state_and_its_events() {
        let mut v = StudioView::default();
        let mon = |enabled: bool| MonitorStatus {
            device: "dev".into(),
            enabled,
            mode: MonitorMode::ProcessedLowLatency,
            level_db: -20.0,
            headphones_confirmed: true,
            feedback_tripped: false,
            latency_ms: Some(18.0),
            output: None,
            warnings: Vec::new(),
            blocked_reason: None,
            requested_quantum: None,
            actual_quantum: None,
            realtime_priority: None,
            lower_delay_available: None,
        };
        v.apply(
            Response::AudioStatus {
                status: AudioStatus {
                    monitors: vec![mon(false)],
                    ..AudioStatus::default()
                },
            },
            0.0,
        );
        assert!(!v.tester.monitor("dev").unwrap().enabled);
        v.on_event(
            Event::MonitorStatus {
                status: Box::new(mon(true)),
            },
            0.0,
        );
        assert!(v.tester.monitor("dev").unwrap().enabled);
        assert_eq!(v.tester.monitors.len(), 1, "replaced, not added");
    }

    #[test]
    fn the_chain_latency_is_the_strips_of_the_source() {
        let strip = |id: &str, ms: f32, sw: bool| MixerChannelState {
            one_voice: false,
            channel: id.into(),
            label: id.into(),
            slot: MixerSlot::A,
            preset: None,
            preset_edited: false,
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            software_processing_allowed: sw,
            latency_ms: ms,
            compare: false,
            listen_stage: None,
            params: Vec::new(),
        };
        let mut v = StudioView::default();
        v.mixer.channels = vec![
            strip("podmic", 0.0, false),
            strip("wm/tx1", 26.5, true),
            strip("wm/tx2", 1.5, true),
        ];
        assert_eq!(v.chain_latency("podmic"), Some((0.0, false)));
        assert_eq!(v.chain_latency("wm"), Some((26.5, true)));
        assert_eq!(v.chain_latency("pw:x"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{StudioTakeState, StudioTrackInfo};

    fn summary(id: &str) -> StudioTakeSummary {
        StudioTakeSummary {
            id: id.into(),
            name: id.into(),
            path: PathBuf::from(id),
            started_iso: "2026-12-13T10:00:00".into(),
            stopped_iso: None,
            rate: 48_000,
            frames: 480_000,
            duration_secs: 10.0,
            edited_frames: 480_000,
            edited_duration_secs: 10.0,
            channels: 1,
            tracks: vec![StudioTrackInfo {
                name: "PodMic USB".into(),
                file: "PodMic USB.wav".into(),
                channels: 1,
                sample_format: "i24".into(),
                frames: 480_000,
                size_bytes: 1,
                exists: true,
            }],
            state: StudioTakeState::Complete,
            size_bytes: 1,
            marker_count: 0,
            pause_count: 0,
            has_edits: false,
            edits_version: None,
        }
    }

    fn detail(id: &str) -> StudioTakeDetail {
        StudioTakeDetail {
            summary: summary(id),
            markers: Vec::new(),
            pauses: Vec::new(),
            edits: StudioEditState::default(),
            script_parts: Vec::new(),
            line_takes: Vec::new(),
            room_tone: None,
            early_speech: None,
        }
    }

    #[test]
    fn a_note_from_the_service_is_shown_in_the_transport() {
        let mut v = StudioView::default();
        v.on_event(
            Event::StudioNote {
                message: "The takes list could not be saved.".into(),
            },
            0.0,
        );
        assert_eq!(
            v.transport.note.as_deref(),
            Some("The takes list could not be saved.")
        );
    }

    #[test]
    fn every_request_goes_out_as_the_person() {
        let mut v = StudioView {
            take: Some(detail("t1")),
            ..StudioView::default()
        };
        let all = [
            StudioAction::Record {
                name: None,
                count_in_secs: None,
            },
            StudioAction::Pause,
            StudioAction::Stop,
            StudioAction::Marker {
                label: None,
                kind: StudioMarkerKind::User,
            },
            StudioAction::Edit {
                ops: vec![StudioEditOp::Cut {
                    from: 0,
                    to: 10,
                    why: "you".into(),
                }],
                label: "Cut".into(),
            },
            StudioAction::MixerSet {
                channel: "c".into(),
                param: "trim.gain".into(),
                value: 1.0,
            },
            StudioAction::NextLine,
        ];
        for a in all {
            let reqs = v.requests_for(a.clone());
            assert_eq!(reqs.len(), 1, "{a:?}");
            let text = format!("{:?}", reqs[0]);
            assert!(
                text.contains("by: User") && !text.contains("Agent"),
                "{a:?} must go out as the person: {text}"
            );
        }
    }

    #[test]
    fn take_actions_need_a_shown_take_and_carry_its_version() {
        let mut v = StudioView::default();
        assert!(v.requests_for(StudioAction::Undo).is_empty());
        let mut t = detail("t1");
        t.edits.version = 7;
        v.take = Some(t);
        assert_eq!(
            v.requests_for(StudioAction::Undo),
            vec![Request::StudioEditUndo {
                take: "t1".into(),
                by: None,
                expect_version: Some(7)
            }]
        );
    }

    #[test]
    fn showing_the_prompter_is_at_once_and_told_to_the_service() {
        let mut v = StudioView::default();
        let reqs = v.requests_for(StudioAction::ShowPrompter(true));
        assert!(v.layout.prompter, "the layout changes before the answer");
        assert!(matches!(
            reqs.as_slice(),
            [Request::StudioPrompterSet {
                visible: Some(true),
                ..
            }]
        ));
        // The service's answer wins.
        let state = PrompterState {
            visible: false,
            ..PrompterState::default()
        };
        v.apply(Response::StudioPrompter { state }, 0.0);
        assert!(!v.layout.prompter);
    }

    #[test]
    fn the_takes_list_picks_the_open_take_then_the_newest() {
        let mut v = StudioView::default();
        let follow = v.apply(
            Response::StudioTakes {
                takes: vec![summary("new"), summary("old")],
            },
            0.0,
        );
        assert_eq!(follow, vec![Request::StudioGetTake { take: "new".into() }]);
        let mut v = StudioView::default();
        v.status.take_id = Some("old".into());
        let follow = v.apply(
            Response::StudioTakes {
                takes: vec![summary("new"), summary("old")],
            },
            0.0,
        );
        assert_eq!(follow, vec![Request::StudioGetTake { take: "old".into() }]);
    }

    #[test]
    fn events_keep_the_view_up_to_date() {
        let mut v = StudioView {
            take: Some(detail("t1")),
            takes: vec![summary("t1")],
            ..StudioView::default()
        };
        // A status for another take asks for that take.
        let status = StudioStatus {
            state: StudioTransportState::Recording,
            take_id: Some("t2".into()),
            position_secs: 3.0,
            ..StudioStatus::default()
        };
        let follow = v.on_event(
            Event::StudioTransportChanged {
                status: Box::new(status),
            },
            10.0,
        );
        assert_eq!(follow, vec![Request::StudioGetTake { take: "t2".into() }]);
        assert!(v.is_live());
        assert!((v.position_secs(11.5) - 4.5).abs() < 1e-9, "the clock runs");
        // A marker on the shown take is added once.
        let marker = StudioMarker {
            id: "m1".into(),
            frame: 10,
            kind: StudioMarkerKind::User,
            label: String::new(),
            by: None,
        };
        for _ in 0..2 {
            v.on_event(
                Event::StudioMarkerAdded {
                    take: "t1".into(),
                    marker: Box::new(marker.clone()),
                },
                0.0,
            );
        }
        assert_eq!(v.take.as_ref().unwrap().markers.len(), 1);
        // An edit by someone else asks for the take again; presets changing asks for the list.
        let follow = v.on_event(
            Event::StudioTakeEdited {
                take: "t1".into(),
                version: 3,
                step: Box::new(StudioEditStep {
                    id: 1,
                    by: StudioCaller::Agent,
                    label: "Cut".into(),
                    tool: None,
                    time: String::new(),
                    change_count: 1,
                    reverted: false,
                }),
                edited_frames: 100,
            },
            0.0,
        );
        assert_eq!(follow, vec![Request::StudioGetTake { take: "t1".into() }]);
        assert_eq!(v.takes[0].edited_frames, 100);
        assert_eq!(
            v.on_event(Event::StudioVoicePresetsChanged, 0.0),
            vec![Request::StudioVoicePresets]
        );
        // Other events are not the studio's.
        assert!(v.on_event(Event::ProfilesChanged, 0.0).is_empty());
    }

    #[test]
    fn the_count_in_is_not_counted_while_recording_and_the_pause_changes_nothing() {
        let mut v = StudioView::default();
        let status = |state, secs: f64, left| StudioStatus {
            state,
            take_id: Some("t1".into()),
            rate: 48_000,
            position_secs: secs,
            position_frames: (secs * 48_000.0) as u64,
            count_in_left_secs: left,
            ..StudioStatus::default()
        };
        v.timeline.edited = true;
        v.set_status(
            status(StudioTransportState::CountIn, 0.02, Some(2.99)),
            10.0,
        );
        v.take = Some(detail("t1"));
        v.take.as_mut().unwrap().edits.version = 0;
        v.take.as_mut().unwrap().edits.cuts.clear();
        v.take.as_mut().unwrap().summary.rate = 48_000;
        v.set_status(status(StudioTransportState::CountIn, 1.0, Some(2.0)), 11.0);
        v.set_status(status(StudioTransportState::Recording, 6.4, None), 16.4);
        assert!((v.recording_secs(16.4) - 3.4).abs() < 0.001);
        assert!((v.recording_secs(17.4) - 4.4).abs() < 0.001, "it runs");
        v.timeline.edited = false;
        assert!((v.recording_secs(16.4) - 6.4).abs() < 0.001, "Original");
        v.timeline.edited = true;
        // Paused, and the service has cut it: the same time.
        v.set_status(status(StudioTransportState::Paused, 6.4, None), 16.4);
        assert!((v.recording_secs(20.0) - 3.4).abs() < 0.001);
        let edits = &mut v.take.as_mut().unwrap().edits;
        edits.version = 1;
        edits.cuts = vec![nv_ipc::StudioCut {
            id: "c1".into(),
            from: 0,
            to: 144_000,
            why: "handle".into(),
            by: StudioCaller::User,
            step: 1,
        }];
        assert!((v.recording_secs(20.0) - 3.4).abs() < 0.001);
        // Brought back: it counts again.
        let edits = &mut v.take.as_mut().unwrap().edits;
        edits.version = 2;
        edits.cuts.clear();
        assert!((v.recording_secs(20.0) - 6.4).abs() < 0.001);
    }

    #[test]
    fn idle_and_stopped_are_not_live() {
        let mut v = StudioView::default();
        for (state, live) in [
            (StudioTransportState::Idle, false),
            (StudioTransportState::Stopped, false),
            (StudioTransportState::CountIn, true),
            (StudioTransportState::Recording, true),
            (StudioTransportState::Paused, true),
        ] {
            v.status.state = state;
            assert_eq!(v.is_live(), live, "{state:?}");
        }
        // Paused: the clock stands still.
        v.status.position_secs = 5.0;
        v.status_at = 1.0;
        assert_eq!(v.position_secs(100.0), 5.0);
    }

    #[test]
    fn losing_the_service_keeps_the_persons_choices() {
        let mut v = StudioView {
            advanced: true,
            ..StudioView::default()
        };
        v.layout.mixer_folded = true;
        v.timeline.row_height = 128.0;
        v.take = Some(detail("t1"));
        v.loaded = true;
        v.forget();
        assert!(v.advanced && v.layout.mixer_folded);
        assert_eq!(v.timeline.row_height, 128.0);
        assert!(v.take.is_none() && !v.loaded);
    }

    #[test]
    fn studio_prefs_round_trip_and_preserve_daemon_config_keys() {
        let dir = crate::watch::testdir::TempDir::new("studio-prefs");
        let path = dir.path().join("norse-voice").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "something_else = true\n\n[default-profile]\n\"podmic-usb\" = \"Podcast voice\"\n",
        )
        .unwrap();

        let prefs = StudioPrefs {
            simple_mixer_height: Some(248.0),
            advanced_mixer_height: Some(392.0),
            track_row_height: Some(112.0),
            pad_row: Some(true),
        };
        save_studio_prefs(&path, &prefs).unwrap();

        let loaded = load_studio_prefs(&path);
        assert_eq!(loaded, prefs);

        // Daemon keys and other tables remain intact.
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Table = raw.parse().unwrap();
        assert_eq!(
            parsed.get("something_else").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            parsed
                .get("default-profile")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("podmic-usb"))
                .and_then(|v| v.as_str()),
            Some("Podcast voice")
        );

        // Corrupted config is never overwritten.
        std::fs::write(&path, "[broken\n").unwrap();
        assert!(save_studio_prefs(&path, &prefs).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken\n");
    }
}
