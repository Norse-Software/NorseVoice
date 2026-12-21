//! The ready-made voice effects of research 08, section 6.2, plus Disguise (D17.56), and the
//! user's own effects as TOML.
//!
//! * Every effect is a [`VoiceFxParams`] at its macro's middle (50 %). The macro ("Amount",
//!   "Size", "Tone", ...) moves the values that define the effect; 0 % is milder, 100 %
//!   stronger. Every number is a starting point; they are tuned after listening (D17.41).
//! * Each effect's `output_db` is a fixed loudness match, measured offline on two speech
//!   recordings at −20 LUFS (example `voice_fx`), so the effect is about as loud as the dry
//!   voice at 50 %. `tests/voice_fx.rs` holds every effect within ±1 LU on a speech-like
//!   synthetic voice.
//! * A user effect is a [`VoiceEffectPreset`] in `voice-effects/<id>.toml` (`schema = 1`).
//!   [`VoiceEffectPreset::from_toml`] refuses unknown keys and a newer schema and clamps every
//!   number to its range, like [`VoicePreset::from_toml`](crate::VoicePreset::from_toml).

use super::params::VoiceFxParams;
use crate::PresetError;
use serde::{Deserialize, Serialize};

/// The schema of a voice effect file.
pub const VOICE_EFFECT_SCHEMA: u32 = 1;

/// The voice effects in the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceEffect {
    /// No effect: the voice passes bit for bit, with no delay.
    Off,
    Deeper,
    Higher,
    Giant,
    Tiny,
    Robot,
    WalkieTalkie,
    PhoneCall,
    Megaphone,
    Cave,
    Echo,
    Disguise,
    /// The user's own values (a saved effect or the Advanced view).
    Custom,
}

impl VoiceEffect {
    /// Every effect, in menu order.
    pub const ALL: [VoiceEffect; 13] = [
        VoiceEffect::Off,
        VoiceEffect::Deeper,
        VoiceEffect::Higher,
        VoiceEffect::Giant,
        VoiceEffect::Tiny,
        VoiceEffect::Robot,
        VoiceEffect::WalkieTalkie,
        VoiceEffect::PhoneCall,
        VoiceEffect::Megaphone,
        VoiceEffect::Cave,
        VoiceEffect::Echo,
        VoiceEffect::Disguise,
        VoiceEffect::Custom,
    ];

    /// The ready-made effects (not Off, not Custom).
    pub const READY: [VoiceEffect; 11] = [
        VoiceEffect::Deeper,
        VoiceEffect::Higher,
        VoiceEffect::Giant,
        VoiceEffect::Tiny,
        VoiceEffect::Robot,
        VoiceEffect::WalkieTalkie,
        VoiceEffect::PhoneCall,
        VoiceEffect::Megaphone,
        VoiceEffect::Cave,
        VoiceEffect::Echo,
        VoiceEffect::Disguise,
    ];

