//! Actions, groups, and studio execution states.
//!
//! Each [`Action`] has a stable string identifier (used in `keys.toml`, CLI, tray, and
//! documentation), a UI group, a plain-English label, and the [`StateSet`] of studio states in
//! which it is active. Two bindings only collide when their [`StateSet`]s overlap.

use crate::surface::{
    ActionSurfaces, CliReachability, McpReachability, ReachableSurface, TrayReachability,
    actions_for_cli as list_cli_actions, actions_for_mcp as list_mcp_actions,
    actions_for_tray as list_tray_actions, surfaces_for,
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Atomic UI/studio state in which a key press is evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StudioState {
    /// Another top-level tab (`Device`, `Profiles`, `Settings`) is active.
    OtherTab,
    /// Recording studio tab when not recording and not paused (idle, stopped, or playing).
    StudioIdle,
    /// Recording in Recording studio while the teleprompter is hidden.
    Recording,
    /// Recording in Recording studio while the teleprompter is visible.
    RecordingWithPrompter,
    /// Recording paused in Recording studio.
    Paused,
    /// Popped-out teleprompter window has focus.
    PrompterWindow,
    /// Soundboard tab or popped-out Soundboard window has focus.
    Soundboard,
}

impl StudioState {
    /// All atomic states in display order.
    pub const ALL: [Self; 7] = [
        Self::OtherTab,
        Self::StudioIdle,
        Self::Recording,
        Self::RecordingWithPrompter,
        Self::Paused,
        Self::PrompterWindow,
        Self::Soundboard,
    ];

    /// Plain-English label shown in the shortcut editor and collision warnings.
    pub const fn label(self) -> &'static str {
        match self {
            Self::OtherTab => "Other tabs",
            Self::StudioIdle => "Not recording",
            Self::Recording => "Recording (prompter hidden)",
            Self::RecordingWithPrompter => "Recording with prompter",
            Self::Paused => "Paused",
            Self::PrompterWindow => "Prompter window",
            Self::Soundboard => "Soundboard",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::OtherTab => 1 << 0,
            Self::StudioIdle => 1 << 1,
            Self::Recording => 1 << 2,
            Self::RecordingWithPrompter => 1 << 3,
            Self::Paused => 1 << 4,
            Self::PrompterWindow => 1 << 5,
            Self::Soundboard => 1 << 6,
        }
    }
}

impl fmt::Display for StudioState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A set of [`StudioState`] values, used for per-state collision checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StateSet(u8);

impl StateSet {
    /// No states.
    pub const EMPTY: Self = Self(0);
    /// Other tabs (`Device`, `Profiles`, `Settings`).
    pub const OTHER_TAB: Self = Self(StudioState::OtherTab.bit());
    /// Studio idle / stopped / playing (`Not recording`).
    pub const STUDIO_IDLE: Self = Self(StudioState::StudioIdle.bit());
    /// Recording without teleprompter.
    pub const RECORDING_NO_PROMPTER: Self = Self(StudioState::Recording.bit());
    /// Recording with teleprompter visible.
    pub const RECORDING_WITH_PROMPTER: Self = Self(StudioState::RecordingWithPrompter.bit());
    /// Paused recording.
    pub const PAUSED: Self = Self(StudioState::Paused.bit());
    /// Popped-out teleprompter window.
    pub const PROMPTER_WINDOW: Self = Self(StudioState::PrompterWindow.bit());
    /// Soundboard tab or popped-out Soundboard window.
    pub const SOUNDBOARD: Self = Self(StudioState::Soundboard.bit());
    /// Active recording (with or without teleprompter).
    pub const RECORDING_ANY: Self =
        Self(StudioState::Recording.bit() | StudioState::RecordingWithPrompter.bit());
    /// Active recording or paused.
    pub const RECORDING_OR_PAUSED: Self = Self(Self::RECORDING_ANY.0 | StudioState::Paused.bit());
    /// Recording without prompter, or paused.
    pub const RECORDING_NO_PROMPTER_OR_PAUSED: Self =
        Self(StudioState::Recording.bit() | StudioState::Paused.bit());
    /// Timeline editing context (`Not recording` or `Paused`).
    pub const EDITING: Self = Self(StudioState::StudioIdle.bit() | StudioState::Paused.bit());
    /// Always active inside the Recording studio tab.
    pub const STUDIO_ALWAYS: Self = Self(
        StudioState::StudioIdle.bit()
            | StudioState::Recording.bit()
            | StudioState::RecordingWithPrompter.bit()
            | StudioState::Paused.bit(),
    );
    /// Active in every state across the whole app (`Global`).
    pub const GLOBAL: Self = Self(
        Self::STUDIO_ALWAYS.0
            | StudioState::OtherTab.bit()
            | StudioState::Soundboard.bit()
            | StudioState::PrompterWindow.bit(),
    );

