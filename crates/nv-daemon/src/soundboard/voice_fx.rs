//! "Voice effect" pads (D17.56, VX8): a pad that switches a voice effect on and off.
//!
//! The pad makes no sound and never touches the soundboard engine: pressing it is a
//! `voice-fx-set` ([`Service::voice_fx_set`]) made with the identity of whoever pressed it, so
//! every limit of voice effects holds for a pad too (the assistant cannot switch an effect on or
//! change one while a recording runs, nor while "Norse Voice Mix" is on unless the person allowed
//! it). Switching an effect off is always allowed.
//!
//! * **Toggle:** a press switches the pad's effect on (at its amount, on its channel or on every
//!   channel); a press while that effect is on switches it off.
//! * **Hold:** a press remembers what each channel had (on or off, effect, amount, values) and
//!   switches the effect on. A release ([`Request::SoundboardStop`] for the pad) puts back exactly
//!   what was there, but leaves a channel alone that the person changed meanwhile, as
//!   `norse-voice-ctl voice-fx hold-stop` does. If putting it back is refused (the assistant
//!   released a hold that restores an effect while a recording runs), the effect is switched off:
//!   a lost or refused release never leaves an effect stuck on.
//! * **State.** The service does not keep "this pad is on" of its own: a pad is on when the
//!   effect it names is on, so a pad also shows an effect that was switched on in the Live tab,
//!   the tray or the command line. [`Service::soundboard_fx_refresh`] works that out after every
//!   voice effect change and puts the pads in the soundboard status as playing pads.
//! * **Stop all** releases held pads (it returns a hold to what was there) and leaves toggled
//!   effects as they are: it stops sound, and "All effects off" in the Live tab is the switch for
//!   effects.

use super::{SoundboardState, err};
use crate::service::{Service, lock};
use nv_ipc::{
    Event, Response, SoundboardActivePad, SoundboardPad, SoundboardPadTint, SoundboardPlayMode,
    SoundboardVoiceFx, StudioCaller, VoiceFxChannel, VoiceFxStatus,
};
use nv_soundboard::{
    Bank, BankStore, MAX_PADS_PER_BANK, Pad, PlayMode, VoiceFxPad, validate_id, validate_name,
};
use std::collections::BTreeMap;
use std::time::Instant;

/// A voice effect pad whose effect is on now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FxVoice {
    pub bank_id: String,
    pub pad_id: String,
    pub label: String,
    pub mode: PlayMode,
}

impl FxVoice {
    pub(super) fn to_ipc(&self) -> SoundboardActivePad {
        SoundboardActivePad {
            bank_id: self.bank_id.clone(),
            pad_id: self.pad_id.clone(),
            label: self.label.clone(),
            cue_only: false,
            position_ms: 0,
            duration_ms: None,
            remaining_ms: None,
            by: StudioCaller::User,
        }
    }
}

/// What one channel had before a hold, and the effect the hold switched on.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HeldChannel {
    was_on: bool,
    was_effect: Option<String>,
    was_custom: Option<String>,
    was_amount: f32,
    was_params: BTreeMap<String, f32>,
}

/// A pad held down: what each of its channels had before.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FxHold {
    pub bank_id: String,
    pub pad_id: String,
    /// The pad's effect (a ready-made id or a saved effect's id).
    effect: String,
    channels: BTreeMap<String, HeldChannel>,
}

impl SoundboardState {
    /// The banks as saved, without making a default board the way `load_banks` does.
    pub(super) fn banks_quiet(&self) -> Vec<Bank> {
        match &self.config.banks_dir {
            Some(dir) => BankStore::new(dir).list().unwrap_or_default(),
            None => self.memory_banks.clone(),
        }
    }

    /// The voice effect pad `pad_id` of `bank_id` (or of the active or first bank), when it is one.
    pub(super) fn fx_pad(&self, bank_id: Option<&str>, pad_id: &str) -> Option<(String, Pad)> {
        let banks = self.banks_quiet();
        let bank = match bank_id {
            Some(id) => banks.into_iter().find(|b| b.id == id),
            None => {
                let wanted = self.active_bank_id.clone();
                let first = banks.first().map(|b| b.id.clone());
                let id = wanted.or(first)?;
                banks.into_iter().find(|b| b.id == id)
            }
        }?;
        let pad = bank.pads.into_iter().find(|p| p.id == pad_id)?;
        pad.is_voice_fx().then_some((bank.id, pad))
    }

