//! Built-in keymap presets: `"Norse Voice"` (default), `"Like a DAW"`, and `"Numpad pads"`.

use crate::action::Action;
use crate::key::{Key, KeyCombo};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Built-in keymap presets (D17.29; research 05, section 4.8).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    /// Norse Voice default: `Space` pauses when the prompter is hidden, advances lines when the
    /// prompter is active, and plays/stops when not recording.
    #[default]
    NorseVoice,
    /// Familiar to Reaper/Audition users: `Space` stops recording as well as playback,
    /// `Ctrl+Space` pauses, and `PageDown` / `Right` (or a pedal) advances the teleprompter.
    LikeADaw,
    /// `Norse Voice` with the number keys (the numpad with NumLock on, or the number row) playing
    /// soundboard pads 1 to 9 and 10, for keyboards without F13 to F24.
    NumpadPads,
}

impl Preset {
    /// All built-in presets.
    pub const ALL: [Self; 3] = [Self::NorseVoice, Self::LikeADaw, Self::NumpadPads];

    /// Stable TOML identifier (`"norse-voice"` or `"like-a-daw"`).
    pub const fn id(self) -> &'static str {
        match self {
            Self::NorseVoice => "norse-voice",
            Self::LikeADaw => "like-a-daw",
            Self::NumpadPads => "numpad-pads",
        }
    }

    /// Plain-English name shown in the keymap dropdown.
    pub const fn name(self) -> &'static str {
        match self {
            Self::NorseVoice => "Norse Voice",
            Self::LikeADaw => "Like a DAW",
            Self::NumpadPads => "Numpad pads",
        }
    }

    /// Parses a preset by id (`"norse-voice"`, `"like-a-daw"`) or display name, case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        let lower = value.trim().to_ascii_lowercase();
        match lower.as_str() {
            "norse-voice" | "norse voice" => Some(Self::NorseVoice),
            "like-a-daw" | "like a daw" => Some(Self::LikeADaw),
            "numpad-pads" | "numpad pads" => Some(Self::NumpadPads),
            _ => None,
        }
    }

    /// Default key combinations assigned to `action` in this preset.
    pub fn bindings_for(self, action: Action) -> Vec<KeyCombo> {
        match (self, action) {
            (Self::NorseVoice, Action::TransportPauseResume) => vec![KeyCombo::plain(Key::P)],
            (Self::LikeADaw, Action::TransportPauseResume) => vec![KeyCombo::ctrl(Key::Space)],

            (Self::NorseVoice, Action::TransportPauseNoPrompter) => {
                vec![KeyCombo::plain(Key::Space)]
            }
            (Self::LikeADaw, Action::TransportPauseNoPrompter) => Vec::new(),

            (Self::NorseVoice, Action::TransportStop) => vec![KeyCombo::plain(Key::S)],
            (Self::LikeADaw, Action::TransportStop) => {
                vec![KeyCombo::plain(Key::Space), KeyCombo::plain(Key::S)]
            }

            (Self::NorseVoice, Action::PrompterNext) => vec![
                KeyCombo::plain(Key::Space),
                KeyCombo::plain(Key::PageDown),
                KeyCombo::plain(Key::Right),
            ],
            (Self::LikeADaw, Action::PrompterNext) => {
                vec![KeyCombo::plain(Key::PageDown), KeyCombo::plain(Key::Right)]
            }

            (Self::NumpadPads, action) => match numpad_pad_key(action) {
                Some(key) => vec![KeyCombo::plain(key)],
                None => Self::NorseVoice.bindings_for(action),
            },

            (_, other) => shared_bindings(other),
        }
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The number key of pad `action` in [`Preset::NumpadPads`]: 1 to 9 for pads 1 to 9 and 0 for
/// pad 10. Pads 11 to 16 have no key there; the Keys tab says so.
const fn numpad_pad_key(action: Action) -> Option<Key> {
    Some(match action {
        Action::SoundboardSlot1 => Key::Num1,
        Action::SoundboardSlot2 => Key::Num2,
        Action::SoundboardSlot3 => Key::Num3,
        Action::SoundboardSlot4 => Key::Num4,
        Action::SoundboardSlot5 => Key::Num5,
        Action::SoundboardSlot6 => Key::Num6,
        Action::SoundboardSlot7 => Key::Num7,
        Action::SoundboardSlot8 => Key::Num8,
        Action::SoundboardSlot9 => Key::Num9,
        Action::SoundboardSlot10 => Key::Num0,
        _ => return None,
    })
}

fn shared_bindings(action: Action) -> Vec<KeyCombo> {
    match action {
        Action::TransportRecord => vec![KeyCombo::plain(Key::R)],
        Action::TransportNewRecording => vec![KeyCombo::ctrl(Key::N)],
        Action::TransportResumePreroll => vec![KeyCombo::shift(Key::P)],
        Action::TransportPlayStop => vec![KeyCombo::plain(Key::Space)],
        Action::TransportPlaySelection => vec![KeyCombo::shift(Key::Space)],
        Action::TransportRetakeMarker => vec![KeyCombo::plain(Key::Backspace)],
        Action::TransportGoStart => vec![KeyCombo::plain(Key::Home)],
        Action::TransportGoEnd => vec![KeyCombo::plain(Key::End)],

        Action::MarkersAdd => vec![KeyCombo::plain(Key::M)],
        Action::MarkersPrev => vec![KeyCombo::alt(Key::Left)],
        Action::MarkersNext => vec![KeyCombo::alt(Key::Right)],

        Action::PrompterToggle => vec![KeyCombo::ctrl(Key::T)],
        Action::PrompterRetake => vec![
            KeyCombo::plain(Key::Backspace),
            KeyCombo::plain(Key::PageUp),
            KeyCombo::plain(Key::Left),
        ],
        Action::PrompterPrev => vec![KeyCombo::shift(Key::Backspace)],
        Action::PrompterNextPaused => {
            vec![KeyCombo::plain(Key::PageDown), KeyCombo::plain(Key::Right)]
        }
        Action::PrompterPrevPaused => {
            vec![KeyCombo::plain(Key::PageUp), KeyCombo::plain(Key::Left)]
        }
        Action::PrompterSpeedUp => vec![KeyCombo::plain(Key::Up)],
        Action::PrompterSpeedDown => vec![KeyCombo::plain(Key::Down)],
        Action::PrompterPopOut => Vec::new(),
        Action::PrompterFullscreen => vec![KeyCombo::plain(Key::F11)],

        Action::NavPlayheadBack => vec![KeyCombo::plain(Key::Left)],
        Action::NavPlayheadForward => vec![KeyCombo::plain(Key::Right)],
        Action::NavPlayheadBackCoarse => vec![KeyCombo::shift(Key::Left)],
        Action::NavPlayheadForwardCoarse => vec![KeyCombo::shift(Key::Right)],
        Action::NavNudgeBack => vec![KeyCombo::plain(Key::Comma)],
        Action::NavNudgeForward => vec![KeyCombo::plain(Key::Period)],
        Action::NavPrevLine => vec![KeyCombo::ctrl(Key::Left)],
        Action::NavNextLine => vec![KeyCombo::ctrl(Key::Right)],
        Action::NavPageBack => vec![KeyCombo::plain(Key::PageUp)],
        Action::NavPageForward => vec![KeyCombo::plain(Key::PageDown)],
        Action::NavShuttleReverse => vec![KeyCombo::plain(Key::J)],
        Action::NavShuttleStop => vec![KeyCombo::plain(Key::K)],
        Action::NavShuttleForward => vec![KeyCombo::plain(Key::L)],

        Action::EditCut => vec![KeyCombo::plain(Key::Delete), KeyCombo::ctrl(Key::X)],
        Action::EditCutBeforePlayhead => vec![KeyCombo::ctrl(Key::OpenBracket)],
        Action::EditCutAfterPlayhead => vec![KeyCombo::ctrl(Key::CloseBracket)],
        Action::EditSplit => vec![KeyCombo::ctrl(Key::I)],
        // Ctrl+\ as in DaVinci Resolve; Ctrl+B is the pad row.
        Action::EditSplitAtPlayhead => vec![KeyCombo::ctrl(Key::Backslash)],
        Action::EditBladeMode => vec![KeyCombo::plain(Key::B)],
        Action::EditAddChapter => vec![KeyCombo::plain(Key::C)],
        Action::EditUndo => vec![KeyCombo::ctrl(Key::Z)],
        Action::EditRedo => vec![KeyCombo::ctrl_shift(Key::Z), KeyCombo::ctrl(Key::Y)],
        Action::EditSelectAll => vec![KeyCombo::ctrl(Key::A)],
        Action::EditHistory => vec![KeyCombo::ctrl(Key::H)],
        Action::EditEdgeNudgeBack => vec![KeyCombo::alt(Key::Comma)],
        Action::EditEdgeNudgeForward => vec![KeyCombo::alt(Key::Period)],
        Action::EditExport => vec![KeyCombo::ctrl_shift(Key::E)],

        Action::ViewZoomIn => vec![KeyCombo::ctrl(Key::Equal)],
        Action::ViewZoomOut => vec![KeyCombo::ctrl(Key::Minus)],
        Action::ViewZoomFit => vec![KeyCombo::ctrl(Key::Num0)],
        Action::ViewZoomSelection => vec![KeyCombo::ctrl(Key::E)],
        Action::ViewFollowPlayhead => vec![KeyCombo::plain(Key::End)],

        Action::MixerMuteMic => vec![KeyCombo::shift(Key::M)],
        Action::MixerMuteApp => vec![KeyCombo::plain(Key::M)],
        Action::MixerToggleCompare | Action::MixerToggleAdvanced => Vec::new(),

        Action::SoundboardSlot1 => vec![KeyCombo::plain(Key::F13)],
        Action::SoundboardSlot2 => vec![KeyCombo::plain(Key::F14)],
        Action::SoundboardSlot3 => vec![KeyCombo::plain(Key::F15)],
        Action::SoundboardSlot4 => vec![KeyCombo::plain(Key::F16)],
        Action::SoundboardSlot5 => vec![KeyCombo::plain(Key::F17)],
        Action::SoundboardSlot6 => vec![KeyCombo::plain(Key::F18)],
        Action::SoundboardSlot7 => vec![KeyCombo::plain(Key::F19)],
        Action::SoundboardSlot8 => vec![KeyCombo::plain(Key::F20)],
        Action::SoundboardSlot9 => vec![KeyCombo::plain(Key::F21)],
        Action::SoundboardSlot10 => vec![KeyCombo::plain(Key::F22)],
        Action::SoundboardSlot11 => vec![KeyCombo::plain(Key::F23)],
        Action::SoundboardSlot12 => vec![KeyCombo::plain(Key::F24)],
        // Pads 13 to 16 have no key by default: F25 and up do not exist on most keyboards.
        Action::SoundboardSlot13
        | Action::SoundboardSlot14
        | Action::SoundboardSlot15
        | Action::SoundboardSlot16 => Vec::new(),
        // Not Ctrl+Alt+Backspace: where "zap" is on, that ends the whole desktop session.
        Action::SoundboardStopAll => vec![KeyCombo::ctrl_shift(Key::Backspace)],
        Action::SoundboardToggleMute
        | Action::SoundboardDuck
        | Action::SoundboardCueOnly
        | Action::SoundboardBankPrev
        | Action::SoundboardBankNext
        | Action::SoundboardBank1
        | Action::SoundboardBank2
        | Action::SoundboardBank3
        | Action::SoundboardBank4
        | Action::SoundboardBank5
        | Action::SoundboardBank6
        | Action::SoundboardBank7
        | Action::SoundboardBank8 => Vec::new(),
        // B for board; free in every preset and in every studio state.
        Action::SoundboardPadRow => vec![KeyCombo::ctrl(Key::B)],

        Action::WindowTabDevice => vec![KeyCombo::ctrl(Key::Num1)],
        Action::WindowTabStudio => vec![KeyCombo::ctrl(Key::Num2)],
        Action::WindowTabSoundboard => vec![KeyCombo::ctrl(Key::Num3)],
        Action::WindowTabProfiles => vec![KeyCombo::ctrl(Key::Num4)],
        Action::WindowTabSettings => vec![KeyCombo::ctrl(Key::Num5)],
        Action::WindowSaveProfile => vec![KeyCombo::ctrl(Key::S)],
        Action::WindowCloseDialog => vec![KeyCombo::plain(Key::Escape)],

        // Preset-specific overrides are handled before calling shared_bindings.
        Action::TransportPauseResume
        | Action::TransportPauseNoPrompter
        | Action::TransportStop
        | Action::PrompterNext => Vec::new(),
    }
}
