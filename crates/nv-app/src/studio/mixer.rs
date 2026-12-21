//! The mixer region: one vertical channel strip per source and the mix strip at the end, like a
//! broadcast mixer for the voice (research 05, 3.1, 3.3 and 5; D17.18, D17.25, D17.29), with the
//! picked strip's settings beside them; or one meter line when folded.
//!
//! * **Simple:** each strip has its voice preset (the eight of `nv-dsp` and your own), a meter
//!   with peak, RMS, a mark at the preset's loudness target and the gain reduction hanging from
//!   the top, a fader with a dB scale, Mute, Solo and Compare. The pane beside the strips holds
//!   the picked strip's tone (Warmth, Mud cut, Presence, Air, Body, Shine and noise reduction)
//!   and its presets: save, duplicate, rename and delete (a deletion waits a few seconds, so it
//!   can be undone).
//! * **Advanced:** the pane shows every stage in chain order as a card with its switch and its
//!   numbers, all from the parameter metadata the service sends (`nv-dsp`: unit, range, step,
//!   log scale), Listen on the de-esser, Pop guard and noise reduction, A and B with Copy, the
//!   Voice EQ curve and the delay the chain adds (`Chain::latency_ms` plus the mix limiter).
//! * **PodMic USB** does its processing in the mic (D17.6): its strip says "In the mic" and has
//!   no software stages. A microphone without a driver gets the full strip (D17.30).
//!
//! Every control asks with a [`StudioAction`]. A drag sends at most one value per
//! [`DRAG_INTERVAL`] and the last one on release. Compare and Listen change only what you hear,
//! never the recording, via `StudioMixerCompare` and `StudioMixerListen`. What the assistant
//! changes (`by: Some(StudioCaller::Agent)` on the service's events) is marked "Assistant" on the
//! strip for a while; the person can always change the mixer, even while recording (the lock in
//! D17.29 is for the assistant).
//!
//! The meters move only while a take is open: the window draws on its 0.1 s timer then and not
//! at all in idle. Nothing here asks for a repaint; marks, Listen and a deletion run out on the
//! next frame after their time.

#[path = "strip.rs"]
mod strip;

use super::state::{StudioAction, StudioView};
use crate::look::{Palette, RADIUS_SM};
use crate::look_pro::{self, Unit, Weight, size, space};
use crate::soundboard::{SbAction, SoundboardView, state::LevelChange};
use eframe::egui::{
    Align, Color32, CornerRadius, Id, Rect, Role, Sense, Stroke, StrokeKind, Ui, UiBuilder,
    WidgetInfo, pos2, vec2,
};
use nv_ipc::{
    Event, MixerChannelMeters, MixerChannelState, MixerParam, MixerStage, MixerState, MixerUnit,
    MonitorStatus, StudioCaller, StudioLoudnessTarget, TransmitterState, VoicePresetSummary,
};

/// The mix strip's channel id.
pub const MIX: &str = "mix";
/// While dragging, at most one value per this many seconds goes to the service (5 a second),
/// and the last one always on release.
pub const DRAG_INTERVAL: f64 = 0.2;
/// How long a strip shows that the assistant changed it.
pub const MARK_SECS: f64 = 10.0;
/// How long a deleted preset can be brought back before it is deleted for good.
pub const UNDO_DELETE_SECS: f64 = 10.0;
/// Listen to one stage stops by itself after this long (research 05, 5.5).
pub const LISTEN_SECS: f64 = 30.0;
/// The numbers beside the meters change at most this often (4 Hz, research 05, 3.9).
const READOUT_SECS: f64 = 0.25;
/// The peak hold line stays this long (research 05, 3.9).
const HOLD_SECS: f64 = 1.5;
/// The mix limiter's lookahead, added to the delay line when it is on.
pub const LIMITER_MS: f32 = nv_dsp::LOOKAHEAD_MS;

/// The widest a strip gets.
const STRIP_MAX: f32 = 168.0;
/// The narrowest a strip gets before the strips scroll.
const STRIP_MIN: f32 = 112.0;
/// The settings pane beside the strips is at least this wide.
const PANE_MIN: f32 = 248.0;
/// With the soundboard strip the pane keeps at least this much, when it had it: Simple's two
/// columns of tone sliders.
const PANE_WIDE: f32 = 2.0 * strip::TONE_COL;
/// With the soundboard strip a channel strip keeps at least this much, when it had it: room for
/// Mute, Solo and "Compare" written out.
const STRIP_COMPARE: f32 = 152.0;
/// The soundboard's narrow strip after the mix (soundboard.md F4): its level and Mute.
pub const SOUNDBOARD_W: f32 = 104.0;
/// The mixer must be at least this wide for the soundboard strip; below it the strips keep the
/// room (the Soundboard tab and the pad row still have the soundboard).
const SOUNDBOARD_FROM: f32 = 600.0;

/// What only this window knows about the mixer.
#[derive(Clone, Debug, Default)]
pub struct MixerUi {
    /// The strip whose settings show beside the strips.
    pub selected: Option<String>,
    /// A value being dragged and what of it was sent.
    drag: Option<Drag>,
    /// The channel whose Compare is active (held or toggled).
    pub compare: Option<String>,
    /// The channel whose Compare button is currently held down.
    pub(super) compare_held: Option<String>,
    compare_drawn: bool,
    /// The stage you hear alone, if any.
    pub listen: Option<Listening>,
    listen_drawn: bool,
    /// What the assistant changed, per channel, newest last.
    pub marks: Vec<Mark>,
    /// The last undoable change was the assistant's (Undo on its mark then takes it back).
    pub last_by_agent: bool,
    /// Step id of the latest assistant change, when known.
    pub last_agent_step: Option<u64>,
    /// Naming a preset (save as, duplicate, rename).
    pub naming: Option<Naming>,
    /// A deleted preset that can still be brought back.
    pub deleted: Option<Deleted>,
    /// Why the last typed value was not used.
    pub refusal: Option<String>,
    /// The numbers beside the meters as shown, at 4 Hz: key, when, value.
    readouts: Vec<(String, f64, f32)>,
    /// Peak holds: key, when, level.
    holds: Vec<(String, f64, f32)>,
}

/// A drag in progress.
#[derive(Clone, Debug)]
struct Drag {
    key: String,
    value: f32,
    sent_at: f64,
    sent: Option<f32>,
}

