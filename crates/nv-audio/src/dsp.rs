//! Per-channel DSP chain (`nv_dsp::AbChain`) and metering (`nv_dsp::Meter`) for the audio
//! engine.
//!
//! Every [`ChannelProcessor`] embeds two [`nv_dsp::Chain`]s via [`nv_dsp::AbChain`] (slots A and
//! B) so switching between settings is delay-compensated and click-free, plus an independent
//! bypass flag that preserves both slots.
//!
//! # Real-time safety
//!
//! All buffers are allocated in [`AudioProcessor::new`]. [`AudioProcessor::apply_update`],
//! [`AudioProcessor::process_in_place`], [`AudioProcessor::process_and_meter`],
//! [`AudioProcessor::read_meter`] and [`AudioProcessor::reset_meter`] never allocate, lock, or do
//! I/O. Call [`nv_dsp::prepare_audio_thread`] once on the audio thread before processing starts.

use crate::meter::Meter;
use crate::proto::{ChannelUse, Command, PresetTarget};
use nv_dsp::{
    AbChain, Chain, ChainSettings, Delay, Fault, Limiter, LimiterParams, ListenStage, MeterError,
    ParamError, Preset, Slot, Stage, StageId, VoiceFx, VoiceFxSettings, VoicePreset, param_info,
};
use nv_ipc::{MeterPoint, VoiceFxOnFault};

/// Maximum frames processed per internal scratch pass (keeps scratch buffers fixed-size).
pub const CHUNK_FRAMES: usize = 1024;

/// A heap-free live DSP update delivered from the engine control loop to a session's audio
/// processing thread over a lock-free ring (`rtrb`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DspUpdate {
    /// Sets one clamped parameter on a channel slot (`None` = currently selected slot).
    SetParam {
        channel: u16,
        param: &'static str,
        value: f32,
        slot: Option<Slot>,
    },
    /// Replaces a channel slot's full [`ChainSettings`] (`None` = currently selected slot).
    SetChain {
        channel: u16,
        settings: ChainSettings,
        slot: Option<Slot>,
    },
    /// Enables or disables channel bypass without modifying A/B slot settings.
    SetBypass { channel: u16, bypass: bool },
    /// Switches click-free between slot A and slot B.
    SelectSlot { channel: u16, slot: Slot },
    /// Copies one slot's settings onto the other.
    CopySlot { channel: u16, from: Slot, to: Slot },
    /// Selects or clears a "Listen to what is removed" stage (monitoring only; never recorded).
    SetListen {
        channel: u16,
        stage: Option<ListenStage>,
    },
    /// Enables or disables Compare (unprocessed latency-aligned monitoring; never recorded).
    SetCompare { channel: u16, on: bool },
    /// How the channels belong together. [`ChannelUse::Linked`] applies every later update of the
    /// first channel to all of them.
    SetChannelUse { channels: ChannelUse },
    /// Updates the mix safety limiter parameters.
    SetMixLimiter { params: LimiterParams },
    /// Sets a channel's voice effect (D17.56), both the recorded one and the one heard in
    /// "Processed, low delay". `mute` keeps the channel silent after a fault.
    SetVoiceFx {
        channel: u16,
        settings: VoiceFxSettings,
        on_fault: VoiceFxOnFault,
        mute: bool,
    },
}

/// Live DSP updates on their way to one session's audio thread. When the ring is full (the audio
/// thread is behind), the newest update per target waits here instead of being dropped, and goes
/// on with the next send or [`DspOutbox::flush`], in order (F11). So the audio thread always ends
/// up with the last value the service sent.
pub struct DspOutbox {
    tx: rtrb::Producer<DspUpdate>,
    pending: Vec<DspUpdate>,
}

impl DspOutbox {
    pub fn new(tx: rtrb::Producer<DspUpdate>) -> Self {
        Self {
            tx,
            pending: Vec::new(),
        }
    }

    /// Queues `update` behind anything still waiting.
    pub fn send(&mut self, update: DspUpdate) {
        if !self.flush() {
            self.hold(update);
        } else if let Err(rtrb::PushError::Full(update)) = self.tx.push(update) {
            self.hold(update);
        }
    }

    /// Moves waiting updates into the ring while it has room. True when nothing waits.
    pub fn flush(&mut self) -> bool {
        let mut sent = 0;
        for &update in &self.pending {
            if self.tx.push(update).is_err() {
                break;
            }
            sent += 1;
        }
        self.pending.drain(..sent);
        self.pending.is_empty()
    }

    /// How many updates wait for room.
    pub fn waiting(&self) -> usize {
        self.pending.len()
    }

    /// Keeps only the newest update per target, at the end, so the order of the last values is
    /// the order they were sent in.
    fn hold(&mut self, update: DspUpdate) {
        self.pending.retain(|p| !p.same_target(&update));
        self.pending.push(update);
    }
}

impl DspUpdate {
    /// True when `other` sets the same thing, so the later one makes the earlier one moot.
    fn same_target(&self, other: &DspUpdate) -> bool {
        use DspUpdate as U;
        match (self, other) {
            (
                U::SetParam {
                    channel: a,
                    param: pa,
                    slot: sa,
                    ..
                },
                U::SetParam {
                    channel: b,
                    param: pb,
                    slot: sb,
                    ..
                },
            ) => a == b && pa == pb && sa == sb,
            (
                U::SetChain {
                    channel: a,
                    slot: sa,
                    ..
                },
                U::SetChain {
                    channel: b,
                    slot: sb,
                    ..
                },
            ) => a == b && sa == sb,
            (U::SetBypass { channel: a, .. }, U::SetBypass { channel: b, .. })
            | (U::SelectSlot { channel: a, .. }, U::SelectSlot { channel: b, .. })
            | (U::SetListen { channel: a, .. }, U::SetListen { channel: b, .. })
            | (U::SetCompare { channel: a, .. }, U::SetCompare { channel: b, .. })
            | (U::SetVoiceFx { channel: a, .. }, U::SetVoiceFx { channel: b, .. }) => a == b,
            (
                U::CopySlot {
                    channel: a,
                    from: fa,
                    to: ta,
                },
                U::CopySlot {
                    channel: b,
                    from: fb,
                    to: tb,
                },
            ) => a == b && fa == fb && ta == tb,
            (U::SetChannelUse { .. }, U::SetChannelUse { .. })
            | (U::SetMixLimiter { .. }, U::SetMixLimiter { .. }) => true,
            _ => false,
        }
    }

