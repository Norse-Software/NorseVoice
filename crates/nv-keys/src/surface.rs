//! Reachability metadata for [`Action`] across non-keyboard surfaces: Tray, CLI, and MCP.
//!
//! Every [`Action`] is always bindable on the keyboard (and foot pedals sending keyboard keys)
//! inside Norse Voice. A subset of actions can also be triggered from:
//! - the system tray menu (`norse-voice --tray`),
//! - the CLI (`norse-voice-ctl ...`, including global desktop shortcuts under Wayland), and
//! - the MCP server (`norse-voice-mcp`).
//!
//! Safety rules (D17.10, D17.17, D17.29) are recorded directly in the metadata:
//! - Recording can never be started from the tray.
//! - Starting or resuming recording via CLI (`studio record`, `studio resume`) or MCP
//!   (`record_request_start`, `record_request_resume`) creates a pending confirmation in the app.
//! - Pausing and stopping (`studio pause`/`stop`, `record_pause`/`record_stop`) act immediately
//!   without confirmation because both preserve all recorded audio safely on disk.

use crate::action::Action;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Input or control surface through which an [`Action`] can be triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReachableSurface {
    /// Keyboard or foot-pedal shortcut inside Norse Voice (or the popped-out prompter window).
    Keyboard,
    /// System tray menu (`norse-voice --tray`).
    Tray,
    /// Command-line client (`norse-voice-ctl`).
    Cli,
    /// Model Context Protocol server (`norse-voice-mcp`).
    Mcp,
}

impl ReachableSurface {
    /// Human-readable surface name.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Keyboard => "Keyboard",
            Self::Tray => "Tray",
            Self::Cli => "CLI",
            Self::Mcp => "MCP",
        }
    }
}

impl fmt::Display for ReachableSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// System tray reachability for an [`Action`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayReachability {
    /// Menu item label shown in `norse-voice --tray`.
    pub label: &'static str,
    /// Optional visibility or state note.
    pub note: Option<&'static str>,
}

/// CLI (`norse-voice-ctl`) reachability for an [`Action`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CliReachability {
    /// Subcommand passed to `norse-voice-ctl` (e.g. `"studio record"`, `"studio pause"`).
    pub command: &'static str,
    /// Full invocation template including `norse-voice-ctl` and any arguments.
    pub invocation: &'static str,
    /// Whether this command creates a pending confirmation in the app instead of acting immediately.
    pub requires_confirmation: bool,
    /// Optional usage or safety note.
    pub note: Option<&'static str>,
}

/// MCP (`norse-voice-mcp`) tool reachability for an [`Action`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpReachability {
    /// Exact MCP tool name (e.g. `"record_request_start"`, `"record_pause"`, `"cut"`).
    pub tool: &'static str,
    /// Whether invoking this tool requires in-app confirmation (`pending` flow).
    pub requires_confirmation: bool,
    /// Safety, rate-limit, or state restriction note for AI assistants and documentation.
    pub safety_note: &'static str,
}

/// Non-keyboard surfaces through which an [`Action`] can be invoked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSurfaces {
    pub tray: Option<TrayReachability>,
    pub cli: Option<CliReachability>,
    pub mcp: Option<McpReachability>,
}

impl ActionSurfaces {
    /// An action only reachable inside the desktop UI (keyboard, foot pedal, or UI controls).
    pub const UI_ONLY: Self = Self {
        tray: None,
        cli: None,
        mcp: None,
    };

    /// Returns `true` when the action has no Tray, CLI, or MCP entry point.
    pub const fn is_ui_only(self) -> bool {
        self.tray.is_none() && self.cli.is_none() && self.mcp.is_none()
    }

    /// Lists all surfaces that can invoke this action (always includes [`ReachableSurface::Keyboard`]).
    pub fn list(self) -> Vec<ReachableSurface> {
        let mut out = vec![ReachableSurface::Keyboard];
        if self.tray.is_some() {
            out.push(ReachableSurface::Tray);
        }
        if self.cli.is_some() {
            out.push(ReachableSurface::Cli);
        }
        if self.mcp.is_some() {
            out.push(ReachableSurface::Mcp);
        }
        out
    }
}

/// Returns all actions reachable via the `norse-voice-ctl` CLI, in [`Action::ALL`] order.
pub fn actions_for_cli() -> Vec<Action> {
    Action::ALL
        .into_iter()
        .filter(|a| a.cli().is_some())
        .collect()
}

/// Returns all actions reachable via the system tray menu, in [`Action::ALL`] order.
pub fn actions_for_tray() -> Vec<Action> {
    Action::ALL
        .into_iter()
        .filter(|a| a.tray().is_some())
        .collect()
}