/// One stage heard alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Listening {
    /// Channel id.
    pub channel: String,
    /// The stage.
    pub stage: MixerStage,
    /// When it started (egui time).
    pub since: f64,
}

/// An assistant change shown on a strip.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    /// Channel id, or [`MIX`].
    pub channel: String,
    /// What changed, in words ("Presence 2.0 dB").
    pub what: String,
    /// Service step id for this change, when known.
    pub step_id: Option<u64>,
    /// When it was seen (egui time).
    pub at: f64,
}

/// What a name is asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum NameFor {
    /// Save the strip as a new preset (also "Duplicate").
    Save,
    /// Rename one of your presets.
    Rename(String),
}

/// The name field under the pane's heading.
#[derive(Clone, Debug, PartialEq)]
pub struct Naming {
    /// What the name is for.
    pub what: NameFor,
    /// The channel whose settings are saved.
    pub channel: String,
    /// The text typed so far.
    pub text: String,
    /// Why the name cannot be used, shown under the field.
    pub problem: Option<String>,
    /// The person agreed to replace a preset of the same name.
    pub replace: bool,
}

/// A deleted preset, kept back for [`UNDO_DELETE_SECS`].
#[derive(Clone, Debug, PartialEq)]
pub struct Deleted {
    /// The preset.
    pub preset: VoicePresetSummary,
    /// When Delete was pressed.
    pub at: f64,
}

/// What a value change is part of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Phase {
    /// A click, a key or a typed value: sent at once.
    Now,
    /// Part of a drag: sent at most once per [`DRAG_INTERVAL`].
    Drag,
    /// The drag ended; `changed` when the value moved in this last frame too.
    Release { changed: bool },
}

impl Phase {
    /// The phase of a control's frame, or `None` when nothing happened.
    pub fn of(resp: &eframe::egui::Response, changed: bool) -> Option<Phase> {
        if resp.drag_stopped() {
            Some(Phase::Release { changed })
        } else if changed && resp.dragged() {
            Some(Phase::Drag)
        } else if changed {
            Some(Phase::Now)
        } else {
            None
        }
    }
}

/// What a value goes to.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    /// A parameter of a channel or of the mix.
    Param {
        /// Channel id, or [`MIX`].
        channel: String,
        /// `"<stage>.<key>"`.
        id: String,
    },
    /// A channel's fader, or the mix fader.
    Fader(String),
}

impl Target {
    fn key(&self) -> String {
        match self {
            Target::Param { channel, id } => format!("{channel}|{id}"),
            Target::Fader(channel) => format!("{channel}|fader"),
        }
    }

    fn channel(&self) -> &str {
        match self {
            Target::Param { channel, .. } | Target::Fader(channel) => channel,
        }
    }

    fn action(&self, value: f32) -> StudioAction {
        match self {
            Target::Param { channel, id } => StudioAction::MixerSet {
                channel: channel.clone(),
                param: id.clone(),
                value,
            },
            Target::Fader(channel) => StudioAction::MixerControl {
                channel: channel.clone(),
                fader_db: Some(value),
                pan: None,
                mute: None,
                solo: None,
            },
        }
    }
}

/// Where the panel's requests go, with the window's own mixer state and the time.
pub(super) struct Out<'a> {
    pub ui: &'a mut MixerUi,
    pub actions: &'a mut Vec<StudioAction>,
    pub now: f64,
}

impl Out<'_> {
    /// Asks for a change of a channel (`StudioView::mixer_asked` remembers it as this window's
    /// own when it is sent) and clears the last refusal.
    pub fn change(&mut self, _channel: &str, a: StudioAction) {
        self.ui.last_by_agent = false;
        self.ui.refusal = None;
        self.actions.push(a);
    }

    /// Asks for something that is not a mixer change (a preset's name, the assistant switch).
    pub fn ask(&mut self, a: StudioAction) {
        self.actions.push(a);
    }

    /// The value to show for `target`: the dragged one while a drag is on, else the service's.
    pub fn shown(&self, target: &Target, service: f32) -> f32 {
        match &self.ui.drag {
            Some(d) if d.key == target.key() => d.value,
            _ => service,
        }
    }

    /// A new value for `target`: at once, throttled while dragging, and the last one on release.
    pub fn send(&mut self, target: &Target, value: f32, phase: Phase) {
        let key = target.key();
        match phase {
            Phase::Now => {
                if self.ui.drag.as_ref().is_some_and(|d| d.key == key) {
                    self.ui.drag = None;
                }
                self.change(target.channel(), target.action(value));
            }
            Phase::Drag => {
                let now = self.now;
                let d = match &mut self.ui.drag {
                    Some(d) if d.key == key => d,
                    other => other.insert(Drag {
                        key,
                        value,
                        sent_at: f64::NEG_INFINITY,
                        sent: None,
                    }),
                };
                d.value = value;
                if now - d.sent_at >= DRAG_INTERVAL && d.sent != Some(value) {
                    d.sent_at = now;
                    d.sent = Some(value);
                    self.change(target.channel(), target.action(value));
                }
            }
            Phase::Release { changed } => {
                let pending = match self.ui.drag.take() {
                    Some(d) if d.key == key => d.sent != Some(value),
                    other => {
                        self.ui.drag = other;
                        changed
                    }
                };
                if pending {
                    self.change(target.channel(), target.action(value));
                }
            }
        }
    }

    /// A number beside a meter, changed at most 4 times a second.
    pub fn slow(&mut self, key: &str, value: f32) -> f32 {
        let now = self.now;
        match self.ui.readouts.iter_mut().find(|r| r.0 == key) {
            Some(r) => {
                if now - r.1 >= READOUT_SECS || !r.2.is_finite() || !value.is_finite() {
                    r.1 = now;
                    r.2 = value;
                }
                r.2
            }
            None => {
                self.ui.readouts.push((key.to_owned(), now, value));
                value
            }
        }
    }

    /// The peak hold of a meter: the highest peak of the last [`HOLD_SECS`].
    pub fn hold(&mut self, key: &str, peak: f32) -> f32 {
        let now = self.now;
        match self.ui.holds.iter_mut().find(|h| h.0 == key) {
            Some(h) => {
                if peak >= h.2 || now - h.1 >= HOLD_SECS {
                    h.1 = now;
                    h.2 = peak;
                }
                h.2
            }
            None => {
                self.ui.holds.push((key.to_owned(), now, peak));
                peak
            }
        }
    }
}

