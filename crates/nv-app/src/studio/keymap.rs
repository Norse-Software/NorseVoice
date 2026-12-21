//! The person's keys in the app (S4, D17.27, D17.29): which key does what, per studio state.
//!
//! The table itself is `nv-keys` ([`Keymap`]): the presets "Norse Voice" and "Like a DAW", the
//! person's changes and the per-state collision check. It is read from `keys.toml`
//! (`$XDG_CONFIG_HOME/norse-voice/`) once at start ([`Keys::load`]) and changed only by the key
//! editor (`crate::keys_ui`), which writes the file again. Nothing here watches or polls the file.
//!
//! From a key to what happens, in two steps:
//!
//! * [`effect`]: what an nv-keys [`Action`] does in a [`StudioState`], whatever the view shows.
//!   `None` when it does nothing there, or nothing yet (cutting and playback come later; [`note`]
//!   says so in the editor). The soundboard's keys are `crate::soundboard::keys`.
//! * [`commands`]: that effect for the view as it is now: [`StudioAction`]s for the service, or a
//!   change only this window makes (a sheet, Simple or Advanced). Empty when there is nothing to
//!   do (no take shown, no script loaded), and then the key is left to the rest of the window.
//!
//! The app keeps its own keys: Ctrl+1 to Ctrl+6 (tabs), Ctrl+S (save the profile) and Ctrl+T (show
//! the teleprompter). The editor shows them but does not change them, and no other action may take
//! them ([`refusal`]). Esc never stops a recording (D17.29): the editor refuses it, and a
//! hand-written `keys.toml` that tries is ignored for that key ([`Keys::take`]).

// --- edit ---
use super::edit::{EditCmd, EditKey, NUDGE_MS};
use super::state::{Sheet, StudioAction, StudioView, TimelineCmd};
use crate::keys_ui::Editor;
use eframe::egui::{self, Event, InputState};
use nv_ipc::{ResumeMode, StudioMarkerKind, StudioTransportState};
use nv_keys::{Action, Key, KeyCombo, KeyStore, Keymap, Modifiers, StateSet, StudioState};

/// Pre-roll for "Resume with pre-roll", in seconds (research 05, 4.4).
pub const PREROLL_SECS: f32 = 2.0;
/// One step of the teleprompter speed keys, in words per minute.
pub const WPM_STEP: i16 = 10;
/// The slowest and fastest teleprompter speed the keys go to.
const WPM_RANGE: (i32, i32) = (60, 300);

/// What an action does in a state, independent of what the view shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Start a new take.
    Record,
    /// Pause the take.
    Pause,
    /// Resume where it paused.
    ResumeHere,
    /// Resume with the last seconds in the headphones first.
    ResumePreroll,
    /// Resume as a new attempt from the last marker or line start.
    PickUp,
    /// While recording: pause, then pick up from the last marker.
    RetakeFromMarker,
    /// Stop the take.
    Stop,
    /// A marker at the recording position.
    Marker,
    /// The teleprompter's next line.
    NextLine,
    /// Back to the previous script line.
    PrevLine,
    /// A new take of the current line.
    RetakeLine,
    /// Move the teleprompter by lines while paused.
    PrompterLine(i8),
    /// Teleprompter speed, in words per minute.
    PrompterSpeed(i16),
    /// Show or hide the teleprompter.
    TogglePrompter,
    /// Undo the last edit.
    Undo,
    /// Redo it.
    Redo,
    /// Open the export dialog.
    Export,
    /// Mute or unmute the microphone's channel.
    MuteMic,
    /// Toggle A/B compare on the active software strip.
    ToggleCompare,
    /// Simple or Advanced.
    ToggleAdvanced,
    /// Close the open sheet or dialog.
    CloseSheet,
    // --- timeline ---
    /// Zoom, scroll, playhead or selection (`timeline.rs`).
    Timeline(TimelineCmd),
    // --- prompter ---
    /// Open or close the teleprompter's own window.
    PopOut,
    /// Fullscreen in the teleprompter's own window.
    Fullscreen,
    // --- edit ---
    /// Cut, split and playback (`edit.rs`).
    Edit(super::edit::EditKey),
    // --- chapters ---
    /// Add a chapter at the playhead (`chapters.rs`).
    AddChapter,
    // --- new recording ---
    /// Put the open take away and start an empty studio (`fresh.rs`).
    NewRecording,
    /// Blade mode on or off: a click on the tracks splits there (`edit.rs`).
    Blade,
}

/// What an effect asks for, for the view as it is now.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// For the service (through [`StudioView::requests_for`]).
    Studio(StudioAction),
    /// Open (`Some`) or close (`None`) a sheet.
    Sheet(Option<Sheet>),
    /// Simple (false) or Advanced (true).
    Advanced(bool),
    /// Blade mode on (true) or off.
    Blade(bool),
}

/// The studio state a key press is judged in.
pub fn state_of(view: &StudioView) -> StudioState {
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            if view.layout.prompter {
                StudioState::RecordingWithPrompter
            } else {
                StudioState::Recording
            }
        }
        StudioTransportState::Paused => StudioState::Paused,
        StudioTransportState::Idle | StudioTransportState::Stopped => StudioState::StudioIdle,
    }
}

