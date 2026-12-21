//! Demo mixer: a PodMic USB (processing in the mic, D17.6), the Wireless Micro's TX1 and TX2 and
//! the mix, with the parameters, presets and latency of `nv-dsp` itself, so the strip shows what
//! the service would (research 05, 5.1 to 5.5). A/B, undo, the assistant's permission while
//! recording (D17.29), and voice presets built in and your own. Meters only while a take is open.

use super::studio::{Handled, StudioDemo};
use nv_dsp::{ChainSettings, LoudnessTarget, MixSettings, ParamInfo, Preset, StageId, all_params};
use nv_ipc::{
    Event, MixerChannelMeters, MixerChannelState, MixerGainReduction, MixerParam, MixerParamValue,
    MixerScale, MixerSlot, MixerStage, MixerState, MixerUnit, Request, Response, StudioCaller,
    StudioLoudnessTarget, StudioTransportState, VoicePresetSummary,
};

/// How many mixer changes undo remembers.
const UNDO_DEPTH: usize = 50;
/// The rate the latency is worked out at (the engine's).
const RATE: u32 = 48_000;

/// One channel strip with its two A/B slots.
#[derive(Clone)]
struct Strip {
    channel: String,
    label: String,
    software: bool,
    slots: [ChainSettings; 2],
    presets: [Option<String>; 2],
    edited: [bool; 2],
    slot: MixerSlot,
    fader_db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    compare: bool,
    listen_stage: Option<MixerStage>,
}

impl Strip {
    fn new(channel: &str, label: &str, software: bool) -> Self {
        let (chain, preset) = if software {
            (Preset::PodcastHost.settings(), Some("podcast-host".into()))
        } else {
            (ChainSettings::bypass_all(), None)
        };
        Strip {
            channel: channel.into(),
            label: label.into(),
            software,
            slots: [chain, chain],
            presets: [preset.clone(), preset],
            edited: [false; 2],
            slot: MixerSlot::A,
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            compare: false,
            listen_stage: None,
        }
    }

    fn i(&self) -> usize {
        usize::from(self.slot == MixerSlot::B)
    }

    fn chain(&self) -> &ChainSettings {
        &self.slots[self.i()]
    }

    fn chain_mut(&mut self) -> &mut ChainSettings {
        let i = self.i();
        &mut self.slots[i]
    }

    fn to_ipc(&self) -> MixerChannelState {
        let chain = self.chain();
        let latency_ms = if self.software {
            nv_dsp::Chain::new(RATE, chain).latency_ms()
        } else {
            0.0
        };
        MixerChannelState {
            one_voice: false,
            channel: self.channel.clone(),
            label: self.label.clone(),
            slot: self.slot,
            preset: self.presets[self.i()].clone(),
            preset_edited: self.edited[self.i()],
            fader_db: self.fader_db,
            pan: self.pan,
            mute: self.mute,
            solo: self.solo,
            software_processing_allowed: self.software,
            latency_ms,
            compare: self.compare,
            listen_stage: self.listen_stage,
            params: all_params()
                .filter(|p| p.stage != StageId::MixLimiter)
                .map(|p| param(p, chain.get(p.id).unwrap_or(p.default), self.software))
                .collect(),
        }
    }
}

/// What undo puts back.
#[derive(Clone)]
struct Snapshot {
    strips: Vec<Strip>,
    mix: MixSettings,
    mix_fader_db: f32,
}

/// One undo/redo step with its author and id.
#[derive(Clone)]
struct UndoStep {
    snap: Snapshot,
    by: StudioCaller,
    step_id: u64,
}

/// The demo's mixer.
pub(super) struct MixerDemo {
    strips: Vec<Strip>,
    mix: MixSettings,
    mix_fader_db: f32,
    allow_agent: bool,
    undo: Vec<UndoStep>,
    redo: Vec<UndoStep>,
    /// Your own presets (the built-in ones come from `nv-dsp`).
    mine: Vec<(VoicePresetSummary, ChainSettings)>,
    /// Recently deleted user presets that can be restored.
    trashed: Vec<(VoicePresetSummary, ChainSettings)>,
    next_step: u64,
}

fn unit(u: nv_dsp::Unit) -> MixerUnit {
    match u {
        nv_dsp::Unit::Db => MixerUnit::Db,
        nv_dsp::Unit::Dbfs => MixerUnit::Dbfs,
        nv_dsp::Unit::Hz => MixerUnit::Hz,
        nv_dsp::Unit::Ms => MixerUnit::Ms,
        nv_dsp::Unit::Percent => MixerUnit::Percent,
        nv_dsp::Unit::Ratio => MixerUnit::Ratio,
        nv_dsp::Unit::Q => MixerUnit::Q,
        nv_dsp::Unit::DbPerOctave => MixerUnit::DbPerOctave,
        nv_dsp::Unit::Switch => MixerUnit::Switch,
    }
}

