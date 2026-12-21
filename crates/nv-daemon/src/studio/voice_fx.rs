//! Voice effects in the service (D17.56, research 08 chapter 5, VX3).
//!
//! * **Where it lives.** Each mixer strip has one voice effect, kept in the mixer
//!   ([`MixerModel::voice_fx`](super::MixerModel), by strip id) so every change is one step of the
//!   mixer's undo history. It is not part of the strip's A/B slots or of any voice preset
//!   (D17.40): a preset never switches it on.
//! * **PodMic USB.** Allowed (a narrow exception to D17.6): only this stage, off by default.
//! * **Restart.** The chosen effect, amount and custom values are remembered in `config.toml`
//!   (`[voice-fx."<strip>"]`): the mixer itself is not saved across restarts, and the service's
//!   own settings file already holds the "Norse Voice Mix" switch. Whether it was on is never
//!   saved: after a restart every effect is off.
//! * **The engine.** What the engine was told is kept per engine channel, so a device that
//!   opens (again) gets it at once, and a strip that stops shaping sound (a receiver switched
//!   between Merged and Split) has its engine channel switched off.
//! * **Faults.** The engine switches a failing effect off at once and, unless the person chose
//!   "Play my normal voice", silences the channel. The service then counts the fault against
//!   the RustGuard feature `audio.voice-fx` (three in ten minutes switch effects off until
//!   "Try again"), shows the effect as off (one undoable step), and keeps the channel muted
//!   until the person switches the effect off or chooses again.
//! * **Takes.** While a recording runs, the service notes when each effect is on; when the
//!   take stops it writes `[[voice_fx]]` tables into `take.toml`, with how much later the
//!   processed tracks and the mix are than the raw tracks.
//! * **Hidden (D17.58).** Without `[experimental] voice_fx = true` in `config.toml` when the
//!   service starts, `voice-fx-*` requests are refused in `handle_for_client`, and nothing here
//!   reaches the engine, the settings file or the clients.
//! * **Saved effects** are `voice-effects/<id>.toml` next to `config.toml`.

use super::{
    ChannelStrip, EngineCommand, MixerModel, StudioState, engine_device_and_channel, err,
    to_record_caller,
};
use crate::service::{Service, lock};
use nv_dsp::{FX_PARAMS, VoiceEffect, VoiceEffectPreset, VoiceFx, VoiceFxParams, VoiceFxSettings};
use nv_ipc::{
    Event, Response, StudioCaller, VoiceFxChannel, VoiceFxEffectInfo, VoiceFxFault, VoiceFxOnFault,
    VoiceFxParamInfo, VoiceFxStatus,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Folder of saved voice effects, next to `config.toml`.
pub(crate) const VOICE_EFFECTS_DIR: &str = "voice-effects";

/// One strip's voice effect as the service holds it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StripVoiceFx {
    /// The chosen effect (`None`: nothing chosen yet). Never [`VoiceEffect::Off`].
    pub(crate) effect: Option<VoiceEffect>,
    /// The saved effect a [`VoiceEffect::Custom`] came from, and its name.
    pub(crate) custom: Option<(String, String)>,
    /// The Simple view's slider, 0 to 100.
    pub(crate) amount: f32,
    /// The values of a [`VoiceEffect::Custom`].
    pub(crate) params: VoiceFxParams,
    pub(crate) on: bool,
    /// Who switched it on last (for `take.toml`).
    pub(crate) by: StudioCaller,
}

impl Default for StripVoiceFx {
    fn default() -> Self {
        Self {
            effect: None,
            custom: None,
            amount: 50.0,
            params: VoiceFxParams::default(),
            on: false,
            by: StudioCaller::User,
        }
    }
}

impl StripVoiceFx {
    /// It sounds: on, with an effect chosen.
    pub(crate) fn sounds(&self) -> bool {
        self.on && self.effect.is_some()
    }

    /// What the engine runs.
    pub(crate) fn settings(&self) -> VoiceFxSettings {
        match self.effect {
            Some(_) if !self.on => VoiceFxSettings::off(),
            None => VoiceFxSettings::off(),
            Some(VoiceEffect::Custom) => VoiceFxSettings::custom(self.params),
            Some(e) => VoiceFxSettings::effect_at(e, self.amount),
        }
    }

    /// Every value the chosen effect uses.
    pub(crate) fn values(&self) -> VoiceFxParams {
        match self.effect {
            Some(VoiceEffect::Custom) => self.params,
            Some(e) => e.params_at(self.amount),
            None => VoiceFxParams::default(),
        }
    }

    fn name(&self) -> Option<String> {
        match (&self.effect, &self.custom) {
            (Some(VoiceEffect::Custom), Some((_, name))) => Some(name.clone()),
            (Some(e), _) => Some(e.name().to_owned()),
            (None, _) => None,
        }
    }

    /// The same choice (what is remembered), whoever made it and whether it is on.
    fn same_choice(&self, other: &StripVoiceFx) -> bool {
        self.effect == other.effect
            && self.custom == other.custom
            && self.amount == other.amount
            && (self.effect != Some(VoiceEffect::Custom) || self.params == other.params)
    }