/// What `action` does in `state`; `None` when it does nothing there (or nothing yet).
pub fn effect(action: Action, state: StudioState) -> Option<Effect> {
    use Action as A;
    if !action.states().contains(state) {
        return None;
    }
    let paused = state == StudioState::Paused;
    Some(match action {
        A::TransportRecord if paused => Effect::ResumeHere,
        A::TransportRecord => Effect::Record,
        A::TransportPauseResume | A::TransportPauseNoPrompter if paused => Effect::ResumeHere,
        A::TransportPauseResume | A::TransportPauseNoPrompter => Effect::Pause,
        A::TransportResumePreroll => Effect::ResumePreroll,
        A::TransportStop => Effect::Stop,
        A::TransportRetakeMarker if paused => Effect::PickUp,
        A::TransportRetakeMarker => Effect::RetakeFromMarker,
        A::MarkersAdd => Effect::Marker,
        A::PrompterToggle => Effect::TogglePrompter,
        A::PrompterNext => Effect::NextLine,
        A::PrompterPrev => Effect::PrevLine,
        A::PrompterRetake => Effect::RetakeLine,
        A::PrompterNextPaused => Effect::PrompterLine(1),
        A::PrompterPrevPaused => Effect::PrompterLine(-1),
        A::PrompterSpeedUp => Effect::PrompterSpeed(WPM_STEP),
        A::PrompterSpeedDown => Effect::PrompterSpeed(-WPM_STEP),
        A::EditUndo => Effect::Undo,
        A::EditRedo => Effect::Redo,
        A::EditExport => Effect::Export,
        A::MixerMuteMic => Effect::MuteMic,
        A::MixerToggleCompare => Effect::ToggleCompare,
        A::MixerToggleAdvanced => Effect::ToggleAdvanced,
        A::WindowCloseDialog => Effect::CloseSheet,
        // --- timeline ---
        A::TransportGoStart => Effect::Timeline(TimelineCmd::GoStart),
        A::TransportGoEnd => Effect::Timeline(TimelineCmd::GoEnd),
        A::MarkersPrev => Effect::Timeline(TimelineCmd::PrevMarker),
        A::MarkersNext => Effect::Timeline(TimelineCmd::NextMarker),
        A::NavPlayheadBack => Effect::Timeline(TimelineCmd::MovePlayhead(-1000)),
        A::NavPlayheadForward => Effect::Timeline(TimelineCmd::MovePlayhead(1000)),
        A::NavPlayheadBackCoarse => Effect::Timeline(TimelineCmd::MovePlayhead(-10_000)),
        A::NavPlayheadForwardCoarse => Effect::Timeline(TimelineCmd::MovePlayhead(10_000)),
        A::NavNudgeBack => Effect::Timeline(TimelineCmd::MovePlayhead(-10)),
        A::NavNudgeForward => Effect::Timeline(TimelineCmd::MovePlayhead(10)),
        A::NavPrevLine => Effect::Timeline(TimelineCmd::PrevLine),
        A::NavNextLine => Effect::Timeline(TimelineCmd::NextLine),
        A::NavPageBack => Effect::Timeline(TimelineCmd::Page(-1)),
        A::NavPageForward => Effect::Timeline(TimelineCmd::Page(1)),
        A::NavShuttleReverse => Effect::Timeline(TimelineCmd::Shuttle(-1)),
        A::NavShuttleStop => Effect::Timeline(TimelineCmd::Shuttle(0)),
        A::NavShuttleForward => Effect::Timeline(TimelineCmd::Shuttle(1)),
        A::EditSelectAll => Effect::Timeline(TimelineCmd::SelectAll),
        A::ViewZoomIn => Effect::Timeline(TimelineCmd::ZoomIn),
        A::ViewZoomOut => Effect::Timeline(TimelineCmd::ZoomOut),
        A::ViewZoomFit => Effect::Timeline(TimelineCmd::ZoomFit),
        A::ViewZoomSelection => Effect::Timeline(TimelineCmd::ZoomSelection),
        A::ViewFollowPlayhead => Effect::Timeline(TimelineCmd::Follow),
        // --- prompter ---
        A::PrompterPopOut => Effect::PopOut,
        A::PrompterFullscreen => Effect::Fullscreen,
        // --- edit ---
        A::EditCut => Effect::Edit(EditKey::Cut),
        A::EditCutBeforePlayhead => Effect::Edit(EditKey::CutBeforePlayhead),
        A::EditCutAfterPlayhead => Effect::Edit(EditKey::CutAfterPlayhead),
        A::EditSplit => Effect::Edit(EditKey::Split),
        A::EditAddChapter => Effect::AddChapter,
        A::EditSplitAtPlayhead => Effect::Edit(EditKey::SplitAtPlayhead),
        A::EditBladeMode => Effect::Blade,
        A::TransportNewRecording => Effect::NewRecording,
        A::EditHistory => Effect::Edit(EditKey::History),
        A::EditEdgeNudgeBack => Effect::Edit(EditKey::EdgeNudge(-NUDGE_MS)),
        A::EditEdgeNudgeForward => Effect::Edit(EditKey::EdgeNudge(NUDGE_MS)),
        A::TransportPlayStop => Effect::Edit(EditKey::PlayStop),
        A::TransportPlaySelection => Effect::Edit(EditKey::PlaySelection),
        _ => return None,
    })
}