/// What the strips read from the view.
pub(super) struct Data<'a> {
    pub mixer: &'a MixerState,
    /// The readings of each strip while a take is open (empty otherwise).
    pub meters: Vec<MixerChannelMeters>,
    pub presets: Vec<&'a VoicePresetSummary>,
    pub transmitters: &'a [TransmitterState],
    pub monitors: &'a [MonitorStatus],
    pub direct_monitors: &'a [(String, bool)],
    pub voice_fx: &'a [super::StripFx],
    pub advanced: bool,
    /// The mute tooltip with the key from the keymap.
    pub mute_hint: String,
}

/// One strip: an input channel or the mix.
#[derive(Clone, Copy)]
pub(super) enum Chan<'a> {
    Input(&'a MixerChannelState),
    Mix,
}

impl<'a> Chan<'a> {
    pub fn id(&self) -> &'a str {
        match self {
            Chan::Input(c) => &c.channel,
            Chan::Mix => MIX,
        }
    }

    pub fn label(&self) -> &'a str {
        match self {
            Chan::Input(c) => &c.label,
            Chan::Mix => "Mix",
        }
    }

    /// Software stages are allowed (false for PodMic USB, D17.6).
    pub fn software(&self) -> bool {
        match self {
            Chan::Input(c) => c.software_processing_allowed,
            Chan::Mix => true,
        }
    }
}

impl<'a> Data<'a> {
    /// The strips in order: the inputs, then the mix.
    pub fn chans(&self) -> Vec<Chan<'a>> {
        self.mixer
            .channels
            .iter()
            .map(Chan::Input)
            .chain(std::iter::once(Chan::Mix))
            .collect()
    }

    /// The meter readings of a channel, only while a take is open.
    pub fn meter(&self, channel: &str) -> Option<&MixerChannelMeters> {
        self.meters.iter().find(|m| m.channel == channel)
    }

    pub fn preset(&self, id: &str) -> Option<&'a VoicePresetSummary> {
        self.presets.iter().copied().find(|p| p.id == id)
    }

    /// The loudness target of a channel's preset; for the mix, the first channel's that has one.
    pub fn target(&self, channel: &str) -> Option<StudioLoudnessTarget> {
        let of = |c: &MixerChannelState| {
            c.preset
                .as_deref()
                .and_then(|p| self.preset(p))
                .map(|p| p.target)
        };
        if channel == MIX {
            self.mixer
                .channels
                .iter()
                .filter_map(of)
                .find(|t| !matches!(t, StudioLoudnessTarget::FollowExport))
        } else {
            self.mixer
                .channels
                .iter()
                .find(|c| c.channel == channel)
                .and_then(of)
        }
    }

    /// Whether a Wireless Micro transmitter strip has its transmitter connected (`None` for
    /// other sources).
    pub fn connected(&self, channel: &str) -> Option<bool> {
        let tx = channel.rsplit('/').next()?;
        if !channel.contains('/') {
            return None;
        }
        self.transmitters
            .iter()
            .find(|t| t.id == tx)
            .map(|t| t.connected)
    }

    /// The mix parameter `id`.
    pub fn mix_param(&self, id: &str) -> Option<&'a MixerParam> {
        self.mixer.mix_params.iter().find(|p| p.id == id)
    }

    /// Warning when hardware direct monitoring on the microphone is on at the same time as
    /// software live monitoring (`MonitorStatus::enabled`).
    pub fn dual_monitor_warning(&self, c: Chan<'_>) -> Option<&'static str> {
        let device_is_dual = |dev: &str| {
            let Some(mon) = self.monitors.iter().find(|m| m.device == dev && m.enabled) else {
                return false;
            };
            let hw_direct_on = self
                .direct_monitors
                .iter()
                .find(|(d, _)| d == dev)
                .is_some_and(|(_, on)| *on);
            let daemon_warned = mon
                .warnings
                .iter()
                .any(|w| super::tester::is_dual_monitor_warning(w));
            hw_direct_on || daemon_warned
        };
        let active = match c {
            Chan::Input(ch) => {
                let dev = ch
                    .channel
                    .strip_suffix("/tx1")
                    .or_else(|| ch.channel.strip_suffix("/tx2"))
                    .unwrap_or(&ch.channel);
                device_is_dual(dev)
            }
            Chan::Mix => self.monitors.iter().any(|m| device_is_dual(&m.device)),
        };
        active.then_some(
            "Direct monitoring is on in the mic while listening: turn one off to avoid double sound.",
        )
    }
}

/// The parameter `id` of a channel (or of the mix).
pub(super) fn param_of<'a>(m: &'a MixerState, channel: &str, id: &str) -> Option<&'a MixerParam> {
    let list = if channel == MIX {
        &m.mix_params
    } else {
        &m.channels.iter().find(|c| c.channel == channel)?.params
    };
    list.iter().find(|p| p.id == id)
}

/// A value with its unit, as the strip writes it.
pub(super) fn format_value(unit: MixerUnit, v: f32) -> String {
    let v64 = f64::from(v);
    match unit {
        MixerUnit::Db | MixerUnit::Dbfs => look_pro::format_value(v64, Unit::Db),
        MixerUnit::Hz => look_pro::format_value(v64, Unit::Hz),
        MixerUnit::Ms => look_pro::format_value(v64, Unit::Ms),
        MixerUnit::Percent => look_pro::format_value(v64, Unit::Percent),
        MixerUnit::Ratio => look_pro::format_value(v64, Unit::Ratio),
        MixerUnit::Q => format!("{v:.2}"),
        MixerUnit::DbPerOctave => format!("{v:.0} dB/oct"),
        MixerUnit::Switch => if v >= 0.5 { "On" } else { "Off" }.to_owned(),
    }
}

/// The name of a stage on its card and in messages.
pub(super) fn stage_label(s: MixerStage) -> &'static str {
    match s {
        MixerStage::Trim => "Trim",
        MixerStage::HighPass => "High-pass",
        MixerStage::PopGuard => "Pop guard",
        MixerStage::NoiseReduction => "Noise reduction",
        MixerStage::Gate => "Gate",
        MixerStage::Compressor => "Compressor",
        MixerStage::DeEsser => "De-esser",
        MixerStage::VoiceEq => "Voice EQ",
        MixerStage::Body => "Body",
        MixerStage::Shine => "Shine",
        MixerStage::MixLimiter => "Mix limiter",
    }
}