    /// Stable id, for files, the CLI and MCP.
    pub fn id(self) -> &'static str {
        match self {
            VoiceEffect::Off => "off",
            VoiceEffect::Deeper => "deeper",
            VoiceEffect::Higher => "higher",
            VoiceEffect::Giant => "giant",
            VoiceEffect::Tiny => "tiny",
            VoiceEffect::Robot => "robot",
            VoiceEffect::WalkieTalkie => "walkie-talkie",
            VoiceEffect::PhoneCall => "phone-call",
            VoiceEffect::Megaphone => "megaphone",
            VoiceEffect::Cave => "cave",
            VoiceEffect::Echo => "echo",
            VoiceEffect::Disguise => "disguise",
            VoiceEffect::Custom => "custom",
        }
    }

    pub fn from_id(id: &str) -> Option<VoiceEffect> {
        Self::ALL.into_iter().find(|e| e.id() == id)
    }

    /// The name in the menu.
    pub fn name(self) -> &'static str {
        match self {
            VoiceEffect::Off => "Off",
            VoiceEffect::Deeper => "Deeper",
            VoiceEffect::Higher => "Higher",
            VoiceEffect::Giant => "Giant",
            VoiceEffect::Tiny => "Tiny",
            VoiceEffect::Robot => "Robot",
            VoiceEffect::WalkieTalkie => "Walkie-talkie",
            VoiceEffect::PhoneCall => "Phone call",
            VoiceEffect::Megaphone => "Megaphone",
            VoiceEffect::Cave => "Cave",
            VoiceEffect::Echo => "Echo",
            VoiceEffect::Disguise => "Disguise",
            VoiceEffect::Custom => "Custom",
        }
    }

    /// One line for the menu and the tooltip.
    pub fn description(self) -> &'static str {
        match self {
            VoiceEffect::Off => "Your own voice, untouched.",
            VoiceEffect::Deeper => "The same you, a little darker.",
            VoiceEffect::Higher => "The same you, a little brighter.",
            VoiceEffect::Giant => "A huge, deep monster voice.",
            VoiceEffect::Tiny => "A tiny, squeaky voice.",
            VoiceEffect::Robot => "A metallic robot.",
            VoiceEffect::WalkieTalkie => "An old two-way radio.",
            VoiceEffect::PhoneCall => "A voice on the phone.",
            VoiceEffect::Megaphone => "A loud megaphone.",
            VoiceEffect::Cave => "A big stone cave.",
            VoiceEffect::Echo => "Echoes, like in a stadium.",
            VoiceEffect::Disguise => {
                "Makes your voice harder to recognise. It is not a privacy tool."
            }
            VoiceEffect::Custom => "Your own settings.",
        }
    }

    /// The label of the one slider in the Simple view, if the effect has one.
    pub fn macro_label(self) -> Option<&'static str> {
        Some(match self {
            VoiceEffect::Off | VoiceEffect::Custom => return None,
            VoiceEffect::Deeper | VoiceEffect::Higher | VoiceEffect::Disguise => "Amount",
            VoiceEffect::Giant | VoiceEffect::Tiny | VoiceEffect::Cave => "Size",
            VoiceEffect::Robot => "Tone",
            VoiceEffect::WalkieTalkie | VoiceEffect::Megaphone => "Drive",
            VoiceEffect::PhoneCall => "Quality",
            VoiceEffect::Echo => "Time",
        })
    }

    /// The effect's values with the macro at 50 % (the values in research 08, 6.2).
    pub fn params(self) -> VoiceFxParams {
        self.params_at(50.0)
    }

    /// The effect's values with the macro at `amount_pct` (0 to 100; 50 is the default).
    /// Off and Custom give [`VoiceFxParams::default`].
    pub fn params_at(self, amount_pct: f32) -> VoiceFxParams {
        let a = if amount_pct.is_finite() {
            (amount_pct / 100.0).clamp(0.0, 1.0)
        } else {
            0.5
        };
        // lo at 0 %, mid at 50 %, hi at 100 %.
        let m = |lo: f32, mid: f32, hi: f32| {
            if a < 0.5 {
                lo + (mid - lo) * 2.0 * a
            } else {
                mid + (hi - mid) * (2.0 * a - 1.0)
            }
        };
        let mut p = VoiceFxParams::default();
        match self {
            VoiceEffect::Off | VoiceEffect::Custom => {}
            VoiceEffect::Deeper => {
                p.pitch_st = m(-1.0, -4.0, -7.0);
                p.formant_st = m(-0.5, -1.0, -2.0);
                p.output_db = 1.4;
            }
            VoiceEffect::Higher => {
                p.pitch_st = m(1.0, 4.0, 7.0);
                p.formant_st = m(0.5, 1.0, 2.0);
                p.output_db = 0.2;
            }
            VoiceEffect::Giant => {
                p.pitch_st = m(-5.0, -9.0, -12.0);
                p.formant_st = m(-3.0, -5.0, -6.0);
                p.bass_db = 4.0;
                p.drive_pct = m(5.0, 15.0, 30.0);
                p.output_db = -0.8;
            }
            VoiceEffect::Tiny => {
                p.pitch_st = m(5.0, 9.0, 12.0);
                p.formant_st = m(3.0, 6.0, 6.0);
                p.low_cut_hz = 150.0;
                p.output_db = 0.3;
            }
            VoiceEffect::Robot => {
                p.ring_hz = m(30.0, 50.0, 80.0);
                p.ring_mix_pct = 100.0;
                p.comb_ms = m(8.0, 5.0, 3.0);
                p.comb_feedback_pct = 55.0;
                p.output_db = 3.1;
            }
            VoiceEffect::WalkieTalkie => {
                p.low_cut_hz = 400.0;
                p.high_cut_hz = 3000.0;
                p.squash_pct = 40.0;
                p.drive_pct = m(25.0, 50.0, 85.0);
                p.output_db = -2.1;
            }
            VoiceEffect::PhoneCall => {
                p.low_cut_hz = 300.0;
                p.high_cut_hz = 3400.0;
                p.rate_hz = m(5500.0, 8000.0, 16000.0);
                p.bits = m(8.0, 12.0, 16.0).round();
                p.squash_pct = 40.0;
                p.output_db = 1.0;
            }
            VoiceEffect::Megaphone => {
                p.low_cut_hz = 500.0;
                p.high_cut_hz = 4500.0;
                p.mid_hz = 1800.0;
                p.mid_db = 6.0;
                p.squash_pct = 30.0;
                p.drive_pct = m(45.0, 70.0, 95.0);
                p.output_db = -2.5;
            }
            VoiceEffect::Cave => {
                p.space_size_pct = m(25.0, 60.0, 95.0);
                p.space_predelay_ms = m(15.0, 35.0, 60.0);
                p.space_mix_pct = 55.0;
                p.output_db = -1.5;
            }
            VoiceEffect::Echo => {
                p.echo_ms = m(150.0, 350.0, 600.0);
                p.echo_feedback_pct = 35.0;
                p.echo_mix_pct = 45.0;
                p.output_db = -0.7;
            }
            VoiceEffect::Disguise => {
                p.pitch_st = m(-1.5, -3.0, -5.0);
                p.formant_st = m(1.0, 2.0, 3.0);
                p.flatten_pct = m(25.0, 50.0, 75.0);
                p.low_cut_hz = 120.0;
                p.high_cut_hz = 7000.0;
                p.output_db = 2.1;
            }
        }
        p.clamp_all();
        p
    }

    /// The effect as an owned preset, for example to "Duplicate" it into a Custom one.
    pub fn to_preset(self) -> VoiceEffectPreset {
        VoiceEffectPreset {
            schema: VOICE_EFFECT_SCHEMA,
            id: self.id().to_string(),
            name: self.name().to_string(),
            params: self.params(),
        }
    }
}