    /// Voice effect pads that are held or on, by pad id (any bank).
    pub(super) fn fx_pad_active(&self, pad_id: &str) -> bool {
        self.fx_voices.iter().any(|v| v.pad_id == pad_id)
            || self.fx_holds.iter().any(|h| h.pad_id == pad_id)
    }
}

/// True when `ch` runs `effect` now: a ready-made id, or a saved effect's id (which the channel
/// reports as `"custom"` with the saved id in `custom`).
fn channel_has(ch: &VoiceFxChannel, effect: &str) -> bool {
    ch.on
        && (ch.effect.as_deref() == Some(effect)
            || (ch.effect.as_deref() == Some("custom") && ch.custom.as_deref() == Some(effect)))
}

/// The channels a pad works on: its own channel, or every channel.
fn targets<'a>(status: &'a VoiceFxStatus, fx: &VoiceFxPad) -> Vec<&'a VoiceFxChannel> {
    status
        .channels
        .iter()
        .filter(|c| fx.channel.as_ref().is_none_or(|w| *w == c.channel))
        .collect()
}

/// The effect of a pad is on: it works on at least one channel, and all of them run it.
fn pad_is_on(status: &VoiceFxStatus, fx: &VoiceFxPad) -> bool {
    let t = targets(status, fx);
    !t.is_empty() && t.iter().all(|c| channel_has(c, &fx.effect))
}

/// The `voice-fx-set` fields that bring a channel back as a hold found it.
fn restore_parts(h: &HeldChannel) -> (Option<String>, Option<f32>, BTreeMap<String, f32>) {
    match (h.was_effect.as_deref(), &h.was_custom) {
        (None, _) => (None, None, BTreeMap::new()),
        (Some("custom"), Some(saved)) => (Some(saved.clone()), None, BTreeMap::new()),
        // The person's own values: "custom" keeps what is there, then the old values go on top.
        (Some("custom"), None) => (Some("custom".into()), None, h.was_params.clone()),
        (Some(e), _) => (Some(e.to_owned()), Some(h.was_amount), BTreeMap::new()),
    }
}

fn is_error(r: &Response) -> Option<String> {
    match r {
        Response::Error { message } => Some(message.clone()),
        _ => None,
    }
}

impl Service {
    /// The voice effects as the service has them now (the pad's source of truth).
    fn fx_status(&self) -> VoiceFxStatus {
        self.voice_fx_status_now(None)
    }

    /// Works out which voice effect pads are on now. True when that changed.
    pub(crate) fn soundboard_fx_refresh(&self) -> bool {
        if !self.experimental().voice_fx {
            return false;
        }
        let banks = lock(&self.soundboard().state).banks_quiet();
        let fx_pads: Vec<(&Bank, &Pad)> = banks
            .iter()
            .flat_map(|b| b.pads.iter().map(move |p| (b, p)))
            .filter(|(_, p)| p.is_voice_fx())
            .collect();
        let voices: Vec<FxVoice> = if fx_pads.is_empty() {
            Vec::new()
        } else {
            let status = self.fx_status();
            fx_pads
                .into_iter()
                .filter(|(_, p)| p.voice_fx.as_ref().is_some_and(|f| pad_is_on(&status, f)))
                .map(|(b, p)| FxVoice {
                    bank_id: b.id.clone(),
                    pad_id: p.id.clone(),
                    label: p.label.clone(),
                    mode: p.mode,
                })
                .collect()
        };
        let mut st = lock(&self.soundboard().state);
        if st.fx_voices == voices {
            return false;
        }
        st.fx_voices = voices;
        true
    }