/// Returns all actions reachable via the `norse-voice-mcp` server, in [`Action::ALL`] order.
pub fn actions_for_mcp() -> Vec<Action> {
    Action::ALL
        .into_iter()
        .filter(|a| a.mcp().is_some())
        .collect()
}

const TRAY_PAUSE_RESUME: TrayReachability = TrayReachability {
    label: "Pause recording / Resume recording",
    note: Some("Shows 'Pause recording' while recording and 'Resume recording' while paused"),
};

const CLI_STUDIO_PAUSE: CliReachability = CliReachability {
    command: "studio pause",
    invocation: "norse-voice-ctl studio pause",
    requires_confirmation: false,
    note: Some(
        "Only pauses, it cannot resume: resuming from a command line is 'norse-voice-ctl studio resume', which needs a confirmation in the app",
    ),
};

const MCP_RECORD_PAUSE: McpReachability = McpReachability {
    tool: "record_pause",
    requires_confirmation: false,
    safety_note: "Pauses active recording without confirmation; resuming via record_request_resume requires in-app confirmation (60 s expiry)",
};

const TRAY_MUTE: TrayReachability = TrayReachability {
    label: "Mute",
    note: Some("Toggle check item shown per controllable device"),
};

const CLI_SET_MUTE: CliReachability = CliReachability {
    command: "set",
    invocation: "norse-voice-ctl set <device> input.mute on|off",
    requires_confirmation: false,
    note: Some("Targets a specific device id; RustGuard and verification rules still apply"),
};

const MCP_MUTE: McpReachability = McpReachability {
    tool: "mute",
    requires_confirmation: false,
    safety_note: "Subject to rate limit (max 5 writes/s) and RustGuard capability check",
};

const CLI_SOUNDBOARD_PLAY: CliReachability = CliReachability {
    command: "soundboard play",
    invocation: "norse-voice-ctl soundboard play <slot|id> [--bank <n>] [--cue]",
    requires_confirmation: false,
    note: Some(
        "Triggers a pad on the active or specified bank; wakes the playback engine on demand and stops it 5 s after playback finishes",
    ),
};

const MCP_SOUNDBOARD_PLAY: McpReachability = McpReachability {
    tool: "soundboard_play",
    requires_confirmation: false,
    safety_note: "Blocked during active recording or when Norse Voice Mix is enabled unless 'Allow the assistant to trigger soundboard clips' is enabled in the app (or cue_only: true); max 2 starts/s",
};

const CLI_SOUNDBOARD_LEVEL: CliReachability = CliReachability {
    command: "soundboard level",
    invocation: "norse-voice-ctl soundboard level [--gain-db <db>] [--mute on|off] [--duck on|off]",
    requires_confirmation: false,
    note: Some("Controls master soundboard gain, mute, and Duck (a fixed -12 dB)"),
};

const MCP_SOUNDBOARD_SET_LEVEL: McpReachability = McpReachability {
    tool: "soundboard_set_level",
    requires_confirmation: false,
    safety_note: "Follows D6 step/rate limits (±6 dB per call, max 5 writes/s); blocked during active recording unless assistant soundboard triggering is enabled",
};

const CLI_SOUNDBOARD_BANK: CliReachability = CliReachability {
    command: "soundboard bank",
    invocation: "norse-voice-ctl soundboard bank <n|next|prev>",
    requires_confirmation: false,
    note: Some("Switches the active soundboard bank"),
};