/// `effect` for the view as it is now. Empty when there is nothing to do.
pub fn commands(effect: Effect, view: &StudioView) -> Vec<Command> {
    let studio = |a: StudioAction| vec![Command::Studio(a)];
    let resume = |mode: ResumeMode, preroll_secs: f32| StudioAction::Resume {
        mode,
        pick_up_from: None,
        preroll_secs,
    };
    let pick_up = view.pick_up_point().map(|(from, _)| StudioAction::Resume {
        mode: ResumeMode::PickUp,
        pick_up_from: Some(from),
        preroll_secs: 0.0,
    });
    let script_len = view.script.as_ref().map_or(0, |s| s.lines.len());
    let take = view.take.is_some();
    match effect {
        Effect::Record => studio(StudioAction::Record {
            name: None,
            // As the Record button: with the count-in unless it is off.
            count_in_secs: (!view.transport.count_in_off)
                .then_some(super::transport::COUNT_IN_SECS),
        }),
        Effect::Pause => studio(StudioAction::Pause),
        Effect::ResumeHere => studio(resume(ResumeMode::Here, 0.0)),
        Effect::ResumePreroll => studio(resume(ResumeMode::Here, PREROLL_SECS)),
        // As the Pick up button: nothing when there is no marker or line start to go back to.
        Effect::PickUp => pick_up.map(studio).unwrap_or_default(),
        Effect::RetakeFromMarker => match pick_up {
            Some(resume) => vec![
                Command::Studio(StudioAction::Pause),
                Command::Studio(resume),
            ],
            // Nothing to go back to: the recording goes on, with the mistake marked.
            None => studio(StudioAction::Marker {
                label: None,
                kind: StudioMarkerKind::Mistake,
            }),
        },
        Effect::Stop => studio(StudioAction::Stop),
        Effect::Marker if view.is_live() => studio(StudioAction::Marker {
            label: None,
            kind: StudioMarkerKind::User,
        }),
        // --- timeline --- a marker on a saved take goes at the playhead.
        Effect::Marker if take => studio(StudioAction::TakeMarker {
            at_frame: view.timeline.playhead,
            label: None,
            kind: StudioMarkerKind::User,
        }),
        Effect::Marker => Vec::new(),
        Effect::NextLine if script_len > 0 => studio(StudioAction::NextLine),
        Effect::RetakeLine if script_len > 0 => studio(StudioAction::RetakeLine),
        Effect::PrevLine
            if script_len > 0
                && (view.prompter.line_index > 0 || view.prompter.waiting_for_manual_pause) =>
        {
            studio(StudioAction::PrevLine)
        }
        Effect::NextLine | Effect::RetakeLine | Effect::PrevLine => Vec::new(),
        // --- prompter --- While paused the service moves on with "next line" (it takes a line
        // number only when no take is open), so forward is that.
        Effect::PrompterLine(1) if view.is_live() => {
            if view.prompter.line_index < script_len {
                studio(StudioAction::NextLine)
            } else {
                Vec::new()
            }
        }
        Effect::PrompterLine(step) if script_len > 0 => {
            let now = view.prompter.line_index as i64;
            let line = (now + i64::from(step)).clamp(0, script_len as i64 - 1) as usize;
            if line as i64 == now {
                return Vec::new();
            }
            studio(StudioAction::PrompterSet {
                mode: None,
                wpm: None,
                line: Some(line),
            })
        }
        Effect::PrompterLine(_) => Vec::new(),
        Effect::PrompterSpeed(step) => {
            let wpm = (i32::from(view.prompter.wpm) + i32::from(step))
                .clamp(WPM_RANGE.0, WPM_RANGE.1) as u16;
            studio(StudioAction::PrompterSet {
                mode: None,
                wpm: Some(wpm),
                line: None,
            })
        }
        Effect::TogglePrompter => studio(StudioAction::ShowPrompter(!view.layout.prompter)),
        // --- edit --- Ctrl+Z goes to the region used last: the mixer or the take's edits.
        Effect::Undo | Effect::Redo => super::edit::undo_keys(effect == Effect::Undo, view),
        Effect::Export if take && view.sheet != Some(Sheet::Export) => {
            vec![Command::Sheet(Some(Sheet::Export))]
        }
        Effect::Export => Vec::new(),
        Effect::MuteMic => match view.mixer.channels.first() {
            Some(c) => studio(StudioAction::MixerControl {
                channel: c.channel.clone(),
                fader_db: None,
                pan: None,
                mute: Some(!c.mute),
                solo: None,
            }),
            None => Vec::new(),
        },
        Effect::ToggleCompare => {
            let target = match view.mixer_ui.selected.as_deref() {
                Some(id) if id != super::mixer::MIX => view
                    .mixer
                    .channels
                    .iter()
                    .find(|c| c.channel == id && c.software_processing_allowed),
                _ => view
                    .mixer
                    .channels
                    .iter()
                    .find(|c| c.software_processing_allowed),
            };
            match target {
                Some(ch) if ch.compare => studio(StudioAction::MixerCompare {
                    channel: ch.channel.clone(),
                    on: false,
                }),
                // Compare is heard only with "Processed, low delay" listening, as the button says.
                Some(ch) if !hears_processed(view, &ch.channel) => Vec::new(),
                Some(ch) => {
                    let mut out: Vec<Command> = view
                        .mixer
                        .channels
                        .iter()
                        .filter(|c| c.compare && c.channel != ch.channel)
                        .map(|c| {
                            Command::Studio(StudioAction::MixerCompare {
                                channel: c.channel.clone(),
                                on: false,
                            })
                        })
                        .collect();
                    out.push(Command::Studio(StudioAction::MixerCompare {
                        channel: ch.channel.clone(),
                        on: true,
                    }));
                    out
                }
                None => view
                    .mixer
                    .channels
                    .iter()
                    .filter(|c| c.compare)
                    .map(|c| {
                        Command::Studio(StudioAction::MixerCompare {
                            channel: c.channel.clone(),
                            on: false,
                        })
                    })
                    .collect(),
            }
        }
        Effect::ToggleAdvanced => vec![Command::Advanced(!view.advanced)],
        Effect::CloseSheet if view.sheet.is_some() => vec![Command::Sheet(None)],
        // --- chapters --- inline rename or the Chapters drawer.
        Effect::CloseSheet if super::chapters::escapes(view) => studio(StudioAction::Chapters(
            super::chapters::ChapterAction::Escape,
        )),
        // --- edit --- then a picked cut, then the history drawer.
        Effect::CloseSheet if super::edit::escapes(view) => {
            studio(StudioAction::EditCmd(EditCmd::Escape))
        }
        // --- timeline --- with nothing open, Esc clears the selection (never stops a take).
        Effect::CloseSheet if view.selection.is_some() => {
            studio(StudioAction::Timeline(TimelineCmd::ClearSelection))
        }
        Effect::CloseSheet => Vec::new(),
        Effect::Timeline(cmd) if super::timeline::can(cmd, view) => {
            studio(StudioAction::Timeline(cmd))
        }
        Effect::Timeline(_) => Vec::new(),
        // --- prompter ---
        Effect::PopOut => studio(StudioAction::PrompterWindow(!view.prompter_ui.window)),
        Effect::Fullscreen if view.prompter_ui.window => studio(StudioAction::PrompterFullscreen(
            !view.prompter_ui.fullscreen,
        )),
        Effect::Fullscreen => Vec::new(),
        // --- edit ---
        Effect::Edit(EditKey::PlayStop) if take => studio(StudioAction::TransportPlayPause),
        Effect::Edit(EditKey::PlayStop) => Vec::new(),
        Effect::Edit(k) => super::edit::key(k, view),
        // --- chapters ---
        Effect::AddChapter if take => studio(StudioAction::Chapters(
            super::chapters::ChapterAction::AddAtPlayhead,
        )),
        Effect::AddChapter => Vec::new(),
        // --- new recording --- (asks first when a take is shown; nothing while recording)
        Effect::NewRecording if !view.is_live() && view.fresh.dialog.is_none() => {
            studio(StudioAction::NewRecording)
        }
        Effect::NewRecording => Vec::new(),
        Effect::Blade if take && super::edit::blocked(view).is_none() => {
            vec![Command::Blade(!view.edit.blade)]
        }
        Effect::Blade => Vec::new(),
    }
}