    /// Validates and converts a protocol [`Command`] into `(device, DspUpdate)` on the control
    /// thread. Returns `Ok(None)` for lifecycle, recording, and monitor commands.
    pub fn from_command(cmd: &Command) -> Result<Option<(&str, DspUpdate)>, String> {
        match cmd {
            Command::Open { .. }
            | Command::Close { .. }
            | Command::StartRecording { .. }
            | Command::ContinueRecording { .. }
            | Command::PauseRecording { .. }
            | Command::ResumeRecording { .. }
            | Command::StopRecording { .. }
            | Command::RecordMarker { .. }
            | Command::TransmitterDropout { .. }
            | Command::SetAutoPause { .. }
            | Command::ContinueRecordingWithPreroll { .. }
            | Command::PlayEdited { .. }
            | Command::ScrubEdited { .. }
            | Command::PausePlayback
            | Command::ResumePlayback
            | Command::StopPlayback
            | Command::SetMixLimiter { .. }
            | Command::MeasureLoopback { .. }
            | Command::CancelLoopback
            | Command::SoundboardOpen { .. }
            | Command::SoundboardClose
            | Command::SoundboardLoadBank { .. }
            | Command::SoundboardPutPad { .. }
            | Command::SoundboardPlay { .. }
            | Command::SoundboardRelease { .. }
            | Command::SoundboardStop { .. }
            | Command::SoundboardStopAll { .. }
            | Command::SoundboardSetMix { .. }
            | Command::SetMonitor { .. }
            | Command::ResetMonitorFeedback { .. } => Ok(None),
            Command::SetParam {
                device,
                channel,
                param,
                value,
                slot,
            } => {
                let info =
                    param_info(param).ok_or_else(|| format!("unknown DSP parameter {param:?}"))?;
                if !value.is_finite() {
                    return Err(format!("non-finite value for DSP parameter {param:?}"));
                }
                Ok(Some((
                    device.as_str(),
                    DspUpdate::SetParam {
                        channel: *channel,
                        param: info.id,
                        value: info.clamp(*value),
                        slot: slot.map(Into::into),
                    },
                )))
            }
            Command::SetChain {
                device,
                channel,
                settings,
                slot,
            } => {
                let mut clamped = *settings;
                clamped.clamp_all();
                Ok(Some((
                    device.as_str(),
                    DspUpdate::SetChain {
                        channel: *channel,
                        settings: clamped,
                        slot: slot.map(Into::into),
                    },
                )))
            }
            Command::ApplyPreset {
                device,
                channel,
                preset,
                slot,
            } => {
                let mut settings = match preset {
                    PresetTarget::Builtin { preset } => preset.settings(),
                    PresetTarget::Voice { preset } => preset.chain,
                };
                settings.clamp_all();
                Ok(Some((
                    device.as_str(),
                    DspUpdate::SetChain {
                        channel: *channel,
                        settings,
                        slot: slot.map(Into::into),
                    },
                )))
            }
            Command::SetBypass {
                device,
                channel,
                bypass,
            } => Ok(Some((
                device.as_str(),
                DspUpdate::SetBypass {
                    channel: *channel,
                    bypass: *bypass,
                },
            ))),
            Command::SelectSlot {
                device,
                channel,
                slot,
            } => Ok(Some((
                device.as_str(),
                DspUpdate::SelectSlot {
                    channel: *channel,
                    slot: (*slot).into(),
                },
            ))),
            Command::CopySlot {
                device,
                channel,
                from,
                to,
            } => Ok(Some((
                device.as_str(),
                DspUpdate::CopySlot {
                    channel: *channel,
                    from: (*from).into(),
                    to: (*to).into(),
                },
            ))),
            Command::SetListen {
                device,
                channel,
                stage,
            } => Ok(Some((
                device.as_str(),
                DspUpdate::SetListen {
                    channel: *channel,
                    stage: *stage,
                },
            ))),
            Command::SetCompare {
                device,
                channel,
                on,
            } => Ok(Some((
                device.as_str(),
                DspUpdate::SetCompare {
                    channel: *channel,
                    on: *on,
                },
            ))),
            Command::SetChannelUse { device, channels } => Ok(Some((
                device.as_str(),
                DspUpdate::SetChannelUse {
                    channels: *channels,
                },
            ))),
            // The recorder's mix reads these, not the chains.
            Command::SetStripMix { .. } | Command::SetMixFader { .. } => Ok(None),
            Command::SetFollowAudio { .. } | Command::SetVoiceMix { .. } => Ok(None),
            Command::SetVoiceFx {
                device,
                channel,
                settings,
                on_fault,
                mute,
            } => {
                let mut settings = *settings;
                settings.params.clamp_all();
                Ok(Some((
                    device.as_str(),
                    DspUpdate::SetVoiceFx {
                        channel: *channel,
                        settings,
                        on_fault: *on_fault,
                        mute: *mute,
                    },
                )))
            }
        }
    }
}

/// Per-channel DSP processor holding a full-quality [`nv_dsp::AbChain`] (for recording and
/// metering), a zero-latency [`nv_dsp::AbChain`] (`latency() == 0`, no denoiser, zero-lookahead
/// Pop guard) for `ProcessedLowLatency` monitoring, and a bypass state.
///
/// After each A/B chain comes a voice effect (D17.56): `fx` on the recorded path and
/// `monitor_fx` on the low-delay listening path. They run even when the chain is bypassed (a
/// PodMic USB's strip stays off, its voice effect still works) and never touch the raw audio.
/// The effect's latency is not padded into the other channels or the raw track: it is reported
/// ([`Self::fx_latency`], `Report::VoiceFxState`) and written into the take.
#[derive(Debug)]
pub struct ChannelProcessor {
    ab: AbChain,
    monitor_ab: AbChain,
    bypassed: bool,
    fx: VoiceFx,
    monitor_fx: VoiceFx,
    fx_on_fault: VoiceFxOnFault,
    /// Silent after a voice effect fault (until the service sends the effect again).
    fx_mute: bool,
    /// `(recorded, listening)` latency last reported, so a change is reported once.
    fx_reported: (usize, usize),
}

impl ChannelProcessor {
    /// Creates a bypassed-settings (all stages off, 0 dB trim) processor at `sample_rate` Hz.
    pub fn new(sample_rate: u32) -> Self {
        let off = ChainSettings::bypass_all();
        Self {
            ab: AbChain::new(sample_rate, &off, &off),
            monitor_ab: AbChain::new_low_delay(sample_rate, &off, &off),
            bypassed: false,
            fx: VoiceFx::new(sample_rate, VoiceFxSettings::off()),
            monitor_fx: VoiceFx::new(sample_rate, VoiceFxSettings::off()),
            fx_on_fault: VoiceFxOnFault::default(),
            fx_mute: false,
            fx_reported: (0, 0),
        }
    }

    /// Sets the voice effect on both paths, what a fault does, and the fault mute. Never
    /// allocates.
    pub fn set_voice_fx(
        &mut self,
        settings: VoiceFxSettings,
        on_fault: VoiceFxOnFault,
        mute: bool,
    ) {
        self.fx.set_settings(settings);
        self.monitor_fx.set_settings(settings);
        self.fx_on_fault = on_fault;
        self.fx_mute = mute;
    }

    /// The voice effect settings last asked for.
    pub fn voice_fx(&self) -> VoiceFxSettings {
        self.fx.settings()
    }

    /// True while the channel is silent after a voice effect fault.
    pub fn voice_fx_muted(&self) -> bool {
        self.fx_mute
    }

    /// What the voice effect adds on the recorded path now, in samples (0 when fully off).
    pub fn fx_latency(&self) -> usize {
        Stage::latency(&self.fx)
    }

    /// What the voice effect adds to "Processed, low delay" listening now, in samples.
    pub fn monitor_fx_latency(&self) -> usize {
        Stage::latency(&self.monitor_fx)
    }

    /// The voice effect latencies `(recorded, listening)` when they changed since the last
    /// call. Never allocates.
    pub fn take_fx_latency_change(&mut self) -> Option<(usize, usize)> {
        let now = (self.fx_latency(), self.monitor_fx_latency());
        (now != self.fx_reported).then(|| {
            self.fx_reported = now;
            now
        })
    }

    /// A voice effect fault, handled at once: the effect is switched off on both paths and,
    /// with [`VoiceFxOnFault::Mute`], the channel goes silent. Gives the fault and whether the
    /// channel is muted, once. A fault while the effect was off (it cannot sound) is cleared
    /// and not reported. Never allocates.
    pub fn take_fx_fault(&mut self) -> Option<(Fault, bool)> {
        let fault = Stage::fault(&self.fx).or_else(|| Stage::fault(&self.monitor_fx))?;
        Stage::clear_fault(&mut self.fx);
        Stage::clear_fault(&mut self.monitor_fx);
        let was_on = self.fx.settings().is_on() || self.fx.is_running();
        if !was_on {
            return None;
        }
        self.fx.set_settings(VoiceFxSettings::off());
        self.monitor_fx.set_settings(VoiceFxSettings::off());
        if self.fx_on_fault == VoiceFxOnFault::Mute {
            self.fx_mute = true;
        }
        Some((fault, self.fx_mute))
    }

    /// The voice effect of the recorded path (read only).
    pub fn fx(&self) -> &VoiceFx {
        &self.fx
    }

    /// Mutable access to the recorded path's voice effect (tests inject faults with it).
    pub fn fx_mut(&mut self) -> &mut VoiceFx {
        &mut self.fx
    }

    /// The voice effect and the fault mute. A fault mutes from the block it happens in, not from
    /// the next [`Self::take_fx_fault`]: a tick is several blocks, and the plain voice must not
    /// be heard in the rest of them.
    fn after_chain(fx: &mut VoiceFx, on_fault: VoiceFxOnFault, mute: &mut bool, mono: &mut [f32]) {
        let on = fx.settings().is_on() || fx.is_running();
        fx.process(mono);
        if on && on_fault == VoiceFxOnFault::Mute && Stage::fault(fx).is_some() {
            *mute = true;
        }
        if *mute {
            mono.fill(0.0);
        }
    }

