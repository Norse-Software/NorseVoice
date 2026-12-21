//! Voice effects (D17.56, research 08 §6.2): what the Live tab and the tray draw from, and what
//! they ask the service for.
//!
//! * **What is shown** is what the service said: [`LiveFxModel::status`] is its `voice-fx`
//!   answer, kept up to date by its events, and names, descriptions, slider labels and the custom
//!   editor's values and ranges come from its `voice-fx-effects` list, so the window and the
//!   engine cannot disagree. Only the tile's second line and the editor's help texts are written
//!   here.
//! * **What is asked** is an [`FxAction`]; [`requests_for`] turns it into requests. A tile sends
//!   the effect *and* `on: true` (choosing an effect alone does not switch it on); Off sends only
//!   `on: false`, so the choice is remembered. The slider and the editor never switch an effect
//!   on.
//! * [`Availability::Demo`] speaks the same requests to the demo's own answers
//!   (`demo/voice_fx.rs`); the tab says that nothing is heard.

use crate::look_pro::Unit;
use nv_ipc::{
    Event, MixerChannelState, Request, Response, StudioCaller, VoiceFxChannel, VoiceFxEffectInfo,
    VoiceFxOnFault, VoiceFxParamInfo, VoiceFxStatus,
};
use std::collections::BTreeMap;

/// The id of the Off tile.
pub const OFF: &str = "off";
/// The id of the Custom tile, and of an effect with its own values.
pub const CUSTOM: &str = "custom";

/// The honest line under Disguise (D17.56, point 10).
pub const DISGUISE_NOTE: &str = "Makes your voice harder to recognise. It is not a privacy tool: \
     people who know you, or software, may still recognise you.";

/// The line for PodMic USB, whose own processing is in the microphone (D17.6, D17.56).
pub const IN_THE_MIC_NOTE: &str = "This microphone does its processing itself. A voice effect is \
     the one software step Voice adds.";

/// What PodMic USB's own headphone output plays while an effect is on (research 08 §5.5).
pub const OWN_MONITOR_NOTE: &str =
    "The mic's own headphone output plays your normal voice; the effect is only on the computer.";

/// The slider's range.
pub const AMOUNT: (f32, f32) = (0.0, 100.0);

/// The second line of a tile whose effect is remembered but off.
pub const TURN_ON_AGAIN: &str = "Turn on again";

/// The second line of an effect the person saved.
pub const SAVED_LINE: &str = "Saved effect";

/// One tile: Off, an effect from the service's list, or Custom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tile {
    /// `"off"`, an effect's id or `"custom"`.
    pub id: String,
    /// The name on the tile.
    pub name: String,
    /// The short line under the name.
    pub line: String,
    /// What it does, for the tooltip.
    pub about: String,
}

/// The short line on a ready-made effect's tile (the service's description is too long for it).
/// Each fits the narrowest tile (tested in `tiles.rs`).
fn tile_line(id: &str) -> Option<&'static str> {
    Some(match id {
        "deeper" => "A bit darker",
        "higher" => "A bit brighter",
        "giant" => "Huge and low",
        "tiny" => "Small and high",
        "robot" => "Metallic",
        "walkie-talkie" => "Old radio",
        "phone-call" => "On the line",
        "megaphone" => "Loud horn",
        "cave" => "Big space",
        "echo" => "Stadium",
        "disguise" => "Less like you",
        _ => return None,
    })
}

/// The effects themselves, ready-made first and then the saved ones: what both the Live tab and
/// "Apply voice effect…" show.
pub fn effect_tiles(effects: &[VoiceFxEffectInfo]) -> Vec<Tile> {
    let (ready, saved): (Vec<_>, Vec<_>) = effects.iter().partition(|e| e.builtin);
    ready
        .into_iter()
        .chain(saved)
        .map(|e| Tile {
            id: e.id.clone(),
            name: e.name.clone(),
            line: match tile_line(&e.id) {
                _ if !e.builtin => SAVED_LINE.into(),
                Some(line) => line.into(),
                None => e.description.clone(),
            },
            about: if e.builtin {
                e.description.clone()
            } else {
                format!("{}: an effect you saved.", e.name)
            },
        })
        .collect()
}