    fn to_choice(&self) -> Option<crate::config::VoiceFxChoice> {
        let effect = self.effect?;
        Some(crate::config::VoiceFxChoice {
            effect: effect.id().to_owned(),
            amount: self.amount,
            custom: self.custom.as_ref().map(|(id, _)| id.clone()),
            params: if effect == VoiceEffect::Custom {
                params_map(&self.params, true)
            } else {
                BTreeMap::new()
            },
        })
    }

    fn from_choice(c: &crate::config::VoiceFxChoice) -> Option<StripVoiceFx> {
        let effect = VoiceEffect::from_id(&c.effect).filter(|e| *e != VoiceEffect::Off)?;
        let mut params = VoiceFxParams::default();
        for (k, v) in &c.params {
            let _ = params.set(k, *v);
        }
        Some(StripVoiceFx {
            effect: Some(effect),
            custom: c
                .custom
                .clone()
                .filter(|_| effect == VoiceEffect::Custom)
                .map(|id| (id.clone(), id)),
            amount: clamp_amount(c.amount),
            params,
            on: false,
            by: StudioCaller::User,
        })
    }
}

pub(super) fn clamp_amount(a: f32) -> f32 {
    if a.is_finite() {
        a.clamp(0.0, 100.0)
    } else {
        50.0
    }
}

/// Values by parameter id (`"voice-fx.pitch"`), or by key when `by_key`.
pub(super) fn params_map(p: &VoiceFxParams, by_key: bool) -> BTreeMap<String, f32> {
    FX_PARAMS
        .iter()
        .map(|i| {
            let name = if by_key { i.key } else { i.id };
            (name.to_owned(), p.get(i.id).unwrap_or(i.default))
        })
        .collect()
}

/// A voice effect on during the open recording.
#[derive(Clone, Debug)]
pub(crate) struct OpenVoiceFxSpan {
    dir: PathBuf,
    item: nv_record::VoiceFxUse,
    what: StripVoiceFx,
}

/// The engine's last word on one channel's voice effect.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct EngineFx {
    latency_frames: u32,
    monitor_latency_frames: u32,
    rate: u32,
}

/// Settings, faults and what the engine was told. Behind a leaf lock in [`super::Studio`].
#[derive(Debug, Default)]
pub(crate) struct VoiceFxRuntime {
    loaded: bool,
    /// The choices read from `config.toml` at start (and kept up to date).
    remembered: BTreeMap<String, StripVoiceFx>,
    on_fault: VoiceFxOnFault,
    assistant_live: bool,
    /// Faults by strip id, until the person switches off or chooses again.
    faults: BTreeMap<String, VoiceFxFault>,
    /// The engine's reports, by (engine device, channel).
    engine: BTreeMap<(String, u16), EngineFx>,
    /// The last `set-voice-fx` per (engine device, channel).
    sent: BTreeMap<(String, u16), EngineCommand>,
    /// The strips as last published, by strip id.
    published: BTreeMap<String, StripVoiceFx>,
}

/// What [`Service::voice_fx_publish`] has to do after the runtime lock is let go.
#[derive(Default)]
struct Publish {
    commands: Vec<(String, EngineCommand)>,
    save: Vec<(String, Option<crate::config::VoiceFxChoice>)>,
}

impl VoiceFxRuntime {
    /// A receiver that went between Merged and Split has other strips on the same engine
    /// channels: a fault (and its mute) goes with it to them, until the person lifts it there.
    fn move_faults(&mut self, strips: &[(String, Option<StripVoiceFx>)]) {
        let hidden: Vec<String> = self
            .faults
            .keys()
            .filter(|id| !strips.iter().any(|(s, _)| s == *id))
            .cloned()
            .collect();
        for id in hidden {
            let (device, _) = engine_device_and_channel(&id);
            let mut now = strips
                .iter()
                .filter(|(s, _)| engine_device_and_channel(s).0 == device)
                .peekable();
            if now.peek().is_none() {
                continue; // the device is gone: it is still silent when it comes back
            }
            if let Some(fault) = self.faults.remove(&id) {
                for (s, _) in now {
                    self.faults
                        .entry(s.clone())
                        .or_insert_with(|| fault.clone());
                }
            }
        }
    }
}

impl StudioState {
    /// Notes the voice effects that are on as the recording starts at `pos`.
    pub(super) fn open_voice_fx_spans(&mut self, pos: u64) {
        self.fx_spans.clear();
        self.update_voice_fx_spans(Some(pos));
    }

    /// Ends or starts the notes of voice effects that changed while recording.
    fn update_voice_fx_spans(&mut self, at: Option<u64>) {
        let Some(rec) = self.engine_rec.as_ref() else {
            return;
        };
        let pos = at.unwrap_or_else(|| self.active_position());
        let dir = rec.dir.clone();
        let latency = VoiceFx::latency_for(rec.rate) as u64;
        let sources = rec.sources.clone();
        let strips: Vec<(String, StripVoiceFx)> = self
            .mixer
            .shown()
            .filter(|c| {
                let (dev, _) = engine_device_and_channel(&c.channel);
                sources.iter().any(|s| s == dev || *s == c.channel)
            })
            .map(|c| {
                let fx = self.mixer.voice_fx.get(&c.channel).cloned();
                (c.channel.clone(), fx.unwrap_or_default())
            })
            .collect();
        for (channel, fx) in strips {
            let open = self
                .fx_spans
                .iter_mut()
                .find(|s| s.item.channel == channel && s.item.end_frame.is_none());
            let same = open
                .as_ref()
                .is_some_and(|s| fx.sounds() && s.what.same_choice(&fx));
            if same {
                continue;
            }
            if let Some(s) = open {
                s.item.end_frame = Some(pos.max(s.item.frame));
            }
            if fx.sounds() {
                let effect = fx.effect.map_or("custom", VoiceEffect::id).to_owned();
                self.fx_spans.push(OpenVoiceFxSpan {
                    dir: dir.clone(),
                    item: nv_record::VoiceFxUse {
                        channel: channel.clone(),
                        effect,
                        custom: fx.custom.as_ref().map(|(id, _)| id.clone()),
                        name: fx.name().unwrap_or_default(),
                        amount: fx.amount.round().clamp(0.0, 100.0) as u8,
                        frame: pos,
                        end_frame: None,
                        latency_frames: latency,
                        by: to_record_caller(fx.by),
                    },
                    what: fx,
                });
            }
        }
    }