    /// Creates a set containing a single state.
    pub const fn of(state: StudioState) -> Self {
        Self(state.bit())
    }

    /// Returns `true` when the set contains no states.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when `state` is in this set.
    pub const fn contains(self, state: StudioState) -> bool {
        (self.0 & state.bit()) != 0
    }

    /// Returns `true` when `self` and `other` share at least one state.
    pub const fn overlaps(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the states present in both sets.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns the states present in either set.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Lists the atomic states contained in this set.
    pub fn states(self) -> Vec<StudioState> {
        StudioState::ALL
            .into_iter()
            .filter(|&s| self.contains(s))
            .collect()
    }

    /// Human-readable description of the states (matches research 05, section 4.8).
    pub fn label(self) -> String {
        if self == Self::GLOBAL {
            return "Everywhere".to_owned();
        }
        if self == Self::STUDIO_ALWAYS {
            return "Always in this tab".to_owned();
        }
        if self == Self::RECORDING_OR_PAUSED {
            return "Recording, paused".to_owned();
        }
        if self == Self::EDITING {
            return "Not recording, paused".to_owned();
        }
        if self == Self::RECORDING_ANY {
            return "Recording".to_owned();
        }
        let names: Vec<&'static str> = self.states().into_iter().map(StudioState::label).collect();
        if names.is_empty() {
            "Never".to_owned()
        } else {
            names.join(", ")
        }
    }
}

impl fmt::Display for StateSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

/// UI grouping in the shortcut editor (research 05, section 4.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionGroup {
    Transport,
    Markers,
    Prompter,
    Navigation,
    Editing,
    View,
    Mixer,
    Soundboard,
    Window,
}

impl ActionGroup {
    /// All groups in editor display order.
    pub const ALL: [Self; 9] = [
        Self::Transport,
        Self::Markers,
        Self::Prompter,
        Self::Navigation,
        Self::Editing,
        Self::View,
        Self::Mixer,
        Self::Soundboard,
        Self::Window,
    ];

    /// Section heading in the shortcut editor.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Transport => "Transport",
            Self::Markers => "Markers",
            Self::Prompter => "Prompter",
            Self::Navigation => "Navigation",
            Self::Editing => "Editing",
            Self::View => "View",
            Self::Mixer => "Mixer",
            Self::Soundboard => "Soundboard",
            Self::Window => "Window",
        }
    }
}

impl fmt::Display for ActionGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Static metadata for an [`Action`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub group: ActionGroup,
    pub states: StateSet,
    pub surfaces: ActionSurfaces,
}

struct CoreInfo {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    group: ActionGroup,
    states: StateSet,
}

/// Every bindable action across Recording studio, teleprompter, mixer, editing, and navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    // Transport
    TransportRecord,
    TransportNewRecording,
    TransportPauseResume,
    TransportPauseNoPrompter,
    TransportResumePreroll,
    TransportStop,
    TransportPlayStop,
    TransportPlaySelection,
    TransportRetakeMarker,
    TransportGoStart,
    TransportGoEnd,

    // Markers
    MarkersAdd,
    MarkersPrev,
    MarkersNext,

    // Prompter (also used by foot pedals)
    PrompterToggle,
    PrompterNext,
    PrompterRetake,
    PrompterPrev,
    PrompterNextPaused,
    PrompterPrevPaused,
    PrompterSpeedUp,
    PrompterSpeedDown,
    PrompterPopOut,
    PrompterFullscreen,

    // Navigation & shuttle
    NavPlayheadBack,
    NavPlayheadForward,
    NavPlayheadBackCoarse,
    NavPlayheadForwardCoarse,
    NavNudgeBack,
    NavNudgeForward,
    NavPrevLine,
    NavNextLine,
    NavPageBack,
    NavPageForward,
    NavShuttleReverse,
    NavShuttleStop,
    NavShuttleForward,

    // Editing
    EditCut,
    EditCutBeforePlayhead,
    EditCutAfterPlayhead,
    EditSplit,
    EditSplitAtPlayhead,
    EditBladeMode,
    EditAddChapter,
    EditUndo,
    EditRedo,
    EditSelectAll,
    EditHistory,
    EditEdgeNudgeBack,
    EditEdgeNudgeForward,
    EditExport,

    // View
    ViewZoomIn,
    ViewZoomOut,
    ViewZoomFit,
    ViewZoomSelection,
    ViewFollowPlayhead,

    // Mixer
    MixerMuteMic,
    MixerMuteApp,
    MixerToggleCompare,
    MixerToggleAdvanced,

    // Soundboard
    SoundboardSlot1,
    SoundboardSlot2,
    SoundboardSlot3,
    SoundboardSlot4,
    SoundboardSlot5,
    SoundboardSlot6,
    SoundboardSlot7,
    SoundboardSlot8,
    SoundboardSlot9,
    SoundboardSlot10,
    SoundboardSlot11,
    SoundboardSlot12,
    SoundboardSlot13,
    SoundboardSlot14,
    SoundboardSlot15,
    SoundboardSlot16,
    SoundboardStopAll,
    SoundboardToggleMute,
    SoundboardDuck,
    SoundboardCueOnly,
    SoundboardBankPrev,
    SoundboardBankNext,
    SoundboardBank1,
    SoundboardBank2,
    SoundboardBank3,
    SoundboardBank4,
    SoundboardBank5,
    SoundboardBank6,
    SoundboardBank7,
    SoundboardBank8,
    SoundboardPadRow,

    // Window & tab navigation
    WindowTabDevice,
    WindowTabStudio,
    WindowTabSoundboard,
    WindowTabProfiles,
    WindowTabSettings,
    WindowSaveProfile,
    WindowCloseDialog,
}

