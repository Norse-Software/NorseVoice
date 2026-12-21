//! Voice effects in `--demo` (D17.56): the service's answers for `voice-fx-*`, from the same
//! ready-made effects and parameter metadata (`nv-dsp`), with nothing heard. The choices, saved
//! effects and settings live in memory only; the Live tab says that nothing is heard.

use nv_dsp::{FX_PARAMS, VOICE_FX_LATENCY_MS, VoiceEffect, VoiceFxParams};
use nv_ipc::{
    Event, MixerChannelState, Request, Response, StudioCaller, VoiceFxChannel, VoiceFxEffectInfo,
    VoiceFxFault, VoiceFxOnFault, VoiceFxParamInfo, VoiceFxStatus,
};
use std::collections::BTreeMap;

/// One channel's choice.
#[derive(Clone, Debug)]
struct Choice {
    effect: Option<VoiceEffect>,
    /// The saved effect (id) the custom values came from.
    custom: Option<String>,
    amount: f32,
    params: VoiceFxParams,
    on: bool,
    fault: Option<VoiceFxFault>,
}

impl Default for Choice {
    fn default() -> Self {
        Choice {
            effect: None,
            custom: None,
            amount: 50.0,
            params: VoiceFxParams::default(),
            on: false,
            fault: None,
        }
    }
}

impl Choice {
    fn values(&self) -> VoiceFxParams {
        match self.effect {
            Some(VoiceEffect::Custom) => self.params,
            Some(e) => e.params_at(self.amount),
            None => VoiceFxParams::default(),
        }
    }
}

/// The demo's voice effects.
pub(super) struct VoiceFxDemo {
    choices: BTreeMap<String, Choice>,
    /// Saved effects: id, name and values.
    saved: Vec<(String, String, VoiceFxParams)>,
    on_fault: VoiceFxOnFault,
    allow_assistant_live: bool,
    /// Why effects may not be switched on (tests only: the demo has no audio that can fail).
    off_because: Option<String>,
}

impl VoiceFxDemo {
    /// Everything off, with one saved effect so the custom editor has something to load.
    pub(super) fn new() -> Self {
        let mut announcer = VoiceFxParams::default();
        for (id, v) in [("pitch", -2.0), ("space-size", 60.0), ("space-mix", 25.0)] {
            let _ = announcer.set(id, v);
        }
        VoiceFxDemo {
            choices: BTreeMap::new(),
            saved: vec![("announcer".into(), "Announcer".into(), announcer)],
            on_fault: VoiceFxOnFault::Mute,
            allow_assistant_live: false,
            off_because: None,
        }
    }

    /// The effect on `channel` fails, as the engine would report it.
    #[cfg(test)]
    pub(super) fn fail(&mut self, channel: &str, off_because: Option<&str>) -> VoiceFxFault {
        let muted = self.on_fault == VoiceFxOnFault::Mute;
        let fault = VoiceFxFault {
            reason: "the effect gave a value that is not a number".into(),
            muted,
            message: if muted {
                "Voice effect stopped. Your channel is muted. Switch the voice effect off or \
                 choose it again to hear your voice."
            } else {
                "Voice effect stopped. Your normal voice plays now."
            }
            .into(),
        };
        let c = self.choices.entry(channel.to_owned()).or_default();
        c.on = false;
        c.fault = Some(fault.clone());
        self.off_because = off_because.map(str::to_owned);
        fault
    }

    fn name(&self, c: &Choice) -> Option<String> {
        let saved = c
            .custom
            .as_ref()
            .filter(|_| c.effect == Some(VoiceEffect::Custom));
        match saved.and_then(|id| self.saved.iter().find(|s| s.0 == *id)) {
            Some(s) => Some(s.1.clone()),
            None => c.effect.map(|e| e.name().to_owned()),
        }
    }