    /// Writes the voice effects used in the take that just stopped to its `take.toml`.
    pub(super) fn write_voice_fx_uses(&mut self, dir: &Path, total_frames: u64) {
        let open = std::mem::take(&mut self.fx_spans);
        let uses: Vec<nv_record::VoiceFxUse> = open
            .into_iter()
            .filter(|s| s.dir == dir)
            .map(|s| {
                let mut u = s.item;
                let end = u.end_frame.unwrap_or(total_frames);
                u.end_frame = Some(end.min(total_frames.max(u.frame)).max(u.frame));
                u
            })
            // Changed before the first frame (in the count-in, or while paused): never recorded.
            .filter(|u| u.end_frame > Some(u.frame))
            .collect();
        if let Err(e) = nv_record::add_voice_fx_uses(dir, &uses) {
            self.notes.push(format!(
                "The list of voice effects used in this take could not be saved ({e}). The \
                 recording is safe."
            ));
        }
    }
}

impl MixerModel {
    /// The voice effect of `channel`, taking the remembered one the first time.
    fn voice_fx_entry(
        &mut self,
        channel: &str,
        remembered: &BTreeMap<String, StripVoiceFx>,
    ) -> &mut StripVoiceFx {
        self.voice_fx
            .entry(channel.to_owned())
            .or_insert_with(|| remembered.get(channel).cloned().unwrap_or_default())
    }
}

/// What a mixer undo or redo may do to voice effects: the same limits as `voice-fx-set`.
pub(super) struct RestoreLimits {
    /// Why the assistant may not switch on or change an effect now.
    refused: Option<String>,
    /// The `audio.voice-fx` fuse is open: nothing is switched on.
    fuse_open: bool,
}

impl RestoreLimits {
    /// Checks `next` against `now`. With the fuse open, effects that would come on stay off.
    pub(super) fn apply(
        &self,
        now: &BTreeMap<String, StripVoiceFx>,
        next: &mut BTreeMap<String, StripVoiceFx>,
    ) -> Result<(), String> {
        for (channel, fx) in next.iter_mut().filter(|(_, fx)| fx.sounds()) {
            let was = now.get(channel).filter(|w| w.sounds());
            if let Some(why) = &self.refused
                && was.is_none_or(|w| w.settings() != fx.settings())
            {
                return Err(why.clone());
            }
            if self.fuse_open && was.is_none() {
                fx.on = false;
            }
        }
        Ok(())
    }
}

fn is_only_off(effect: Option<&str>, amount: Option<f32>, params: bool, on: Option<bool>) -> bool {
    amount.is_none()
        && !params
        && matches!(
            (effect, on),
            (None, Some(false)) | (Some("off"), None | Some(false))
        )
}

fn fault_message(muted: bool) -> String {
    if muted {
        "Voice effect stopped. Your channel is muted. Switch the voice effect off or choose it \
         again to hear your voice."
            .to_owned()
    } else {
        "Voice effect stopped. Your normal voice plays now.".to_owned()
    }
}

