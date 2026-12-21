//! Voice effects ("Voice effects" in the app, D17.56): the wire types.
//!
//! One effect per mixer channel (the same channel ids as the studio mixer: a device id, a
//! receiver's `"<device>/tx1"` and `"<device>/tx2"` in Split, or `"pw:<node.name>"`). The effect
//! sits after Shine and before the fader and pan, outside voice presets and A/B. It changes
//! the processed track, the mix, "Norse Voice Mix" and "Processed, low delay" listening, never
//! the raw track and never the soundboard. It also works on PodMic USB (a narrow exception to
//! D17.6: only this stage, off by default, never switched on by a voice preset).
//!
//! # Requests and answers
//!
//! | Request (`op`) | Answer (`ok`) | Notes |
//! |---|---|---|
//! | `voice-fx-status` | `voice-fx` | Read only. `channel` narrows it to one channel |
//! | `voice-fx-list` | `voice-fx-effects` | Ready-made and saved effects, with parameter metadata |
//! | `voice-fx-set` | `voice-fx` | Choose an effect, set the amount or values, switch on or off. One mixer undo step |
//! | `voice-fx-save` | `voice-fx-effects` | Saves `voice-effects/<id>.toml` |
//! | `voice-fx-delete` | `voice-fx-effects` | Refused for the assistant (MCP) |
//! | `voice-fx-settings` | `voice-fx` | "If a voice effect fails" and "Allow the assistant to change voice effects live". Refused for MCP |
//! | `voice-fx-retry` | `voice-fx` | Resets the `audio.voice-fx` breaker after repeated failures. Refused for MCP |
//!
//! Events: `voice-fx-changed` (any change, also from the engine: a fault, the effect fading
//! fully off), `voice-fx-fault` (the effect failed while on) and `voice-fx-effects-changed`
//! (a saved effect was added, replaced or deleted).
//!
//! A channel muted by a fault stays muted until the person (not the assistant) switches the
//! effect off or chooses again. The assistant's limits also hold for `studio-mixer-undo`.
//!
//! The effect is off after the service starts; the chosen effect and amount are remembered.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What happens to a channel when its voice effect fails while on (D17.56).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceFxOnFault {
    /// The channel goes silent, with a clear message, until the effect is switched off or
    /// chosen again (the default: nobody hears their own voice by surprise).
    #[default]
    Mute,
    /// The effect switches off and the plain voice goes on.
    PlainVoice,
}

/// The voice effect failed while on (NaN or infinity in or out of it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxFault {
    /// What went wrong, in plain English.
    pub reason: String,
    /// The channel is silent because of it (see [`VoiceFxOnFault::Mute`]).
    pub muted: bool,
    /// What the app shows, for example "Voice effect stopped. Your channel is muted."
    pub message: String,
}

/// The voice effect of one mixer channel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxChannel {
    /// Mixer channel id (as in the studio mixer).
    pub channel: String,
    /// What the mixer shows for it.
    #[serde(default)]
    pub label: String,
    /// The effect is switched on.
    pub on: bool,
    /// The chosen effect: a ready-made id (`"deeper"`, `"robot"`, ...) or `"custom"`. `None`
    /// until one is chosen. Remembered across restarts of the service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    /// The saved effect (`voice-effects/<id>.toml`) the values came from, when `effect` is
    /// `"custom"` and one was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    /// What the menu shows for the chosen effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The one slider of the Simple view, 0 to 100 (50 is the effect's own setting). Ignored by
    /// `"custom"`.
    pub amount: f32,
    /// What the slider is called for this effect ("Amount", "Size", "Tone", ...), when it has
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_label: Option<String>,
    /// Every value the effect uses now, by parameter id (`"voice-fx.pitch"`), in physical units.
    #[serde(default)]
    pub params: BTreeMap<String, f32>,
    /// The audio engine runs the effect now (it is on, or still fading out).
    #[serde(default)]
    pub running: bool,
    /// How much later the processed track, the mix and "Norse Voice Mix" are than the raw
    /// track because of the effect, in milliseconds (0 when off; 25 while on).
    #[serde(default)]
    pub latency_ms: f32,
    /// What the effect adds to "Processed, low delay" listening, in milliseconds.
    #[serde(default)]
    pub monitor_latency_ms: f32,
    /// The effect failed while on, until the effect is switched off or chosen again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<VoiceFxFault>,
    /// The channel is a PodMic USB (or a PipeWire source of one): the rest of the strip stays
    /// off (D17.6), only the voice effect works here, and the mic's own monitoring plays the
    /// normal voice.
    #[serde(default)]
    pub podmic: bool,
}

/// Voice effects on every channel, and their settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxStatus {
    /// One per mixer channel that shapes sound now.
    #[serde(default)]
    pub channels: Vec<VoiceFxChannel>,
    /// "If a voice effect fails": mute the channel (default) or play the normal voice.
    #[serde(default)]
    pub on_fault: VoiceFxOnFault,
    /// "Allow the assistant to change voice effects live" (off by default). Without it the
    /// assistant cannot switch an effect on or change one while "Norse Voice Mix" is on.
    #[serde(default)]
    pub allow_assistant_live: bool,
    /// Effects may be switched on: the RustGuard feature `audio.voice-fx` is on.
    #[serde(default = "crate::studio::default_true")]
    pub available: bool,
    /// Why they may not, in plain English (the breaker tripped after repeated failures).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One effect in the menu: ready-made or saved by the person.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxEffectInfo {
    /// Ready-made id (`"walkie-talkie"`) or the saved effect's id (its file name without
    /// `.toml`).
    pub id: String,
    /// What the menu shows.
    pub name: String,
    /// One line for the tooltip.
    #[serde(default)]
    pub description: String,
    /// Ready-made (`true`) or saved by the person (`false`).
    pub builtin: bool,
    /// The slider of the Simple view ("Amount", "Size", ...), for a ready-made effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_label: Option<String>,
    /// It changes pitch or formant (needs the pitch tracker).
    #[serde(default)]
    pub uses_pitch: bool,
    /// Its values, by parameter id (a ready-made effect at amount 50).
    #[serde(default)]
    pub params: BTreeMap<String, f32>,
}

/// Metadata of one voice effect parameter, for the Advanced view, the CLI and MCP.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxParamInfo {
    /// `"voice-fx.pitch"`.
    pub id: String,
    /// `"pitch"` (accepted wherever an id is).
    pub key: String,
    /// "Pitch".
    pub label: String,
    /// "Pitch", "Character", "Tone", "Space" or "Output".
    pub group: String,
    /// `"st"`, `"%"`, `"Hz"`, `"ms"`, `"dB"` or `"bits"`.
    pub unit: String,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub default: f32,
}