    /// Applies `settings` to `slot` (or the currently selected slot when `None`). Never allocates.
    pub fn apply_settings(&mut self, slot: Option<Slot>, settings: &ChainSettings) {
        let target = slot.unwrap_or_else(|| self.ab.selected());
        let mut clamped = *settings;
        clamped.clamp_all();
        self.ab.set_slot(target, &clamped);
        self.monitor_ab.set_slot(target, &clamped);
    }

    /// Applies a built-in [`Preset`] to `slot` (or the currently selected slot when `None`).
    /// Never allocates.
    pub fn apply_preset(&mut self, slot: Option<Slot>, preset: Preset) {
        self.apply_settings(slot, &preset.settings());
    }

    /// Applies a [`VoicePreset`] to `slot` (or the currently selected slot when `None`).
    /// Never allocates.
    pub fn apply_voice_preset(&mut self, slot: Option<Slot>, preset: &VoicePreset) {
        self.apply_settings(slot, &preset.chain);
    }

    /// Sets one parameter by id (`"voice-eq.presence"`), clamped by `nv_dsp`. Never allocates.
    pub fn set_param(
        &mut self,
        slot: Option<Slot>,
        param: &str,
        value: f32,
    ) -> Result<f32, ParamError> {
        let target = slot.unwrap_or_else(|| self.ab.selected());
        let mut settings = *self.ab.slot(target);
        let applied = settings.set(param, value)?;
        self.ab.set_slot(target, &settings);
        self.monitor_ab.set_slot(target, &settings);
        Ok(applied)
    }

    /// Enables or disables channel bypass, resetting the active chain when un-bypassing.
    pub fn set_bypassed(&mut self, bypass: bool) {
        if self.bypassed && !bypass {
            self.ab.chain_mut(self.ab.selected()).reset();
            self.monitor_ab
                .chain_mut(self.monitor_ab.selected())
                .reset();
        }
        self.bypassed = bypass;
    }

    /// True when the channel is bypassed.
    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    /// Switches click-free to `slot` (`Slot::A` or `Slot::B`). Never allocates.
    pub fn select_slot(&mut self, slot: Slot) {
        self.ab.select(slot);
        self.monitor_ab.select(slot);
    }

    /// Copies settings from `from` to `to`. Never allocates.
    pub fn copy_slot(&mut self, from: Slot, to: Slot) {
        self.ab.copy(from, to);
        self.monitor_ab.copy(from, to);
    }

    /// Applies a [`DspUpdate`] without allocating.
    pub fn apply_update(&mut self, update: DspUpdate) {
        match update {
            DspUpdate::SetParam {
                param, value, slot, ..
            } => {
                let _ = self.set_param(slot, param, value);
            }
            DspUpdate::SetChain { settings, slot, .. } => {
                self.apply_settings(slot, &settings);
            }
            DspUpdate::SetBypass { bypass, .. } => {
                self.set_bypassed(bypass);
            }
            DspUpdate::SelectSlot { slot, .. } => {
                self.select_slot(slot);
            }
            DspUpdate::CopySlot { from, to, .. } => {
                self.copy_slot(from, to);
            }
            DspUpdate::SetListen { stage, .. } => {
                self.set_listen(stage);
            }
            DspUpdate::SetCompare { on, .. } => {
                self.set_compare(on);
            }
            DspUpdate::SetVoiceFx {
                settings,
                on_fault,
                mute,
                ..
            } => {
                self.set_voice_fx(settings, on_fault, mute);
            }
            DspUpdate::SetChannelUse { .. } | DspUpdate::SetMixLimiter { .. } => {}
        }
    }

    /// Selects or clears a "Listen to what is removed" stage for monitoring. Never allocates.
    pub fn set_listen(&mut self, stage: Option<ListenStage>) {
        self.ab.set_listen(stage);
        self.monitor_ab.set_listen(stage);
    }

    /// Currently active Listen stage on the audible chain, if any.
    pub fn listen(&self) -> Option<ListenStage> {
        self.ab.chain(self.ab.selected()).listen()
    }

    /// Enables or disables Compare (unprocessed latency-aligned audition) for monitoring.
    /// Never allocates and never modifies recorded audio.
    pub fn set_compare(&mut self, on: bool) {
        self.ab.set_compare(on);
        self.monitor_ab.set_compare(on);
    }

    /// True when Compare is active on this channel.
    pub fn compare(&self) -> bool {
        self.ab.compare()
    }

    /// Processes one mono block in place through the full-quality chain, then the voice
    /// effect. Never allocates.
    pub fn process(&mut self, mono: &mut [f32]) {
        if !self.bypassed {
            self.ab.process(mono);
        }
        Self::after_chain(&mut self.fx, self.fx_on_fault, &mut self.fx_mute, mono);
    }

    /// Processes one mono block in place through the zero-latency monitor chain (no denoiser,
    /// zero-lookahead Pop guard, keeping Trim/HPF/Gate/Compressor/De-esser/EQ/Body/Shine), then
    /// the listening voice effect. Never allocates.
    pub fn process_monitor(&mut self, mono: &mut [f32]) {
        if !self.bypassed {
            self.monitor_ab.process(mono);
        }
        Self::after_chain(
            &mut self.monitor_fx,
            self.fx_on_fault,
            &mut self.fx_mute,
            mono,
        );
    }

    /// Processes one mono block in place identically to [`Self::process`] while writing what the
    /// active Listen stage removes to `listen` (zeroed when Listen is off or bypassed). Never
    /// allocates.
    pub fn process_listen(&mut self, mono: &mut [f32], listen: &mut [f32]) {
        let n = mono.len().min(listen.len());
        if self.bypassed {
            listen[..n].fill(0.0);
        } else {
            self.ab.process_listen(mono, &mut listen[..n]);
        }
        Self::after_chain(&mut self.fx, self.fx_on_fault, &mut self.fx_mute, mono);
    }

    /// Processes one mono block through the zero-latency monitor chain while writing what the
    /// active Listen stage removes to `listen`. Never allocates.
    ///
    /// Listen and Compare audition the strip itself, so the listening voice effect is left out
    /// of `listen`; it still runs on `mono`, so switching back is seamless.
    pub fn process_monitor_listen(&mut self, mono: &mut [f32], listen: &mut [f32]) {
        let n = mono.len().min(listen.len());
        if self.bypassed {
            listen[..n].fill(0.0);
        } else {
            self.monitor_ab.process_listen(mono, &mut listen[..n]);
        }
        Self::after_chain(
            &mut self.monitor_fx,
            self.fx_on_fault,
            &mut self.fx_mute,
            mono,
        );
    }

    /// Currently selected A/B slot.
    pub fn selected_slot(&self) -> Slot {
        self.ab.selected()
    }

    /// True while a click-free A/B crossfade is in progress.
    pub fn is_switching(&self) -> bool {
        self.ab.is_switching()
    }

    /// Active settings of the selected slot.
    pub fn settings(&self) -> &ChainSettings {
        self.ab.settings()
    }

    /// Settings of `slot`.
    pub fn slot_settings(&self, slot: Slot) -> &ChainSettings {
        self.ab.slot(slot)
    }

    /// Underlying full-quality [`AbChain`].
    pub fn ab(&self) -> &AbChain {
        &self.ab
    }

    /// Mutable access to the underlying full-quality [`AbChain`].
    pub fn ab_mut(&mut self) -> &mut AbChain {
        &mut self.ab
    }

    /// Underlying zero-latency monitor [`AbChain`].
    pub fn monitor_ab(&self) -> &AbChain {
        &self.monitor_ab
    }

    /// Active full-quality [`Chain`] for the currently selected slot.
    pub fn chain(&self) -> &Chain {
        self.ab.chain(self.ab.selected())
    }

    /// Active zero-latency monitor [`Chain`] for the currently selected slot.
    pub fn monitor_chain(&self) -> &Chain {
        self.monitor_ab.chain(self.monitor_ab.selected())
    }

    /// [`Chain`] for a specific slot.
    pub fn chain_for(&self, slot: Slot) -> &Chain {
        self.ab.chain(slot)
    }

    /// Active full-chain latency in samples (`0` when bypassed).
    pub fn latency(&self) -> usize {
        if self.bypassed { 0 } else { self.ab.latency() }
    }

    /// Active low-delay monitor latency in samples: the chain (always `0`) plus the listening
    /// voice effect (0 when off, 25 ms while on).
    pub fn monitor_latency(&self) -> usize {
        let chain = if self.bypassed {
            0
        } else {
            self.monitor_ab.latency()
        };
        chain + self.monitor_fx_latency()
    }