/// A voice effect as data: ready-made ([`VoiceEffect::to_preset`]) or the user's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceEffectPreset {
    /// [`VOICE_EFFECT_SCHEMA`].
    pub schema: u32,
    /// Lower-case letters, digits and `-`, 1 to 64 characters. The file name without `.toml`.
    pub id: String,
    /// What the menu shows, 1 to 64 characters.
    pub name: String,
    pub params: VoiceFxParams,
}

/// A voice effect read from TOML, with the parameters that were out of range and clamped.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedVoiceEffect {
    pub effect: VoiceEffectPreset,
    /// Parameter ids (see [`FX_PARAMS`](super::FX_PARAMS)) that were clamped.
    pub clamped: Vec<&'static str>,
}

impl VoiceEffectPreset {
    /// The effect as TOML. Values are clamped first, so the file is always valid.
    pub fn to_toml(&self) -> String {
        let mut p = self.clone();
        p.schema = VOICE_EFFECT_SCHEMA;
        p.params.clamp_all();
        // Plain data with string keys cannot fail to serialise.
        toml::to_string(&p).unwrap_or_default()
    }

    /// Reads an effect. Unknown keys, a newer or missing schema and a bad id or name are
    /// refused; numbers out of range are clamped (NaN becomes the default) and listed.
    pub fn from_toml(text: &str) -> Result<LoadedVoiceEffect, PresetError> {
        let value: toml::Table =
            toml::from_str(text).map_err(|e| PresetError::Parse(e.message().to_string()))?;
        match value.get("schema").and_then(toml::Value::as_integer) {
            Some(s) if s == i64::from(VOICE_EFFECT_SCHEMA) => {}
            Some(s) => return Err(PresetError::Schema(u32::try_from(s).unwrap_or(u32::MAX))),
            None => return Err(PresetError::Parse("missing `schema`".to_string())),
        }
        let mut effect: VoiceEffectPreset = value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| PresetError::Parse(e.message().to_string()))?;
        let back = toml::Table::try_from(&effect).map_err(|e| PresetError::Parse(e.to_string()))?;
        let mut unknown = Vec::new();
        crate::preset::unknown_keys(&value, &back, "", &mut unknown);
        if !unknown.is_empty() {
            return Err(PresetError::UnknownKeys(unknown));
        }
        if !crate::VoicePreset::valid_id(&effect.id) {
            return Err(PresetError::BadId(effect.id));
        }
        if effect.name.trim().is_empty() || effect.name.chars().count() > 64 {
            return Err(PresetError::BadName);
        }
        let clamped = effect.params.clamp_all_report();
        Ok(LoadedVoiceEffect { effect, clamped })
    }
}