fn stage(s: StageId) -> MixerStage {
    match s {
        StageId::Trim => MixerStage::Trim,
        StageId::HighPass => MixerStage::HighPass,
        StageId::PopGuard => MixerStage::PopGuard,
        StageId::NoiseReduction => MixerStage::NoiseReduction,
        StageId::Gate => MixerStage::Gate,
        StageId::Compressor => MixerStage::Compressor,
        StageId::DeEsser => MixerStage::DeEsser,
        StageId::VoiceEq => MixerStage::VoiceEq,
        StageId::Body => MixerStage::Body,
        StageId::Shine => MixerStage::Shine,
        StageId::MixLimiter => MixerStage::MixLimiter,
    }
}

/// A parameter as the service sends it (`to_mixer_param` in `nv-daemon`).
fn param(info: &ParamInfo, value: f32, writable: bool) -> MixerParam {
    MixerParam {
        id: info.id.into(),
        stage: stage(info.stage),
        key: info.key.into(),
        label: info.label.into(),
        unit: unit(info.unit),
        min: info.min,
        max: info.max,
        step: info.step,
        default: info.default,
        scale: match info.scale {
            nv_dsp::Scale::Linear => MixerScale::Linear,
            nv_dsp::Scale::Log => MixerScale::Log,
        },
        stepped: info.stepped,
        simple: info.simple,
        value,
        writable,
        max_step_per_call: None,
    }
}

fn target(t: LoudnessTarget) -> StudioLoudnessTarget {
    match t {
        LoudnessTarget::FollowExport => StudioLoudnessTarget::FollowExport,
        LoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        } => StudioLoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        },
        LoudnessTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        } => StudioLoudnessTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        },
    }
}

/// The values a chain sets, as a preset lists them.
fn values(chain: &ChainSettings) -> Vec<MixerParamValue> {
    all_params()
        .filter(|p| p.stage != StageId::MixLimiter)
        .filter_map(|p| {
            chain.get(p.id).map(|value| MixerParamValue {
                id: p.id.into(),
                value,
            })
        })
        .collect()
}

fn builtin(p: Preset) -> VoicePresetSummary {
    VoicePresetSummary {
        id: p.id().into(),
        name: p.name().into(),
        style: p.style().into(),
        builtin: true,
        target: target(p.target()),
        params: values(&p.settings()),
    }
}

impl MixerDemo {
    pub(super) fn new() -> Self {
        MixerDemo {
            strips: vec![
                Strip::new("sim-podmic-usb", "PodMic USB", false),
                Strip::new("sim-wireless-micro/tx1", "TX1", true),
                Strip::new("sim-wireless-micro/tx2", "TX2", true),
            ],
            mix: MixSettings::default(),
            mix_fader_db: 0.0,
            allow_agent: false,
            undo: Vec::new(),
            redo: Vec::new(),
            mine: Vec::new(),
            trashed: Vec::new(),
            next_step: 1,
        }
    }

    fn state_for(&self, is_live: bool) -> MixerState {
        MixerState {
            channels: self.strips.iter().map(Strip::to_ipc).collect(),
            mix_params: all_params()
                .filter(|p| p.stage == StageId::MixLimiter)
                .map(|p| param(p, self.mix.get(p.id).unwrap_or(p.default), true))
                .collect(),
            mix_fader_db: self.mix_fader_db,
            allow_agent_during_recording: self.allow_agent,
            can_undo: !self.undo.is_empty(),
            can_redo: !self.redo.is_empty(),
            cpu_pct: is_live.then_some(2.4),
        }
    }

    fn presets(&self) -> Vec<VoicePresetSummary> {
        Preset::ALL
            .into_iter()
            .map(builtin)
            .chain(self.mine.iter().map(|(s, _)| s.clone()))
            .collect()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            strips: self.strips.clone(),
            mix: self.mix,
            mix_fader_db: self.mix_fader_db,
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.strips = s.strips;
        self.mix = s.mix;
        self.mix_fader_db = s.mix_fader_db;
    }

    /// Remembers the state before a change and returns the new step id.
    fn remember(&mut self, by: StudioCaller) -> u64 {
        let step_id = self.next_step;
        self.next_step += 1;
        self.undo.push(UndoStep {
            snap: self.snapshot(),
            by,
            step_id,
        });
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
        step_id
    }

    fn strip_mut(&mut self, id: &str) -> Result<&mut Strip, String> {
        self.strips
            .iter_mut()
            .find(|c| c.channel == id)
            .ok_or_else(|| format!("There is no mixer channel {id}. Pick one of the strips."))
    }