    pub(super) fn status(&self, strips: &[MixerChannelState], only: Option<&str>) -> VoiceFxStatus {
        let channels = strips
            .iter()
            .filter(|s| only.is_none_or(|o| o == s.channel))
            .map(|s| {
                let c = self.choices.get(&s.channel).cloned().unwrap_or_default();
                let ms = if c.on { VOICE_FX_LATENCY_MS } else { 0.0 };
                VoiceFxChannel {
                    channel: s.channel.clone(),
                    label: s.label.clone(),
                    on: c.on,
                    effect: c.effect.map(|e| e.id().to_owned()),
                    custom: c.custom.clone(),
                    name: self.name(&c),
                    amount: c.amount,
                    amount_label: c
                        .effect
                        .and_then(VoiceEffect::macro_label)
                        .map(str::to_owned),
                    params: params_map(&c.values()),
                    running: false,
                    latency_ms: ms,
                    monitor_latency_ms: ms,
                    fault: c.fault,
                    podmic: !s.software_processing_allowed,
                }
            })
            .collect();
        VoiceFxStatus {
            channels,
            on_fault: self.on_fault,
            allow_assistant_live: self.allow_assistant_live,
            available: self.off_because.is_none(),
            reason: self.off_because.clone(),
        }
    }

    /// The name of the effect with this id, ready-made or saved.
    pub(super) fn effect_name(&self, id: &str) -> Option<String> {
        self.effects()
            .into_iter()
            .find(|e| e.id == id)
            .map(|e| e.name)
    }

    /// The ids of every effect, ready-made and saved.
    pub(super) fn effect_ids(&self) -> Vec<String> {
        self.effects().into_iter().map(|e| e.id).collect()
    }

    fn effects(&self) -> Vec<VoiceFxEffectInfo> {
        let ready = VoiceEffect::READY.into_iter().map(|e| VoiceFxEffectInfo {
            id: e.id().into(),
            name: e.name().into(),
            description: e.description().into(),
            builtin: true,
            amount_label: e.macro_label().map(str::to_owned),
            uses_pitch: e.params().uses_pitch(),
            params: params_map(&e.params()),
        });
        let saved = self.saved.iter().map(|(id, name, p)| VoiceFxEffectInfo {
            id: id.clone(),
            name: name.clone(),
            description: "Your own voice effect.".into(),
            builtin: false,
            amount_label: None,
            uses_pitch: p.uses_pitch(),
            params: params_map(p),
        });
        ready.chain(saved).collect()
    }

    fn list(&self) -> Response {
        Response::VoiceFxEffects {
            effects: self.effects(),
            params: FX_PARAMS
                .iter()
                .map(|i| VoiceFxParamInfo {
                    id: i.id.into(),
                    key: i.key.into(),
                    label: i.label.into(),
                    group: i.group.into(),
                    unit: i.unit.symbol().into(),
                    min: i.min,
                    max: i.max,
                    step: i.step,
                    default: i.default,
                })
                .collect(),
        }
    }

    /// Answers a `voice-fx-*` request, with the event the service would send. `None` for any
    /// other request.
    pub(super) fn handle(
        &mut self,
        req: &Request,
        strips: &[MixerChannelState],
    ) -> Option<Result<(Response, Option<Event>), String>> {
        let changed = |demo: &Self, only: Option<&str>| {
            Ok((
                Response::VoiceFx {
                    status: demo.status(strips, only),
                    step_id: None,
                },
                Some(Event::VoiceFxChanged {
                    status: demo.status(strips, None),
                    by: Some(StudioCaller::User),
                    step_id: None,
                }),
            ))
        };
        Some(match req {
            Request::VoiceFxStatus { channel } => Ok((
                Response::VoiceFx {
                    status: self.status(strips, channel.as_deref()),
                    step_id: None,
                },
                None,
            )),
            Request::VoiceFxList => Ok((self.list(), None)),
            Request::VoiceFxSet {
                channel,
                effect,
                amount,
                params,
                on,
                ..
            } => self
                .set(
                    strips,
                    channel.as_deref(),
                    effect.as_deref(),
                    *amount,
                    params,
                    *on,
                )
                .and_then(|()| changed(self, channel.as_deref())),
            Request::VoiceFxSave {
                id,
                name,
                channel,
                params,
                overwrite,
                ..
            } => self
                .save(id, name, channel.as_deref(), params, *overwrite)
                .map(|()| self.listed()),
            Request::VoiceFxDelete { id } => {
                let before = self.saved.len();
                self.saved.retain(|s| s.0 != *id);
                if self.saved.len() == before {
                    Err(format!("No saved voice effect called {id:?}."))
                } else {
                    Ok(self.listed())
                }
            }
            Request::VoiceFxSettings {
                on_fault,
                allow_assistant_live,
            } => {
                self.on_fault = on_fault.unwrap_or(self.on_fault);
                self.allow_assistant_live =
                    allow_assistant_live.unwrap_or(self.allow_assistant_live);
                changed(self, None)
            }
            Request::VoiceFxRetry => {
                self.off_because = None;
                changed(self, None)
            }
            _ => return None,
        })
    }