/// Static reachability table for every [`Action`].
pub(crate) const fn surfaces_for(action: Action) -> ActionSurfaces {
    match action {
        Action::TransportRecord => ActionSurfaces {
            // D17.29: recording can never be started from the tray menu.
            tray: None,
            cli: Some(CliReachability {
                command: "studio record",
                invocation: "norse-voice-ctl studio record [--source <id>] [--title <name>] [--count-in <ms>]",
                requires_confirmation: true,
                note: Some(
                    "Creates a pending confirmation in the app; never starts recording directly",
                ),
            }),
            mcp: Some(McpReachability {
                tool: "record_request_start",
                requires_confirmation: true,
                safety_note: "Creates a pending confirmation in the app (60 s expiry); never starts recording directly",
            }),
        },
        Action::TransportPauseResume => ActionSurfaces {
            tray: Some(TRAY_PAUSE_RESUME),
            cli: Some(CLI_STUDIO_PAUSE),
            mcp: Some(MCP_RECORD_PAUSE),
        },
        Action::TransportPauseNoPrompter => ActionSurfaces {
            tray: Some(TrayReachability {
                label: TRAY_PAUSE_RESUME.label,
                note: Some("Tray pause/resume applies regardless of teleprompter visibility"),
            }),
            cli: Some(CliReachability {
                note: Some(
                    "Only pauses, regardless of teleprompter visibility. Resuming is 'norse-voice-ctl studio resume', which needs a confirmation in the app",
                ),
                ..CLI_STUDIO_PAUSE
            }),
            mcp: Some(MCP_RECORD_PAUSE),
        },
        Action::TransportResumePreroll => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "studio resume",
                invocation: "norse-voice-ctl studio resume --preroll 3",
                requires_confirmation: true,
                note: Some(
                    "Creates a pending confirmation in the app; the pre-roll (0 to 10 s) plays in the headphones, so it needs headphones",
                ),
            }),
            mcp: Some(McpReachability {
                tool: "record_request_resume",
                requires_confirmation: true,
                safety_note: "Creates a pending confirmation in the app (60 s expiry); never resumes recording directly",
            }),
        },
        Action::TransportStop => ActionSurfaces {
            tray: Some(TrayReachability {
                label: "Stop recording",
                note: Some("Shown while recording or paused"),
            }),
            cli: Some(CliReachability {
                command: "studio stop",
                invocation: "norse-voice-ctl studio stop",
                requires_confirmation: false,
                note: Some("Stops active recording cleanly and finalizes the take"),
            }),
            mcp: Some(McpReachability {
                tool: "record_stop",
                requires_confirmation: false,
                safety_note: "Stops active recording cleanly without confirmation and preserves all recorded files on disk",
            }),
        },
        Action::TransportRetakeMarker => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "studio resume --mode pick-up",
                invocation: "norse-voice-ctl studio resume --mode pick-up",
                requires_confirmation: true,
                note: Some(
                    "Goes back to the start of the current line, or to the last marker, and asks to resume from there; requires confirmation in the app",
                ),
            }),
            mcp: Some(McpReachability {
                tool: "record_request_resume",
                requires_confirmation: true,
                safety_note: "Pass mode=\"pick_up\"; creates a pending confirmation in the app (60 s expiry)",
            }),
        },
        Action::MarkersAdd => ActionSurfaces {
            tray: Some(TrayReachability {
                label: "Add marker",
                note: Some("Shown while recording or paused"),
            }),
            cli: Some(CliReachability {
                command: "studio marker",
                invocation: "norse-voice-ctl studio marker [--label <text>] [--at-ms <ms> [--edited]]",
                requires_confirmation: false,
                note: Some(
                    "Adds a marker at the current position, or at --at-ms in the take (raw recording time; add --edited for the time the timeline shows)",
                ),
            }),
            mcp: Some(McpReachability {
                tool: "record_marker",
                requires_confirmation: false,
                safety_note: "Non-destructive; adds a marker at the recording head (use add_marker for saved takes)",
            }),
        },
        Action::PrompterRetake => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "studio retake",
                invocation: "norse-voice-ctl studio retake [--line <id>]",
                requires_confirmation: false,
                note: Some("Marks a retake on the active teleprompter line"),
            }),
            mcp: None,
        },
        Action::EditCut => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "cut",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list op logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditCutBeforePlayhead => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "cut_before_playhead",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list op logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditCutAfterPlayhead => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "cut_after_playhead",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list op logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditSplit => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "split_part",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list op logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditSplitAtPlayhead => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "split_at",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list split point logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditAddChapter => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "add_chapter",
                requires_confirmation: false,
                safety_note: "Non-destructive edit-list op logged as one undoable 'Assistant' step; blocked while recording",
            }),
        },
        Action::EditUndo => ActionSurfaces {
            tray: None,
            cli: None,
            mcp: Some(McpReachability {
                tool: "undo_assistant_edit",
                requires_confirmation: false,
                safety_note: "Only undoes the assistant's own topmost edit step (use mixer_undo for mixer changes); never undoes user edits",
            }),
        },
        Action::EditExport => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "studio export",
                invocation: "norse-voice-ctl studio export <take> <out-dir-or-file> [--preset <id>] [--what mix|tracks|parts|lines] [--wait] [--raw]",
                requires_confirmation: false,
                note: Some("Starts an export job and never overwrites existing files"),
            }),
            mcp: Some(McpReachability {
                tool: "export_take",
                requires_confirmation: false,
                safety_note: "Restricted to Export/ or user-approved folders; never overwrites existing files (collisions get ' (2)')",
            }),
        },
        Action::MixerMuteMic | Action::MixerMuteApp => ActionSurfaces {
            tray: Some(TRAY_MUTE),
            cli: Some(CLI_SET_MUTE),
            mcp: Some(MCP_MUTE),
        },
        Action::SoundboardSlot1
        | Action::SoundboardSlot2
        | Action::SoundboardSlot3
        | Action::SoundboardSlot4
        | Action::SoundboardSlot5
        | Action::SoundboardSlot6
        | Action::SoundboardSlot7
        | Action::SoundboardSlot8
        | Action::SoundboardSlot9
        | Action::SoundboardSlot10
        | Action::SoundboardSlot11
        | Action::SoundboardSlot12
        | Action::SoundboardSlot13
        | Action::SoundboardSlot14
        | Action::SoundboardSlot15
        | Action::SoundboardSlot16 => ActionSurfaces {
            tray: None,
            cli: Some(CLI_SOUNDBOARD_PLAY),
            mcp: Some(MCP_SOUNDBOARD_PLAY),
        },
        Action::SoundboardStopAll => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "soundboard stop-all",
                invocation: "norse-voice-ctl soundboard stop-all [--fade-ms <ms>]",
                requires_confirmation: false,
                note: Some("Stops all active soundboard pads with a smooth fade-out"),
            }),
            mcp: Some(McpReachability {
                tool: "soundboard_stop_all",
                requires_confirmation: false,
                safety_note: "Always allowed without confirmation (safe direction); fades out all active pads",
            }),
        },
        Action::SoundboardToggleMute | Action::SoundboardDuck => ActionSurfaces {
            tray: None,
            cli: Some(CLI_SOUNDBOARD_LEVEL),
            mcp: Some(MCP_SOUNDBOARD_SET_LEVEL),
        },
        Action::SoundboardBankPrev
        | Action::SoundboardBankNext
        | Action::SoundboardBank1
        | Action::SoundboardBank2
        | Action::SoundboardBank3
        | Action::SoundboardBank4
        | Action::SoundboardBank5
        | Action::SoundboardBank6
        | Action::SoundboardBank7
        | Action::SoundboardBank8 => ActionSurfaces {
            tray: None,
            cli: Some(CLI_SOUNDBOARD_BANK),
            mcp: None,
        },
        Action::WindowSaveProfile => ActionSurfaces {
            tray: None,
            cli: Some(CliReachability {
                command: "save",
                invocation: "norse-voice-ctl save <device> <name>",
                requires_confirmation: false,
                note: Some("Saves profile as a file on this computer, never on the microphone"),
            }),
            mcp: Some(McpReachability {
                tool: "save_profile",
                requires_confirmation: false,
                safety_note: "Creates a new profile only (create_only); overwriting an existing profile requires confirmation in the app",
            }),
        },
        // UI-only actions (playback, playhead navigation, zoom, teleprompter display, tab switching, dialogs).
        Action::TransportPlayStop
        | Action::TransportPlaySelection
        | Action::TransportGoStart
        | Action::TransportGoEnd
        | Action::MarkersPrev
        | Action::MarkersNext
        | Action::PrompterToggle
        | Action::PrompterNext
        | Action::PrompterPrev
        | Action::PrompterNextPaused
        | Action::PrompterPrevPaused
        | Action::PrompterSpeedUp
        | Action::PrompterSpeedDown
        | Action::PrompterPopOut
        | Action::PrompterFullscreen
        | Action::NavPlayheadBack
        | Action::NavPlayheadForward
        | Action::NavPlayheadBackCoarse
        | Action::NavPlayheadForwardCoarse
        | Action::NavNudgeBack
        | Action::NavNudgeForward
        | Action::NavPrevLine
        | Action::NavNextLine
        | Action::NavPageBack
        | Action::NavPageForward
        | Action::NavShuttleReverse
        | Action::NavShuttleStop
        | Action::NavShuttleForward
        | Action::EditRedo
        | Action::EditSelectAll
        | Action::EditHistory
        | Action::EditEdgeNudgeBack
        | Action::EditEdgeNudgeForward
        | Action::ViewZoomIn
        | Action::ViewZoomOut
        | Action::ViewZoomFit
        | Action::ViewZoomSelection
        | Action::ViewFollowPlayhead
        | Action::MixerToggleCompare
        | Action::MixerToggleAdvanced
        | Action::SoundboardCueOnly
        | Action::SoundboardPadRow
        | Action::TransportNewRecording
        | Action::EditBladeMode
        | Action::WindowTabDevice
        | Action::WindowTabStudio
        | Action::WindowTabSoundboard
        | Action::WindowTabProfiles
        | Action::WindowTabSettings
        | Action::WindowCloseDialog => ActionSurfaces::UI_ONLY,
    }
}