/// Off, the effects and Custom.
pub fn tiles_of(effects: &[VoiceFxEffectInfo]) -> Vec<Tile> {
    let mut tiles = vec![Tile {
        id: OFF.into(),
        name: "Off".into(),
        line: "Normal voice".into(),
        about: "No voice effect. Your choice is remembered for next time.".into(),
    }];
    tiles.extend(effect_tiles(effects));
    tiles.push(Tile {
        id: CUSTOM.into(),
        name: "Custom".into(),
        line: "Your settings".into(),
        about: "Your own settings, from the custom editor. They start from the effect that is \
                chosen when you pick this."
            .into(),
    });
    tiles
}

/// The unit of a value, from the service's text for it.
pub fn unit_of(p: &VoiceFxParamInfo) -> Unit {
    match p.unit.as_str() {
        "st" => Unit::Semitones,
        "%" => Unit::Percent,
        "Hz" => Unit::Hz,
        "ms" => Unit::Ms,
        "bits" => Unit::Bits,
        _ => Unit::Db,
    }
}

/// What a value of the custom effect does, for the tooltip.
pub fn param_about(key: &str) -> Option<&'static str> {
    Some(match key {
        "pitch" => "Moves the voice up or down. 12 semitones is an octave.",
        "formant" => {
            "Moves the voice's colour without moving its pitch: lower sounds bigger, higher smaller."
        }
        "flatten" => "Pulls the pitch towards one note: 100% is a monotone.",
        "ring-freq" => "The robot tone's pitch.",
        "ring-mix" => "How much robot tone. 0% is off.",
        "comb-time" => "How metallic it rings: shorter is brighter.",
        "comb-feedback" => "How long it rings. 0% is off.",
        "drive" => "Saturation, from warm to broken. 0% is off.",
        "bits" => "Fewer bits sound rougher. 24 is off.",
        "rate" => "A lower rate sounds like an old phone. 48 kHz is off.",
        "low-cut" => "Removes everything below this, as a radio or a phone does. 20 Hz is off.",
        "high-cut" => "Removes everything above this. 20 kHz is off.",
        "bass" => "The level of the low end.",
        "mid-freq" => "Where the horn's ring sits.",
        "mid-gain" => "How strong the horn's ring is.",
        "squash" => "Evens out loud and quiet. 0% is off.",
        "echo-time" => "Time between the repeats.",
        "echo-feedback" => "How many repeats you hear.",
        "echo-mix" => "How loud the repeats are. 0% is off.",
        "space-size" => "How large the room sounds.",
        "space-predelay" => "The gap before the room answers.",
        "space-mix" => "How much of the room you hear. 0% is off.",
        "mix" => "How much of the effect you hear: 100% is only the effect.",
        "output" => "The level after the effect.",
        _ => return None,
    })
}

/// What the tab asks for (see [`requests_for`]).
#[derive(Clone, Debug, PartialEq)]
pub enum FxAction {
    /// Choose an effect on a channel and switch it on; [`OFF`] switches off and keeps the choice.
    Select {
        /// The mixer's channel id.
        channel: String,
        /// `"off"`, a ready-made effect, `"custom"` or a saved effect's id.
        effect: String,
    },
    /// The effect's slider, 0 to 100 %. Never switches the effect on.
    Amount {
        /// The mixer's channel id.
        channel: String,
        /// The new amount.
        amount: f32,
    },
    /// Every channel off ("All effects off").
    AllOff,
    /// One custom value on a channel; the channel's effect becomes Custom. Never switches it on.
    Param {
        /// The mixer's channel id.
        channel: String,
        /// The parameter's id (`"voice-fx.pitch"`).
        param: String,
        /// The new value.
        value: f32,
    },
    /// Save the channel's values under a name.
    Save {
        /// The mixer's channel id.
        channel: String,
        /// The name (trimmed, not empty).
        name: String,
        /// Replace the saved effect of that name (the person said so).
        replace: bool,
    },
    /// Delete a saved effect.
    Delete {
        /// Its id.
        id: String,
    },
    /// After a fault: the channel's effect on again (and the fuse reset when it is out).
    TryAgain {
        /// The mixer's channel id.
        channel: String,
    },
    /// Effects are switched off after repeated failures: allow them again. Switches nothing on.
    Retry,
    /// "If a voice effect fails".
    OnFault(VoiceFxOnFault),
    /// "Allow the assistant to change voice effects live".
    AssistantLive(bool),
}