/// The accessible and readable name of a parameter: "Compressor ratio", "Warmth frequency".
pub(super) fn param_name(p: &MixerParam) -> String {
    let stage = stage_label(p.stage);
    if p.key == "enabled" {
        format!("{stage} on")
    } else if p.stage == MixerStage::VoiceEq || p.label.starts_with(stage) {
        p.label.clone()
    } else {
        format!("{stage} {}", p.label.to_lowercase())
    }
}

/// What a preset is called on a strip: its name, "(changed)" when edited, "Custom" without.
pub(super) fn preset_text(d: &Data<'_>, c: &MixerChannelState) -> String {
    match c.preset.as_deref() {
        Some(id) => {
            let name = d.preset(id).map_or(id, |p| p.name.as_str());
            if c.preset_edited {
                format!("{name} (changed)")
            } else {
                name.to_owned()
            }
        }
        None => "Custom".to_owned(),
    }
}

impl MixerUi {
    fn mark(&mut self, channel: &str, what: String, step_id: Option<u64>, now: f64) {
        let same_step = step_id.is_some()
            && self
                .marks
                .iter()
                .any(|m| m.channel == channel && m.step_id == step_id);
        if same_step {
            if let Some(prev) = self
                .marks
                .iter_mut()
                .find(|m| m.channel == channel && m.step_id == step_id)
            {
                if !prev.what.contains(&what) {
                    prev.what = format!("{}, {what}", prev.what);
                }
                prev.at = now;
            }
        } else {
            self.marks.retain(|m| m.channel != channel);
            self.marks.push(Mark {
                channel: channel.to_owned(),
                what,
                step_id,
                at: now,
            });
        }
        self.last_by_agent = true;
        self.last_agent_step = step_id;
    }

    /// Keeps Compare and Listen in step with the service's [`MixerState`].
    pub(super) fn sync(&mut self, mixer: &MixerState, now: f64) {
        self.compare = mixer
            .channels
            .iter()
            .find(|c| c.compare)
            .map(|c| c.channel.clone());
        if self
            .compare_held
            .as_deref()
            .is_some_and(|ch| self.compare.as_deref() != Some(ch))
        {
            self.compare_held = None;
        }
        let active = mixer
            .channels
            .iter()
            .find_map(|c| c.listen_stage.map(|stage| (c.channel.clone(), stage)));
        self.listen = active.map(|(channel, stage)| {
            let since = self
                .listen
                .as_ref()
                .filter(|l| l.channel == channel && l.stage == stage)
                .map_or(now, |l| l.since);
            Listening {
                channel,
                stage,
                since,
            }
        });
    }

    /// The assistant's mark on a strip, while it lasts.
    pub fn mark_of(&self, channel: &str, now: f64) -> Option<&Mark> {
        self.marks
            .iter()
            .find(|m| m.channel == channel && now - m.at < MARK_SECS)
    }

    /// Ends what has run out: marks, Listen after 30 s, and the deleted-preset undo notice.
    fn tidy(&mut self, now: f64, actions: &mut Vec<StudioAction>) {
        self.marks.retain(|m| now - m.at < MARK_SECS);
        if let Some(l) = &self.listen
            && now - l.since >= LISTEN_SECS
        {
            actions.push(StudioAction::MixerListen {
                channel: l.channel.clone(),
                stage: None,
            });
            self.listen = None;
        }
        if let Some(d) = &self.deleted
            && now - d.at >= UNDO_DELETE_SECS
        {
            self.deleted = None;
        }
        self.compare_drawn = false;
        self.listen_drawn = false;
    }

    /// Lets go of a held Compare and Listen when their controls were not drawn this frame (the
    /// mixer folded, another strip picked, Simple chosen).
    fn let_go(&mut self, actions: &mut Vec<StudioAction>) {
        if !self.compare_drawn
            && let Some(channel) = self.compare_held.take()
        {
            if self.compare.as_deref() == Some(channel.as_str()) {
                self.compare = None;
            }
            actions.push(StudioAction::MixerCompare { channel, on: false });
        }
        if !self.listen_drawn
            && let Some(l) = self.listen.take()
        {
            actions.push(StudioAction::MixerListen {
                channel: l.channel,
                stage: None,
            });
        }
    }
}

/// What changed on a channel between two states, in words, or `None`.
fn channel_change(
    old: &MixerChannelState,
    new: &MixerChannelState,
    d: &[VoicePresetSummary],
) -> Option<String> {
    if old.preset != new.preset {
        let name = new
            .preset
            .as_deref()
            .map(|id| {
                d.iter()
                    .find(|p| p.id == id)
                    .map_or(id, |p| p.name.as_str())
            })
            .unwrap_or("Custom");
        return Some(format!("Voice {name}"));
    }
    if old.slot != new.slot {
        return Some(format!("Switched to {:?}", new.slot));
    }
    if old.mute != new.mute {
        return Some(if new.mute { "Muted" } else { "Unmuted" }.to_owned());
    }
    if old.solo != new.solo {
        return Some(if new.solo { "Solo on" } else { "Solo off" }.to_owned());
    }
    if (old.fader_db - new.fader_db).abs() > 1e-4 {
        return Some(format!(
            "Level {}",
            format_value(MixerUnit::Db, new.fader_db)
        ));
    }
    new.params.iter().find_map(|p| {
        let o = old.params.iter().find(|o| o.id == p.id)?;
        ((o.value - p.value).abs() > 1e-4)
            .then(|| format!("{} {}", param_name(p), format_value(p.unit, p.value)))
    })
}

impl StudioView {
    /// Notes when the window asks for an undoable mixer change so the assistant's undo flag is
    /// cleared immediately.
    pub(super) fn mixer_asked(&mut self, a: &StudioAction) {
        use StudioAction as A;
        match a {
            A::MixerSet { .. }
            | A::MixerStage { .. }
            | A::MixerControl { .. }
            | A::MixerAb { .. }
            | A::MixerCopyAb { .. }
            | A::ApplyVoicePreset { .. }
            | A::SaveVoicePreset { .. }
            | A::SaveVoicePresetValues { .. }
            | A::MixerUndo
            | A::MixerRedo
            | A::RenameVoicePreset { .. }
            | A::DeleteVoicePreset(_)
            | A::RestoreVoicePreset(_)
            | A::AllowAgentMixer(_) => {
                self.mixer_ui.last_by_agent = false;
                self.mixer_ui.last_agent_step = None;
            }
            _ => {}
        }
    }