    /// A strip whose sound the app may process (D17.6).
    fn software_mut(&mut self, id: &str) -> Result<&mut Strip, String> {
        let s = self.strip_mut(id)?;
        if !s.software {
            return Err(format!(
                "{} does its processing in the mic, so the app leaves its sound alone.",
                s.label
            ));
        }
        Ok(s)
    }

    /// Plausible meters: a voice around −18 LUFS while a take is open, nothing otherwise. The mix
    /// is measured on what goes to Mix.wav only while the take records (`recording`), and then
    /// has the take's integrated loudness; otherwise it is an estimate without one, as in the
    /// service (`docs/mcp.md`, `mixer_meters`).
    fn meters(&self, live: bool, recording: bool) -> Vec<MixerChannelMeters> {
        let quiet = |channel: &str| MixerChannelMeters {
            channel: channel.into(),
            peak_db: -62.0,
            rms_db: -68.0,
            lufs_m: None,
            lufs_s: None,
            lufs_i: None,
            noise_floor_db: Some(-66.0),
            voice_activity_pct: Some(0.0),
            reduction: MixerGainReduction::default(),
        };
        let speaking = |channel: &str, peak: f32, chain: Option<&ChainSettings>| {
            let on = |id| chain.is_some_and(|c| c.is_enabled(id));
            MixerChannelMeters {
                channel: channel.into(),
                peak_db: peak,
                rms_db: peak - 12.0,
                lufs_m: Some(peak - 9.5),
                lufs_s: Some(peak - 10.0),
                lufs_i: Some(peak - 10.2),
                noise_floor_db: Some(-66.0),
                voice_activity_pct: Some(72.0),
                reduction: MixerGainReduction {
                    pop_guard_db: 0.0,
                    gate_db: 0.0,
                    compressor_db: if on(StageId::Compressor) { -3.5 } else { 0.0 },
                    de_esser_db: if on(StageId::DeEsser) { -1.2 } else { 0.0 },
                    mix_limiter_db: 0.0,
                },
            }
        };
        let mut out: Vec<MixerChannelMeters> = self
            .strips
            .iter()
            .map(|c| match (live, c.channel.ends_with("/tx2")) {
                // TX2 is switched off in the demo.
                (true, false) => speaking(
                    &c.channel,
                    if c.software { -9.0 } else { -12.0 },
                    c.software.then(|| c.chain()),
                ),
                _ => quiet(&c.channel),
            })
            .collect();
        out.push(if live {
            let mut mix = speaking("mix", -6.5, None);
            if !recording {
                mix.lufs_i = None;
            }
            if self.mix.limiter.enabled {
                mix.reduction.mix_limiter_db = -1.8;
            }
            mix
        } else {
            quiet("mix")
        });
        out
    }
}

/// A take is open: the engine runs and the meters move (recording, paused or counting in).
fn live(s: &StudioDemo) -> bool {
    matches!(
        s.transport.status().state,
        StudioTransportState::Recording
            | StudioTransportState::Paused
            | StudioTransportState::CountIn
    )
}

/// Refuses an assistant change while recording unless the person allowed it (D17.29).
fn agent_may(s: &StudioDemo, by: StudioCaller) -> Result<(), String> {
    if by == StudioCaller::Agent && s.transport.is_recording() && !s.mixer.allow_agent {
        return Err(
            "The assistant cannot change the mixer while you record. You can allow it in the \
             mixer."
                .into(),
        );
    }
    Ok(())
}

/// Announces the mixer and gives its state.
fn changed(s: &mut StudioDemo, by: Option<StudioCaller>, step_id: Option<u64>) -> Response {
    let state = s.mixer.state_for(live(s));
    s.emit(Event::StudioMixerChanged {
        state: Box::new(state.clone()),
        by,
        step_id,
    });
    Response::StudioMixerState { state }
}

fn set(
    s: &mut StudioDemo,
    channel: &str,
    id: &str,
    value: f32,
    by: StudioCaller,
) -> Result<Response, String> {
    agent_may(s, by)?;
    let info = nv_dsp::param_info(id).ok_or_else(|| format!("There is no setting {id}."))?;
    if !value.is_finite() || value < info.min || value > info.max {
        return Err(format!(
            "{} takes {} to {}, not {value}. Nothing was changed.",
            info.label, info.min, info.max
        ));
    }
    let m = &mut s.mixer;
    let step = if channel == "mix" {
        if info.stage != StageId::MixLimiter {
            return Err(format!("The mix has no setting {id}."));
        }
        m.remember(by)
    } else {
        if info.stage == StageId::MixLimiter {
            return Err("The limiter sits on the mix, not on a channel.".into());
        }
        m.software_mut(channel)?;
        m.remember(by)
    };
    let stored = if channel == "mix" {
        m.mix.set(id, value)
    } else {
        let strip = m.software_mut(channel)?;
        let i = strip.i();
        strip.edited[i] = strip.presets[i].is_some();
        strip.chain_mut().set(id, value)
    }
    .map_err(|e| format!("Couldn't set {}: {e}.", info.label))?;
    s.emit(Event::StudioMixerParamChanged {
        channel: channel.into(),
        param: id.into(),
        value: stored,
        by: Some(by),
        step_id: Some(step),
    });
    changed(s, Some(by), Some(step));
    Ok(Response::StudioMixerParamSet {
        channel: channel.into(),
        param: id.into(),
        value: stored,
        step_id: Some(step),
    })
}