impl Action {
    /// Complete ordered list of all actions.
    pub const ALL: [Self; 98] = [
        Self::TransportRecord,
        Self::TransportNewRecording,
        Self::TransportPauseResume,
        Self::TransportPauseNoPrompter,
        Self::TransportResumePreroll,
        Self::TransportStop,
        Self::TransportPlayStop,
        Self::TransportPlaySelection,
        Self::TransportRetakeMarker,
        Self::TransportGoStart,
        Self::TransportGoEnd,
        Self::MarkersAdd,
        Self::MarkersPrev,
        Self::MarkersNext,
        Self::PrompterToggle,
        Self::PrompterNext,
        Self::PrompterRetake,
        Self::PrompterPrev,
        Self::PrompterNextPaused,
        Self::PrompterPrevPaused,
        Self::PrompterSpeedUp,
        Self::PrompterSpeedDown,
        Self::PrompterPopOut,
        Self::PrompterFullscreen,
        Self::NavPlayheadBack,
        Self::NavPlayheadForward,
        Self::NavPlayheadBackCoarse,
        Self::NavPlayheadForwardCoarse,
        Self::NavNudgeBack,
        Self::NavNudgeForward,
        Self::NavPrevLine,
        Self::NavNextLine,
        Self::NavPageBack,
        Self::NavPageForward,
        Self::NavShuttleReverse,
        Self::NavShuttleStop,
        Self::NavShuttleForward,
        Self::EditCut,
        Self::EditCutBeforePlayhead,
        Self::EditCutAfterPlayhead,
        Self::EditSplit,
        Self::EditSplitAtPlayhead,
        Self::EditBladeMode,
        Self::EditAddChapter,
        Self::EditUndo,
        Self::EditRedo,
        Self::EditSelectAll,
        Self::EditHistory,
        Self::EditEdgeNudgeBack,
        Self::EditEdgeNudgeForward,
        Self::EditExport,
        Self::ViewZoomIn,
        Self::ViewZoomOut,
        Self::ViewZoomFit,
        Self::ViewZoomSelection,
        Self::ViewFollowPlayhead,
        Self::MixerMuteMic,
        Self::MixerMuteApp,
        Self::MixerToggleCompare,
        Self::MixerToggleAdvanced,
        Self::SoundboardSlot1,
        Self::SoundboardSlot2,
        Self::SoundboardSlot3,
        Self::SoundboardSlot4,
        Self::SoundboardSlot5,
        Self::SoundboardSlot6,
        Self::SoundboardSlot7,
        Self::SoundboardSlot8,
        Self::SoundboardSlot9,
        Self::SoundboardSlot10,
        Self::SoundboardSlot11,
        Self::SoundboardSlot12,
        Self::SoundboardSlot13,
        Self::SoundboardSlot14,
        Self::SoundboardSlot15,
        Self::SoundboardSlot16,
        Self::SoundboardStopAll,
        Self::SoundboardToggleMute,
        Self::SoundboardDuck,
        Self::SoundboardCueOnly,
        Self::SoundboardBankPrev,
        Self::SoundboardBankNext,
        Self::SoundboardBank1,
        Self::SoundboardBank2,
        Self::SoundboardBank3,
        Self::SoundboardBank4,
        Self::SoundboardBank5,
        Self::SoundboardBank6,
        Self::SoundboardBank7,
        Self::SoundboardBank8,
        Self::SoundboardPadRow,
        Self::WindowTabDevice,
        Self::WindowTabStudio,
        Self::WindowTabSoundboard,
        Self::WindowTabProfiles,
        Self::WindowTabSettings,
        Self::WindowSaveProfile,
        Self::WindowCloseDialog,
    ];

    /// Looks up an action by its stable TOML / CLI identifier (e.g. `"prompter.next"`).
    pub fn from_id(id: &str) -> Option<Self> {
        let trimmed = id.trim();
        Self::ALL.into_iter().find(|a| a.id() == trimmed)
    }