    /// First fault on the audible chain, if any.
    pub fn first_fault(&self) -> Option<(StageId, Fault)> {
        self.ab.first_fault()
    }

    /// Clears a fault on both the full-quality and low-delay chains.
    pub fn clear_fault(&mut self, stage: StageId) {
        let active = self.ab.selected();
        self.ab.chain_mut(active).clear_fault(stage);
        let mon_active = self.monitor_ab.selected();
        self.monitor_ab.chain_mut(mon_active).clear_fault(stage);
    }
}

/// Multi-channel audio processor for one open capture: one [`ChannelProcessor`] per channel,
/// a zero-lookahead hard monitor limiter (`-1 dBFS`), and one [`nv_dsp::Meter`] over all channels.
pub struct AudioProcessor {
    rate: u32,
    channels: Vec<ChannelProcessor>,
    /// One per channel: pads the recorded path so every channel comes out equally late.
    align: Vec<Delay>,
    /// One per channel: the unprocessed audio, as late as the processed (see [`Self::raw_aligned`]).
    raw_align: Vec<Delay>,
    /// How late every recorded channel is, in samples.
    recording_latency: usize,
    raw_scratch: Vec<f32>,
    channel_use: ChannelUse,
    monitor_limiter: Limiter,
    meter: Meter,
    last_cpu_pct: f32,
    mono_scratch: Vec<f32>,
    mon_mono_scratch: Vec<f32>,
    listen_scratch: Vec<f32>,
    processed_scratch: Vec<f32>,
    monitor_scratch: Vec<f32>,
}

impl AudioProcessor {
    /// Builds a processor for `channels` interleaved channels at `rate` Hz.
    pub fn new(rate: u32, channels: u16) -> Result<Self, MeterError> {
        let n_ch = usize::from(channels.max(1));
        let meter = Meter::new(rate, channels.max(1))?;
        let mut per_ch = Vec::with_capacity(n_ch);
        for _ in 0..n_ch {
            per_ch.push(ChannelProcessor::new(rate));
        }
        // What the longest chain can take, not what the settings take now: a preset, an A/B switch
        // or a bypass then never moves a channel against the others.
        let recording_latency = per_ch
            .iter()
            .map(|c: &ChannelProcessor| c.chain().max_latency())
            .max()
            .unwrap_or(0);
        let delays = |len: usize| -> Vec<Delay> {
            (0..n_ch)
                .map(|_| {
                    let mut d = Delay::new(recording_latency + 1);
                    d.set_len(len);
                    d
                })
                .collect()
        };
        Ok(Self {
            rate,
            align: delays(0),
            raw_align: delays(recording_latency),
            recording_latency,
            raw_scratch: vec![0.0; CHUNK_FRAMES * n_ch],
            channels: per_ch,
            channel_use: ChannelUse::default(),
            monitor_limiter: Limiter::new_zero_lookahead(rate, n_ch, LimiterParams::default()),
            meter,
            last_cpu_pct: 0.0,
            mono_scratch: vec![0.0; CHUNK_FRAMES],
            mon_mono_scratch: vec![0.0; CHUNK_FRAMES],
            listen_scratch: vec![0.0; CHUNK_FRAMES],
            processed_scratch: vec![0.0; CHUNK_FRAMES * n_ch],
            monitor_scratch: vec![0.0; CHUNK_FRAMES * n_ch],
        })
    }

    /// Updates the low-delay monitor hard limiter parameters (default `-1.0 dBFS` ceiling).
    /// Never allocates.
    pub fn set_mix_limiter(&mut self, params: LimiterParams) {
        self.monitor_limiter.set_params(params);
    }

    /// Access to the zero-lookahead monitor limiter.
    pub fn monitor_limiter(&self) -> &Limiter {
        &self.monitor_limiter
    }

    /// Sample rate in Hz.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Number of channels.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// All channel processors.
    pub fn channels(&self) -> &[ChannelProcessor] {
        &self.channels
    }

    /// One channel processor by zero-based index.
    pub fn channel(&self, idx: usize) -> Option<&ChannelProcessor> {
        self.channels.get(idx)
    }

    /// Mutable access to one channel processor by zero-based index.
    pub fn channel_mut(&mut self, idx: usize) -> Option<&mut ChannelProcessor> {
        self.channels.get_mut(idx)
    }

    /// Applies one [`DspUpdate`] to the addressed channel (out-of-range indices are ignored).
    /// Never allocates.
    pub fn apply_update(&mut self, update: DspUpdate) {
        if let DspUpdate::SetMixLimiter { params } = update {
            self.set_mix_limiter(params);
            return;
        }
        if let DspUpdate::SetChannelUse { channels } = update {
            self.channel_use = channels;
            return;
        }
        let idx = match update {
            DspUpdate::SetParam { channel, .. }
            | DspUpdate::SetChain { channel, .. }
            | DspUpdate::SetBypass { channel, .. }
            | DspUpdate::SelectSlot { channel, .. }
            | DspUpdate::CopySlot { channel, .. }
            | DspUpdate::SetListen { channel, .. }
            | DspUpdate::SetCompare { channel, .. }
            | DspUpdate::SetVoiceFx { channel, .. } => usize::from(channel),
            DspUpdate::SetChannelUse { .. } | DspUpdate::SetMixLimiter { .. } => return,
        };
        if idx == 0 && self.channel_use == ChannelUse::Linked {
            for ch in &mut self.channels {
                ch.apply_update(update);
            }
        } else if let Some(ch) = self.channels.get_mut(idx) {
            ch.apply_update(update);
        }
    }

    /// Dynamic gain reduction readings for channel `idx`, if it exists.
    pub fn channel_reduction(&self, idx: usize) -> Option<nv_dsp::GainReduction> {
        self.channels.get(idx).map(|ch| ch.chain().reduction())
    }

    /// Current mix safety limiter gain reduction in dB (`<= 0.0`).
    pub fn mix_limiter_reduction_db(&self) -> f32 {
        self.monitor_limiter.reduction_db()
    }

    /// Measured DSP processing CPU usage percentage (`0.0..=100.0`).
    pub fn cpu_pct(&self) -> f32 {
        self.last_cpu_pct
    }

    /// Total active DSP latency across the loudest/longest channel in milliseconds (recording path).
    pub fn max_latency_ms(&self) -> f32 {
        let max_samples = self
            .channels
            .iter()
            .map(ChannelProcessor::latency)
            .max()
            .unwrap_or(0);
        max_samples as f32 * 1000.0 / self.rate.max(1) as f32
    }

    /// Total DSP latency on the `ProcessedLowLatency` monitor branch in milliseconds (always `0.0`).
    pub fn monitor_latency_ms(&self) -> f32 {
        let max_samples = self
            .channels
            .iter()
            .map(ChannelProcessor::monitor_latency)
            .max()
            .unwrap_or(0)
            + self.monitor_limiter.latency();
        max_samples as f32 * 1000.0 / self.rate.max(1) as f32
    }

    /// How late every channel is on the recorded path, in samples: always the same, whatever is
    /// switched on, so channels and devices can be summed without combing.
    pub fn recording_latency(&self) -> usize {
        self.recording_latency
    }

    /// Hands `raw` on in chunks, [`Self::recording_latency`] late and otherwise bit for bit, so an
    /// unprocessed track lines up with the processed ones and the mix. Zero heap allocations.
    pub fn raw_aligned(&mut self, raw: &[f32], mut on_chunk: impl FnMut(&[f32])) {
        let n_ch = self.channels.len().max(1);
        for chunk in raw.chunks(CHUNK_FRAMES * n_ch) {
            let out = &mut self.raw_scratch[..chunk.len()];
            out.copy_from_slice(chunk);
            for (c, d) in self.raw_align.iter_mut().enumerate() {
                d.run_interleaved(out, c, n_ch);
            }
            on_chunk(out);
        }
    }

    /// Processes `raw` interleaved frames through per-channel DSP chains into internal scratch and
    /// feeds the meter, leaving `raw` untouched. Zero heap allocations for any input length.
    pub fn process_and_meter(&mut self, raw: &[f32]) {
        self.process_and_meter_with_monitor(raw, |_, _| {});
    }

    /// Like [`Self::process_and_meter`], invoking `on_processed` with each processed interleaved
    /// chunk (`<= CHUNK_FRAMES`) before the scratch buffer is reused. Zero heap allocations.
    pub fn process_and_meter_with(&mut self, raw: &[f32], mut on_processed: impl FnMut(&[f32])) {
        self.process_and_meter_with_monitor(raw, |processed, _| on_processed(processed));
    }