fn stage_key(stage: MixerStage) -> &'static str {
    match stage {
        MixerStage::Trim => "trim",
        MixerStage::HighPass => "high-pass",
        MixerStage::PopGuard => "pop-guard",
        MixerStage::NoiseReduction => "noise-reduction",
        MixerStage::Gate => "gate",
        MixerStage::Compressor => "compressor",
        MixerStage::DeEsser => "de-esser",
        MixerStage::VoiceEq => "voice-eq",
        MixerStage::Body => "body",
        MixerStage::Shine => "shine",
        MixerStage::MixLimiter => "mix-limiter",
    }
}

/// Answers the mixer's and the voice presets' requests.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    Handled::Done(match req {
        Request::StudioMixerGet => Ok(Response::StudioMixerState {
            state: s.mixer.state_for(live(s)),
        }),
        Request::StudioMixerMeters { .. } => Ok(Response::StudioMixerMeters {
            channels: s.mixer.meters(live(s), s.transport.is_recording()),
        }),
        Request::StudioMixerSet {
            channel,
            param,
            value,
            by,
        } => set(s, &channel, &param, value, by),
        Request::StudioMixerSetStage {
            channel,
            stage,
            enabled,
            by,
        } => {
            if stage == MixerStage::Trim {
                Err("Trim cannot be turned off. Set it to 0 dB instead.".into())
            } else {
                let id = format!("{}.enabled", stage_key(stage));
                set(s, &channel, &id, if enabled { 1.0 } else { 0.0 }, by)
            }
        }
        Request::StudioMixerSetControl {
            channel,
            fader_db,
            pan,
            mute,
            solo,
            by,
        } => agent_may(s, by).and_then(|()| {
            let m = &mut s.mixer;
            if channel == "mix" {
                let step = m.remember(by);
                if let Some(f) = fader_db {
                    m.mix_fader_db = f.clamp(-60.0, 12.0);
                }
                return Ok(changed(s, Some(by), Some(step)));
            }
            m.strip_mut(&channel)?;
            let step = m.remember(by);
            let c = m.strip_mut(&channel)?;
            if let Some(f) = fader_db {
                c.fader_db = f.clamp(-60.0, 12.0);
            }
            if let Some(p) = pan {
                c.pan = p.clamp(-1.0, 1.0);
            }
            if let Some(x) = mute {
                c.mute = x;
            }
            if let Some(x) = solo {
                c.solo = x;
            }
            Ok(changed(s, Some(by), Some(step)))
        }),
        Request::StudioMixerSelectAb { channel, slot, by } => agent_may(s, by).and_then(|()| {
            let m = &mut s.mixer;
            if m.software_mut(&channel)?.slot != slot {
                let step = m.remember(by);
                m.software_mut(&channel)?.slot = slot;
                changed(s, Some(by), Some(step));
            }
            Ok(Response::StudioMixerAbChanged { channel, slot })
        }),
        Request::StudioMixerCopyAb { channel, from, by } => agent_may(s, by).and_then(|()| {
            if channel == "mix" {
                return Err("A/B slots apply to channel strips, not \"mix\".".into());
            }
            let m = &mut s.mixer;
            m.software_mut(&channel)?;
            let step = m.remember(by);
            let strip = m.software_mut(&channel)?;
            let (src, dst) = match from {
                MixerSlot::A => (0, 1),
                MixerSlot::B => (1, 0),
            };
            strip.slots[dst] = strip.slots[src];
            strip.presets[dst] = strip.presets[src].clone();
            strip.edited[dst] = strip.edited[src];
            Ok(changed(s, Some(by), Some(step)))
        }),
        Request::StudioMixerCompare { channel, on } => compare_channel(s, &channel, on),
        Request::StudioMixerListen { channel, stage } => listen_channel(s, &channel, stage),
        Request::StudioMixerUndo { by } => {
            let m = &mut s.mixer;
            if by == Some(StudioCaller::Agent)
                && m.undo.last().is_some_and(|e| e.by != StudioCaller::Agent)
            {
                Err(
                    "Cannot undo: the latest mixer change was made by the person, not the \
                     assistant."
                        .into(),
                )
            } else if let Some(prev) = m.undo.pop() {
                let now = m.snapshot();
                m.redo.push(UndoStep {
                    snap: now,
                    by: prev.by,
                    step_id: prev.step_id,
                });
                m.restore(prev.snap);
                Ok(changed(
                    s,
                    Some(by.unwrap_or(StudioCaller::User)),
                    Some(prev.step_id),
                ))
            } else {
                Err("There is nothing to undo in the mixer.".into())
            }
        }
        Request::StudioMixerRedo => {
            let m = &mut s.mixer;
            match m.redo.pop() {
                Some(next) => {
                    let now = m.snapshot();
                    m.undo.push(UndoStep {
                        snap: now,
                        by: next.by,
                        step_id: next.step_id,
                    });
                    m.restore(next.snap);
                    Ok(changed(s, Some(next.by), Some(next.step_id)))
                }
                None => Err("There is nothing to redo in the mixer.".into()),
            }
        }
        Request::StudioSetAgentMixerInRecording { allow } => {
            s.mixer.allow_agent = allow;
            s.transport.set_agent_mixer(allow);
            Ok(changed(s, None, None))
        }
        Request::StudioVoicePresets => Ok(Response::StudioVoicePresets {
            presets: s.mixer.presets(),
        }),
        Request::StudioApplyVoicePreset {
            channel,
            preset,
            by,
        } => agent_may(s, by).and_then(|()| apply_preset(s, &channel, &preset, by)),
        Request::StudioSaveVoicePreset {
            channel,
            name,
            create_only,
            by,
            values,
        } => save_preset(s, &channel, name, create_only, by, values),
        Request::StudioRenameVoicePreset { id, name } => rename_preset(s, &id, name),
        Request::StudioDeleteVoicePreset { id } => {
            if Preset::from_id(&id).is_some() {
                Err("Built-in voice presets cannot be deleted.".into())
            } else {
                match s.mixer.mine.iter().position(|(p, _)| p.id == id) {
                    Some(i) => {
                        let entry = s.mixer.mine.remove(i);
                        s.mixer.trashed.push(entry);
                        while s.mixer.trashed.len() > 32 {
                            s.mixer.trashed.remove(0);
                        }
                        let mut cleared = false;
                        for strip in &mut s.mixer.strips {
                            for slot in 0..2 {
                                if strip.presets[slot].as_deref() == Some(id.as_str()) {
                                    strip.presets[slot] = None;
                                    strip.edited[slot] = false;
                                    cleared = true;
                                }
                            }
                        }
                        if cleared {
                            changed(s, None, None);
                        }
                        s.emit(Event::StudioVoicePresetsChanged);
                        Ok(Response::StudioVoicePresetDeleted { id })
                    }
                    None => Err(format!("There is no voice preset {id}.")),
                }
            }
        }
        Request::StudioRestoreVoicePreset { id } => {
            let pos = s
                .mixer
                .trashed
                .iter()
                .rposition(|(p, _)| p.id == id || p.name.eq_ignore_ascii_case(&id));
            match pos {
                Some(i) => {
                    let (preset, chain) = s.mixer.trashed.remove(i);
                    if s.mixer.mine.iter().any(|(p, _)| p.id == preset.id) {
                        Err(format!(
                            "A voice preset named \"{}\" already exists.",
                            preset.name
                        ))
                    } else {
                        s.mixer.mine.push((preset, chain));
                        s.emit(Event::StudioVoicePresetsChanged);
                        Ok(Response::StudioVoicePresets {
                            presets: s.mixer.presets(),
                        })
                    }
                }
                None => Err(format!(
                    "No recently deleted voice preset called {id:?} was found."
                )),
            }
        }
        other => return Handled::Pass(other),
    })
}