impl FxAction {
    /// What the action does, for "Couldn't …" when it is refused.
    pub fn doing(&self) -> &'static str {
        match self {
            FxAction::Select { .. } => "change the voice effect",
            FxAction::Amount { .. } => "change the effect's amount",
            FxAction::AllOff => "turn the voice effects off",
            FxAction::Param { .. } => "change the custom effect",
            FxAction::Save { .. } => "save the custom effect",
            FxAction::Delete { .. } => "delete the saved effect",
            FxAction::TryAgain { .. } | FxAction::Retry => "switch the voice effects on again",
            FxAction::OnFault(_) | FxAction::AssistantLive(_) => "save the setting",
        }
    }
}

/// The request that chooses `effect` on `channel` and switches it on; [`OFF`] only switches off
/// (on every channel when `channel` is `None`), so the choice is remembered. The tray sends the
/// same.
pub fn select_request(channel: Option<&str>, effect: &str) -> Request {
    let off = effect == OFF;
    Request::VoiceFxSet {
        channel: channel.map(str::to_owned),
        effect: (!off).then(|| effect.to_owned()),
        amount: None,
        params: BTreeMap::new(),
        on: Some(!off),
        by: StudioCaller::User,
    }
}

/// The requests for an action. None while the service has no voice effects.
pub fn requests_for(fx: &LiveFxModel, a: &FxAction) -> Vec<Request> {
    if !fx.enabled() {
        return Vec::new();
    }
    let change = |channel: &str, amount: Option<f32>, params: BTreeMap<String, f32>| {
        vec![Request::VoiceFxSet {
            channel: Some(channel.to_owned()),
            effect: None,
            amount,
            params,
            on: None,
            by: StudioCaller::User,
        }]
    };
    let settings = |on_fault, allow_assistant_live| {
        vec![Request::VoiceFxSettings {
            on_fault,
            allow_assistant_live,
        }]
    };
    match a {
        FxAction::Select { channel, effect } => vec![select_request(Some(channel), effect)],
        FxAction::AllOff => vec![select_request(None, OFF)],
        FxAction::Amount { channel, amount } => {
            let v = amount.clamp(AMOUNT.0, AMOUNT.1);
            change(channel, Some(v), BTreeMap::new())
        }
        FxAction::Param {
            channel,
            param,
            value,
        } => change(channel, None, BTreeMap::from([(param.clone(), *value)])),
        FxAction::Save {
            channel,
            name,
            replace,
        } => {
            let name = name.trim();
            if name.is_empty() {
                return Vec::new();
            }
            let own = fx.saved_named(name).filter(|_| *replace);
            vec![Request::VoiceFxSave {
                id: own.map_or_else(|| fx.free_id(name), |e| e.id.clone()),
                name: name.to_owned(),
                channel: Some(channel.clone()),
                params: BTreeMap::new(),
                overwrite: own.is_some(),
                by: StudioCaller::User,
            }]
        }
        FxAction::Delete { id } => vec![Request::VoiceFxDelete { id: id.clone() }],
        FxAction::TryAgain { channel } => {
            let Some(effect) = fx.channel(channel).and_then(|c| c.effect.as_deref()) else {
                return Vec::new();
            };
            let mut reqs = Vec::new();
            if !fx.status.available {
                reqs.push(Request::VoiceFxRetry);
            }
            reqs.push(select_request(Some(channel), effect));
            reqs
        }
        FxAction::Retry => vec![Request::VoiceFxRetry],
        FxAction::OnFault(f) => settings(Some(*f), None),
        FxAction::AssistantLive(on) => settings(None, Some(*on)),
    }
}