    /// Like [`Self::process_and_meter_with`], also providing a zero-latency low-delay monitor slice
    /// `(processed, monitor)`: `processed` gets the full-quality `Chain` (for recording & metering),
    /// while `monitor` runs through the zero-latency monitor chain (skipping denoiser and using
    /// zero-lookahead Pop guard) and the zero-lookahead hard safety limiter (`-1 dBFS`), or reflects
    /// any active `ListenStage` without affecting `processed`. Zero heap allocations.
    pub fn process_and_meter_with_monitor(
        &mut self,
        raw: &[f32],
        mut on_chunk: impl FnMut(&[f32], &[f32]),
    ) {
        let n_ch = self.channels.len();
        if n_ch == 0 {
            return;
        }
        let total_frames = raw.len() / n_ch;
        if total_frames == 0 {
            return;
        }
        let t0 = std::time::Instant::now();
        let mut start = 0;
        while start < total_frames {
            let frames = (total_frames - start).min(CHUNK_FRAMES);
            let in_slice = &raw[start * n_ch..(start + frames) * n_ch];
            let out_slice = &mut self.processed_scratch[..frames * n_ch];
            let mon_slice = &mut self.monitor_scratch[..frames * n_ch];
            out_slice.copy_from_slice(in_slice);
            mon_slice.copy_from_slice(in_slice);
            process_interleaved_chunk_with_monitor(
                &mut self.channels,
                &mut self.mono_scratch[..frames],
                &mut self.mon_mono_scratch[..frames],
                &mut self.listen_scratch[..frames],
                out_slice,
                mon_slice,
            );
            for (c, (ch, d)) in self.channels.iter().zip(&mut self.align).enumerate() {
                d.set_len(self.recording_latency.saturating_sub(ch.latency()));
                d.run_interleaved(out_slice, c, n_ch);
            }
            if self.channel_use == ChannelUse::OneVoice {
                first_channel_to_all(out_slice, n_ch);
                first_channel_to_all(mon_slice, n_ch);
            }
            self.monitor_limiter.process(mon_slice);
            self.meter.process(out_slice);
            on_chunk(out_slice, mon_slice);
            start += frames;
        }
        let audio_s = total_frames as f64 / f64::from(self.rate.max(1));
        let inst = ((t0.elapsed().as_secs_f64() / audio_s) * 100.0).clamp(0.0, 100.0) as f32;
        self.last_cpu_pct = if self.last_cpu_pct <= 0.0 {
            inst
        } else {
            0.2 * inst + 0.8 * self.last_cpu_pct
        };
    }

    /// Processes `interleaved` frames in place through per-channel DSP chains and feeds the meter.
    /// Zero heap allocations for any input length.
    pub fn process_in_place(&mut self, interleaved: &mut [f32]) {
        let n_ch = self.channels.len();
        if n_ch == 0 {
            return;
        }
        let total_frames = interleaved.len() / n_ch;
        if total_frames == 0 {
            return;
        }
        let t0 = std::time::Instant::now();
        let mut start = 0;
        while start < total_frames {
            let frames = (total_frames - start).min(CHUNK_FRAMES);
            let slice = &mut interleaved[start * n_ch..(start + frames) * n_ch];
            process_interleaved_chunk(&mut self.channels, &mut self.mono_scratch[..frames], slice);
            if self.channel_use == ChannelUse::OneVoice {
                first_channel_to_all(slice, n_ch);
            }
            self.meter.process(slice);
            start += frames;
        }
        let audio_s = total_frames as f64 / f64::from(self.rate.max(1));
        let inst = ((t0.elapsed().as_secs_f64() / audio_s) * 100.0).clamp(0.0, 100.0) as f32;
        self.last_cpu_pct = if self.last_cpu_pct <= 0.0 {
            inst
        } else {
            0.2 * inst + 0.8 * self.last_cpu_pct
        };
    }

    /// Reads raw per-channel meter readings without allocating (empty when no frames arrived).
    pub fn read_meter(&mut self) -> &[nv_dsp::ChannelReading] {
        self.meter.read_raw()
    }

    /// Reads IPC [`MeterPoint`]s since the last read, or `None` when no frames arrived.
    pub fn read_meter_points(&mut self) -> Option<Vec<MeterPoint>> {
        self.meter.read_points()
    }

    /// Resets the meter state without allocating.
    pub fn reset_meter(&mut self) {
        self.meter.reset();
    }
}

/// The other channels' chains still run, so a switch back to separate voices is seamless.
fn first_channel_to_all(interleaved: &mut [f32], n_ch: usize) {
    for frame in interleaved.chunks_exact_mut(n_ch) {
        let first = frame[0];
        frame.fill(first);
    }
}

fn process_interleaved_chunk(
    channels: &mut [ChannelProcessor],
    mono: &mut [f32],
    interleaved: &mut [f32],
) {
    let n_ch = channels.len();
    for (c, ch) in channels.iter_mut().enumerate() {
        if ch.is_bypassed() && !ch.fx().is_running() && !ch.voice_fx_muted() {
            continue;
        }
        for (i, dst) in mono.iter_mut().enumerate() {
            *dst = interleaved[i * n_ch + c];
        }
        ch.process(mono);
        for (i, &src) in mono.iter().enumerate() {
            interleaved[i * n_ch + c] = src;
        }
    }
}