fn compare_channel(s: &mut StudioDemo, channel: &str, on: bool) -> Result<Response, String> {
    if channel == "mix" {
        return Err("Compare applies to channel strips, not \"mix\".".into());
    }
    let strip = s.mixer.strip_mut(channel)?;
    if !strip.software && on {
        return Err(format!(
            "{} does its processing in the mic, so Compare is unavailable.",
            strip.label
        ));
    }
    let was = strip.compare;
    strip.compare = on;
    let state = s.mixer.state_for(live(s));
    if was != on {
        s.emit(Event::StudioMixerChanged {
            state: Box::new(state.clone()),
            by: Some(StudioCaller::User),
            step_id: None,
        });
    }
    Ok(Response::StudioMixerState { state })
}

fn listen_channel(
    s: &mut StudioDemo,
    channel: &str,
    stage: Option<MixerStage>,
) -> Result<Response, String> {
    if channel == "mix" {
        return Err("Listen applies to channel strips, not \"mix\".".into());
    }
    if let Some(st) = stage
        && !matches!(
            st,
            MixerStage::PopGuard | MixerStage::NoiseReduction | MixerStage::DeEsser
        )
    {
        return Err(
            "Listen is only available for Pop guard, Noise reduction, and De-esser.".into(),
        );
    }
    let strip = s.mixer.strip_mut(channel)?;
    if !strip.software && stage.is_some() {
        return Err(format!(
            "{} does its processing in the mic, so Listen is unavailable.",
            strip.label
        ));
    }
    let was = strip.listen_stage;
    strip.listen_stage = stage;
    let state = s.mixer.state_for(live(s));
    if was != stage {
        s.emit(Event::StudioMixerChanged {
            state: Box::new(state.clone()),
            by: Some(StudioCaller::User),
            step_id: None,
        });
    }
    Ok(Response::StudioMixerState { state })
}