/// Where the voice effects come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    /// The service did not answer for voice effects (it is older than this window).
    #[default]
    NotConnected,
    /// `--demo`: the choices work in the window and nothing is heard.
    Demo,
    /// The service has voice effects.
    Ready,
}

/// The voice effects as the service last said.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveFxModel {
    /// Where the effects come from.
    pub availability: Availability,
    /// Every channel's effect, and the settings.
    pub status: VoiceFxStatus,
    /// Ready-made and saved effects.
    pub effects: Vec<VoiceFxEffectInfo>,
    /// The custom editor's values, in its order.
    pub params: Vec<VoiceFxParamInfo>,
    /// Off, the ready-made and saved effects, and Custom.
    tiles: Vec<Tile>,
}

/// The new word about one or every channel: `only` is the channel that was asked about, whose
/// answer has nothing about the others.
pub fn merge(into: &mut VoiceFxStatus, mut new: VoiceFxStatus, only: Option<&str>) {
    if only.is_some() {
        let mut all = std::mem::take(&mut into.channels);
        for c in new.channels {
            match all.iter_mut().find(|o| o.channel == c.channel) {
                Some(o) => *o = c,
                None => all.push(c),
            }
        }
        new.channels = all;
    }
    *into = new;
}

/// The channel a request narrows its answer to.
pub fn asked_channel(req: &Request) -> Option<&str> {
    match req {
        Request::VoiceFxStatus { channel } | Request::VoiceFxSet { channel, .. } => {
            channel.as_deref()
        }
        _ => None,
    }
}

/// True while the channel's effect is switched on.
pub fn is_on(c: &VoiceFxChannel) -> bool {
    c.on && c.effect.is_some()
}

/// True while a failed effect keeps the channel silent.
pub fn is_muted(c: &VoiceFxChannel) -> bool {
    c.fault.as_ref().is_some_and(|f| f.muted)
}

/// The id of the channel's tile: a saved effect's own while it is saved, else the effect's.
pub fn tile_id<'a>(c: &'a VoiceFxChannel, effects: &[VoiceFxEffectInfo]) -> Option<&'a str> {
    let id = c.effect.as_deref()?;
    let saved = c
        .custom
        .as_deref()
        .filter(|s| id == CUSTOM && effects.iter().any(|e| e.id == *s));
    Some(saved.unwrap_or(id))
}

/// What to call the channel's chosen effect: a saved effect's own name, else what the service
/// says.
pub fn effect_name(c: &VoiceFxChannel, effects: &[VoiceFxEffectInfo]) -> Option<String> {
    let id = c.effect.as_deref()?;
    let saved = c.custom.as_deref().filter(|_| id == CUSTOM);
    let known = |id: &str| effects.iter().find(|e| e.id == id).map(|e| e.name.clone());
    saved
        .and_then(known)
        .or_else(|| c.name.clone())
        .or_else(|| known(id))
        .or_else(|| Some(id.to_owned()))
}

impl LiveFxModel {
    /// An empty model for `availability`.
    pub fn new(availability: Availability) -> Self {
        LiveFxModel {
            availability,
            tiles: tiles_of(&[]),
            ..LiveFxModel::default()
        }
    }

    /// True when the tiles take clicks.
    pub fn enabled(&self) -> bool {
        self.availability != Availability::NotConnected
    }

    /// True when an effect may be switched on (always possible: Off).
    pub fn may_switch_on(&self) -> bool {
        self.enabled() && self.status.available
    }