    /// Marks what the assistant changed (`by: Some(StudioCaller::Agent)`) before the view takes
    /// the event in, and tracks the latest undoable mixer step author.
    pub(super) fn mixer_heard(&mut self, ev: &Event, now: f64) {
        let ui = &mut self.mixer_ui;
        match ev {
            Event::StudioMixerParamChanged {
                channel,
                param,
                value,
                by,
                step_id,
            } => {
                if *by == Some(StudioCaller::Agent) {
                    if let Some(p) = param_of(&self.mixer, channel, param)
                        && (p.value - value).abs() > 1e-4
                    {
                        let what = format!("{} {}", param_name(p), format_value(p.unit, *value));
                        ui.mark(channel, what, *step_id, now);
                    }
                } else if *by == Some(StudioCaller::User) && step_id.is_some() {
                    ui.last_by_agent = false;
                    ui.last_agent_step = None;
                }
            }
            Event::StudioMixerChanged { state, by, step_id } => {
                if *by != Some(StudioCaller::Agent) {
                    if *by == Some(StudioCaller::User) && step_id.is_some() {
                        ui.last_by_agent = false;
                        ui.last_agent_step = None;
                        if let Some(id) = step_id {
                            ui.marks.retain(|m| m.step_id != Some(*id));
                        }
                    }
                    return;
                }
                ui.last_by_agent = true;
                ui.last_agent_step = *step_id;
                for c in &state.channels {
                    if let Some(old) = self.mixer.channels.iter().find(|o| o.channel == c.channel)
                        && let Some(what) = channel_change(old, c, &self.presets)
                    {
                        ui.mark(&c.channel, what, *step_id, now);
                    }
                }
                let old = &self.mixer;
                let what = if (old.mix_fader_db - state.mix_fader_db).abs() > 1e-4 {
                    Some(format!(
                        "Level {}",
                        format_value(MixerUnit::Db, state.mix_fader_db)
                    ))
                } else {
                    state.mix_params.iter().find_map(|p| {
                        let o = old.mix_params.iter().find(|o| o.id == p.id)?;
                        ((o.value - p.value).abs() > 1e-4)
                            .then(|| format!("{} {}", param_name(p), format_value(p.unit, p.value)))
                    })
                };
                if let Some(what) = what {
                    ui.mark(MIX, what, *step_id, now);
                }
            }
            _ => {}
        }
    }
}

/// Splits the view into what the strips read and what they change.
fn parts(view: &mut StudioView) -> (Data<'_>, &mut MixerUi) {
    let live = view.is_live();
    // A few readings a frame, copied only while they move.
    let meters: Vec<MixerChannelMeters> = if live {
        let ids = view.mixer.channels.iter().map(|c| c.channel.as_str());
        ids.chain(std::iter::once(MIX))
            .filter_map(|id| view.meter(id).cloned())
            .collect()
    } else {
        Vec::new()
    };
    let mute_hint = format!(
        "Mute{}",
        super::keymap::hint_paren(view, nv_keys::Action::MixerMuteMic)
    );
    let StudioView {
        mixer,
        presets,
        status,
        tester,
        mixer_ui,
        advanced,
        voice_fx,
        ..
    } = view;
    let hidden = mixer_ui.deleted.as_ref().map(|d| d.preset.id.clone());
    let data = Data {
        mixer,
        meters,
        presets: presets
            .iter()
            .filter(|p| Some(&p.id) != hidden.as_ref())
            .collect(),
        transmitters: &status.transmitters,
        monitors: &tester.monitors,
        direct_monitors: &tester.direct_monitors,
        voice_fx,
        advanced: *advanced,
        mute_hint,
    };
    (data, mixer_ui)
}

/// Total vertical chrome outside `pane`'s body: region padding + header + pane header + foot.
const CHROME_H: f32 = 2.0 * super::kit::PAD
    + super::kit::HEADER
    + space::SM
    + space::CONTROL
    + 2.0 * space::XS
    + strip::ROW_H
    + space::XS;

/// Channel id to show in the settings pane (`mixer_ui.selected` if valid, else the first software
/// input strip, else the first strip).
pub(super) fn selected_channel(view: &StudioView) -> Option<String> {
    let valid = |id: &str| id == MIX || view.mixer.channels.iter().any(|c| c.channel == id);
    if let Some(sel) = view.mixer_ui.selected.as_deref()
        && valid(sel)
    {
        return Some(sel.to_owned());
    }
    view.mixer
        .channels
        .iter()
        .find(|c| c.software_processing_allowed)
        .or_else(|| view.mixer.channels.first())
        .map(|c| c.channel.clone())
        .or_else(|| Some(MIX.to_owned()))
}

/// Computes `(strip_w, strips_w, pane_w)` for `n` channels inside `area_w`.
fn layout_widths(area_w: f32, n: usize) -> (f32, f32, f32) {
    let nf = n.max(1) as f32;
    let gaps = space::SM * (nf - 1.0);
    let strip_w = ((area_w - PANE_MIN - space::MD - gaps) / nf)
        .clamp(STRIP_MIN, STRIP_MAX)
        .floor();
    let strips_w = (strip_w * nf + gaps).min((area_w - PANE_MIN - space::MD).max(strip_w));
    let pane_w = (area_w - strips_w - space::MD).max(0.0);
    (strip_w, strips_w, pane_w)
}

/// Exact vertical height (in logical pixels) needed by the open mixer region at `avail_w`
/// within `max_h` for the active mode (`Simple` vs `Advanced`), selected strip, chain cards, and
/// any non-floating scrollbar reserve (D17.38).
pub fn content_height(view: &StudioView, avail_w: f32, max_h: f32) -> f32 {
    let area_w = (avail_w - 2.0 * super::kit::PAD).max(0.0);
    let pane_w = with_soundboard(area_w, view.mixer.channels.len() + 1).pane_w;
    let aligned_max = (max_h / 4.0).floor() * 4.0;
    let max_body_h = (aligned_max - CHROME_H).max(0.0);
    let body_h = strip::pane_body_height(view, pane_w, max_body_h);
    ((CHROME_H + body_h) / 4.0).ceil() * 4.0
}