    /// Stable identifier used in `keys.toml`, CLI, tray, and documentation.
    pub const fn id(self) -> &'static str {
        self.info().id
    }

    /// Plain-English display name shown in the shortcut editor.
    pub const fn name(self) -> &'static str {
        self.info().name
    }

    /// Group in the shortcut editor.
    pub const fn group(self) -> ActionGroup {
        self.info().group
    }

    /// States in which this action can trigger.
    pub const fn states(self) -> StateSet {
        self.info().states
    }

    /// Non-keyboard surface reachability (Tray, CLI, MCP) for this action.
    pub const fn surfaces(self) -> ActionSurfaces {
        surfaces_for(self)
    }

    /// Tray menu reachability for this action, or `None` when not in the tray menu.
    pub const fn tray(self) -> Option<TrayReachability> {
        surfaces_for(self).tray
    }

    /// Tray menu item label, or `None` when not reachable from the tray menu.
    pub const fn tray_label(self) -> Option<&'static str> {
        match self.tray() {
            Some(t) => Some(t.label),
            None => None,
        }
    }

    /// CLI reachability metadata, or `None` when not exposed via `norse-voice-ctl`.
    pub const fn cli(self) -> Option<CliReachability> {
        surfaces_for(self).cli
    }

    /// Exact `norse-voice-ctl` subcommand string (e.g. `"studio record"`), or `None` when UI-only.
    pub const fn cli_command(self) -> Option<&'static str> {
        match self.cli() {
            Some(c) => Some(c.command),
            None => None,
        }
    }

    /// MCP tool reachability metadata, or `None` when not exposed via `norse-voice-mcp`.
    pub const fn mcp(self) -> Option<McpReachability> {
        surfaces_for(self).mcp
    }

    /// Exact `norse-voice-mcp` tool name (e.g. `"record_request_start"`), or `None` when UI-only.
    pub const fn mcp_tool(self) -> Option<&'static str> {
        match self.mcp() {
            Some(m) => Some(m.tool),
            None => None,
        }
    }

    /// All surfaces through which this action can be invoked (always includes [`ReachableSurface::Keyboard`]).
    pub fn reachable_surfaces(self) -> Vec<ReachableSurface> {
        self.surfaces().list()
    }

    /// Returns `true` when this action is only reachable inside the desktop UI (keyboard / UI controls).
    pub const fn is_ui_only(self) -> bool {
        self.surfaces().is_ui_only()
    }

    /// All actions reachable via the `norse-voice-ctl` CLI.
    pub fn actions_for_cli() -> Vec<Self> {
        list_cli_actions()
    }

    /// All actions reachable via the system tray menu.
    pub fn actions_for_tray() -> Vec<Self> {
        list_tray_actions()
    }

    /// All actions reachable via the `norse-voice-mcp` server.
    pub fn actions_for_mcp() -> Vec<Self> {
        list_mcp_actions()
    }

    /// Full metadata record for this action.
    pub const fn info(self) -> ActionInfo {
        let core = self.core_info();
        ActionInfo {
            id: core.id,
            name: core.name,
            description: core.description,
            group: core.group,
            states: core.states,
            surfaces: surfaces_for(self),
        }
    }

    const fn core_info(self) -> CoreInfo {
        match self {
            Self::TransportRecord => CoreInfo {
                id: "transport.record",
                name: "Start recording",
                description: "Starts recording (with count-in if enabled), or resumes when paused",
                group: ActionGroup::Transport,
                states: StateSet::EDITING,
            },
            Self::TransportNewRecording => CoreInfo {
                id: "transport.new_recording",
                name: "New recording",
                description: "Puts the open take away (keep it with a name, or move it to Trash) and leaves an empty studio ready for Record",
                group: ActionGroup::Transport,
                states: StateSet::STUDIO_IDLE,
            },
            Self::TransportPauseResume => CoreInfo {
                id: "transport.pause_resume",
                name: "Pause or resume",
                description: "Pauses recording without closing the take, or resumes from pause",
                group: ActionGroup::Transport,
                states: StateSet::RECORDING_OR_PAUSED,
            },
            Self::TransportPauseNoPrompter => CoreInfo {
                id: "transport.pause_no_prompter",
                name: "Pause or resume (prompter hidden)",
                description: "Pauses recording when the teleprompter is hidden, or resumes from pause",
                group: ActionGroup::Transport,
                states: StateSet::RECORDING_NO_PROMPTER_OR_PAUSED,
            },
            Self::TransportResumePreroll => CoreInfo {
                id: "transport.resume_preroll",
                name: "Resume with pre-roll",
                description: "Plays the last seconds in headphones before continuing the take",
                group: ActionGroup::Transport,
                states: StateSet::PAUSED,
            },
            Self::TransportStop => CoreInfo {
                id: "transport.stop",
                name: "Stop recording",
                description: "Stops recording and finalizes the take",
                group: ActionGroup::Transport,
                states: StateSet::RECORDING_OR_PAUSED,
            },
            Self::TransportPlayStop => CoreInfo {
                id: "transport.play_stop",
                name: "Play or stop",
                description: "Starts or stops playback of the current take",
                group: ActionGroup::Transport,
                states: StateSet::STUDIO_IDLE,
            },
            Self::TransportPlaySelection => CoreInfo {
                id: "transport.play_selection",
                name: "Play selection",
                description: "Plays the currently selected time range",
                group: ActionGroup::Transport,
                states: StateSet::STUDIO_IDLE,
            },
            Self::TransportRetakeMarker => CoreInfo {
                id: "transport.retake_marker",
                name: "Retake from last marker",
                description: "Cuts back to the last marker or line start and starts a new attempt",
                group: ActionGroup::Transport,
                states: StateSet::RECORDING_NO_PROMPTER_OR_PAUSED,
            },
            Self::TransportGoStart => CoreInfo {
                id: "transport.go_start",
                name: "Go to start",
                description: "Moves the playhead to the start of the take",
                group: ActionGroup::Transport,
                states: StateSet::STUDIO_IDLE,
            },
            Self::TransportGoEnd => CoreInfo {
                id: "transport.go_end",
                name: "Go to end",
                description: "Moves the playhead to the end of the take",
                group: ActionGroup::Transport,
                states: StateSet::STUDIO_IDLE,
            },
            Self::MarkersAdd => CoreInfo {
                id: "markers.add",
                name: "Add marker",
                description: "Places a marker at the current playhead or recording position",
                group: ActionGroup::Markers,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::MarkersPrev => CoreInfo {
                id: "markers.prev",
                name: "Previous marker",
                description: "Jumps the playhead to the previous marker",
                group: ActionGroup::Markers,
                states: StateSet::STUDIO_IDLE,
            },
            Self::MarkersNext => CoreInfo {
                id: "markers.next",
                name: "Next marker",
                description: "Jumps the playhead to the next marker",
                group: ActionGroup::Markers,
                states: StateSet::STUDIO_IDLE,
            },
            Self::PrompterToggle => CoreInfo {
                id: "prompter.toggle",
                name: "Show or hide prompter",
                description: "Shows or hides the teleprompter in Recording studio",
                group: ActionGroup::Prompter,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::PrompterNext => CoreInfo {
                id: "prompter.next",
                name: "Next line",
                description: "Advances the teleprompter to the next script line while recording",
                group: ActionGroup::Prompter,
                states: StateSet::RECORDING_WITH_PROMPTER,
            },
            Self::PrompterRetake => CoreInfo {
                id: "prompter.retake",
                name: "Retake line",
                description: "Marks the current attempt for retake and restarts the line",
                group: ActionGroup::Prompter,
                states: StateSet::RECORDING_WITH_PROMPTER,
            },
            Self::PrompterPrev => CoreInfo {
                id: "prompter.prev",
                name: "Previous line",
                description: "Goes back one script line while recording, to read it again",
                group: ActionGroup::Prompter,
                states: StateSet::RECORDING_WITH_PROMPTER,
            },
            Self::PrompterNextPaused => CoreInfo {
                id: "prompter.next_paused",
                name: "Next line (paused)",
                description: "Moves the teleprompter forward one line while recording stays paused",
                group: ActionGroup::Prompter,
                states: StateSet::PAUSED,
            },
            Self::PrompterPrevPaused => CoreInfo {
                id: "prompter.prev_paused",
                name: "Previous line (paused)",
                description: "Moves the teleprompter back one line while recording stays paused",
                group: ActionGroup::Prompter,
                states: StateSet::PAUSED,
            },
            Self::PrompterSpeedUp => CoreInfo {
                id: "prompter.speed_up",
                name: "Increase prompter speed",
                description: "Increases teleprompter speed by 10 words per minute",
                group: ActionGroup::Prompter,
                states: StateSet::RECORDING_WITH_PROMPTER,
            },
            Self::PrompterSpeedDown => CoreInfo {
                id: "prompter.speed_down",
                name: "Decrease prompter speed",
                description: "Decreases teleprompter speed by 10 words per minute",
                group: ActionGroup::Prompter,
                states: StateSet::RECORDING_WITH_PROMPTER,
            },
            Self::PrompterPopOut => CoreInfo {
                id: "prompter.pop_out",
                name: "Pop out prompter window",
                description: "Opens or closes the separate mirror-capable teleprompter window",
                group: ActionGroup::Prompter,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::PrompterFullscreen => CoreInfo {
                id: "prompter.fullscreen",
                name: "Toggle prompter fullscreen",
                description: "Toggles fullscreen in the popped-out teleprompter window",
                group: ActionGroup::Prompter,
                states: StateSet::PROMPTER_WINDOW,
            },
            Self::NavPlayheadBack => CoreInfo {
                id: "nav.playhead_back",
                name: "Move playhead back (1 s)",
                description: "Moves the playhead 1 second backward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPlayheadForward => CoreInfo {
                id: "nav.playhead_forward",
                name: "Move playhead forward (1 s)",
                description: "Moves the playhead 1 second forward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPlayheadBackCoarse => CoreInfo {
                id: "nav.playhead_back_coarse",
                name: "Move playhead back (10 s)",
                description: "Moves the playhead 10 seconds backward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPlayheadForwardCoarse => CoreInfo {
                id: "nav.playhead_forward_coarse",
                name: "Move playhead forward (10 s)",
                description: "Moves the playhead 10 seconds forward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavNudgeBack => CoreInfo {
                id: "nav.nudge_back",
                name: "Nudge playhead back (10 ms)",
                description: "Moves the playhead 10 milliseconds backward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavNudgeForward => CoreInfo {
                id: "nav.nudge_forward",
                name: "Nudge playhead forward (10 ms)",
                description: "Moves the playhead 10 milliseconds forward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPrevLine => CoreInfo {
                id: "nav.prev_line",
                name: "Previous script line",
                description: "Jumps the playhead to the previous script line",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavNextLine => CoreInfo {
                id: "nav.next_line",
                name: "Next script line",
                description: "Jumps the playhead to the next script line",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPageBack => CoreInfo {
                id: "nav.page_back",
                name: "Scroll timeline back",
                description: "Scrolls the timeline one viewport width backward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavPageForward => CoreInfo {
                id: "nav.page_forward",
                name: "Scroll timeline forward",
                description: "Scrolls the timeline one viewport width forward",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavShuttleReverse => CoreInfo {
                id: "nav.shuttle_reverse",
                name: "Shuttle reverse",
                description: "Scrubs backward at 1x, 2x, or 4x speed on repeated presses",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavShuttleStop => CoreInfo {
                id: "nav.shuttle_stop",
                name: "Shuttle stop",
                description: "Stops shuttle playback",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::NavShuttleForward => CoreInfo {
                id: "nav.shuttle_forward",
                name: "Shuttle forward",
                description: "Scrubs forward at 1x, 2x, or 4x speed on repeated presses",
                group: ActionGroup::Navigation,
                states: StateSet::STUDIO_IDLE,
            },
            Self::EditCut => CoreInfo {
                id: "edit.cut",
                name: "Cut selection",
                description: "Marks the selected time range as cut in the non-destructive edit list",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditCutBeforePlayhead => CoreInfo {
                id: "edit.cut_before_playhead",
                name: "Cut before playhead",
                description: "Marks everything from the start of the take up to the playhead as cut in the non-destructive edit list",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditCutAfterPlayhead => CoreInfo {
                id: "edit.cut_after_playhead",
                name: "Cut after playhead",
                description: "Marks everything from the playhead to the end of the take as cut in the non-destructive edit list",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditSplit => CoreInfo {
                id: "edit.split",
                name: "Split part",
                description: "Creates a new export part boundary at the playhead",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditSplitAtPlayhead => CoreInfo {
                id: "edit.split_at_playhead",
                name: "Split at playhead",
                description: "Sets a split point on every track at the playhead, so the piece between two split points can be picked and deleted",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditBladeMode => CoreInfo {
                id: "edit.blade_mode",
                name: "Blade mode",
                description: "Turns blade mode on or off: a click on the tracks sets a split point there",
                group: ActionGroup::Editing,
                states: StateSet::STUDIO_IDLE,
            },
            Self::EditAddChapter => CoreInfo {
                id: "edit.add_chapter",
                name: "Add chapter",
                description: "Adds a named chapter boundary at the playhead",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditUndo => CoreInfo {
                id: "edit.undo",
                name: "Undo",
                description: "Undoes the most recent edit or mixer change",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditRedo => CoreInfo {
                id: "edit.redo",
                name: "Redo",
                description: "Redoes the last undone edit or mixer change",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditSelectAll => CoreInfo {
                id: "edit.select_all",
                name: "Select all",
                description: "Selects the full duration of the current take",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditHistory => CoreInfo {
                id: "edit.history",
                name: "Edit history",
                description: "Opens or closes the edit history drawer",
                group: ActionGroup::Editing,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::EditEdgeNudgeBack => CoreInfo {
                id: "edit.edge_nudge_back",
                name: "Nudge cut edge back (10 ms)",
                description: "Moves the selected cut edge or selection boundary 10 milliseconds backward",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditEdgeNudgeForward => CoreInfo {
                id: "edit.edge_nudge_forward",
                name: "Nudge cut edge forward (10 ms)",
                description: "Moves the selected cut edge or selection boundary 10 milliseconds forward",
                group: ActionGroup::Editing,
                states: StateSet::EDITING,
            },
            Self::EditExport => CoreInfo {
                id: "edit.export",
                name: "Export...",
                description: "Opens the export dialog for the current take",
                group: ActionGroup::Editing,
                states: StateSet::STUDIO_IDLE,
            },
            Self::ViewZoomIn => CoreInfo {
                id: "view.zoom_in",
                name: "Zoom in",
                description: "Zooms the timeline in around the playhead",
                group: ActionGroup::View,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::ViewZoomOut => CoreInfo {
                id: "view.zoom_out",
                name: "Zoom out",
                description: "Zooms the timeline out around the playhead",
                group: ActionGroup::View,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::ViewZoomFit => CoreInfo {
                id: "view.zoom_fit",
                name: "Zoom to whole take",
                description: "Fits the entire take into the timeline viewport",
                group: ActionGroup::View,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::ViewZoomSelection => CoreInfo {
                id: "view.zoom_selection",
                name: "Zoom to selection",
                description: "Zooms the timeline to fit the current selection",
                group: ActionGroup::View,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::ViewFollowPlayhead => CoreInfo {
                id: "view.follow_playhead",
                name: "Follow recording head",
                description: "Resumes auto-scrolling the timeline to follow the recording head",
                group: ActionGroup::View,
                states: StateSet::RECORDING_ANY,
            },
            Self::MixerMuteMic => CoreInfo {
                id: "mixer.mute_mic",
                name: "Mute mic (in studio)",
                description: "Toggles microphone mute while in Recording studio",
                group: ActionGroup::Mixer,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::MixerMuteApp => CoreInfo {
                id: "mixer.mute_app",
                name: "Mute mic (other tabs)",
                description: "Toggles microphone mute on Device, Profiles, and Settings tabs",
                group: ActionGroup::Mixer,
                states: StateSet::OTHER_TAB,
            },
            Self::MixerToggleCompare => CoreInfo {
                id: "mixer.toggle_compare",
                name: "Toggle A/B compare",
                description: "Toggles monitoring between processed and unprocessed sound",
                group: ActionGroup::Mixer,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::MixerToggleAdvanced => CoreInfo {
                id: "mixer.toggle_advanced",
                name: "Toggle Simple / Advanced mixer",
                description: "Switches between Simple and Advanced mixer controls",
                group: ActionGroup::Mixer,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::SoundboardSlot1 => soundboard_slot_info(1),
            Self::SoundboardSlot2 => soundboard_slot_info(2),
            Self::SoundboardSlot3 => soundboard_slot_info(3),
            Self::SoundboardSlot4 => soundboard_slot_info(4),
            Self::SoundboardSlot5 => soundboard_slot_info(5),
            Self::SoundboardSlot6 => soundboard_slot_info(6),
            Self::SoundboardSlot7 => soundboard_slot_info(7),
            Self::SoundboardSlot8 => soundboard_slot_info(8),
            Self::SoundboardSlot9 => soundboard_slot_info(9),
            Self::SoundboardSlot10 => soundboard_slot_info(10),
            Self::SoundboardSlot11 => soundboard_slot_info(11),
            Self::SoundboardSlot12 => soundboard_slot_info(12),
            Self::SoundboardSlot13 => soundboard_slot_info(13),
            Self::SoundboardSlot14 => soundboard_slot_info(14),
            Self::SoundboardSlot15 => soundboard_slot_info(15),
            Self::SoundboardSlot16 => soundboard_slot_info(16),
            Self::SoundboardStopAll => CoreInfo {
                id: "soundboard.stop_all",
                name: "Stop all soundboard sounds",
                description: "Stops all playing soundboard pads with a smooth fade-out",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardToggleMute => CoreInfo {
                id: "soundboard.mute",
                name: "Mute soundboard",
                description: "Mutes or unmutes the soundboard master bus",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardDuck => CoreInfo {
                id: "soundboard.duck",
                name: "Duck soundboard",
                description: "Turns the soundboard down by a fixed 12 dB, or back up; it does not follow your voice",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardCueOnly => CoreInfo {
                id: "soundboard.cue_only",
                name: "Toggle soundboard cue-only mode",
                description: "Routes triggered pads to headphones only without entering the mix or recording",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardBankPrev => CoreInfo {
                id: "soundboard.bank.prev",
                name: "Previous soundboard bank",
                description: "Switches to the previous soundboard bank",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardBankNext => CoreInfo {
                id: "soundboard.bank.next",
                name: "Next soundboard bank",
                description: "Switches to the next soundboard bank",
                group: ActionGroup::Soundboard,
                states: StateSet::GLOBAL,
            },
            Self::SoundboardBank1 => soundboard_bank_info(1),
            Self::SoundboardBank2 => soundboard_bank_info(2),
            Self::SoundboardBank3 => soundboard_bank_info(3),
            Self::SoundboardBank4 => soundboard_bank_info(4),
            Self::SoundboardBank5 => soundboard_bank_info(5),
            Self::SoundboardBank6 => soundboard_bank_info(6),
            Self::SoundboardBank7 => soundboard_bank_info(7),
            Self::SoundboardBank8 => soundboard_bank_info(8),
            Self::SoundboardPadRow => CoreInfo {
                id: "soundboard.pad_row",
                name: "Show or hide the pad row",
                description: "Shows or hides the soundboard's pad row above the transport in Recording studio",
                group: ActionGroup::Soundboard,
                states: StateSet::STUDIO_ALWAYS,
            },
            Self::WindowTabDevice => CoreInfo {
                id: "window.tab_device",
                name: "Go to Device tab",
                description: "Switches to the Device tab",
                group: ActionGroup::Window,
                states: StateSet::GLOBAL,
            },
            Self::WindowTabStudio => CoreInfo {
                id: "window.tab_studio",
                name: "Go to Recording studio tab",
                description: "Switches to the Recording studio tab",
                group: ActionGroup::Window,
                states: StateSet::GLOBAL,
            },
            Self::WindowTabSoundboard => CoreInfo {
                id: "window.tab_soundboard",
                name: "Go to Soundboard tab",
                description: "Switches to the Soundboard tab",
                group: ActionGroup::Window,
                states: StateSet::GLOBAL,
            },
            Self::WindowTabProfiles => CoreInfo {
                id: "window.tab_profiles",
                name: "Go to Profiles tab",
                description: "Switches to the Profiles tab",
                group: ActionGroup::Window,
                states: StateSet::GLOBAL,
            },
            Self::WindowTabSettings => CoreInfo {
                id: "window.tab_settings",
                name: "Go to Settings tab",
                description: "Switches to the Settings tab",
                group: ActionGroup::Window,
                states: StateSet::GLOBAL,
            },
            Self::WindowSaveProfile => CoreInfo {
                id: "window.save_profile",
                name: "Save profile",
                description: "Saves changes to the current hardware profile",
                group: ActionGroup::Window,
                states: StateSet::OTHER_TAB,
            },
            Self::WindowCloseDialog => CoreInfo {
                id: "window.close_dialog",
                name: "Close popover or dialog",
                description: "Closes the active popover or dialog (never stops recording)",
                group: ActionGroup::Window,
                states: StateSet::OTHER_TAB
                    .union(StateSet::SOUNDBOARD)
                    .union(StateSet::STUDIO_IDLE),
            },
        }
    }
}

const fn soundboard_slot_info(slot: u8) -> CoreInfo {
    const TABLE: [(&str, &str); 16] = [
        ("soundboard.slot.1", "Play soundboard pad 1"),
        ("soundboard.slot.2", "Play soundboard pad 2"),
        ("soundboard.slot.3", "Play soundboard pad 3"),
        ("soundboard.slot.4", "Play soundboard pad 4"),
        ("soundboard.slot.5", "Play soundboard pad 5"),
        ("soundboard.slot.6", "Play soundboard pad 6"),
        ("soundboard.slot.7", "Play soundboard pad 7"),
        ("soundboard.slot.8", "Play soundboard pad 8"),
        ("soundboard.slot.9", "Play soundboard pad 9"),
        ("soundboard.slot.10", "Play soundboard pad 10"),
        ("soundboard.slot.11", "Play soundboard pad 11"),
        ("soundboard.slot.12", "Play soundboard pad 12"),
        ("soundboard.slot.13", "Play soundboard pad 13"),
        ("soundboard.slot.14", "Play soundboard pad 14"),
        ("soundboard.slot.15", "Play soundboard pad 15"),
        ("soundboard.slot.16", "Play soundboard pad 16"),
    ];
    let (id, name) = TABLE[(slot - 1) as usize];
    CoreInfo {
        id,
        name,
        description: "Triggers the corresponding pad slot in the active soundboard bank",
        group: ActionGroup::Soundboard,
        states: StateSet::GLOBAL,
    }
}

const fn soundboard_bank_info(bank: u8) -> CoreInfo {
    const TABLE: [(&str, &str); 8] = [
        ("soundboard.bank.1", "Select soundboard bank 1"),
        ("soundboard.bank.2", "Select soundboard bank 2"),
        ("soundboard.bank.3", "Select soundboard bank 3"),
        ("soundboard.bank.4", "Select soundboard bank 4"),
        ("soundboard.bank.5", "Select soundboard bank 5"),
        ("soundboard.bank.6", "Select soundboard bank 6"),
        ("soundboard.bank.7", "Select soundboard bank 7"),
        ("soundboard.bank.8", "Select soundboard bank 8"),
    ];
    let (id, name) = TABLE[(bank - 1) as usize];
    CoreInfo {
        id,
        name,
        description: "Switches the active soundboard bank",
        group: ActionGroup::Soundboard,
        states: StateSet::GLOBAL,
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl Serialize for Action {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_id(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown keymap action {s:?}")))
    }
}