fn process_interleaved_chunk_with_monitor(
    channels: &mut [ChannelProcessor],
    mono: &mut [f32],
    mon_mono: &mut [f32],
    listen: &mut [f32],
    interleaved: &mut [f32],
    monitor: &mut [f32],
) {
    let n_ch = channels.len();
    for (c, ch) in channels.iter_mut().enumerate() {
        for i in 0..mono.len() {
            let s = interleaved[i * n_ch + c];
            mono[i] = s;
            mon_mono[i] = s;
        }
        if ch.is_bypassed() {
            // The strip is bypassed; its voice effect (outside the strip) still runs.
            ch.process(mono);
            let has_listen = ch.listen().is_some() && !ch.compare();
            if !has_listen {
                ch.process_monitor(mon_mono);
            }
            for i in 0..mono.len() {
                let idx = i * n_ch + c;
                interleaved[idx] = mono[i];
                monitor[idx] = if has_listen { 0.0 } else { mon_mono[i] };
            }
            continue;
        }
        // Recording & metering ALWAYS receive the full-quality `Chain::process` output.
        ch.process(mono);
        for (i, &m) in mono.iter().enumerate() {
            interleaved[i * n_ch + c] = m;
        }
        // Monitoring receives the zero-latency low-delay branch (or Compare/Listen output).
        if ch.compare() || ch.listen().is_some() {
            ch.process_monitor_listen(mon_mono, listen);
            for (i, &l) in listen.iter().enumerate() {
                monitor[i * n_ch + c] = l;
            }
        } else {
            ch.process_monitor(mon_mono);
            for (i, &m) in mon_mono.iter().enumerate() {
                monitor[i * n_ch + c] = m;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F11: a full ring keeps the newest value per target instead of dropping it, in order.
    #[test]
    fn a_full_dsp_ring_keeps_the_last_value_per_target() {
        let (tx, mut rx) = rtrb::RingBuffer::<DspUpdate>::new(1);
        let mut out = DspOutbox::new(tx);
        let set = |value: f32| DspUpdate::SetParam {
            channel: 0,
            param: "voice-eq.presence",
            value,
            slot: None,
        };
        out.send(set(1.0)); // fills the ring
        out.send(set(2.0));
        out.send(DspUpdate::SetCompare {
            channel: 0,
            on: true,
        });
        out.send(set(3.0));
        assert_eq!(out.waiting(), 2, "one per target");
        assert_eq!(rx.pop(), Ok(set(1.0)));
        assert!(!out.flush());
        assert_eq!(
            rx.pop(),
            Ok(DspUpdate::SetCompare {
                channel: 0,
                on: true
            })
        );
        assert!(out.flush());
        assert_eq!(rx.pop(), Ok(set(3.0)), "the last value wins");
        assert!(rx.pop().is_err());
        assert_eq!(out.waiting(), 0);
    }
    use crate::SAMPLE_RATE;
    use crate::proto::AbSlot;
    use std::f64::consts::TAU;

    fn sine_interleaved(hz: f64, dbfs: f64, frames: usize, channels: usize) -> Vec<f32> {
        let amp = 10f64.powf(dbfs / 20.0);
        (0..frames)
            .flat_map(|n| {
                let x = (amp * (TAU * hz * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                std::iter::repeat_n(x, channels)
            })
            .collect()
    }

    #[test]
    fn channels_process_independently_and_noise_reduction_is_available_at_48k() {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 2).unwrap();
        assert!(proc.channel(0).unwrap().chain().noise_reduction_available());
        assert!(proc.channel(1).unwrap().chain().noise_reduction_available());

        // Boost channel 0 trim by +6 dB; leave channel 1 at 0 dB.
        proc.apply_update(DspUpdate::SetParam {
            channel: 0,
            param: "trim.gain",
            value: 6.0,
            slot: None,
        });
        // Long enough for the gain to settle behind the recorded path's delay.
        let input = sine_interleaved(1000.0, -20.0, 8192, 2);
        proc.process_and_meter(&input);
        let points = proc.read_meter_points().unwrap();
        assert!((points[0].peak_db + 14.0).abs() < 0.1, "{points:?}");
        assert!((points[1].peak_db + 20.0).abs() < 0.05, "{points:?}");
    }

    #[test]
    fn bypass_preserves_slot_settings_and_passes_audio_untouched() {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        proc.apply_update(DspUpdate::SetParam {
            channel: 0,
            param: "trim.gain",
            value: 6.0,
            slot: Some(Slot::A),
        });
        let raw = sine_interleaved(1000.0, -20.0, 1600, 1);

        proc.apply_update(DspUpdate::SetBypass {
            channel: 0,
            bypass: true,
        });
        let mut out = raw.clone();
        proc.process_in_place(&mut out);
        assert_eq!(out, raw);
        let pts = proc.read_meter_points().unwrap();
        assert!((pts[0].peak_db + 20.0).abs() < 0.05, "{pts:?}");

        // Un-bypass restores the +6 dB trim without losing slot settings.
        proc.apply_update(DspUpdate::SetBypass {
            channel: 0,
            bypass: false,
        });
        let mut out = raw.clone();
        proc.process_in_place(&mut out);
        let pts = proc.read_meter_points().unwrap();
        assert!((pts[0].peak_db + 14.0).abs() < 0.1, "{pts:?}");
    }

    #[test]
    fn ab_switching_is_click_free_across_presets() {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings: Preset::PodcastHost.settings(),
            slot: Some(Slot::A),
        });
        proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings: Preset::Radio.settings(),
            slot: Some(Slot::B),
        });

        let mut buf = sine_interleaved(250.0, -18.0, SAMPLE_RATE as usize / 2, 1);
        // Settle A first.
        proc.process_in_place(&mut buf[..9600]);
        assert_eq!(proc.channel(0).unwrap().selected_slot(), Slot::A);

        // Trigger A -> B switch and process the warmup + crossfade blocks.
        proc.apply_update(DspUpdate::SelectSlot {
            channel: 0,
            slot: Slot::B,
        });
        assert_eq!(proc.channel(0).unwrap().selected_slot(), Slot::B);
        assert!(proc.channel(0).unwrap().is_switching());

        let rest = &mut buf[9600..];
        let mut prev = 0.0f32;
        let mut max_step = 0.0f32;
        for (idx, chunk) in rest.chunks_mut(256).enumerate() {
            proc.process_in_place(chunk);
            if idx > 0 {
                for &s in chunk.iter() {
                    max_step = max_step.max((s - prev).abs());
                    prev = s;
                }
            } else if let Some(&last) = chunk.last() {
                prev = last;
            }
        }
        assert!(!proc.channel(0).unwrap().is_switching());
        // A click would produce a large sample-to-sample discontinuity; smooth crossfade stays bounded.
        assert!(max_step < 0.08, "unexpected click step {max_step}");
    }

    #[test]
    fn command_conversion_validates_params_and_clamps_voice_presets() {
        let bad = Command::SetParam {
            device: "d".into(),
            channel: 0,
            param: "no.such.param".into(),
            value: 1.0,
            slot: None,
        };
        assert!(DspUpdate::from_command(&bad).is_err());

        let nan = Command::SetParam {
            device: "d".into(),
            channel: 0,
            param: "trim.gain".into(),
            value: f32::NAN,
            slot: None,
        };
        assert!(DspUpdate::from_command(&nan).is_err());

        let mut vp = Preset::Radio.to_voice_preset();
        vp.chain.trim_db = 999.0;
        let apply = Command::ApplyPreset {
            device: "d".into(),
            channel: 0,
            preset: PresetTarget::Voice {
                preset: Box::new(vp),
            },
            slot: Some(AbSlot::B),
        };
        let (_, upd) = DspUpdate::from_command(&apply).unwrap().unwrap();
        match upd {
            DspUpdate::SetChain {
                settings,
                slot: Some(Slot::B),
                ..
            } => {
                assert!(settings.trim_db <= 24.0);
            }
            other => panic!("unexpected update: {other:?}"),
        }
    }

    /// Noise-like and never repeating, so a delayed copy shows as correlation at its delay only.
    fn noise(frames: usize, n_ch: usize) -> Vec<f32> {
        let mut x = 0x1234_5678u32;
        (0..frames)
            .flat_map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                std::iter::repeat_n((x as f32 / u32::MAX as f32 - 0.5) * 0.2, n_ch)
            })
            .collect()
    }

    /// The metallic voice (Dec 2026): a receiver in Merged mode sends the same voice on both
    /// channels, one had a preset, and the mix held the voice twice, 25 ms apart.
    #[test]
    fn channels_with_different_chains_come_out_in_step_so_their_sum_does_not_comb() {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 3).unwrap();
        // Pop guard and noise reduction (the stages that take time) on, but doing next to nothing.
        let mut late = ChainSettings::bypass_all();
        late.set_enabled(StageId::PopGuard, true);
        late.set_enabled(StageId::NoiseReduction, true);
        late.noise_reduction.params.amount_pct = 0.0;
        proc.apply_update(DspUpdate::SetChain {
            channel: 1,
            settings: late,
            slot: None,
        });
        proc.channel_mut(2).unwrap().set_bypassed(true);
        let lag = proc.recording_latency();
        assert_eq!(lag, 1_200, "5 ms pop guard and 20 ms noise reduction");

        let frames = 48_000;
        let input = noise(frames, 3);
        let (mut raw, mut out) = (Vec::new(), Vec::new());
        for block in input.chunks(3 * 700) {
            proc.raw_aligned(block, |r| raw.extend_from_slice(r));
            proc.process_and_meter_with_monitor(block, |p, _| out.extend_from_slice(p));
        }
        assert_eq!((raw.len(), out.len()), (input.len(), input.len()));
        let ch =
            |v: &[f32], c: usize| -> Vec<f32> { v.iter().skip(c).step_by(3).copied().collect() };
        let dry = ch(&input, 0);
        // Unprocessed and bypassed channels, and the raw track, are the input bit for bit, `lag` late.
        for (what, v) in [
            ("off", ch(&out, 0)),
            ("bypassed", ch(&out, 2)),
            ("raw", ch(&raw, 0)),
        ] {
            assert!(v[..lag].iter().all(|s| *s == 0.0), "{what}");
            assert!(v[lag..] == dry[..frames - lag], "{what} is not in step");
        }
        // The processed channel lines up with them, and nothing is left 25 ms away from it.
        let sum: Vec<f32> = ch(&out, 0)
            .iter()
            .zip(ch(&out, 1))
            .map(|(a, b)| a + b)
            .collect();
        let corr = |at: usize| -> f64 {
            sum[at..]
                .iter()
                .zip(&dry)
                .map(|(a, b)| f64::from(*a) * f64::from(*b))
                .sum()
        };
        let voice = corr(lag);
        assert!(voice > 0.0);
        for echo in [0, 2 * lag] {
            let db = 20.0 * (corr(echo).abs() / voice).log10();
            assert!(db < -20.0, "an echo of {db:.1} dB, {lag} samples away");
        }
    }

    /// Merged counts as one voice: a preset on the first channel is heard on both, recorded and
    /// monitored, exactly as it sounds alone. Split leaves the second channel to itself.
    #[test]
    fn one_voice_gives_every_channel_the_first_ones_sound() {
        nv_dsp::prepare_audio_thread();
        let run = |n_ch: usize, channels: ChannelUse| -> (Vec<f32>, Vec<f32>) {
            let mut proc = AudioProcessor::new(SAMPLE_RATE, n_ch as u16).unwrap();
            proc.apply_update(DspUpdate::SetChannelUse { channels });
            proc.apply_update(DspUpdate::SetChain {
                channel: 0,
                settings: Preset::YoutubeNarration.settings(),
                slot: None,
            });
            let (mut rec, mut mon) = (Vec::new(), Vec::new());
            proc.process_and_meter_with_monitor(&noise(24_000, n_ch), |p, m| {
                rec.extend_from_slice(p);
                mon.extend_from_slice(m);
            });
            (rec, mon)
        };
        let ch =
            |v: &[f32], c: usize| -> Vec<f32> { v.iter().skip(c).step_by(2).copied().collect() };
        let (alone, _) = run(1, ChannelUse::Separate);
        let (rec, mon) = run(2, ChannelUse::OneVoice);
        assert!(ch(&rec, 0) == alone && ch(&rec, 1) == alone);
        assert!(ch(&mon, 0) == ch(&mon, 1));
        let (rec, mon) = run(2, ChannelUse::Separate);
        assert!(ch(&rec, 0) == alone && ch(&rec, 1) != alone);
        assert!(ch(&mon, 0) != ch(&mon, 1));
        // A stereo microphone: its one strip shapes both sides.
        let (rec, mon) = run(2, ChannelUse::Linked);
        assert!(ch(&rec, 0) == alone && ch(&rec, 1) == alone);
        assert!(ch(&mon, 0) == ch(&mon, 1));
    }

    #[test]
    fn low_delay_monitor_branch_has_zero_latency_and_hard_limits_while_recording_keeps_full_chain()
    {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        let mut settings = Preset::Radio.settings();
        for id in StageId::CHAIN {
            settings.set_enabled(id, true);
        }
        settings.trim_db = 18.0; // Push peak well above -1 dBFS so monitor hard limiter must clamp.
        proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings,
            slot: None,
        });

        // Full chain keeps 20 ms denoiser + 5 ms pop guard = 25 ms; monitor branch is 0 ms.
        assert!((proc.max_latency_ms() - 25.0).abs() < 0.1);
        assert_eq!(proc.monitor_latency_ms(), 0.0);
        assert_eq!(proc.channel(0).unwrap().monitor_latency(), 0);
        assert!(proc.channel(0).unwrap().monitor_chain().is_low_delay());

        let input = sine_interleaved(1000.0, -6.0, 480, 1);
        let mut recorded = Vec::new();
        let mut monitored = Vec::new();
        proc.process_and_meter_with_monitor(&input, |p, m| {
            recorded.extend_from_slice(p);
            monitored.extend_from_slice(m);
        });

        // First 480 samples of recorded output are still inside the 1200-sample denoiser+popguard delay -> 0.
        assert!(recorded.iter().all(|&s| s == 0.0));
        // Monitor output arrives immediately (zero latency) and never exceeds -1 dBFS.
        assert!(monitored[100..].iter().any(|&s| s.abs() > 0.1));
        let ceil = nv_dsp::db_to_lin(-1.0) + 1e-6;
        let max_mon = monitored.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(
            max_mon <= ceil,
            "monitor hard limiter let {max_mon} exceed -1 dBFS ({ceil})"
        );
    }

    #[test]
    fn compare_mode_auditions_unprocessed_monitor_without_changing_recorded_audio() {
        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        let mut settings = Preset::Radio.settings();
        for id in StageId::CHAIN {
            settings.set_enabled(id, true);
        }
        settings.trim_db = -12.0; // Distinct gain shift vs unprocessed bypass.
        proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings,
            slot: None,
        });

        let input = sine_interleaved(1000.0, -12.0, 960, 1);

        // Baseline: Compare off.
        let mut rec_normal = Vec::new();
        proc.process_and_meter_with_monitor(&input, |p, _| rec_normal.extend_from_slice(p));

        // Reset processor with identical settings and Compare ON.
        let mut proc_cmp = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        proc_cmp.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings,
            slot: None,
        });
        proc_cmp.apply_update(DspUpdate::SetCompare {
            channel: 0,
            on: true,
        });
        assert!(proc_cmp.channel(0).unwrap().compare());

        let mut rec_compare = Vec::new();
        let mut mon_compare = Vec::new();
        proc_cmp.process_and_meter_with_monitor(&input, |p, m| {
            rec_compare.extend_from_slice(p);
            mon_compare.extend_from_slice(m);
        });

        // Recorded track output MUST be bit-for-bit identical whether Compare is on or off.
        assert_eq!(rec_normal, rec_compare);
        // Unprocessed monitor carries full -12 dBFS amplitude (> 0.2), whereas processed trim=-12 dB
        // attenuated recorded output significantly below 0.1.
        let mon_peak = mon_compare.iter().fold(0.0f32, |a, b| a.max(b.abs()));
        let rec_peak = rec_compare.iter().fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(
            mon_peak > 0.2 && rec_peak < 0.15,
            "mon={mon_peak} rec={rec_peak}"
        );
        assert!(proc_cmp.cpu_pct() >= 0.0);
        assert!(proc_cmp.mix_limiter_reduction_db() <= 0.0);
    }

    // ----- Voice effects (D17.56, VX3) -----

    fn fnv(samples: &[f32]) -> u64 {
        samples.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, s| {
            (h ^ u64::from(s.to_bits())).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// Runs `ticks` blocks of a 150 Hz voice-like tone through `proc`, as the engine's pump
    /// does: the raw track first, then processed and listening. Gives the three streams.
    fn run_tracks(proc: &mut AudioProcessor, ticks: usize) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        let (mut raw, mut processed, mut monitor) = (Vec::new(), Vec::new(), Vec::new());
        let n_ch = proc.channel_count();
        for t in 0..ticks {
            let block: Vec<f32> = (0..1600)
                .flat_map(|i| {
                    let n = (t * 1600 + i) as f64;
                    let x = (0.2 * (TAU * 150.0 * n / f64::from(SAMPLE_RATE)).sin()
                        + 0.05 * (TAU * 450.0 * n / f64::from(SAMPLE_RATE)).sin())
                        as f32;
                    std::iter::repeat_n(x, n_ch)
                })
                .collect();
            proc.raw_aligned(&block, |r| raw.extend_from_slice(r));
            proc.process_and_meter_with_monitor(&block, |p, m| {
                processed.extend_from_slice(p);
                monitor.extend_from_slice(m);
            });
        }
        (raw, processed, monitor)
    }

    fn robot(channel: u16) -> DspUpdate {
        DspUpdate::SetVoiceFx {
            channel,
            settings: nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Robot),
            on_fault: VoiceFxOnFault::Mute,
            mute: false,
        }
    }

    #[test]
    fn a_voice_effect_changes_processed_and_listening_but_never_the_raw_track() {
        let mut plain = AudioProcessor::new(SAMPLE_RATE, 2).unwrap();
        let mut fx = AudioProcessor::new(SAMPLE_RATE, 2).unwrap();
        fx.apply_update(robot(0));
        let (raw_a, proc_a, mon_a) = run_tracks(&mut plain, 20);
        let (raw_b, proc_b, mon_b) = run_tracks(&mut fx, 20);
        // Raw: bit for bit the same, effect or not (checksum and samples).
        assert_eq!(fnv(&raw_a), fnv(&raw_b));
        assert_eq!(raw_a, raw_b);
        // Processed and listening: channel 0 changed, channel 1 (no effect) bit for bit equal.
        let ch = |v: &[f32], c: usize| v.iter().skip(c).step_by(2).copied().collect::<Vec<_>>();
        assert_ne!(fnv(&ch(&proc_a, 0)), fnv(&ch(&proc_b, 0)));
        assert_ne!(fnv(&ch(&mon_a, 0)), fnv(&ch(&mon_b, 0)));
        assert_eq!(ch(&proc_a, 1), ch(&proc_b, 1));
        assert_eq!(ch(&mon_a, 1), ch(&mon_b, 1));
        // Off: the processed path is the plain one again, bit for bit (after the fade).
        let mut off = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        let mut none = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        off.apply_update(robot(0));
        run_tracks(&mut off, 10);
        off.apply_update(DspUpdate::SetVoiceFx {
            channel: 0,
            settings: nv_dsp::VoiceFxSettings::off(),
            on_fault: VoiceFxOnFault::Mute,
            mute: false,
        });
        run_tracks(&mut off, 2);
        // The same blocks in the same order (the alignment delay carries the last ones).
        run_tracks(&mut none, 10);
        run_tracks(&mut none, 2);
        let (_, p_off, _) = run_tracks(&mut off, 3);
        let (_, p_none, _) = run_tracks(&mut none, 3);
        assert_eq!(p_off, p_none);
    }

    #[test]
    fn the_voice_effect_latency_is_reported_on_both_paths_and_only_when_it_changes() {
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        let fx_frames = nv_dsp::VoiceFx::latency_for(SAMPLE_RATE);
        assert_eq!(fx_frames, 1200, "25 ms at 48 kHz");
        assert_eq!(proc.channel_mut(0).unwrap().take_fx_latency_change(), None);
        assert_eq!(proc.monitor_latency_ms(), 0.0);
        proc.apply_update(robot(0));
        let ch = proc.channel_mut(0).unwrap();
        assert_eq!(ch.fx_latency(), fx_frames);
        assert_eq!(ch.monitor_latency(), fx_frames, "listening hears it too");
        assert_eq!(
            ch.latency(),
            ch.chain().latency(),
            "the chain's latency is apart"
        );
        assert_eq!(ch.take_fx_latency_change(), Some((fx_frames, fx_frames)));
        assert_eq!(ch.take_fx_latency_change(), None, "once");
        assert!((proc.monitor_latency_ms() - 25.0).abs() < 0.01);
        proc.apply_update(DspUpdate::SetVoiceFx {
            channel: 0,
            settings: nv_dsp::VoiceFxSettings::off(),
            on_fault: VoiceFxOnFault::Mute,
            mute: false,
        });
        // Still fading out: the latency holds until the stage is fully off.
        assert_eq!(proc.channel(0).unwrap().fx_latency(), fx_frames);
        run_tracks(&mut proc, 2);
        let ch = proc.channel_mut(0).unwrap();
        assert_eq!(ch.fx_latency(), 0);
        assert_eq!(ch.take_fx_latency_change(), Some((0, 0)));
    }

    #[test]
    fn a_voice_effect_runs_on_a_strip_that_is_all_off_or_bypassed() {
        // A PodMic USB's strip stays all off (D17.6); its voice effect works (D17.56).
        for bypass in [false, true] {
            let mut plain = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
            let mut fx = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
            for p in [&mut plain, &mut fx] {
                p.apply_update(DspUpdate::SetBypass { channel: 0, bypass });
            }
            fx.apply_update(robot(0));
            let (raw_a, proc_a, mon_a) = run_tracks(&mut plain, 10);
            let (raw_b, proc_b, mon_b) = run_tracks(&mut fx, 10);
            assert_eq!(raw_a, raw_b);
            assert_ne!(proc_a, proc_b, "bypass={bypass}");
            assert_ne!(mon_a, mon_b, "bypass={bypass}");
        }
    }

    #[test]
    fn a_voice_effect_fault_mutes_the_channel_or_plays_the_plain_voice() {
        for on_fault in [VoiceFxOnFault::Mute, VoiceFxOnFault::PlainVoice] {
            let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
            proc.apply_update(DspUpdate::SetVoiceFx {
                channel: 0,
                settings: nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Deeper),
                on_fault,
                mute: false,
            });
            run_tracks(&mut proc, 3);
            // The chain before it never lets NaN through, so the fault is put in directly.
            let ch = proc.channel_mut(0).unwrap();
            let mut bad = [0.1, f32::NAN, 0.1];
            ch.fx_mut().process(&mut bad);
            let (_, muted) = ch.take_fx_fault().expect("a fault while on is reported");
            assert_eq!(muted, on_fault == VoiceFxOnFault::Mute);
            assert!(ch.take_fx_fault().is_none(), "reported once");
            assert!(!ch.voice_fx().is_on(), "switched off");
            run_tracks(&mut proc, 2);
            let (_, processed, monitor) = run_tracks(&mut proc, 3);
            let peak = |v: &[f32]| v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            match on_fault {
                VoiceFxOnFault::Mute => {
                    assert_eq!(peak(&processed), 0.0);
                    assert_eq!(peak(&monitor), 0.0);
                }
                VoiceFxOnFault::PlainVoice => {
                    assert!(peak(&processed) > 0.1, "{}", peak(&processed));
                    assert!(peak(&monitor) > 0.1);
                }
            }
            // The service sends the effect again without the mute: the voice is back.
            proc.apply_update(DspUpdate::SetVoiceFx {
                channel: 0,
                settings: nv_dsp::VoiceFxSettings::off(),
                on_fault,
                mute: false,
            });
            let (_, processed, _) = run_tracks(&mut proc, 2);
            assert!(peak(&processed) > 0.1);
        }
        // A fault while off cannot sound: cleared, not reported.
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
        let ch = proc.channel_mut(0).unwrap();
        let mut bad = [f32::NAN];
        ch.fx_mut().process(&mut bad);
        assert!(ch.take_fx_fault().is_none());
        assert!(ch.fx().fault().is_none());
    }

    #[test]
    fn voice_fx_commands_convert_with_clamped_values_and_link_like_the_rest() {
        let mut settings = nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Custom);
        settings.params.pitch_st = 99.0;
        let cmd = Command::SetVoiceFx {
            device: "d".into(),
            channel: 1,
            settings,
            on_fault: VoiceFxOnFault::PlainVoice,
            mute: true,
        };
        let Ok(Some((
            "d",
            DspUpdate::SetVoiceFx {
                channel,
                settings,
                on_fault,
                mute,
            },
        ))) = DspUpdate::from_command(&cmd)
        else {
            panic!("converts");
        };
        assert_eq!(channel, 1);
        assert_eq!(settings.params.pitch_st, 12.0);
        assert_eq!(on_fault, VoiceFxOnFault::PlainVoice);
        assert!(mute);
        // Linked channels follow the first one.
        let mut proc = AudioProcessor::new(SAMPLE_RATE, 2).unwrap();
        proc.apply_update(DspUpdate::SetChannelUse {
            channels: ChannelUse::Linked,
        });
        proc.apply_update(robot(0));
        assert!(proc.channel(1).unwrap().voice_fx().is_on());
        // A full ring keeps the newest effect per channel.
        let (tx, mut rx) = rtrb::RingBuffer::<DspUpdate>::new(1);
        let mut out = DspOutbox::new(tx);
        out.send(robot(0));
        out.send(robot(1));
        out.send(robot(1));
        assert_eq!(out.waiting(), 1);
        assert!(rx.pop().is_ok());
    }

    /// A fault in the first block of a tick must not let the plain voice through in the blocks
    /// after it, before the engine has looked for faults (D17.56: the channel is muted).
    #[test]
    fn a_fault_with_mute_never_leaks_the_plain_voice_in_the_same_tick() {
        for on_fault in [VoiceFxOnFault::Mute, VoiceFxOnFault::PlainVoice] {
            let mut proc = AudioProcessor::new(SAMPLE_RATE, 1).unwrap();
            proc.apply_update(DspUpdate::SetVoiceFx {
                channel: 0,
                settings: nv_dsp::VoiceFxSettings::effect(nv_dsp::VoiceEffect::Disguise),
                on_fault,
                mute: false,
            });
            run_tracks(&mut proc, 5);
            let ch = proc.channel_mut(0).unwrap();
            // Straight into the effect: the chain before it never lets NaN through.
            ch.fx_mut().process(&mut [0.1, f32::NAN, 0.1]);
            let mut leaked = 0.0f32;
            for _ in 0..3 {
                let mut block = vec![0.2f32; CHUNK_FRAMES];
                let mut heard = vec![0.2f32; CHUNK_FRAMES];
                ch.process(&mut block);
                ch.process_monitor(&mut heard);
                leaked = block
                    .iter()
                    .chain(&heard)
                    .fold(leaked, |m, x| m.max(x.abs()));
            }
            if on_fault == VoiceFxOnFault::Mute {
                assert_eq!(leaked, 0.0, "the plain voice came through");
            } else {
                assert!(leaked > 0.1);
            }
            let (_, muted) = ch.take_fx_fault().expect("still reported");
            assert_eq!(muted, on_fault == VoiceFxOnFault::Mute);
        }
    }
}