/// Draws the strips and the picked strip's settings into the mixer's region body (or the layer
/// over the tracks in a compact window), with the soundboard's strip after the mix when the app
/// lends the soundboard (`sb`) and there is room for it.
pub fn show_with(
    ui: &mut Ui,
    view: &mut StudioView,
    sb: Option<&mut super::padrow::Host<'_>>,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let fallback = selected_channel(view);
    let now = ui.input(|i| i.time);
    let (d, mui) = parts(view);
    mui.tidy(now, actions);
    let chans = d.chans();
    if mui
        .selected
        .as_deref()
        .is_none_or(|s| !chans.iter().any(|c| c.id() == s))
    {
        mui.selected = fallback;
    }
    let selected = mui.selected.clone().unwrap_or_default();
    let mut out = Out {
        ui: mui,
        actions,
        now,
    };

    let area = ui.max_rect();
    let w = with_soundboard(area.width(), chans.len());
    let strips = Rect::from_min_size(area.min, vec2(w.strips_w, area.height()));
    // --- soundboard --- (its strip after the mix, `padrow.rs`)
    let mut right = strips.right();
    if w.soundboard {
        let r = Rect::from_min_size(
            pos2(strips.right() + space::SM, area.top()),
            vec2(SOUNDBOARD_W, area.height()),
        );
        if let Some(host) = sb {
            super::padrow::strip(ui, r, host, pal);
        }
        right = r.right();
    }
    let pane = Rect::from_min_max(pos2(right + space::MD, area.top()), area.max);
    let strip_w = w.strip_w;

    let picked = strip::strips(ui, pal, strips, strip_w, &d, &chans, &selected, &mut out);
    if let Some(p) = picked {
        out.ui.selected = Some(p);
    }
    if let Some(c) = chans.iter().find(|c| c.id() == selected)
        && pane.width() >= PANE_MIN * 0.75
    {
        strip::pane(ui, pal, pane, &d, *c, &mut out);
    }
    out.ui.let_go(out.actions);
}

/// The widths of the open mixer with the soundboard's strip (soundboard.md F4).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Widths {
    /// One channel strip.
    strip_w: f32,
    /// All channel strips with the gaps between them.
    strips_w: f32,
    /// The settings pane beside them.
    pane_w: f32,
    /// The soundboard strip has room after the mix.
    soundboard: bool,
}

/// The widths for `n` channels in a mixer `area_w` wide with the soundboard's strip. Its room
/// comes, in this order, from the settings pane down to [`PANE_WIDE`] (Simple keeps its two
/// columns of tone sliders), from the channel strips down to [`STRIP_COMPARE`] ("Compare" stays
/// written out, night decision 45), and only when it is really tight from the strips down to
/// [`STRIP_MIN`] ("C"). The pane never gives more, so no control of it is hidden for the strip
/// (D17.38). When even that is not enough there is no soundboard strip (the Soundboard tab and
/// the pad row still have the soundboard).
fn with_soundboard(area_w: f32, n: usize) -> Widths {
    let (strip_w, strips_w, pane_w) = layout_widths(area_w, n);
    let without = Widths {
        strip_w,
        strips_w,
        pane_w,
        soundboard: false,
    };
    if area_w < SOUNDBOARD_FROM {
        return without;
    }
    let nf = n.max(1) as f32;
    let mut need = SOUNDBOARD_W + space::SM;
    let from_pane = need.min((pane_w - PANE_WIDE).max(0.0));
    need -= from_pane;
    let mut strip = strip_w;
    for floor in [STRIP_COMPARE, STRIP_MIN] {
        if need <= 0.0 {
            break;
        }
        let each = (need / nf).ceil().min((strip - floor).max(0.0));
        strip -= each;
        need -= each * nf;
    }
    if need > 0.0 {
        return without;
    }
    let strips_w = if strip < strip_w {
        strip * nf + space::SM * (nf - 1.0)
    } else {
        strips_w
    };
    Widths {
        strip_w: strip,
        strips_w,
        pane_w: (area_w - strips_w - SOUNDBOARD_W - space::SM - space::MD).max(0.0),
        soundboard: true,
    }
}

/// The soundboard's strip in `rect` (soundboard.md F4): its name, its level as a fader with the
/// same dB law as the other strips, the level in numbers, and Mute at the foot. It sends what
/// the Soundboard tab sends (`SoundboardSetLevel` through [`SbAction::Level`]): a drag shows at
/// once and goes out when it ends. It changes the soundboard bus, so it is the same level as on
/// the Soundboard tab and in its own window.
pub(crate) fn soundboard_strip(
    ui: &mut Ui,
    pal: &Palette,
    rect: Rect,
    view: &mut SoundboardView,
    out: &mut Vec<SbAction>,
) {
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        Color32::TRANSPARENT,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let mut s = ui.new_child(
        UiBuilder::new()
            .id_salt("mixer-soundboard-strip")
            .max_rect(rect)
            .accessibility_role(Role::Group)
            .accessibility_label("Soundboard strip"),
    );
    crate::widgets::group_bounds(&s, rect);
    let inner = rect.shrink(8.0);
    let ready = view.loaded;
    let name_r = Rect::from_min_size(inner.min, vec2(inner.width(), 20.0));
    let name = strip::text_in(
        &s,
        name_r,
        "Soundboard",
        look_pro::font(s.ctx(), Weight::SemiBold, size::LABEL),
        pal.text,
        Align::Min,
    );
    let named = s.interact(name, Id::unique("mixer-soundboard-name"), Sense::hover());
    named.widget_info(|| WidgetInfo::labeled(Role::Label, true, "Soundboard"));
    named.on_hover_text(
        "The soundboard's level and Mute, the same as on the Soundboard tab. Its sounds go into \
         the mix and onto their own track.",
    );
    let foot = Rect::from_min_max(pos2(inner.left(), inner.bottom() - strip::ROW_H), inner.max);
    let value_r = Rect::from_min_size(
        pos2(inner.left(), foot.top() - space::XS - 16.0),
        vec2(inner.width(), 16.0),
    );
    let fader = Rect::from_center_size(
        pos2(inner.center().x, (name_r.bottom() + value_r.top()) / 2.0),
        vec2(
            24.0,
            (value_r.top() - name_r.bottom() - 2.0 * space::SM).max(0.0),
        ),
    );
    if fader.height() >= 32.0 {
        let mut g = view.status.gain_db;
        let resp = s.add_enabled_ui(ready, |ui| {
            strip::vfader(
                ui,
                pal,
                fader,
                Id::unique("mixer-soundboard-fader"),
                "Soundboard level",
                &mut g,
            )
        });
        let resp = resp.inner;
        let (lo, hi) = crate::soundboard::state::BUS_GAIN;
        if resp.changed() {
            view.status.gain_db = g.clamp(lo, hi);
        }
        if (resp.changed() && !resp.dragged()) || resp.drag_stopped() {
            out.push(SbAction::Level(LevelChange {
                gain_db: Some(view.status.gain_db),
                ..LevelChange::default()
            }));
        }
    }
    let (n, _) = look_pro::format_parts(f64::from(view.status.gain_db), Unit::Db);
    strip::text_in(
        &s,
        value_r,
        &format!("{n} dB"),
        look_pro::font(s.ctx(), Weight::Medium, size::SMALL),
        if view.status.mute {
            pal.text_dim
        } else {
            pal.text
        },
        Align::Center,
    );
    let mute = view.status.mute;
    let r = Rect::from_center_size(foot.center(), vec2(strip::ROW_H + 4.0, strip::ROW_H));
    let resp = strip::chip(
        &mut s,
        pal,
        r,
        Id::unique("mixer-soundboard-mute"),
        "M",
        "Mute soundboard",
        Some(mute),
        ready,
    )
    .on_hover_text("Mutes the whole soundboard");
    if resp.clicked() {
        out.push(SbAction::Level(LevelChange {
            mute: Some(!mute),
            ..LevelChange::default()
        }));
    }
}