    /// Off, the ready-made and saved effects, and Custom, in the order of the tiles.
    pub fn tiles(&self) -> &[Tile] {
        &self.tiles
    }

    /// One per mixer channel, in the mixer's order.
    pub fn channels(&self) -> &[VoiceFxChannel] {
        &self.status.channels
    }

    /// The channel with this id.
    pub fn channel(&self, id: &str) -> Option<&VoiceFxChannel> {
        self.status.channels.iter().find(|c| c.channel == id)
    }

    /// The effects the person saved.
    pub fn saved(&self) -> impl Iterator<Item = &VoiceFxEffectInfo> {
        self.effects.iter().filter(|e| !e.builtin)
    }

    /// The saved effect with this name, whatever its case.
    pub fn saved_named(&self, name: &str) -> Option<&VoiceFxEffectInfo> {
        let name = name.trim().to_lowercase();
        self.saved().find(|e| e.name.to_lowercase() == name)
    }

    /// True when `name` is the name of a tile that is not a saved effect, so a saved effect of
    /// that name would mix them up.
    pub fn is_ready_made(&self, name: &str) -> bool {
        let name = name.trim().to_lowercase();
        self.tiles
            .iter()
            .any(|t| t.name.to_lowercase() == name && !self.saved().any(|e| e.id == t.id))
    }

    /// A free id (the file name) for a new saved effect called `name`.
    fn free_id(&self, name: &str) -> String {
        let base = id_from(name);
        let taken = |id: &str| {
            self.effects.iter().any(|e| e.id == id) || self.tiles.iter().any(|t| t.id == id)
        };
        std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base}-{n}")))
            .find(|id| !taken(id))
            .unwrap_or(base)
    }

    /// What to call the channel's chosen effect, if one was chosen.
    pub fn name_of(&self, c: &VoiceFxChannel) -> Option<String> {
        effect_name(c, &self.effects)
    }

    /// True while any channel has an effect on.
    pub fn any_on(&self) -> bool {
        self.channels().iter().any(is_on)
    }

    /// True while any channel is silent because its effect failed.
    pub fn any_muted(&self) -> bool {
        self.channels().iter().any(is_muted)
    }

    fn set_status(&mut self, new: VoiceFxStatus, only: Option<&str>) {
        merge(&mut self.status, new, only);
        if self.availability == Availability::NotConnected {
            self.availability = Availability::Ready;
        }
    }

    fn set_effects(&mut self, effects: Vec<VoiceFxEffectInfo>) {
        self.tiles = tiles_of(&effects);
        self.effects = effects;
    }

    /// The answer to a request; `only` is [`asked_channel`] of it.
    pub fn on_answer(&mut self, r: Response, only: Option<&str>) {
        match r {
            Response::VoiceFx { status, .. } => self.set_status(status, only),
            Response::VoiceFxEffects { effects, params } => {
                self.set_effects(effects);
                self.params = params;
            }
            _ => {}
        }
    }

    /// An event of the service. False when it was about something else.
    pub fn on_event(&mut self, ev: &Event) -> bool {
        match ev {
            Event::VoiceFxChanged { status, .. } => self.set_status(status.clone(), None),
            Event::VoiceFxFault { channel, fault } => {
                if let Some(c) = self
                    .status
                    .channels
                    .iter_mut()
                    .find(|c| c.channel == *channel)
                {
                    c.on = false;
                    c.fault = Some(fault.clone());
                }
            }
            Event::VoiceFxEffectsChanged { effects } => self.set_effects(effects.clone()),
            _ => return false,
        }
        true
    }

    /// Gives a transmitter its device's name ("Wireless Micro TX1", not just "TX1").
    pub fn name_channels(&mut self, device_name: impl Fn(&str) -> Option<String>) {
        for c in &mut self.status.channels {
            c.label = channel_label(&c.channel, &c.label, &device_name);
        }
    }

    /// True when the mixer's channels are not the ones the effects were read for.
    pub fn misses(&self, mixer: &[MixerChannelState]) -> bool {
        !mixer.is_empty()
            && !mixer
                .iter()
                .map(|c| &c.channel)
                .eq(self.channels().iter().map(|c| &c.channel))
    }
}