/// True when `a` and `b` do the same thing in every state of `overlap`, so a key on both is not
/// a conflict ("Pause or resume" and its prompter-hidden twin, for example).
pub fn same_effect(a: Action, b: Action, overlap: StateSet) -> bool {
    !overlap.is_empty()
        && overlap.states().into_iter().all(|s| {
            let e = effect(a, s);
            e.is_some() && e == effect(b, s)
        })
}

/// Why `combo` may not be bound to `action`, or `None` when it may.
pub fn refusal(action: Action, combo: KeyCombo) -> Option<String> {
    if let Some(reason) = nv_keys::is_reserved(combo) {
        return Some(reason.to_owned());
    }
    fixed_refusal(action, combo).map(str::to_owned)
}

/// The part of [`refusal`] for the app's own keys, which `nv-keys` does not know: also what a key
/// file that is imported is held to (F49). The app's own actions keep their keys, so they are
/// never refused.
pub fn fixed_refusal(action: Action, combo: KeyCombo) -> Option<&'static str> {
    if fixed(action) {
        return None;
    }
    // The app's own keys match with extra Shift or Alt too (egui's logical match), so those are
    // taken as well.
    let m = combo.modifiers;
    if m.ctrl && !m.super_key {
        match combo.key {
            Key::Num1 | Key::Num2 | Key::Num3 | Key::Num4 | Key::Num5 | Key::Num6 => {
                return Some("Ctrl+1 to Ctrl+6 switch tabs.");
            }
            Key::S => return Some("Ctrl+S saves the profile."),
            Key::T => return Some("Ctrl+T shows or hides the teleprompter."),
            _ => {}
        }
    }
    if action == Action::TransportStop && is_escape(combo) {
        return Some("Esc never stops a recording.");
    }
    None
}

/// The app's own keys: shown in the editor, never changed there.
pub fn fixed(action: Action) -> bool {
    matches!(
        action,
        Action::PrompterToggle
            | Action::WindowTabDevice
            | Action::WindowTabStudio
            // --- soundboard ---
            | Action::WindowTabSoundboard
            | Action::WindowTabProfiles
            | Action::WindowTabSettings
            | Action::WindowSaveProfile
    )
}

/// Why an action does nothing yet, for the editor (its keys are kept for when it does).
pub fn note(action: Action) -> Option<&'static str> {
    let _ = action;
    None
}