/// Draws the folded mixer: one line, left to right, beside the region's controls: each source's
/// name, a small meter and Mute, and the mix's short-term loudness.
pub fn show_line(
    ui: &mut Ui,
    view: &mut StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let now = ui.input(|i| i.time);
    let (d, mui) = parts(view);
    mui.tidy(now, actions);
    let mut out = Out {
        ui: mui,
        actions,
        now,
    };
    strip::meter_line(ui, pal, &d, &mut out);
    out.ui.let_go(out.actions);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soundboard_strip_takes_from_the_wide_pane_then_from_the_strips_down_to_compare() {
        for (w, n) in [
            (1224.0, 4),
            (1864.0, 4),
            (1100.0, 4),
            (900.0, 3),
            (700.0, 2),
            (620.0, 3),
        ] {
            let (strip_w, strips_w, pane_w) = layout_widths(w, n);
            let with = with_soundboard(w, n);
            let need = SOUNDBOARD_W + space::SM;
            if !with.soundboard {
                assert_eq!(
                    (with.strip_w, with.strips_w, with.pane_w),
                    (strip_w, strips_w, pane_w),
                    "{w}: no strip, nothing taken"
                );
                continue;
            }
            assert!(with.strip_w >= STRIP_MIN, "{w}: strips stay usable");
            assert!(
                with.pane_w >= pane_w.min(PANE_WIDE) - 0.5,
                "{w}: the pane never gives up more than its surplus ({} of {pane_w})",
                with.pane_w
            );
            if strip_w >= STRIP_COMPARE
                && pane_w - PANE_WIDE + (strip_w - STRIP_COMPARE) * n as f32 >= need
            {
                assert!(
                    with.strip_w >= STRIP_COMPARE,
                    "{w}: Compare stays written out"
                );
            }
            assert!(
                with.strips_w + need + space::MD + with.pane_w <= w + 0.5,
                "{w}: everything fits"
            );
        }
        let at_1280 = with_soundboard(1224.0, 4);
        assert!(at_1280.soundboard, "a 1280 window has it");
        assert!(at_1280.strip_w >= STRIP_COMPARE, "with Compare written out");
        assert!(
            at_1280.pane_w >= PANE_WIDE,
            "and Simple's two columns of tone"
        );
        let at_1920 = with_soundboard(1864.0, 4);
        assert_eq!(
            at_1920.strip_w,
            layout_widths(1864.0, 4).0,
            "1920: the strips keep it all"
        );
        assert!(
            !with_soundboard(500.0, 2).soundboard,
            "a narrow mixer does not"
        );
    }

    fn out<'a>(ui: &'a mut MixerUi, actions: &'a mut Vec<StudioAction>, now: f64) -> Out<'a> {
        Out { ui, actions, now }
    }

    #[test]
    fn a_drag_sends_a_few_values_a_second_and_the_last_on_release() {
        let mut ui = MixerUi::default();
        let mut actions = Vec::new();
        let t = Target::Fader("tx1".into());
        // One second of dragging at 60 frames a second.
        for i in 0..60 {
            let now = f64::from(i) / 60.0;
            out(&mut ui, &mut actions, now).send(&t, -f32::from(i as u8) / 10.0, Phase::Drag);
        }
        let during = actions.len();
        assert!(
            during as f64 <= 1.0 / DRAG_INTERVAL + 1.0,
            "{during} sends in one second"
        );
        out(&mut ui, &mut actions, 1.0).send(&t, -6.0, Phase::Release { changed: false });
        assert_eq!(actions.len(), during + 1, "the final value on release");
        assert!(matches!(
            actions.last(),
            Some(StudioAction::MixerControl { fader_db: Some(v), .. }) if *v == -6.0
        ));
        out(&mut ui, &mut actions, 1.1).send(&t, -6.0, Phase::Release { changed: false });
        assert_eq!(actions.len(), during + 1, "nothing more after the drag");
    }

    #[test]
    fn the_dragged_value_shows_until_release() {
        let mut ui = MixerUi::default();
        let mut actions = Vec::new();
        let t = Target::Param {
            channel: "tx1".into(),
            id: "voice-eq.air".into(),
        };
        let mut o = out(&mut ui, &mut actions, 0.0);
        o.send(&t, 1.0, Phase::Drag);
        o.now = 0.05;
        o.send(&t, 1.5, Phase::Drag);
        assert_eq!(o.shown(&t, 1.0), 1.5, "the local value, not the service's");
        o.send(&t, 1.5, Phase::Release { changed: false });
        assert_eq!(o.shown(&t, 1.5), 1.5);
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn readouts_change_at_four_hertz_and_holds_last() {
        let mut ui = MixerUi::default();
        let mut actions = Vec::new();
        let mut o = out(&mut ui, &mut actions, 0.0);
        assert_eq!(o.slow("a", -12.0), -12.0);
        o.now = 0.1;
        assert_eq!(o.slow("a", -10.0), -12.0, "held back");
        o.now = 0.3;
        assert_eq!(o.slow("a", -10.0), -10.0);
        assert_eq!(o.hold("h", -6.0), -6.0);
        o.now = 1.0;
        assert_eq!(o.hold("h", -20.0), -6.0, "the peak stays");
        o.now = 2.0;
        assert_eq!(o.hold("h", -20.0), -20.0, "then falls");
    }

    #[test]
    fn listen_and_a_deletion_run_out_without_a_timer() {
        let mut ui = MixerUi {
            listen: Some(Listening {
                channel: "tx1".into(),
                stage: MixerStage::DeEsser,
                since: 0.0,
            }),
            deleted: Some(Deleted {
                preset: VoicePresetSummary {
                    id: "mine".into(),
                    name: "Mine".into(),
                    style: String::new(),
                    builtin: false,
                    target: StudioLoudnessTarget::FollowExport,
                    params: Vec::new(),
                },
                at: 0.0,
            }),
            ..MixerUi::default()
        };
        let mut actions = Vec::new();
        ui.tidy(5.0, &mut actions);
        assert!(actions.is_empty() && ui.listen.is_some() && ui.deleted.is_some());
        ui.tidy(31.0, &mut actions);
        assert!(ui.listen.is_none() && ui.deleted.is_none());
        assert!(actions.contains(&StudioAction::MixerListen {
            channel: "tx1".into(),
            stage: None
        }));
    }

    #[test]
    fn names_and_values_read_well() {
        assert_eq!(format_value(MixerUnit::Q, 1.2), "1.20");
        assert_eq!(format_value(MixerUnit::Dbfs, -20.0), "\u{2212}20.0 dB");
        assert_eq!(format_value(MixerUnit::Hz, 3500.0), "3.50 kHz");
        assert_eq!(format_value(MixerUnit::Switch, 1.0), "On");
    }

    #[test]
    fn content_height_adapts_to_mode_width_and_budget() {
        let mut view = StudioView::default();
        let stage = |stage, id: &str, key: &str| MixerParam {
            id: id.into(),
            stage,
            key: key.into(),
            label: key.into(),
            unit: MixerUnit::Db,
            min: -24.0,
            max: 24.0,
            step: 0.5,
            default: 0.0,
            value: 0.0,
            scale: nv_ipc::MixerScale::Linear,
            stepped: false,
            writable: true,
            simple: false,
            max_step_per_call: None,
        };
        let mut params = Vec::new();
        for (s, prefix, count) in [
            (MixerStage::Trim, "trim", 1),
            (MixerStage::HighPass, "high-pass", 2),
            (MixerStage::PopGuard, "pop-guard", 3),
            (MixerStage::NoiseReduction, "noise-reduction", 1),
            (MixerStage::Gate, "gate", 6),
            (MixerStage::Compressor, "compressor", 7),
            (MixerStage::DeEsser, "de-esser", 5),
            (MixerStage::VoiceEq, "voice-eq", 10),
            (MixerStage::Body, "body", 2),
            (MixerStage::Shine, "shine", 2),
        ] {
            if s != MixerStage::Trim {
                params.push(stage(s, &format!("{prefix}.enabled"), "enabled"));
            }
            for i in 0..count {
                params.push(stage(s, &format!("{prefix}.p{i}"), &format!("p{i}")));
            }
        }
        view.mixer.channels = vec![
            MixerChannelState {
                one_voice: false,
                channel: "tx1".into(),
                label: "TX1".into(),
                software_processing_allowed: true,
                preset: None,
                preset_edited: false,
                slot: nv_ipc::MixerSlot::A,
                fader_db: 0.0,
                pan: 0.0,
                mute: false,
                solo: false,
                compare: false,
                listen_stage: None,
                latency_ms: 25.0,
                params,
            },
            MixerChannelState {
                one_voice: false,
                channel: "tx2".into(),
                label: "TX2".into(),
                software_processing_allowed: true,
                preset: None,
                preset_edited: false,
                slot: nv_ipc::MixerSlot::A,
                fader_db: 0.0,
                pan: 0.0,
                mute: false,
                solo: false,
                compare: false,
                listen_stage: None,
                latency_ms: 25.0,
                params: Vec::new(),
            },
            MixerChannelState {
                one_voice: false,
                channel: "podmic".into(),
                label: "PodMic USB".into(),
                software_processing_allowed: false,
                preset: None,
                preset_edited: false,
                slot: nv_ipc::MixerSlot::A,
                fader_db: 0.0,
                pan: 0.0,
                mute: false,
                solo: false,
                compare: false,
                listen_stage: None,
                latency_ms: 0.0,
                params: Vec::new(),
            },
        ];

        // Simple mode stays compact.
        view.advanced = false;
        let simple_h = content_height(&view, 1920.0, 600.0);
        assert!((simple_h - 232.0).abs() <= 8.0, "Simple={simple_h}");

        // Advanced mode asks for two rows only when the budget is generous; with a tight one it
        // asks for one row that pages, and leaves the room to the tracks.
        view.advanced = true;
        let h_2560 = content_height(&view, 2528.0, 840.0);
        let h_2000 = content_height(&view, 1968.0, 588.0);
        let h_2000_tall = content_height(&view, 1968.0, 1100.0);
        assert!(h_2560 > 300.0 && h_2560 <= 840.0, "h_2560={h_2560}");
        assert!(h_2000 > 300.0 && h_2000 <= 588.0, "h_2000={h_2000}");
        assert!(h_2000_tall > h_2000, "{h_2000_tall} wraps to two rows");

        // When height budget cannot fit wrapped rows, drops to 1 row that pages in whole cards.
        let h_2000_tight = content_height(&view, 1968.0, 420.0);
        let h_1280 = content_height(&view, 1248.0, 408.0);
        assert!(h_2000_tight <= h_2000 && (360.0..=400.0).contains(&h_2000_tight));
        assert!((360.0..=400.0).contains(&h_1280), "h_1280={h_1280}");
    }
}