fn apply_preset(
    s: &mut StudioDemo,
    channel: &str,
    preset: &str,
    by: StudioCaller,
) -> Result<Response, String> {
    let m = &mut s.mixer;
    let found = Preset::ALL
        .into_iter()
        .find(|p| p.id() == preset || p.name().eq_ignore_ascii_case(preset))
        .map(|p| (p.id().to_owned(), p.settings()))
        .or_else(|| {
            m.mine
                .iter()
                .find(|(p, _)| p.id == preset || p.name.eq_ignore_ascii_case(preset))
                .map(|(p, c)| (p.id.clone(), *c))
        });
    let Some((id, chain)) = found else {
        return Err(format!("There is no voice preset {preset}."));
    };
    m.software_mut(channel)?;
    let step = m.remember(by);
    let strip = m.software_mut(channel)?;
    let i = strip.i();
    strip.slots[i] = chain;
    strip.presets[i] = Some(id);
    strip.edited[i] = false;
    Ok(changed(s, Some(by), Some(step)))
}

/// An id from a name: lower case, `-` for anything else.
fn id_of(name: &str) -> String {
    let mut id = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.ends_with('-') {
            id.push('-');
        }
    }
    id.trim_matches('-').to_owned()
}

fn save_preset(
    s: &mut StudioDemo,
    channel: &str,
    name: String,
    create_only: bool,
    by: StudioCaller,
    explicit_values: Option<Vec<MixerParamValue>>,
) -> Result<Response, String> {
    let name = name.trim().to_owned();
    let id = id_of(&name);
    if id.is_empty() {
        return Err("Give the voice preset a name with letters or digits.".into());
    }
    if Preset::ALL
        .iter()
        .any(|p| p.id() == id || p.name().eq_ignore_ascii_case(&name))
    {
        return Err(format!(
            "\"{name}\" is a built-in preset. Pick another name."
        ));
    }
    let m = &mut s.mixer;
    let (chain, bind_channel) = if let Some(explicit) = explicit_values {
        let mut chain = ChainSettings::bypass_all();
        for pv in explicit {
            if !pv.value.is_finite() {
                return Err(format!(
                    "Voice preset parameter {:?} must be a finite number.",
                    pv.id
                ));
            }
            let Some(info) = nv_dsp::param_info(&pv.id) else {
                return Err(format!("There is no setting {}.", pv.id));
            };
            if info.stage == StageId::MixLimiter {
                return Err(format!(
                    "Mix limiter parameter {:?} cannot be saved in a voice preset.",
                    pv.id
                ));
            }
            chain
                .set(&pv.id, pv.value)
                .map_err(|e| format!("Couldn't set {}: {e}.", info.label))?;
        }
        let trimmed = channel.trim();
        let bind = if trimmed.is_empty() {
            false
        } else {
            if trimmed == "mix" {
                return Err("Voice presets apply to channel strips, not \"mix\".".into());
            }
            m.software_mut(trimmed)?;
            true
        };
        (chain, bind)
    } else {
        (*m.software_mut(channel)?.chain(), true)
    };
    let refuse_overwrite = create_only || by == StudioCaller::Agent;
    if let Some(i) = m.mine.iter().position(|(p, _)| p.id == id) {
        if refuse_overwrite {
            return Err(format!(
                "There is a voice preset called \"{name}\" already. Pick another name, or \
                 replace it."
            ));
        }
        m.mine.remove(i);
    }
    let preset = VoicePresetSummary {
        id: id.clone(),
        name,
        style: "Your own".into(),
        builtin: false,
        target: StudioLoudnessTarget::FollowExport,
        params: values(&chain),
    };
    m.mine.push((preset.clone(), chain));
    if bind_channel {
        let strip = m.software_mut(channel.trim())?;
        let i = strip.i();
        strip.presets[i] = Some(id);
        strip.edited[i] = false;
        changed(s, Some(by), None);
    }
    s.emit(Event::StudioVoicePresetsChanged);
    Ok(Response::StudioVoicePresetSaved { preset })
}