/// The name of a channel: the device's name, and the channel's own label when that is not the
/// device's name already ("Wireless Micro TX1").
pub fn channel_label(
    channel: &str,
    label: &str,
    device_name: impl Fn(&str) -> Option<String>,
) -> String {
    let device = channel.split('/').next().unwrap_or(channel);
    match device_name(device) {
        Some(name) if channel.contains('/') && !label.contains(&name) => {
            format!("{name} {label}")
        }
        Some(name) if label.is_empty() => name,
        _ => label.to_owned(),
    }
}

/// A file name for `name`: lower-case letters, digits and `-` ("Søvnig robot" gives
/// `sovnig-robot`), never empty and with room for a number after it.
fn id_from(name: &str) -> String {
    let mut id = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        match c {
            'a'..='z' | '0'..='9' => id.push(c),
            'æ' | 'ä' => id.push_str("ae"),
            'ø' | 'ö' => id.push('o'),
            'å' | 'á' | 'à' | 'â' => id.push('a'),
            'é' | 'è' | 'ê' | 'ë' => id.push('e'),
            'ü' => id.push('u'),
            _ if !id.is_empty() && !id.ends_with('-') => id.push('-'),
            _ => {}
        }
        if id.len() >= 48 {
            break;
        }
    }
    let id = id.trim_end_matches('-');
    if id.is_empty() {
        "my-effect".to_owned()
    } else {
        id.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::VoiceFxFault;

    const POD: &str = "sim-podmic-usb";
    const TX1: &str = "sim-wireless-micro/tx1";

    fn effect(id: &str, name: &str, builtin: bool) -> VoiceFxEffectInfo {
        VoiceFxEffectInfo {
            id: id.into(),
            name: name.into(),
            description: format!("About {name}."),
            builtin,
            ..VoiceFxEffectInfo::default()
        }
    }

    fn channel(id: &str, label: &str) -> VoiceFxChannel {
        VoiceFxChannel {
            channel: id.into(),
            label: label.into(),
            amount: 50.0,
            ..VoiceFxChannel::default()
        }
    }

    /// What the service would say with two channels and two ready-made effects.
    fn model() -> LiveFxModel {
        let mut m = LiveFxModel::new(Availability::NotConnected);
        m.on_answer(
            Response::VoiceFx {
                status: VoiceFxStatus {
                    channels: vec![channel(POD, "PodMic USB"), channel(TX1, "TX1")],
                    available: true,
                    ..VoiceFxStatus::default()
                },
                step_id: None,
            },
            None,
        );
        m.on_answer(
            Response::VoiceFxEffects {
                effects: vec![
                    effect("robot", "Robot", true),
                    effect("new-one", "Brand new", true),
                    effect("night-caller", "Night caller", false),
                ],
                params: Vec::new(),
            },
            None,
        );
        m
    }

    fn set_of(m: &LiveFxModel, a: FxAction) -> Vec<serde_json::Value> {
        requests_for(m, &a)
            .iter()
            .map(|r| serde_json::to_value(r).unwrap())
            .collect()
    }

    use serde_json::json;

    #[test]
    fn a_tile_switches_on_and_off_keeps_the_choice() {
        let m = model();
        let select = |effect: &str| FxAction::Select {
            channel: POD.into(),
            effect: effect.into(),
        };
        assert_eq!(
            set_of(&m, select("robot")),
            [
                json!({"op": "voice-fx-set", "channel": POD, "effect": "robot", "on": true,
                    "by": "you"})
            ]
        );
        assert_eq!(
            set_of(&m, select(OFF)),
            [json!({"op": "voice-fx-set", "channel": POD, "on": false, "by": "you"})],
            "the effect is not named, so it is remembered"
        );
        assert_eq!(
            set_of(&m, FxAction::AllOff),
            [json!({"op": "voice-fx-set", "on": false, "by": "you"})]
        );
    }

    #[test]
    fn the_slider_and_the_editor_never_switch_an_effect_on() {
        let m = model();
        assert_eq!(
            set_of(
                &m,
                FxAction::Amount {
                    channel: POD.into(),
                    amount: 140.0
                }
            ),
            [json!({"op": "voice-fx-set", "channel": POD, "amount": 100.0, "by": "you"})]
        );
        assert_eq!(
            set_of(
                &m,
                FxAction::Param {
                    channel: POD.into(),
                    param: "voice-fx.pitch".into(),
                    value: -3.0
                }
            ),
            [
                json!({"op": "voice-fx-set", "channel": POD, "params": {"voice-fx.pitch": -3.0},
                    "by": "you"})
            ]
        );
    }

    #[test]
    fn saving_picks_a_free_id_and_replaces_only_when_told() {
        let m = model();
        let save = |name: &str, replace| {
            let reqs = requests_for(
                &m,
                &FxAction::Save {
                    channel: TX1.into(),
                    name: name.into(),
                    replace,
                },
            );
            match reqs.into_iter().next() {
                Some(Request::VoiceFxSave {
                    id,
                    name,
                    overwrite,
                    channel,
                    ..
                }) => {
                    assert_eq!(channel.as_deref(), Some(TX1));
                    Some((id, name, overwrite))
                }
                _ => None,
            }
        };
        let is = |id: &str, name: &str, over| Some((id.to_owned(), name.to_owned(), over));
        assert_eq!(save(" Low  one ", false), is("low-one", "Low  one", false));
        assert_eq!(
            save("Søvnig bjørn!", false),
            is("sovnig-bjorn", "Søvnig bjørn!", false)
        );
        assert_eq!(
            save("Night Caller", true),
            is("night-caller", "Night Caller", true)
        );
        assert_eq!(
            save("Night-caller", false),
            is("night-caller-2", "Night-caller", false),
            "another effect has the id"
        );
        assert_eq!(save("Custom", false), is("custom-2", "Custom", false));
        assert_eq!(save("🎤", false), is("my-effect", "🎤", false));
        assert_eq!(save("  ", false), None);
        assert!(nv_dsp::VoicePreset::valid_id(&id_from(&"å".repeat(80))));
    }

    #[test]
    fn try_again_resets_the_fuse_only_when_it_is_out() {
        let mut m = model();
        let again = FxAction::TryAgain {
            channel: POD.into(),
        };
        assert!(requests_for(&m, &again).is_empty(), "nothing was chosen");
        m.status.channels[0].effect = Some("robot".into());
        let on = select_request(Some(POD), "robot");
        assert_eq!(requests_for(&m, &again), std::slice::from_ref(&on));
        m.status.available = false;
        assert_eq!(requests_for(&m, &again), [Request::VoiceFxRetry, on]);
        assert_eq!(
            requests_for(&m, &FxAction::Retry),
            [Request::VoiceFxRetry],
            "the general one switches nothing on"
        );
    }

    #[test]
    fn the_settings_go_out_one_at_a_time() {
        let m = model();
        assert_eq!(
            set_of(&m, FxAction::OnFault(VoiceFxOnFault::PlainVoice)),
            [json!({"op": "voice-fx-settings", "on_fault": "plain-voice"})]
        );
        assert_eq!(
            set_of(&m, FxAction::AssistantLive(true)),
            [json!({"op": "voice-fx-settings", "allow_assistant_live": true})]
        );
        assert_eq!(
            set_of(
                &m,
                FxAction::Delete {
                    id: "night-caller".into()
                }
            ),
            [json!({"op": "voice-fx-delete", "id": "night-caller"})]
        );
    }

    #[test]
    fn a_service_without_voice_effects_is_asked_for_nothing() {
        let m = LiveFxModel::new(Availability::NotConnected);
        assert!(requests_for(&m, &FxAction::AllOff).is_empty());
        assert!(!m.may_switch_on());
    }

    #[test]
    fn the_tiles_are_off_the_services_effects_and_custom() {
        let m = model();
        let names: Vec<&str> = m.tiles().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["Off", "Robot", "Brand new", "Night caller", "Custom"]
        );
        assert_eq!(m.tiles()[1].line, "Metallic");
        assert_eq!(m.tiles()[1].about, "About Robot.", "the service's words");
        assert_eq!(m.tiles()[2].line, "About Brand new.", "one we do not know");
        assert_eq!(m.tiles()[3].line, SAVED_LINE);
        assert_eq!(m.saved().count(), 1);
        assert!(m.is_ready_made(" robot") && !m.is_ready_made("night caller"));
    }

    #[test]
    fn an_answer_about_one_channel_leaves_the_others_alone() {
        let mut m = model();
        assert_eq!(m.availability, Availability::Ready, "it answered");
        let mut c = channel(TX1, "TX1");
        c.on = true;
        c.effect = Some("robot".into());
        m.on_answer(
            Response::VoiceFx {
                status: VoiceFxStatus {
                    channels: vec![c],
                    available: true,
                    ..VoiceFxStatus::default()
                },
                step_id: None,
            },
            Some(TX1),
        );
        assert_eq!(m.channels().len(), 2);
        assert!(!is_on(&m.channels()[0]) && is_on(&m.channels()[1]));
        m.name_channels(|id| (id == "sim-wireless-micro").then(|| "Wireless Micro".into()));
        assert_eq!(m.channels()[1].label, "Wireless Micro TX1");
        m.name_channels(|_| Some("Wireless Micro".into()));
        assert_eq!(m.channels()[1].label, "Wireless Micro TX1", "named once");
        // An event is about everyone: a channel that is gone goes.
        assert!(m.on_event(&Event::VoiceFxChanged {
            status: VoiceFxStatus {
                channels: vec![channel(POD, "PodMic USB")],
                available: true,
                ..VoiceFxStatus::default()
            },
            by: None,
            step_id: None,
        }));
        assert_eq!(m.channels().len(), 1);
    }

    #[test]
    fn a_fault_and_a_new_list_are_followed() {
        let mut m = model();
        m.status.channels[0].on = true;
        m.status.channels[0].effect = Some("robot".into());
        assert!(m.any_on() && !m.any_muted());
        assert!(m.on_event(&Event::VoiceFxFault {
            channel: POD.into(),
            fault: VoiceFxFault {
                reason: "NaN".into(),
                muted: true,
                message: "Voice effect stopped. Your channel is muted.".into(),
            },
        }));
        assert!(!m.any_on() && m.any_muted());
        assert_eq!(m.name_of(&m.channels()[0]).as_deref(), Some("Robot"));
        assert!(m.on_event(&Event::VoiceFxEffectsChanged { effects: vec![] }));
        assert_eq!(m.tiles().len(), 2, "Off and Custom");
        assert!(!m.on_event(&Event::ProfilesChanged));
    }

    #[test]
    fn a_saved_effect_is_called_by_its_own_name() {
        let m = model();
        let mut c = channel(POD, "PodMic USB");
        assert_eq!(m.name_of(&c), None);
        c.effect = Some(CUSTOM.into());
        c.name = Some("night-caller".into());
        c.custom = Some("night-caller".into());
        assert_eq!(
            m.name_of(&c).as_deref(),
            Some("Night caller"),
            "after a restart the service only knows its id"
        );
        c.custom = Some("deleted".into());
        c.name = Some("Deleted one".into());
        assert_eq!(m.name_of(&c).as_deref(), Some("Deleted one"));
    }
}