/// The desktop-wide shortcut command for an action, when `norse-voice-ctl` has one (D17.29:
/// global keys are the desktop's own shortcuts running the command line).
pub fn global_command(action: Action) -> Option<(&'static str, bool)> {
    let cli = action.cli()?;
    let global = cli.command.starts_with("studio") || cli.command.starts_with("soundboard");
    global.then_some((cli.invocation, cli.requires_confirmation))
}

/// The key of `action` as the person's keymap has it, written as the key editor does: "Ctrl+T".
/// With several keys the one that works in the view's state comes first; empty when the action
/// has no key (so a tip shows no key rather than a wrong one). Use this for the keys in tooltips
/// instead of writing "Ctrl T" in the text.
pub fn hint(view: &StudioView, action: Action) -> String {
    hint_in(&view.keys.map, state_of(view), action)
}

/// [`hint`] for a `state` and a `map`, for windows that have no [`StudioView`] at hand.
pub fn hint_in(map: &Keymap, state: StudioState, action: Action) -> String {
    let keys = map.keys_for(action);
    keys.iter()
        .find(|c| map.resolve(state, **c) == Some(action))
        .or(keys.first())
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// [`hint`] as the end of a tooltip: " (Ctrl+T)", or nothing when the action has no key.
pub fn hint_paren(view: &StudioView, action: Action) -> String {
    let k = hint(view, action);
    if k.is_empty() { k } else { format!(" ({k})") }
}

/// A key the app keeps for itself (not in the keymap: the file browser's Backspace, the mini
/// window's M, the soundboard's Esc), written as [`hint_paren`] writes keys: " (Backspace)".
pub fn fixed_paren(combo: KeyCombo) -> String {
    format!(" ({combo})")
}

/// Plain Esc.
pub fn is_escape(combo: KeyCombo) -> bool {
    combo == KeyCombo::plain(Key::Escape)
}

/// A key press as an nv-keys combination; `None` for keys a binding cannot use (modifier keys on
/// their own, media keys and the like).
pub fn combo_of(key: egui::Key, mods: egui::Modifiers) -> Option<KeyCombo> {
    use egui::Key as E;
    let k = match key {
        E::A => Key::A,
        E::B => Key::B,
        E::C => Key::C,
        E::D => Key::D,
        E::E => Key::E,
        E::F => Key::F,
        E::G => Key::G,
        E::H => Key::H,
        E::I => Key::I,
        E::J => Key::J,
        E::K => Key::K,
        E::L => Key::L,
        E::M => Key::M,
        E::N => Key::N,
        E::O => Key::O,
        E::P => Key::P,
        E::Q => Key::Q,
        E::R => Key::R,
        E::S => Key::S,
        E::T => Key::T,
        E::U => Key::U,
        E::V => Key::V,
        E::W => Key::W,
        E::X => Key::X,
        E::Y => Key::Y,
        E::Z => Key::Z,
        E::Num0 => Key::Num0,
        E::Num1 => Key::Num1,
        E::Num2 => Key::Num2,
        E::Num3 => Key::Num3,
        E::Num4 => Key::Num4,
        E::Num5 => Key::Num5,
        E::Num6 => Key::Num6,
        E::Num7 => Key::Num7,
        E::Num8 => Key::Num8,
        E::Num9 => Key::Num9,
        E::F1 => Key::F1,
        E::F2 => Key::F2,
        E::F3 => Key::F3,
        E::F4 => Key::F4,
        E::F5 => Key::F5,
        E::F6 => Key::F6,
        E::F7 => Key::F7,
        E::F8 => Key::F8,
        E::F9 => Key::F9,
        E::F10 => Key::F10,
        E::F11 => Key::F11,
        E::F12 => Key::F12,
        E::F13 => Key::F13,
        E::F14 => Key::F14,
        E::F15 => Key::F15,
        E::F16 => Key::F16,
        E::F17 => Key::F17,
        E::F18 => Key::F18,
        E::F19 => Key::F19,
        E::F20 => Key::F20,
        E::F21 => Key::F21,
        E::F22 => Key::F22,
        E::F23 => Key::F23,
        E::F24 => Key::F24,
        E::F25 => Key::F25,
        E::F26 => Key::F26,
        E::F27 => Key::F27,
        E::F28 => Key::F28,
        E::F29 => Key::F29,
        E::F30 => Key::F30,
        E::F31 => Key::F31,
        E::F32 => Key::F32,
        E::F33 => Key::F33,
        E::F34 => Key::F34,
        E::F35 => Key::F35,
        E::Space => Key::Space,
        E::Enter => Key::Enter,
        E::Escape => Key::Escape,
        E::Backspace => Key::Backspace,
        E::Tab => Key::Tab,
        E::Delete => Key::Delete,
        E::Insert => Key::Insert,
        E::Home => Key::Home,
        E::End => Key::End,
        E::PageUp => Key::PageUp,
        E::PageDown => Key::PageDown,
        E::ArrowLeft => Key::Left,
        E::ArrowRight => Key::Right,
        E::ArrowUp => Key::Up,
        E::ArrowDown => Key::Down,
        E::Comma => Key::Comma,
        E::Period => Key::Period,
        E::Equals => Key::Equal,
        E::Minus => Key::Minus,
        E::Plus => Key::Plus,
        E::Slash => Key::Slash,
        E::Backslash => Key::Backslash,
        E::Semicolon => Key::Semicolon,
        E::Quote => Key::Apostrophe,
        E::OpenBracket => Key::OpenBracket,
        E::CloseBracket => Key::CloseBracket,
        E::Backtick => Key::Backtick,
        _ => return None,
    };
    Some(KeyCombo::new(
        Modifiers {
            // egui sets `command` for Ctrl on Linux (and in tests); either means Ctrl here.
            ctrl: mods.ctrl || mods.command,
            shift: mods.shift,
            alt: mods.alt,
            super_key: mods.mac_cmd,
        },
        k,
    ))
}

/// The keymap the window uses, where it is kept, and its editor's state. Lives in
/// [`StudioView`] and is kept when the service goes away.
#[derive(Clone, Debug, Default)]
pub struct Keys {
    /// The table in use.
    pub map: Keymap,
    /// Where it is saved; `None` in tests and when no config folder is known (then changes last
    /// until the app closes).
    store: Option<KeyStore>,
    /// Why `keys.toml` could not be read or written (what, why and what next, in one line).
    pub problem: Option<String>,
    /// The key editor.
    pub editor: Editor,
}

impl Keys {
    /// Reads `keys.toml` from `store` once (the default keys when there is none). A file that
    /// cannot be read leaves the default keys and says why; it is replaced on the next change.
    pub fn load(store: Option<KeyStore>) -> Keys {
        let mut keys = Keys::default();
        if let Some(s) = &store {
            match s.load_or_default() {
                Ok(map) => keys.map = map,
                Err(e) => {
                    keys.problem = Some(format!(
                        "Couldn't read {}: {e}. The default keys are used; your next change \
                         replaces the file.",
                        s.path().display()
                    ));
                }
            }
        }
        keys.store = store;
        keys
    }

    /// Where the keys are saved.
    pub fn store(&self) -> Option<&KeyStore> {
        self.store.as_ref()
    }

    /// Uses `map` from now on and saves it.
    pub fn set_map(&mut self, map: Keymap) {
        self.map = map;
        if let Some(s) = &self.store {
            self.problem = s.save(&self.map).err().map(|e| {
                format!(
                    "Couldn't save {}: {e}. The keys apply until you close the app.",
                    s.path().display()
                )
            });
        }
    }

    /// Takes the key presses this frame that mean an action in `state` for which `wanted` says
    /// yes, and returns those actions in order. Taken presses are removed from the input, so no
    /// widget sees them as well. Nothing is taken while the editor is open, and plain Esc is never
    /// taken for "Stop recording" (D17.29), whatever the file says.
    pub fn take(
        &self,
        input: &mut InputState,
        state: StudioState,
        mut wanted: impl FnMut(Action, KeyCombo) -> bool,
    ) -> Vec<Action> {
        let mut hits = Vec::new();
        if self.editor.is_open() {
            return hits;
        }
        input.events.retain(|ev| {
            let Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = ev
            else {
                return true;
            };
            let Some(combo) = combo_of(*key, *modifiers) else {
                return true;
            };
            match self
                .map
                .resolve(state, combo)
                .or_else(|| spare(state, combo))
            {
                Some(Action::TransportStop) if is_escape(combo) => true,
                Some(a) if wanted(a, combo) => {
                    hits.push(a);
                    false
                }
                _ => true,
            }
        });
        hits
    }
}

/// What a key nobody bound does anyway: Backspace cuts like Delete when nothing is recorded or
/// paused (there it is the retake key). Not in the key table, so a key file where Backspace was
/// given to something else still loads, and that wins.
fn spare(state: StudioState, combo: KeyCombo) -> Option<Action> {
    (state == StudioState::StudioIdle && combo == KeyCombo::plain(Key::Backspace))
        .then_some(Action::EditCut)
}

/// True for plain arrow keys: a focused slider, list or divider keeps those.
pub fn is_arrow(combo: KeyCombo) -> bool {
    combo.modifiers.is_empty() && matches!(combo.key, Key::Left | Key::Right | Key::Up | Key::Down)
}

/// Space or Enter with no modifier: they press the focused control. In idle that wins over the
/// keymap; while a take is live the transport keeps Space, so a focused button can never stop a
/// pause from happening.
pub fn is_activate(combo: KeyCombo) -> bool {
    combo.modifiers.is_empty() && matches!(combo.key, Key::Space | Key::Enter)
}

/// True when the microphone behind `channel` is listened to as "Processed, low delay", the only
/// listening where Compare and Listen are heard (see `strip::hearing_block`).
fn hears_processed(view: &StudioView, channel: &str) -> bool {
    let device = channel
        .strip_suffix("/tx1")
        .or_else(|| channel.strip_suffix("/tx2"))
        .unwrap_or(channel);
    view.tester.monitors.iter().any(|m| {
        m.device == device && m.enabled && m.mode == nv_ipc::MonitorMode::ProcessedLowLatency
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_keys::Preset;

    fn view_in(state: StudioTransportState, prompter: bool) -> StudioView {
        let mut v = StudioView::default();
        v.status.state = state;
        v.layout.prompter = prompter;
        v
    }

    #[test]
    fn the_state_follows_the_transport_and_the_prompter() {
        use StudioTransportState as T;
        assert_eq!(state_of(&view_in(T::Idle, true)), StudioState::StudioIdle);
        assert_eq!(
            state_of(&view_in(T::Stopped, false)),
            StudioState::StudioIdle
        );
        assert_eq!(
            state_of(&view_in(T::Recording, false)),
            StudioState::Recording
        );
        assert_eq!(
            state_of(&view_in(T::Recording, true)),
            StudioState::RecordingWithPrompter
        );
        assert_eq!(state_of(&view_in(T::Paused, true)), StudioState::Paused);
    }

    #[test]
    fn the_default_keys_do_what_research_05_says() {
        let nv = Keymap::from_preset(Preset::NorseVoice);
        let key = |state, combo| nv.resolve(state, combo).and_then(|a| effect(a, state));
        let plain = KeyCombo::plain;
        use StudioState as S;
        assert_eq!(key(S::StudioIdle, plain(Key::R)), Some(Effect::Record));
        assert_eq!(key(S::Paused, plain(Key::R)), Some(Effect::ResumeHere));
        assert_eq!(key(S::Recording, plain(Key::Space)), Some(Effect::Pause));
        assert_eq!(
            key(S::RecordingWithPrompter, plain(Key::Space)),
            Some(Effect::NextLine)
        );
        assert_eq!(key(S::Paused, plain(Key::Space)), Some(Effect::ResumeHere));
        assert_eq!(key(S::Recording, plain(Key::S)), Some(Effect::Stop));
        assert_eq!(key(S::Recording, plain(Key::M)), Some(Effect::Marker));
        assert_eq!(
            key(S::Recording, KeyCombo::shift(Key::M)),
            Some(Effect::MuteMic)
        );
        assert_eq!(key(S::Paused, plain(Key::Backspace)), Some(Effect::PickUp));
        assert_eq!(
            key(S::Paused, KeyCombo::shift(Key::P)),
            Some(Effect::ResumePreroll)
        );
        assert_eq!(
            key(S::StudioIdle, plain(Key::Escape)),
            Some(Effect::CloseSheet)
        );
    }

    #[test]
    fn esc_never_stops_a_recording_in_any_preset() {
        for preset in Preset::ALL {
            let map = Keymap::from_preset(preset);
            for state in [
                StudioState::Recording,
                StudioState::RecordingWithPrompter,
                StudioState::Paused,
            ] {
                let a = map.resolve(state, KeyCombo::plain(Key::Escape));
                assert_ne!(a.and_then(|a| effect(a, state)), Some(Effect::Stop));
            }
        }
        assert!(refusal(Action::TransportStop, KeyCombo::plain(Key::Escape)).is_some());
        assert!(refusal(Action::WindowCloseDialog, KeyCombo::plain(Key::Escape)).is_none());
    }

    #[test]
    fn the_apps_own_keys_and_reserved_keys_are_refused_with_a_reason() {
        for key in [
            Key::Num1,
            Key::Num2,
            Key::Num3,
            Key::Num4,
            Key::Num5,
            Key::Num6,
        ] {
            assert_eq!(
                refusal(Action::MarkersAdd, KeyCombo::ctrl(key)),
                Some("Ctrl+1 to Ctrl+6 switch tabs.".to_owned())
            );
        }
        for combo in [
            KeyCombo::plain(Key::Tab),
            KeyCombo::plain(Key::F6),
            KeyCombo::ctrl(Key::Q),
            KeyCombo::ctrl(Key::Num1),
            KeyCombo::ctrl_shift(Key::Num4),
            KeyCombo::ctrl(Key::Num5),
            KeyCombo::ctrl(Key::S),
            KeyCombo::ctrl(Key::T),
        ] {
            let why = refusal(Action::MarkersAdd, combo);
            assert!(why.as_deref().is_some_and(|w| w.ends_with('.')), "{combo}");
        }
        assert!(refusal(Action::MarkersAdd, KeyCombo::plain(Key::F13)).is_none());
    }

    #[test]
    fn pause_twins_are_the_same_effect_but_the_prompter_line_is_not() {
        assert!(same_effect(
            Action::TransportPauseResume,
            Action::TransportPauseNoPrompter,
            StateSet::RECORDING_NO_PROMPTER_OR_PAUSED
        ));
        assert!(!same_effect(
            Action::TransportPauseResume,
            Action::PrompterNext,
            StateSet::RECORDING_WITH_PROMPTER
        ));
        assert!(same_effect(
            Action::MixerToggleCompare,
            Action::MixerToggleCompare,
            StateSet::STUDIO_IDLE
        ));
        assert!(!same_effect(
            Action::MixerToggleCompare,
            Action::MixerMuteMic,
            StateSet::STUDIO_IDLE
        ));
    }

    #[test]
    fn effects_need_what_they_act_on() {
        let v = StudioView::default();
        assert!(commands(Effect::Marker, &v).is_empty(), "no take open");
        assert!(commands(Effect::Undo, &v).is_empty(), "no take shown");
        assert!(commands(Effect::NextLine, &v).is_empty(), "no script");
        assert!(commands(Effect::CloseSheet, &v).is_empty(), "nothing open");
        assert!(commands(Effect::MuteMic, &v).is_empty(), "no channel");
        let live = view_in(StudioTransportState::Recording, false);
        assert_eq!(
            commands(Effect::Marker, &live),
            vec![Command::Studio(StudioAction::Marker {
                label: None,
                kind: StudioMarkerKind::User
            })]
        );
        // No marker to go back to: the recording is not stopped for nothing.
        assert_eq!(
            commands(Effect::RetakeFromMarker, &live),
            vec![Command::Studio(StudioAction::Marker {
                label: None,
                kind: StudioMarkerKind::Mistake
            })]
        );
        assert!(commands(Effect::PickUp, &live).is_empty());
    }

    #[test]
    fn every_action_either_works_somewhere_or_says_why_not() {
        for a in Action::ALL {
            let works = StudioState::ALL.iter().any(|&s| effect(a, s).is_some());
            // --- soundboard --- its keys are `crate::soundboard::keys`.
            let app =
                fixed(a) || a == Action::MixerMuteApp || crate::soundboard::keys::is_soundboard(a);
            assert!(
                works || app || note(a).is_some(),
                "{a} does nothing and the editor would not say why"
            );
            assert!(!(works && note(a).is_some()), "{a} works but has a note");
        }
    }

    #[test]
    fn egui_keys_become_combinations_and_modifier_keys_do_not() {
        let ctrl = egui::Modifiers::COMMAND;
        assert_eq!(
            combo_of(egui::Key::T, ctrl),
            Some(KeyCombo::ctrl(Key::T)),
            "egui's command is Ctrl"
        );
        assert_eq!(
            combo_of(egui::Key::F13, egui::Modifiers::NONE),
            Some(KeyCombo::plain(Key::F13))
        );
        assert_eq!(
            combo_of(egui::Key::M, egui::Modifiers::SHIFT),
            Some(KeyCombo::shift(Key::M))
        );
        assert_eq!(combo_of(egui::Key::ShiftLeft, egui::Modifiers::SHIFT), None);
    }

    #[test]
    fn a_broken_key_file_leaves_the_default_keys_and_says_why() {
        let dir = std::env::temp_dir().join(format!("nv-keys-broken-{}", std::process::id()));
        let path = dir.join("norse-voice").join("keys.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "schema = 99\n").unwrap();
        let keys = Keys::load(Some(KeyStore::new(&path)));
        assert_eq!(keys.map, Keymap::default());
        assert!(
            keys.problem
                .as_deref()
                .is_some_and(|p| p.contains("default keys"))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hint_writes_the_keys_as_the_editor_does_and_follows_the_keymap() {
        use StudioTransportState as T;
        let mut v = view_in(T::Recording, false);
        assert_eq!(hint(&v, Action::PrompterToggle), "Ctrl+T");
        assert_eq!(hint(&v, Action::ViewZoomIn), "Ctrl+=");
        assert_eq!(hint(&v, Action::ViewZoomFit), "Ctrl+0");
        // Space also means "Next line" with the prompter, but not here.
        assert_eq!(hint(&v, Action::TransportPauseNoPrompter), "Space");
        assert_eq!(hint(&v, Action::SoundboardDuck), "", "no key, no text");
        assert_eq!(hint_paren(&v, Action::SoundboardDuck), "");
        assert_eq!(hint_paren(&v, Action::PrompterToggle), " (Ctrl+T)");
        // A key of the person's own shows instead of the default.
        let mut map = v.keys.map.clone();
        map.set_keys(Action::ViewZoomFit, vec![KeyCombo::ctrl_shift(Key::F)])
            .unwrap();
        v.keys.set_map(map);
        assert_eq!(hint(&v, Action::ViewZoomFit), "Ctrl+Shift+F");
        // The Like a DAW keymap has no plain Space for the pause without prompter.
        v.keys.set_map(Keymap::from_preset(Preset::LikeADaw));
        assert_eq!(hint(&v, Action::TransportPauseResume), "Ctrl+Space");
    }

    #[test]
    fn hint_picks_the_key_that_works_in_the_state() {
        use StudioTransportState as T;
        let nv = Keymap::from_preset(Preset::NorseVoice);
        // Space and the page keys all give the next line; Space is what works while recording.
        let v = view_in(T::Recording, true);
        assert_eq!(hint(&v, Action::PrompterNext), "Space");
        assert_eq!(
            hint_in(&nv, StudioState::Paused, Action::PrompterNextPaused),
            "PageDown"
        );
    }

    #[test]
    fn imported_keys_are_held_to_the_apps_own_keys_but_its_own_actions_keep_theirs() {
        assert_eq!(
            fixed_refusal(Action::MarkersAdd, KeyCombo::ctrl(Key::S)),
            Some("Ctrl+S saves the profile.")
        );
        assert!(fixed_refusal(Action::MarkersAdd, KeyCombo::ctrl(Key::Num3)).is_some());
        assert!(fixed_refusal(Action::MarkersAdd, KeyCombo::ctrl(Key::T)).is_some());
        assert_eq!(
            fixed_refusal(Action::WindowSaveProfile, KeyCombo::ctrl(Key::S)),
            None
        );
        assert_eq!(
            fixed_refusal(Action::MarkersAdd, KeyCombo::plain(Key::F9)),
            None
        );
        let toml = "schema = 1\nbase = \"norse-voice\"\n[[bind]]\naction = \"markers.add\"\nkeys = [\"Ctrl+S\", \"Ctrl+2\", \"F9\"]\n";
        let r = Keymap::default()
            .import_toml_with(toml, fixed_refusal)
            .unwrap();
        assert_eq!(r.rejected_reserved.len(), 2);
        assert_eq!(
            r.keymap.keys_for(Action::MarkersAdd),
            [KeyCombo::plain(Key::F9)]
        );
    }
}