    fn listed(&self) -> (Response, Option<Event>) {
        let ev = Event::VoiceFxEffectsChanged {
            effects: self.effects(),
        };
        (self.list(), Some(ev))
    }

    fn set(
        &mut self,
        strips: &[MixerChannelState],
        channel: Option<&str>,
        effect: Option<&str>,
        amount: Option<f32>,
        params: &BTreeMap<String, f32>,
        on: Option<bool>,
    ) -> Result<(), String> {
        if on == Some(true)
            && let Some(why) = &self.off_because
        {
            return Err(format!("Voice effects are switched off: {why}"));
        }
        let targets: Vec<&str> = strips
            .iter()
            .map(|s| s.channel.as_str())
            .filter(|s| channel.is_none_or(|c| c == *s))
            .collect();
        if targets.is_empty() {
            return Err("There is no microphone channel to put a voice effect on.".into());
        }
        for t in targets {
            let mut c = self.choices.get(t).cloned().unwrap_or_default();
            match effect {
                Some("off") => c.on = false,
                Some("custom") => {
                    c.params = c.values();
                    c.effect = Some(VoiceEffect::Custom);
                }
                Some(id) => {
                    if let Some(e) = VoiceEffect::from_id(id) {
                        c.effect = Some(e);
                        c.custom = None;
                    } else if let Some(s) = self.saved.iter().find(|s| s.0 == id) {
                        c.effect = Some(VoiceEffect::Custom);
                        c.custom = Some(s.0.clone());
                        c.params = s.2;
                    } else {
                        return Err(format!("No voice effect called {id:?}."));
                    }
                }
                None => {}
            }
            if let Some(a) = amount {
                c.amount = a.clamp(0.0, 100.0);
            }
            if !params.is_empty() {
                let mut values = c.values();
                for (k, v) in params {
                    values.set(k, *v).map_err(|e| format!("{k}: {e}"))?;
                }
                c.effect = Some(VoiceEffect::Custom);
                c.params = values;
            }
            c.on = on.unwrap_or(c.on);
            if c.on && c.effect.is_none() {
                return Err("Choose a voice effect first.".into());
            }
            c.fault = None;
            self.choices.insert(t.to_owned(), c);
        }
        Ok(())
    }

    fn save(
        &mut self,
        id: &str,
        name: &str,
        channel: Option<&str>,
        params: &BTreeMap<String, f32>,
        overwrite: bool,
    ) -> Result<(), String> {
        let mut values = channel
            .and_then(|c| self.choices.get(c))
            .map(Choice::values)
            .unwrap_or_default();
        for (k, v) in params {
            values.set(k, *v).map_err(|e| format!("{k}: {e}"))?;
        }
        let entry = (id.to_owned(), name.trim().to_owned(), values);
        match self.saved.iter_mut().find(|s| s.0 == id) {
            Some(_) if !overwrite => {
                return Err(format!("A voice effect called {id:?} is saved already."));
            }
            Some(s) => *s = entry,
            None => self.saved.push(entry),
        }
        self.saved.sort_by_key(|s| s.1.to_lowercase());
        Ok(())
    }
}

/// Every value by parameter id (`"voice-fx.pitch"`).
fn params_map(p: &VoiceFxParams) -> BTreeMap<String, f32> {
    FX_PARAMS
        .iter()
        .map(|i| (i.id.to_owned(), p.get(i.id).unwrap_or(i.default)))
        .collect()
}