    /// After a voice effect or a pad changed: refreshes and tells the clients when a pad's state
    /// changed. Call it with no lock held.
    pub(crate) fn soundboard_fx_changed(&self) {
        if !self.soundboard_fx_refresh() {
            return;
        }
        let status = self.fx_snapshot();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// The soundboard status, without probing PipeWire (a voice effect pad needs no audio).
    fn fx_snapshot(&self) -> nv_ipc::SoundboardStatus {
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let mut st = lock(&self.soundboard().state);
        let now = Instant::now();
        st.prune_finished_voices(now);
        st.status_snapshot(available, reason, recording_soundboard, now)
    }

    fn fx_answer(&self) -> Response {
        self.soundboard_fx_changed();
        Response::SoundboardStatus {
            status: self.fx_snapshot(),
        }
    }

    /// A voice effect pad was pressed (`SoundboardPlay`).
    pub(super) fn soundboard_fx_press(
        &self,
        bank_id: &str,
        pad: &Pad,
        by: StudioCaller,
    ) -> Response {
        let Some(fx) = pad.voice_fx.as_ref() else {
            return err("That pad is not a voice effect pad.");
        };
        let status = self.fx_status();
        let tg = targets(&status, fx);
        if tg.is_empty() {
            return err(match &fx.channel {
                Some(c) => format!(
                    "The voice effect pad {:?} works on the channel {c:?}, which is not \
                     connected now.",
                    pad.label
                ),
                None => "There is no microphone channel to put a voice effect on.".to_owned(),
            });
        }
        let on = pad_is_on(&status, fx);
        match pad.mode {
            PlayMode::Hold => self.fx_hold_start(bank_id, pad, fx, &status, by),
            _ => {
                let r = if on {
                    self.voice_fx_set(
                        fx.channel.as_deref(),
                        None,
                        None,
                        &BTreeMap::new(),
                        Some(false),
                        by,
                    )
                } else {
                    self.voice_fx_set(
                        fx.channel.as_deref(),
                        Some(&fx.effect),
                        Some(fx.amount),
                        &BTreeMap::new(),
                        Some(true),
                        by,
                    )
                };
                if let Some(message) = is_error(&r) {
                    return err(message);
                }
                self.fx_answer()
            }
        }
    }

    /// Hold: remember what each channel had, then switch the effect on.
    fn fx_hold_start(
        &self,
        bank_id: &str,
        pad: &Pad,
        fx: &VoiceFxPad,
        status: &VoiceFxStatus,
        by: StudioCaller,
    ) -> Response {
        let tg = targets(status, fx);
        let still_held = {
            let st = lock(&self.soundboard().state);
            st.fx_holds
                .iter()
                .find(|h| h.bank_id == bank_id && h.pad_id == pad.id)
                .cloned()
        };
        // A repeated press while the hold is in force keeps the first memory, so a key repeat
        // never makes "on" look like the old state.
        let mut channels: BTreeMap<String, HeldChannel> = BTreeMap::new();
        for c in &tg {
            let kept = still_held
                .as_ref()
                .filter(|h| channel_has(c, &h.effect))
                .and_then(|h| h.channels.get(&c.channel));
            channels.insert(
                c.channel.clone(),
                kept.cloned().unwrap_or_else(|| HeldChannel {
                    was_on: c.on,
                    was_effect: c.effect.clone(),
                    was_custom: c.custom.clone(),
                    was_amount: c.amount,
                    was_params: c.params.clone(),
                }),
            );
        }
        let hold = FxHold {
            bank_id: bank_id.to_owned(),
            pad_id: pad.id.clone(),
            effect: fx.effect.clone(),
            channels,
        };
        // The memory first: a switch-on without a memory could never be put back.
        {
            let mut st = lock(&self.soundboard().state);
            st.fx_holds
                .retain(|h| !(h.bank_id == bank_id && h.pad_id == pad.id));
            st.fx_holds.push(hold.clone());
        }
        let mut done: Vec<String> = Vec::new();
        for c in &tg {
            let r = self.voice_fx_set(
                Some(&c.channel),
                Some(&fx.effect),
                Some(fx.amount),
                &BTreeMap::new(),
                Some(true),
                by,
            );
            if let Some(message) = is_error(&r) {
                // Put back what this press already changed, and forget the memory.
                let mut partial = hold.clone();
                partial.channels.retain(|k, _| done.contains(k));
                self.fx_restore(&partial, by);
                lock(&self.soundboard().state)
                    .fx_holds
                    .retain(|h| !(h.bank_id == bank_id && h.pad_id == pad.id));
                self.soundboard_fx_changed();
                return err(message);
            }
            done.push(c.channel.clone());
        }
        self.fx_answer()
    }

    /// Puts each held channel back as the hold found it. A channel the person changed meanwhile
    /// is left alone. A restore that is refused switches the effect off instead.
    fn fx_restore(&self, hold: &FxHold, by: StudioCaller) {
        let now = self.fx_status();
        for (channel, held) in &hold.channels {
            let ours = now
                .channels
                .iter()
                .find(|c| &c.channel == channel)
                .is_some_and(|c| channel_has(c, &hold.effect));
            if !ours {
                continue;
            }
            let (effect, amount, params) = restore_parts(held);
            let r = self.voice_fx_set(
                Some(channel),
                effect.as_deref(),
                amount,
                &params,
                Some(held.was_on),
                by,
            );
            if is_error(&r).is_some() {
                // Never leave the effect stuck on: off is always allowed.
                let _ =
                    self.voice_fx_set(Some(channel), None, None, &BTreeMap::new(), Some(false), by);
            }
        }
    }

    /// A voice effect pad was released (`SoundboardStop`): a hold is put back, a toggle that is
    /// on is switched off. Returns `None` when `pad_id` is not a voice effect pad that is held
    /// or on, so the normal stop goes on.
    pub(super) fn soundboard_fx_release(&self, pad_id: &str, by: StudioCaller) -> Option<Response> {
        let (hold, voice) = {
            let mut st = lock(&self.soundboard().state);
            if !st.fx_pad_active(pad_id) {
                return None;
            }
            let pos = st.fx_holds.iter().position(|h| h.pad_id == pad_id);
            let hold = pos.map(|i| st.fx_holds.remove(i));
            let voice = st.fx_voices.iter().find(|v| v.pad_id == pad_id).cloned();
            (hold, voice)
        };
        if let Some(hold) = hold {
            self.fx_restore(&hold, by);
        } else if let Some(v) = voice {
            // A toggle (or a hold that was lost): switch the effect off.
            let pad = lock(&self.soundboard().state).fx_pad(Some(&v.bank_id), &v.pad_id);
            if let Some((_, pad)) = pad
                && let Some(fx) = &pad.voice_fx
            {
                let r = self.voice_fx_set(
                    fx.channel.as_deref(),
                    None,
                    None,
                    &BTreeMap::new(),
                    Some(false),
                    by,
                );
                if let Some(message) = is_error(&r) {
                    return Some(err(message));
                }
            }
        }
        Some(self.fx_answer())
    }

    /// "Stop all": every held voice effect pad is put back.
    pub(super) fn soundboard_fx_release_all(&self, by: StudioCaller) {
        let holds: Vec<FxHold> = std::mem::take(&mut lock(&self.soundboard().state).fx_holds);
        if holds.is_empty() {
            return;
        }
        for h in &holds {
            self.fx_restore(h, by);
        }
        self.soundboard_fx_changed();
    }

    /// Creates or changes a voice effect pad (the person's own request).
    pub(super) fn soundboard_configure_voice_fx(&self, p: ConfigureFx) -> Response {
        if p.by == StudioCaller::Agent {
            return err(
                "Refused: the assistant cannot create or change a voice effect pad. The \
                 person chooses what a pad does to their voice, in the Soundboard tab.",
            );
        }
        if let Err(e) = validate_id("bank", &p.bank_id) {
            return err(e.to_string());
        }
        if let Err(e) = validate_id("pad", &p.pad_id) {
            return err(e.to_string());
        }
        if let Some(l) = &p.label
            && let Err(e) = validate_name("pad", l)
        {
            return err(e.to_string());
        }
        if let Some(m) = p.mode
            && !matches!(m, SoundboardPlayMode::Toggle | SoundboardPlayMode::Hold)
        {
            return err("A voice effect pad is a toggle or a hold.");
        }
        let fx = VoiceFxPad {
            effect: p.voice_fx.effect.clone(),
            amount: p.voice_fx.amount,
            channel: p.voice_fx.channel.clone(),
        };
        if let Err(e) = fx.validate(&p.pad_id) {
            return err(e.to_string());
        }
        let (ipc_pad, all_ipc_banks) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == p.bank_id) else {
                return err(format!("Soundboard bank {:?} was not found.", p.bank_id));
            };
            let existing = bank.pads.iter().position(|q| q.id == p.pad_id);
            let mut pad = match existing {
                Some(i) if bank.pads[i].is_voice_fx() => bank.pads[i].clone(),
                Some(_) => {
                    return err(format!(
                        "Pad {:?} has a sound. Clear it first to make it a voice effect pad.",
                        p.pad_id
                    ));
                }
                None => {
                    if bank.pads.len() >= MAX_PADS_PER_BANK {
                        return err(format!(
                            "Bank {:?} already has {MAX_PADS_PER_BANK} pads.",
                            bank.id
                        ));
                    }
                    let label = p.label.clone().unwrap_or_else(|| title_from_id(&fx.effect));
                    Pad::new_voice_fx(p.pad_id.clone(), label, fx.clone(), PlayMode::Toggle)
                }
            };
            pad.voice_fx = Some(fx);
            if let Some(slot) = p.slot {
                pad.slot = Some(slot);
            }
            if let Some(l) = &p.label {
                pad.label = l.trim().to_owned();
            }
            if let Some(t) = p.tint {
                pad.tint = Some(super::map_tint_from_ipc(t));
            }
            if let Some(m) = p.mode {
                pad.mode = super::map_play_mode_from_ipc(m);
            }
            match existing {
                Some(i) => bank.pads[i] = pad.clone(),
                None => bank.pads.push(pad.clone()),
            }
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(super::SoundboardUndoStep {
                by: p.by,
                banks_changed: true,
                snapshot: snap_before,
            });
            // A hold made with the old settings is over.
            st.fx_holds
                .retain(|h| !(h.bank_id == bank.id && h.pad_id == pad.id));
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            (
                st.build_ipc_pad(&pad, &bank.id, now),
                st.build_ipc_banks(&all, now),
            )
        };
        self.soundboard_fx_refresh();
        let status = self.fx_snapshot();
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardPad {
            bank_id: p.bank_id,
            pad: ipc_pad,
        }
    }
}