fn rename_preset(s: &mut StudioDemo, id: &str, name: String) -> Result<Response, String> {
    if let Some(p) = Preset::from_id(id) {
        return Err(format!(
            "\"{}\" is built in, so it keeps its name. Duplicate it to rename the copy.",
            p.name()
        ));
    }
    let name = name.trim().to_owned();
    if name.is_empty() {
        return Err("Give the voice preset a name.".into());
    }
    let m = &mut s.mixer;
    if m.mine
        .iter()
        .any(|(p, _)| p.id != id && p.name.eq_ignore_ascii_case(&name))
        || Preset::ALL
            .iter()
            .any(|p| p.name().eq_ignore_ascii_case(&name))
    {
        return Err(format!(
            "There is a voice preset called \"{name}\" already. Pick another name."
        ));
    }
    match m.mine.iter_mut().find(|(p, _)| p.id == id) {
        Some((p, _)) => {
            p.name = name;
            let preset = p.clone();
            s.emit(Event::StudioVoicePresetsChanged);
            Ok(Response::StudioVoicePresetSaved { preset })
        }
        None => Err(format!("There is no voice preset {id}.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TX1: &str = "sim-wireless-micro/tx1";

    fn call(s: &mut StudioDemo, r: Request) -> Result<Response, String> {
        s.handle(r)
    }

    fn value(s: &StudioDemo, channel: &str, id: &str) -> f32 {
        let st = s.mixer.state_for(false);
        let c = st.channels.iter().find(|c| c.channel == channel).unwrap();
        c.params.iter().find(|p| p.id == id).unwrap().value
    }

    #[test]
    fn a_setting_changes_and_undoes_and_out_of_range_is_refused() {
        let mut s = StudioDemo::new();
        let set = |value| Request::StudioMixerSet {
            channel: TX1.into(),
            param: "voice-eq.presence".into(),
            value,
            by: StudioCaller::User,
        };
        assert!(call(&mut s, set(99.0)).is_err());
        let r = call(&mut s, set(3.0)).unwrap();
        assert!(matches!(r, Response::StudioMixerParamSet { value, .. } if value == 3.0));
        assert!(s.mixer.state_for(false).can_undo);
        assert!(s.mixer.state_for(false).channels[1].preset_edited);
        call(&mut s, Request::StudioMixerUndo { by: None }).unwrap();
        assert_eq!(value(&s, TX1, "voice-eq.presence"), 2.0, "Podcast host");
        assert!(s.mixer.state_for(false).can_redo);
    }

    #[test]
    fn a_mic_with_its_own_processing_is_left_alone() {
        let mut s = StudioDemo::new();
        let r = call(
            &mut s,
            Request::StudioMixerSet {
                channel: "sim-podmic-usb".into(),
                param: "trim.gain".into(),
                value: 1.0,
                by: StudioCaller::User,
            },
        );
        assert!(r.unwrap_err().contains("in the mic"));
        let st = s.mixer.state_for(false);
        assert!(!st.channels[0].software_processing_allowed);
        assert_eq!(st.channels[0].latency_ms, 0.0);
    }

    #[test]
    fn the_strip_has_the_parameters_and_latency_of_nv_dsp() {
        let s = StudioDemo::new();
        let st = s.mixer.state_for(false);
        let tx1 = &st.channels[1];
        assert_eq!(tx1.params.len(), all_params().count() - 3);
        // Podcast host: Pop guard (5 ms) and noise reduction (20 ms).
        assert!((tx1.latency_ms - 25.0).abs() < 0.1, "{}", tx1.latency_ms);
        assert_eq!(st.mix_params.len(), 3);
    }

    #[test]
    fn presets_apply_a_and_b_are_kept_apart() {
        let mut s = StudioDemo::new();
        call(
            &mut s,
            Request::StudioApplyVoicePreset {
                channel: TX1.into(),
                preset: "radio".into(),
                by: StudioCaller::User,
            },
        )
        .unwrap();
        assert_eq!(value(&s, TX1, "compressor.ratio"), 4.0);
        call(
            &mut s,
            Request::StudioMixerSelectAb {
                channel: TX1.into(),
                slot: MixerSlot::B,
                by: StudioCaller::User,
            },
        )
        .unwrap();
        assert_eq!(
            value(&s, TX1, "compressor.ratio"),
            3.0,
            "B is still the host"
        );
    }

    #[test]
    fn your_own_presets_are_saved_renamed_and_deleted_and_built_ins_stay() {
        let mut s = StudioDemo::new();
        let save = || Request::StudioSaveVoicePreset {
            channel: TX1.into(),
            name: "My voice".into(),
            create_only: true,
            by: StudioCaller::User,
            values: None,
        };
        let Response::StudioVoicePresetSaved { preset } = call(&mut s, save()).unwrap() else {
            panic!("saved");
        };
        assert!(!preset.builtin);
        assert!(!preset.params.is_empty());
        assert!(call(&mut s, save()).is_err());
        assert!(
            call(
                &mut s,
                Request::StudioDeleteVoicePreset { id: "radio".into() }
            )
            .is_err()
        );
        call(
            &mut s,
            Request::StudioRenameVoicePreset {
                id: preset.id.clone(),
                name: "Morning voice".into(),
            },
        )
        .unwrap();
        call(&mut s, Request::StudioDeleteVoicePreset { id: preset.id }).unwrap();
        assert!(
            s.take_events()
                .iter()
                .any(|e| matches!(e, Event::StudioVoicePresetsChanged))
        );
        assert_eq!(s.mixer.presets().len(), 9);
        let Response::StudioVoicePresets { presets } = call(
            &mut s,
            Request::StudioRestoreVoicePreset {
                id: "my-voice".into(),
            },
        )
        .unwrap() else {
            panic!("restored");
        };
        assert_eq!(presets.len(), 10);
        assert!(presets.iter().any(|p| p.id == "my-voice"));
    }

    #[test]
    fn explicit_values_save_compare_listen_and_copy_ab_work_in_demo() {
        let mut s = StudioDemo::new();
        let Response::StudioVoicePresetSaved { preset } = call(
            &mut s,
            Request::StudioSaveVoicePreset {
                channel: String::new(),
                name: "Explicit demo".into(),
                create_only: true,
                by: StudioCaller::User,
                values: Some(vec![MixerParamValue {
                    id: "voice-eq.presence".into(),
                    value: 4.5,
                }]),
            },
        )
        .unwrap() else {
            panic!("saved");
        };
        assert!(
            preset
                .params
                .iter()
                .any(|p| p.id == "voice-eq.presence" && (p.value - 4.5).abs() < 1e-4)
        );
        // Compare and Listen work on software strips and are refused on PodMic USB.
        let Response::StudioMixerState { state } = call(
            &mut s,
            Request::StudioMixerCompare {
                channel: TX1.into(),
                on: true,
            },
        )
        .unwrap() else {
            panic!("compare");
        };
        assert!(
            state
                .channels
                .iter()
                .find(|c| c.channel == TX1)
                .unwrap()
                .compare
        );
        assert!(
            call(
                &mut s,
                Request::StudioMixerCompare {
                    channel: "sim-podmic-usb".into(),
                    on: true,
                },
            )
            .is_err()
        );
        let Response::StudioMixerState { state } = call(
            &mut s,
            Request::StudioMixerListen {
                channel: TX1.into(),
                stage: Some(MixerStage::DeEsser),
            },
        )
        .unwrap() else {
            panic!("listen");
        };
        assert_eq!(
            state
                .channels
                .iter()
                .find(|c| c.channel == TX1)
                .unwrap()
                .listen_stage,
            Some(MixerStage::DeEsser)
        );
        assert!(
            call(
                &mut s,
                Request::StudioMixerListen {
                    channel: "sim-podmic-usb".into(),
                    stage: Some(MixerStage::DeEsser),
                },
            )
            .is_err()
        );
        // Copy A to B is one undo step.
        call(
            &mut s,
            Request::StudioMixerSet {
                channel: TX1.into(),
                param: "compressor.ratio".into(),
                value: 5.5,
                by: StudioCaller::User,
            },
        )
        .unwrap();
        call(
            &mut s,
            Request::StudioMixerCopyAb {
                channel: TX1.into(),
                from: MixerSlot::A,
                by: StudioCaller::User,
            },
        )
        .unwrap();
        call(
            &mut s,
            Request::StudioMixerSelectAb {
                channel: TX1.into(),
                slot: MixerSlot::B,
                by: StudioCaller::User,
            },
        )
        .unwrap();
        assert_eq!(value(&s, TX1, "compressor.ratio"), 5.5);
        call(&mut s, Request::StudioMixerUndo { by: None }).unwrap();
        call(&mut s, Request::StudioMixerUndo { by: None }).unwrap();
        call(
            &mut s,
            Request::StudioMixerSelectAb {
                channel: TX1.into(),
                slot: MixerSlot::B,
                by: StudioCaller::User,
            },
        )
        .unwrap();
        assert_eq!(value(&s, TX1, "compressor.ratio"), 3.0);
    }
}