impl Service {
    /// The runtime, read from `config.toml` the first time.
    fn fx(&self) -> std::sync::MutexGuard<'_, VoiceFxRuntime> {
        let mut rt = lock(&self.studio().voice_fx);
        if !rt.loaded {
            rt.loaded = true;
            // `config.toml` holds only the id of a saved effect.
            let names: BTreeMap<String, String> = self
                .saved_voice_effects()
                .into_iter()
                .map(|p| (p.id, p.name))
                .collect();
            if let Some(path) = self.config_path() {
                match crate::config::load(path) {
                    Ok(c) => {
                        rt.on_fault = c.voice_fx_on_fault;
                        rt.assistant_live = c.voice_fx_assistant_live;
                        rt.remembered = c
                            .voice_fx
                            .iter()
                            .filter_map(|(k, v)| {
                                let mut f = StripVoiceFx::from_choice(v)?;
                                if let Some((id, name)) = f.custom.as_mut()
                                    && let Some(n) = names.get(id)
                                {
                                    name.clone_from(n);
                                }
                                Some((k.clone(), f))
                            })
                            .collect();
                    }
                    Err(e) => eprintln!("norse-voiced: voice effects: {e}"),
                }
            }
        }
        rt
    }

    /// Where saved voice effects live (`None` without a settings file).
    fn voice_effects_dir(&self) -> Option<PathBuf> {
        Some(self.config_path()?.parent()?.join(VOICE_EFFECTS_DIR))
    }

    /// The saved voice effects, by name. A file that cannot be read is left out (and logged).
    pub(super) fn saved_voice_effects(&self) -> Vec<VoiceEffectPreset> {
        let Some(dir) = self.voice_effects_dir() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out: Vec<VoiceEffectPreset> = entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("toml") {
                    return None;
                }
                let stem = path.file_stem()?.to_str()?.to_owned();
                let text = std::fs::read_to_string(&path).ok()?;
                match VoiceEffectPreset::from_toml(&text) {
                    Ok(l) if l.effect.id == stem => Some(l.effect),
                    Ok(_) => {
                        eprintln!(
                            "norse-voiced: {} is left out: its id is not its file name",
                            path.display()
                        );
                        None
                    }
                    Err(e) => {
                        eprintln!("norse-voiced: {} is left out: {e}", path.display());
                        None
                    }
                }
            })
            .collect();
        out.sort_by_key(|p| p.name.to_lowercase());
        out
    }

    fn voice_fx_effects(&self) -> Vec<VoiceFxEffectInfo> {
        let ready = VoiceEffect::READY.into_iter().map(|e| VoiceFxEffectInfo {
            id: e.id().to_owned(),
            name: e.name().to_owned(),
            description: e.description().to_owned(),
            builtin: true,
            amount_label: e.macro_label().map(str::to_owned),
            uses_pitch: e.params().uses_pitch(),
            params: params_map(&e.params(), false),
        });
        let saved = self
            .saved_voice_effects()
            .into_iter()
            .map(|p| VoiceFxEffectInfo {
                uses_pitch: p.params.uses_pitch(),
                params: params_map(&p.params, false),
                id: p.id,
                name: p.name,
                description: "Your own voice effect.".to_owned(),
                builtin: false,
                amount_label: None,
            });
        ready.chain(saved).collect()
    }

    /// The state of every strip that shapes sound now (or only `only`).
    pub(crate) fn voice_fx_status_now(&self, only: Option<&str>) -> VoiceFxStatus {
        let devices = self.studio_devices();
        let strips: Vec<(ChannelStrip, Option<StripVoiceFx>)> = {
            let mut st = lock(&self.studio().state);
            let selected = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &selected);
            st.mixer
                .shown()
                .filter(|c| only.is_none_or(|o| o == c.channel))
                .map(|c| (c.clone(), st.mixer.voice_fx.get(&c.channel).cloned()))
                .collect()
        };
        let available = self.sentinel().check_voice_fx();
        let rt = self.fx();
        let channels = strips
            .into_iter()
            .map(|(strip, fx)| {
                let fx = fx
                    .or_else(|| rt.remembered.get(&strip.channel).cloned())
                    .unwrap_or_default();
                let (dev, idx) = engine_device_and_channel(&strip.channel);
                let engine = rt.engine.get(&(dev.to_owned(), idx)).copied();
                let ms = |frames: u32, rate: u32| frames as f32 * 1000.0 / rate.max(1) as f32;
                let expected = if fx.sounds() {
                    nv_dsp::VOICE_FX_LATENCY_MS
                } else {
                    0.0
                };
                let (latency_ms, monitor_latency_ms, running) = match engine {
                    Some(e) => (
                        ms(e.latency_frames, e.rate),
                        ms(e.monitor_latency_frames, e.rate),
                        e.latency_frames > 0 || e.monitor_latency_frames > 0,
                    ),
                    None => (expected, expected, false),
                };
                VoiceFxChannel {
                    label: strip.label.clone(),
                    on: fx.sounds(),
                    effect: fx.effect.map(|e| e.id().to_owned()),
                    custom: fx.custom.as_ref().map(|(id, _)| id.clone()),
                    name: fx.name(),
                    amount: fx.amount,
                    amount_label: fx
                        .effect
                        .and_then(VoiceEffect::macro_label)
                        .map(str::to_owned),
                    params: params_map(&fx.values(), false),
                    running,
                    latency_ms,
                    monitor_latency_ms,
                    fault: rt.faults.get(&strip.channel).cloned(),
                    podmic: !strip.software_processing_allowed,
                    channel: strip.channel,
                }
            })
            .collect();
        VoiceFxStatus {
            channels,
            on_fault: rt.on_fault,
            allow_assistant_live: rt.assistant_live,
            available: available.is_ok(),
            reason: available.err(),
        }
    }

    /// Answers `voice-fx-status`.
    pub(crate) fn voice_fx_status(&self, channel: Option<&str>) -> Response {
        let status = self.voice_fx_status_now(channel);
        if let Some(c) = channel
            && status.channels.is_empty()
        {
            return err(format!(
                "No mixer channel called {c:?}. Connect a device, or use a channel from \
                 voice-fx-status."
            ));
        }
        Response::VoiceFx {
            status,
            step_id: None,
        }
    }

    /// Answers `voice-fx-list`.
    pub(crate) fn voice_fx_list(&self) -> Response {
        Response::VoiceFxEffects {
            effects: self.voice_fx_effects(),
            params: FX_PARAMS
                .iter()
                .map(|i| VoiceFxParamInfo {
                    id: i.id.to_owned(),
                    key: i.key.to_owned(),
                    label: i.label.to_owned(),
                    group: i.group.to_owned(),
                    unit: i.unit.symbol().to_owned(),
                    min: i.min,
                    max: i.max,
                    step: i.step,
                    default: i.default,
                })
                .collect(),
        }
    }

    /// Why the assistant may not switch on or change a voice effect now, if it may not.
    fn voice_fx_agent_refusal(&self) -> Option<String> {
        if self.recording_in_progress() {
            return Some(
                "Refused: the assistant cannot switch on or change a voice effect while a \
                 recording runs (D17.29). Switching it off is always allowed."
                    .to_owned(),
            );
        }
        if self.voice_mix_on() && !self.fx().assistant_live {
            return Some(
                "Refused: \"Norse Voice Mix\" is on, so other programs hear this live. The \
                 person has not allowed the assistant to change voice effects live (Settings). \
                 Switching an effect off is always allowed."
                    .to_owned(),
            );
        }
        None
    }

    /// Why the assistant may not switch "Norse Voice Mix" on now: an effect it chose would go
    /// live without the person's leave, which `voice-fx-set` refuses while the mix is on.
    pub(crate) fn voice_fx_mix_refusal(&self) -> Option<String> {
        if self.voice_mix_on() || self.fx().assistant_live {
            return None;
        }
        let st = lock(&self.studio().state);
        let mut strips = st.mixer.shown();
        strips
            .any(|c| {
                let fx = st.mixer.voice_fx.get(&c.channel);
                fx.is_some_and(|f| f.sounds() && f.by == StudioCaller::Agent)
            })
            .then(|| {
                "Refused: the assistant switched a voice effect on, and with \"Norse Voice Mix\" \
                 on other programs would hear it live. The person has not allowed the assistant \
                 to change voice effects live (Settings). Switch the effect off first, or ask \
                 the person to switch \"Norse Voice Mix\" on."
                    .to_owned()
            })
    }

    /// The limits of a mixer undo or redo by `by`. Call it with no lock held.
    pub(super) fn voice_fx_restore_limits(&self, by: StudioCaller) -> RestoreLimits {
        RestoreLimits {
            refused: (by == StudioCaller::Agent)
                .then(|| self.voice_fx_agent_refusal())
                .flatten(),
            fuse_open: self.sentinel().check_voice_fx().is_err(),
        }
    }

    /// Answers `voice-fx-set` (see [`nv_ipc::Request::VoiceFxSet`]).
    pub(crate) fn voice_fx_set(
        &self,
        channel: Option<&str>,
        effect: Option<&str>,
        amount: Option<f32>,
        params: &BTreeMap<String, f32>,
        on: Option<bool>,
        by: StudioCaller,
    ) -> Response {
        if effect == Some("off") && on == Some(true) {
            return err("Choose an effect to switch on, not \"off\".");
        }
        if let Some(a) = amount
            && !a.is_finite()
        {
            return err("The amount must be a number from 0 to 100.");
        }
        if let Some((k, _)) = params.iter().find(|(_, v)| !v.is_finite()) {
            return err(format!("{k} must be a finite number."));
        }
        let only_off = is_only_off(effect, amount, !params.is_empty(), on);
        if on == Some(true)
            && let Err(why) = self.sentinel().check_voice_fx()
        {
            return err(format!(
                "Voice effects are switched off: {why} Use \"Try again\" (voice-fx-retry) once \
                 the cause is fixed. Switching an effect off is always allowed."
            ));
        }
        if by == StudioCaller::Agent
            && !only_off
            && let Some(why) = self.voice_fx_agent_refusal()
        {
            return err(why);
        }
        // A saved effect is read before any lock is taken.
        let saved = match effect {
            Some(id) if id != "off" && id != "custom" && VoiceEffect::from_id(id).is_none() => {
                match self.saved_voice_effects().into_iter().find(|p| p.id == id) {
                    Some(p) => Some(p),
                    None => {
                        let ready: Vec<&str> = VoiceEffect::READY.iter().map(|e| e.id()).collect();
                        return err(format!(
                            "No voice effect called {id:?}. Use one of {}, \"custom\", \"off\", \
                             or a saved effect from voice-fx-list.",
                            ready.join(", ")
                        ));
                    }
                }
            }
            _ => None,
        };
        let devices = self.studio_devices();
        let remembered = self.fx().remembered.clone();
        let result: Result<(Vec<String>, Option<u64>), String> = {
            let mut st = lock(&self.studio().state);
            let selected = st.selected_sources.clone();
            st.mixer.sync_devices(&devices, &selected);
            let targets: Vec<String> = match channel {
                Some(c) => match st.mixer.ensure_channel(c, &devices) {
                    Ok(strip) => vec![strip.channel.clone()],
                    Err(e) => return err(e),
                },
                None => st.mixer.shown().map(|c| c.channel.clone()).collect(),
            };
            if targets.is_empty() {
                return err("There is no microphone channel to put a voice effect on.");
            }
            for t in &targets {
                st.mixer.voice_fx_entry(t, &remembered);
            }
            let before = st.mixer.snapshot();
            let mut problem = None;
            for t in &targets {
                let fx = st.mixer.voice_fx_entry(t, &remembered);
                let was = fx.clone();
                match effect {
                    Some("off") => fx.on = false,
                    Some("custom") => {
                        fx.params = fx.values();
                        fx.effect = Some(VoiceEffect::Custom);
                    }
                    Some(id) => {
                        if let Some(p) = &saved {
                            fx.effect = Some(VoiceEffect::Custom);
                            fx.custom = Some((p.id.clone(), p.name.clone()));
                            fx.params = p.params;
                        } else if let Some(e) = VoiceEffect::from_id(id) {
                            fx.effect = Some(e);
                            fx.custom = None;
                        }
                    }
                    None => {}
                }
                if let Some(a) = amount {
                    fx.amount = clamp_amount(a);
                }
                if !params.is_empty() {
                    let mut values = fx.values();
                    for (k, v) in params {
                        if let Err(e) = values.set(k, *v) {
                            problem = Some(format!("{k}: {e}"));
                        }
                    }
                    fx.effect = Some(VoiceEffect::Custom);
                    fx.params = values;
                }
                if let Some(o) = on {
                    fx.on = o;
                }
                if fx.on && fx.effect.is_none() {
                    if on == Some(true) {
                        problem = Some(
                            "Choose a voice effect first (for example \"deeper\" or \"robot\")."
                                .to_owned(),
                        );
                    }
                    fx.on = false;
                }
                if fx.sounds() && (!was.sounds() || fx.settings() != was.settings()) {
                    fx.by = by;
                }
            }
            if let Some(p) = problem {
                st.mixer.restore(before);
                Err(p)
            } else {
                let label = if only_off {
                    "Voice effect off"
                } else {
                    "Voice effect"
                };
                let step_id = st.mixer.record_step(by, label.to_owned(), before);
                if step_id.is_some() {
                    st.update_voice_fx_spans(None);
                }
                Ok((targets, step_id))
            }
        };
        let (targets, step_id) = match result {
            Ok(r) => r,
            Err(e) => return err(e),
        };
        {
            let mut rt = self.fx();
            for t in &targets {
                // A channel silenced by a fault stays silent until the person chooses an effect or
                // uses the switch. A new amount or value alone must not bring the voice back.
                let chose = by == StudioCaller::User && (effect.is_some() || on.is_some());
                if chose || rt.faults.get(t).is_some_and(|f| !f.muted) {
                    rt.faults.remove(t);
                }
            }
        }
        self.voice_fx_publish(Some(by), step_id, true);
        Response::VoiceFx {
            status: self.voice_fx_status_now(channel),
            step_id,
        }
    }

    /// Brings the engine, `config.toml` and (with `broadcast`) the clients up to the mixer's
    /// voice effects.
    pub(super) fn voice_fx_publish(
        &self,
        by: Option<StudioCaller>,
        step_id: Option<u64>,
        broadcast: bool,
    ) {
        self.voice_fx_publish_with(by, step_id, broadcast, false);
    }

    fn voice_fx_publish_with(
        &self,
        by: Option<StudioCaller>,
        step_id: Option<u64>,
        broadcast: bool,
        clear_changed: bool,
    ) {
        // Switched off (D17.58): the engine is never told about an effect, not even one
        // remembered in `config.toml`, and the clients hear nothing.
        if !self.experimental().voice_fx {
            return;
        }
        let order = lock(&self.studio().voice_fx_order);
        let strips: Vec<(String, Option<StripVoiceFx>)> = {
            let st = lock(&self.studio().state);
            st.mixer
                .shown()
                .map(|c| {
                    (
                        c.channel.clone(),
                        st.mixer.voice_fx.get(&c.channel).cloned(),
                    )
                })
                .collect()
        };
        let todo = {
            let mut rt = self.fx();
            let mut todo = Publish::default();
            let mut desired: BTreeMap<(String, u16), EngineCommand> = BTreeMap::new();
            let on_fault = rt.on_fault;
            rt.move_faults(&strips);
            for (channel, fx) in &strips {
                let fx = match fx {
                    Some(f) => f.clone(),
                    None => rt.remembered.get(channel).cloned().unwrap_or_default(),
                };
                if clear_changed
                    && by != Some(StudioCaller::Agent)
                    && rt.published.get(channel).is_some_and(|p| *p != fx)
                {
                    rt.faults.remove(channel);
                }
                let mute = rt.faults.get(channel).is_some_and(|f| f.muted);
                let (dev, idx) = engine_device_and_channel(channel);
                desired.insert(
                    (dev.to_owned(), idx),
                    EngineCommand::SetVoiceFx {
                        device: dev.to_owned(),
                        channel: idx,
                        settings: fx.settings(),
                        on_fault,
                        mute,
                    },
                );
                let remembered = rt.remembered.get(channel);
                let changed = match (remembered, fx.effect) {
                    (Some(r), Some(_)) => !r.same_choice(&fx),
                    (None, Some(_)) => true,
                    (Some(_), None) => true,
                    (None, None) => false,
                };
                if changed {
                    todo.save.push((channel.clone(), fx.to_choice()));
                    if fx.effect.is_some() {
                        let mut keep = fx.clone();
                        keep.on = false;
                        rt.remembered.insert(channel.clone(), keep);
                    } else {
                        rt.remembered.remove(channel);
                    }
                }
                rt.published.insert(channel.clone(), fx);
            }
            // An engine channel no strip shapes any more is switched off.
            for (key, cmd) in &rt.sent {
                if !desired.contains_key(key)
                    && let EngineCommand::SetVoiceFx {
                        device,
                        channel,
                        settings,
                        mute,
                        ..
                    } = cmd
                    && (settings.is_on() || *mute)
                {
                    desired.insert(
                        key.clone(),
                        EngineCommand::SetVoiceFx {
                            device: device.clone(),
                            channel: *channel,
                            settings: VoiceFxSettings::off(),
                            on_fault,
                            mute: false,
                        },
                    );
                }
            }
            for (key, cmd) in desired {
                if rt.sent.get(&key) != Some(&cmd) {
                    todo.commands.push((key.0.clone(), cmd.clone()));
                    rt.sent.insert(key, cmd);
                }
            }
            todo
        };
        if !todo.save.is_empty()
            && let Some(path) = self.config_path()
            && let Err(e) = crate::config::update(path, |text| {
                crate::config::edit_voice_fx_choices(text, &todo.save)
            })
        {
            self.guard().warn(
                "audio.voice-fx-save",
                format!("The chosen voice effect could not be saved: {e}"),
            );
        }
        for (device, cmd) in &todo.commands {
            self.send_engine_command_if_open(device, cmd);
        }
        drop(order);
        if broadcast {
            self.broadcast(&Event::VoiceFxChanged {
                status: self.voice_fx_status_now(None),
                by,
                step_id,
            });
            // Voice effect pads in the soundboard show whether their effect is on.
            self.soundboard_fx_changed();
        }
    }

    /// Tells the engine again what `device` should run.
    pub(super) fn voice_fx_resend(&self, device: &str) {
        let _order = lock(&self.studio().voice_fx_order);
        for cmd in self.voice_fx_engine_commands(device, false) {
            self.send_engine_command_if_open(device, &cmd);
        }
    }

    /// After a mixer undo or redo: a voice effect that changed back clears its fault.
    pub(super) fn voice_fx_after_restore(&self, by: Option<StudioCaller>, step_id: Option<u64>) {
        {
            let mut st = lock(&self.studio().state);
            st.update_voice_fx_spans(None);
        }
        self.voice_fx_publish_with(by, step_id, true, true);
    }

    /// The `set-voice-fx` commands the engine needs for `device`; `opened` when the engine
    /// opens it (again), so its effects start off there. Reads only the leaf lock, so it may be
    /// called with the audio state locked.
    pub(crate) fn voice_fx_engine_commands(
        &self,
        device: &str,
        opened: bool,
    ) -> Vec<EngineCommand> {
        let mut rt = lock(&self.studio().voice_fx);
        if opened {
            rt.engine.retain(|(d, _), _| d != device);
        }
        rt.sent
            .iter()
            .filter(|((d, _), _)| d == device)
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// The engine switched a failing voice effect off (and muted the channel, if `muted`).
    pub(crate) fn on_engine_voice_fx_fault(
        &self,
        device: &str,
        channel: u16,
        reason: &str,
        muted: bool,
    ) {
        let strip = {
            let st = lock(&self.studio().state);
            let mut shown = st.mixer.shown();
            shown
                .find(|c| engine_device_and_channel(&c.channel) == (device, channel))
                // One strip shapes every channel of a stereo microphone.
                .or_else(|| st.mixer.shown().find(|c| c.channel == device))
                .map(|c| {
                    let on = st.mixer.voice_fx.get(&c.channel).is_some_and(|f| f.on);
                    (c.channel.clone(), c.label.clone(), on)
                })
        };
        let Some((strip, label, on)) = strip else {
            self.guard().warn(
                "audio.voice-fx",
                format!(
                    "A voice effect failed on {device} (channel {}): {reason}",
                    channel + 1
                ),
            );
            return;
        };
        if !on && self.fx().faults.get(&strip).is_some_and(|f| f.muted) {
            return; // the other channel of the same strip failed too: told and counted already
        }
        let fault = VoiceFxFault {
            reason: reason.to_owned(),
            muted,
            message: fault_message(muted),
        };
        self.fx().faults.insert(strip.clone(), fault.clone());
        let still = self
            .sentinel()
            .voice_fx_failed(&format!("The voice effect on {label} failed: {reason}"));
        self.guard().warn(
            "audio.voice-fx",
            format!(
                "The voice effect on {label} was switched off because it failed in the audio \
                 engine ({reason}). {}{}",
                fault.message,
                if still {
                    ""
                } else {
                    " Voice effects stay off after repeated failures until \"Try again\"."
                }
            ),
        );
        let step_id = {
            let mut st = lock(&self.studio().state);
            let remembered = self.fx().remembered.clone();
            st.mixer.voice_fx_entry(&strip, &remembered);
            let before = st.mixer.snapshot();
            if let Some(fx) = st.mixer.voice_fx.get_mut(&strip) {
                fx.on = false;
            }
            let step = st.mixer.record_step(
                StudioCaller::User,
                "Voice effect turned off: it failed".to_owned(),
                before,
            );
            st.update_voice_fx_spans(None);
            step
        };
        self.voice_fx_publish(None, step_id, true);
        self.broadcast(&Event::VoiceFxFault {
            channel: strip,
            fault,
        });
    }

    /// The engine says what a channel's voice effect adds now.
    pub(crate) fn on_engine_voice_fx_state(
        &self,
        device: &str,
        channel: u16,
        latency_frames: u32,
        monitor_latency_frames: u32,
        rate: u32,
    ) {
        let e = EngineFx {
            latency_frames,
            monitor_latency_frames,
            rate,
        };
        let changed = self.fx().engine.insert((device.to_owned(), channel), e) != Some(e);
        if changed {
            self.broadcast(&Event::VoiceFxChanged {
                status: self.voice_fx_status_now(None),
                by: None,
                step_id: None,
            });
        }
    }

    /// Answers `voice-fx-save`.
    pub(crate) fn voice_fx_save(
        &self,
        id: &str,
        name: &str,
        channel: Option<&str>,
        params: &BTreeMap<String, f32>,
        overwrite: bool,
        by: StudioCaller,
    ) -> Response {
        if !nv_dsp::VoicePreset::valid_id(id) {
            return err(
                "A voice effect id is 1 to 64 lower-case letters, digits and \"-\" (for example \
                 \"my-robot\").",
            );
        }
        if VoiceEffect::from_id(id).is_some() {
            return err(format!(
                "{id:?} is a ready-made voice effect; choose another id for your own."
            ));
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
            return err("A voice effect name is 1 to 64 characters on one line.");
        }
        if channel.is_none() && params.is_empty() {
            return err("Give the values (params), or a channel to take them from.");
        }
        let mut values = match channel {
            Some(c) => {
                let status = self.voice_fx_status_now(Some(c));
                let Some(ch) = status.channels.first() else {
                    return err(format!("No mixer channel called {c:?}."));
                };
                let mut v = VoiceFxParams::default();
                for (k, x) in &ch.params {
                    let _ = v.set(k, *x);
                }
                v
            }
            None => VoiceFxParams::default(),
        };
        for (k, v) in params {
            if let Err(e) = values.set(k, *v) {
                return err(format!("{k}: {e}"));
            }
        }
        let Some(dir) = self.voice_effects_dir() else {
            return err("Norse Voice has no settings folder, so voice effects cannot be saved.");
        };
        let path = dir.join(format!("{id}.toml"));
        let _files = lock(self.files_lock());
        if path.exists() {
            if by == StudioCaller::Agent {
                return err(format!(
                    "Refused: a voice effect called {id:?} is saved already. Replacing it needs \
                     the person's confirmation in the app."
                ));
            }
            if !overwrite {
                return err(format!(
                    "A voice effect called {id:?} is saved already. Save with overwrite to \
                     replace it."
                ));
            }
        }
        let preset = VoiceEffectPreset {
            schema: nv_dsp::VOICE_EFFECT_SCHEMA,
            id: id.to_owned(),
            name: name.to_owned(),
            params: values,
        };
        if let Err(e) = std::fs::create_dir_all(&dir)
            .and_then(|()| nv_profile::write_atomic(&path, preset.to_toml().as_bytes()))
        {
            return err(format!("{} could not be written: {e}", path.display()));
        }
        drop(_files);
        self.broadcast(&Event::VoiceFxEffectsChanged {
            effects: self.voice_fx_effects(),
        });
        self.voice_fx_list()
    }

    /// Answers `voice-fx-delete`.
    pub(crate) fn voice_fx_delete(&self, id: &str) -> Response {
        if VoiceEffect::from_id(id).is_some() {
            return err(format!(
                "{id:?} is a ready-made voice effect; it cannot be deleted."
            ));
        }
        if !nv_dsp::VoicePreset::valid_id(id) {
            return err(format!("No saved voice effect called {id:?}."));
        }
        let Some(dir) = self.voice_effects_dir() else {
            return err(format!("No saved voice effect called {id:?}."));
        };
        let path = dir.join(format!("{id}.toml"));
        {
            let _files = lock(self.files_lock());
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return err(format!("No saved voice effect called {id:?}."));
                }
                Err(e) => return err(format!("{} could not be deleted: {e}", path.display())),
            }
        }
        self.broadcast(&Event::VoiceFxEffectsChanged {
            effects: self.voice_fx_effects(),
        });
        self.voice_fx_list()
    }

    /// Answers `voice-fx-settings`.
    pub(crate) fn voice_fx_settings(
        &self,
        on_fault: Option<VoiceFxOnFault>,
        assistant_live: Option<bool>,
    ) -> Response {
        {
            let mut rt = self.fx();
            if let Some(f) = on_fault {
                rt.on_fault = f;
            }
            if let Some(l) = assistant_live {
                rt.assistant_live = l;
            }
        }
        if let Some(path) = self.config_path()
            && let Err(e) = crate::config::update(path, |text| {
                crate::config::edit_voice_fx_settings(text, on_fault, assistant_live)
            })
        {
            self.guard().warn(
                "audio.voice-fx-save",
                format!("The voice effect settings could not be saved: {e}"),
            );
        }
        self.voice_fx_publish(Some(StudioCaller::User), None, true);
        Response::VoiceFx {
            status: self.voice_fx_status_now(None),
            step_id: None,
        }
    }

    /// Answers `voice-fx-retry`.
    pub(crate) fn voice_fx_retry(&self) -> Response {
        self.sentinel().voice_fx_retry();
        let status = self.voice_fx_status_now(None);
        self.broadcast(&Event::VoiceFxChanged {
            status: status.clone(),
            by: Some(StudioCaller::User),
            step_id: None,
        });
        Response::VoiceFx {
            status,
            step_id: None,
        }
    }
}

#[cfg(test)]
mod pad_tests;
#[cfg(test)]
mod tests;