/// What `soundboard-configure-voice-fx` asks for.
pub(super) struct ConfigureFx {
    pub bank_id: String,
    pub pad_id: String,
    pub slot: Option<u8>,
    pub label: Option<String>,
    pub tint: Option<SoundboardPadTint>,
    pub mode: Option<SoundboardPlayMode>,
    pub voice_fx: SoundboardVoiceFx,
    pub by: StudioCaller,
}

/// "walkie-talkie" becomes "Walkie talkie" (the name of a new pad when none was given).
fn title_from_id(id: &str) -> String {
    let mut s = id.replace(['-', '_'], " ");
    if let Some(first) = s.get(0..1) {
        s = first.to_uppercase() + &s[1..];
    }
    s.chars().take(64).collect()
}

/// The voice effect fields of a pad on the wire.
pub(super) fn to_ipc(pad: &Pad) -> Option<SoundboardVoiceFx> {
    pad.voice_fx.as_ref().map(|f| SoundboardVoiceFx {
        effect: f.effect.clone(),
        amount: f.amount,
        channel: f.channel.clone(),
    })
}

/// Marks the pad as playing while its effect is on.
pub(super) fn mark_playing(ipc: &mut SoundboardPad, st: &SoundboardState, bank_id: &str) {
    if ipc.voice_fx.is_some() {
        ipc.playing = st
            .fx_voices
            .iter()
            .any(|v| v.bank_id == bank_id && v.pad_id == ipc.id);
    }
}
