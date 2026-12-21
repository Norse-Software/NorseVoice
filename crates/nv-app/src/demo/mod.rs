//! `norse-voice --demo`: simulated devices inside the app, for development and screenshots.
//!
//! The devices sit behind the same safety layer as in the service: `nv_drivers::Device` and the
//! `nv_guard::Sentinel` (D4), so a Wireless Micro gets no compressor here either. Profiles live in
//! memory only; the demo never touches the user's profile folder or any hardware.
//!
//! The Recording studio (IPC v4) is in `studio.rs` with one file per area (`studio_*.rs`); every
//! request this file does not know goes there.
//!
//! Waveform bins are answered as the service's waveform thread answers them: later, through
//! [`Backend::take_incoming`], with the window woken (ytelse.md F2).

// --- soundboard ---
mod apply_fx;
mod soundboard;
mod studio;
mod studio_cleanup;
mod studio_export;
mod studio_lines;
mod studio_mixer;
mod studio_models;
mod studio_prompter;
mod studio_takes;
mod studio_tester;
pub(crate) mod studio_transcript;
mod studio_transport;
// --- live ---
mod voice_fx;

#[cfg(test)]
pub use studio_tester::loop_answer;

use crate::backend::{Backend, BackendError, Incoming, MeterStream, Mode, WaveformAsk};
use eframe::egui;
use norse_rustguard::{Guard, GuardBuilder, LogConfig};
use nv_core::{DeviceModel, Value};
use nv_drivers::{Device, models};
use nv_guard::Sentinel;
use nv_ipc::{DeviceSummary, Event, ParamState, ProfileSummary, Request, Response};
use nv_sim::SimDevice;
use std::collections::{BTreeMap, VecDeque};
use studio::StudioDemo;

/// What the demo shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DemoSetup {
    /// Add a PodMic USB that is seen on the bus but not controllable (for that screen).
    pub detected: bool,
    /// No devices at all (for the empty screen).
    pub empty: bool,
}

struct DemoDevice {
    id: String,
    model: &'static DeviceModel,
    /// `None` for a device only seen on the bus.
    device: Option<Device>,
    /// The profile applied or saved last (as the service tracks it).
    profile: Option<String>,
    /// Changed since that profile.
    edited: bool,
}

struct DemoProfile {
    device: String,
    values: BTreeMap<String, Value>,
}

/// Simulated devices in the app.
pub struct DemoBackend {
    sentinel: Sentinel,
    devices: Vec<DemoDevice>,
    profiles: BTreeMap<String, DemoProfile>,
    /// Default profile per model key (the service keeps these in `config.toml`).
    defaults: BTreeMap<String, String>,
    queue: VecDeque<Incoming>,
    /// The Recording studio (IPC v4), one file per area.
    studio: StudioDemo,
    // --- live ---
    /// The voice effects (D17.56): chosen in the window, never heard.
    voice_fx: voice_fx::VoiceFxDemo,
    /// Voice effects are switched on (D17.58). Off in the demo as in the service; tests turn it on.
    experimental: nv_ipc::Experimental,
    /// The window, woken when waveform bins are waiting.
    waker: Option<egui::Context>,
}

impl DemoBackend {
    /// A demo with its own detached RustGuard (no log file).
    pub fn new(setup: DemoSetup) -> Self {
        let guard = GuardBuilder::new("norse-voice-demo")
            .log(LogConfig::off())
            .start_detached();
        Self::with_guard(guard, setup)
    }

    /// A demo on a given guard (tests use the RustGuard test kit).
    pub fn with_guard(guard: Guard, setup: DemoSetup) -> Self {
        let sentinel = Sentinel::new(guard);
        let mut devices = Vec::new();
        if !setup.empty {
            for model in [&models::PODMIC_USB, &models::WIRELESS_MICRO] {
                sentinel.connected(model);
                devices.push(DemoDevice {
                    id: format!("sim-{}", model.key),
                    model,
                    device: Some(Device::new(Box::new(SimDevice::new(model)))),
                    profile: None,
                    edited: false,
                });
            }
            if setup.detected {
                devices.push(DemoDevice {
                    id: "usb-demo-podmic".into(),
                    model: &models::PODMIC_USB,
                    device: None,
                    profile: None,
                    edited: false,
                });
            }
        }
        let mut demo = DemoBackend {
            sentinel,
            devices,
            profiles: BTreeMap::new(),
            defaults: BTreeMap::new(),
            queue: VecDeque::new(),
            studio: StudioDemo::new(),
            voice_fx: voice_fx::VoiceFxDemo::new(),
            experimental: nv_ipc::Experimental::default(),
            waker: None,
        };
        demo.seed_profiles();
        demo
    }

    #[cfg(test)]
    pub fn with_tracks(mut self, count: usize) -> Self {
        self.studio.takes.set_tracks(count);
        self
    }

    /// The demo with voice effects switched on (D17.58).
    #[cfg(test)]
    pub fn with_voice_fx(mut self) -> Self {
        self.set_voice_fx(true);
        self
    }

    /// Switches voice effects on or off, as `config.toml` does for the service. The window hears
    /// it when it next connects.
    #[cfg(test)]
    pub fn set_voice_fx(&mut self, on: bool) {
        self.experimental.voice_fx = on;
    }

    /// The voice effect on `channel` fails, as the engine would report it; with `off_because`
    /// it was the last straw and effects are switched off until "Try again".
    #[cfg(test)]
    pub fn fail_voice_fx(&mut self, channel: &str, off_because: Option<&str>) {
        let fault = self.voice_fx.fail(channel, off_because);
        let strips = self.mixer_channels();
        let status = self.voice_fx.status(&strips, None);
        self.queue.push_back(Incoming::Event(Event::VoiceFxChanged {
            status,
            by: None,
            step_id: None,
        }));
        self.queue.push_back(Incoming::Event(Event::VoiceFxFault {
            channel: channel.to_owned(),
            fault,
        }));
    }

    /// The mixer's channels: each has one voice effect.
    fn mixer_channels(&mut self) -> Vec<nv_ipc::MixerChannelState> {
        match self.studio.handle(Request::StudioMixerGet) {
            Ok(Response::StudioMixerState { state }) => state.channels,
            _ => Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn with_trash_unavailable(mut self, reason: impl Into<String>) -> Self {
        self.studio.takes.trash_unavailable_reason = Some(reason.into());
        self
    }

    fn seed_profiles(&mut self) {
        let n = |v: f32| Value::Number(v);
        let b = Value::Bool;
        let podcast: BTreeMap<String, Value> = [
            ("input.gain", n(46.0)),
            ("hpf.enabled", b(true)),
            ("gate.enabled", b(true)),
            ("gate.threshold", n(-48.0)),
            ("comp.enabled", b(true)),
            ("comp.ratio", n(3.0)),
            ("processing.mode", Value::Choice(2)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let flat: BTreeMap<String, Value> = [
            ("hpf.enabled", b(false)),
            ("gate.enabled", b(false)),
            ("comp.enabled", b(false)),
            ("exciter.enabled", b(false)),
            ("bass.enabled", b(false)),
            ("processing.mode", Value::Choice(2)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let interview: BTreeMap<String, Value> = [
            ("routing", Value::Choice(1)),
            ("tx1.noise", Value::Choice(1)),
            ("tx2.noise", Value::Choice(1)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        self.profiles.insert(
            "Podcast voice".into(),
            DemoProfile {
                device: "podmic-usb".into(),
                values: podcast,
            },
        );
        self.profiles.insert(
            "Flat".into(),
            DemoProfile {
                device: "podmic-usb".into(),
                values: flat,
            },
        );
        self.profiles.insert(
            "Interview".into(),
            DemoProfile {
                device: "wireless-micro".into(),
                values: interview,
            },
        );
    }

    fn find(&mut self, id: &str) -> Result<&mut DemoDevice, String> {
        self.devices.iter_mut().find(|d| d.id == id).ok_or_else(|| {
            format!(
                "There is no device called {id}. It may have been unplugged. Pick another device."
            )
        })
    }

    fn summary(sentinel: &Sentinel, d: &DemoDevice) -> DeviceSummary {
        DeviceSummary {
            id: d.id.clone(),
            model: d.model.key.into(),
            name: d.model.name.into(),
            firmware: d.device.as_ref().and_then(Device::firmware),
            simulated: d.device.as_ref().is_some_and(Device::is_simulated),
            controllable: d.device.is_some(),
            allowed: if d.device.is_some() {
                sentinel.allowed(d.model)
            } else {
                Vec::new()
            },
            profile: d.profile.clone(),
            edited: d.edited,
            reason: d.device.is_none().then(|| {
                "Voice has no verified settings for this microphone yet, so it leaves it \
                 alone. It still works as a normal USB microphone; control comes in a later \
                 version."
                    .to_owned()
            }),
            blocker: None,
            kept: None,
        }
    }

    /// Notes the profile of a device (or that it was edited) and announces the change, as the
    /// service does with [`Event::DeviceChanged`].
    fn mark(&mut self, device: &str, profile: Option<&str>) {
        let Some(i) = self.devices.iter().position(|d| d.id == device) else {
            return;
        };
        let d = &mut self.devices[i];
        let before = (d.profile.clone(), d.edited);
        match profile {
            Some(name) => {
                d.profile = Some(name.to_owned());
                d.edited = false;
            }
            None => d.edited = d.profile.is_some(),
        }
        if (d.profile.clone(), d.edited) != before {
            let device = Self::summary(&self.sentinel, &self.devices[i]);
            self.queue
                .push_back(Incoming::Event(Event::DeviceChanged { device }));
        }
    }

    fn params(sentinel: &Sentinel, d: &mut DemoDevice) -> Vec<ParamState> {
        let model = d.model;
        model
            .params
            .iter()
            .map(|spec| {
                let (value, writable) = match d.device.as_mut() {
                    Some(dev) => (
                        dev.read(sentinel, spec.id).ok(),
                        dev.is_simulated() && sentinel.check(model, spec.capability).is_ok(),
                    ),
                    None => (None, false),
                };
                ParamState {
                    id: spec.id.into(),
                    capability: spec.capability,
                    label: spec.label.into(),
                    kind: spec.kind,
                    choices: spec.choices.iter().map(|c| (*c).to_owned()).collect(),
                    verification: spec.verification,
                    value,
                    writable,
                    absent: None,
                }
            })
            .collect()
    }

    fn handle(&mut self, req: Request) -> Result<Response, String> {
        if !self.experimental.voice_fx && req.is_voice_fx() {
            return Err(nv_ipc::VOICE_FX_OFF.into());
        }
        match req {
            Request::Hello { .. } => Ok(Response::Hello {
                version: nv_ipc::VERSION,
                experimental: self.experimental,
            }),
            Request::Subscribe => Ok(Response::Subscribed),
            // The audio engine's requests are the microphone test's (`studio_tester.rs`).
            Request::Devices | Request::Rescan => Ok(Response::Devices {
                devices: self
                    .devices
                    .iter()
                    .map(|d| Self::summary(&self.sentinel, d))
                    .collect(),
            }),
            Request::State { device } => {
                let sentinel = &self.sentinel;
                let d = self
                    .devices
                    .iter_mut()
                    .find(|d| d.id == device)
                    .ok_or_else(|| {
                        format!("There is no device called {device}. It may have been unplugged.")
                    })?;
                Ok(Response::State {
                    device: Self::summary(sentinel, d),
                    params: Self::params(sentinel, d),
                })
            }
            Request::Set {
                device,
                param,
                value,
            } => {
                let value = self.write(&device, &param, value)?;
                self.mark(&device, None);
                self.queue.push_back(Incoming::Event(Event::ParamChanged {
                    device,
                    param,
                    value,
                }));
                Ok(Response::Set { value })
            }
            Request::Profiles => Ok(Response::Profiles {
                profiles: self
                    .profiles
                    .iter()
                    .map(|(name, p)| ProfileSummary {
                        name: name.clone(),
                        device: p.device.clone(),
                        default: self.defaults.get(&p.device) == Some(name),
                    })
                    .collect(),
            }),
            Request::DeleteProfile { name } => {
                if self.profiles.remove(&name).is_none() {
                    return Err(format!(
                        "There is no profile called \"{name}\", so nothing was deleted."
                    ));
                }
                self.defaults.retain(|_, n| *n != name);
                let marked: Vec<String> = self
                    .devices
                    .iter()
                    .filter(|d| d.profile.as_deref() == Some(name.as_str()))
                    .map(|d| d.id.clone())
                    .collect();
                for id in marked {
                    if let Some(i) = self.devices.iter().position(|d| d.id == id) {
                        self.devices[i].profile = None;
                        self.devices[i].edited = false;
                        let device = Self::summary(&self.sentinel, &self.devices[i]);
                        self.queue
                            .push_back(Incoming::Event(Event::DeviceChanged { device }));
                    }
                }
                self.queue
                    .push_back(Incoming::Event(Event::ProfilesChanged));
                Ok(Response::Deleted { name })
            }
            Request::SetDefaultProfile { model, name } => {
                match &name {
                    Some(n) => {
                        let p = self.profiles.get(n).ok_or_else(|| {
                            format!("There is no profile called \"{n}\". Pick another one.")
                        })?;
                        if p.device != model {
                            return Err(format!(
                                "\"{n}\" is a profile for another kind of device."
                            ));
                        }
                        self.defaults.insert(model.clone(), n.clone());
                    }
                    None => {
                        self.defaults.remove(&model);
                    }
                }
                self.queue
                    .push_back(Incoming::Event(Event::ProfilesChanged));
                Ok(Response::DefaultSet { model, name })
            }
            Request::ApplyProfile { device, name } => {
                let profile = self.profiles.get(&name).ok_or_else(|| {
                    format!("Can't find the profile \"{name}\". It may have been deleted. Pick another one.")
                })?;
                let values: Vec<(String, Value)> = profile
                    .values
                    .iter()
                    .map(|(k, v)| (k.clone(), *v))
                    .collect();
                let for_model = profile.device.clone();
                let model_key = self.find(&device)?.model.key;
                if for_model != model_key {
                    return Err(format!(
                        "\"{name}\" is a profile for another kind of device. Nothing was changed."
                    ));
                }
                let mut applied = 0;
                let mut skipped = Vec::new();
                for (param, value) in values {
                    match self.write(&device, &param, value) {
                        Ok(v) => {
                            applied += 1;
                            self.queue.push_back(Incoming::Event(Event::ParamChanged {
                                device: device.clone(),
                                param,
                                value: v,
                            }));
                        }
                        Err(why) => skipped.push((param, why)),
                    }
                }
                self.mark(&device, Some(&name));
                Ok(Response::Applied { applied, skipped })
            }
            Request::SaveProfile {
                device,
                name,
                create_only,
            } => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return Err("A profile needs a name. Type one, then save again.".into());
                }
                if create_only && self.profiles.contains_key(&name) {
                    return Err(format!("A profile called \"{name}\" already exists."));
                }
                let sentinel = &self.sentinel;
                let d = self
                    .devices
                    .iter_mut()
                    .find(|d| d.id == device)
                    .ok_or_else(|| {
                        format!("There is no device called {device}. It may have been unplugged.")
                    })?;
                let model = d.model.key.to_owned();
                let values = Self::params(sentinel, d)
                    .into_iter()
                    .filter_map(|p| p.value.map(|v| (p.id, v)))
                    .collect();
                self.profiles.insert(
                    name.clone(),
                    DemoProfile {
                        device: model,
                        values,
                    },
                );
                self.queue
                    .push_back(Incoming::Event(Event::ProfilesChanged));
                self.mark(&device, Some(&name));
                Ok(Response::Saved { name })
            }
            // The demo has no audio, so there is no Norse Voice Mix to publish (F47: never
            // pretend).
            Request::VoiceMixStatus => Ok(Response::VoiceMix {
                status: nv_ipc::VoiceMixStatus {
                    description: nv_ipc::VOICE_MIX_DESCRIPTION.into(),
                    ..nv_ipc::VoiceMixStatus::default()
                },
            }),
            Request::VoiceMixSet { .. } => Err("The demo has no audio, so it cannot publish \
                 Norse Voice Mix. Run the app with norse-voiced to use it."
                .into()),
            // --- live --- voice effects: the service's answers, nothing heard.
            req @ (Request::VoiceFxStatus { .. }
            | Request::VoiceFxList
            | Request::VoiceFxSet { .. }
            | Request::VoiceFxSave { .. }
            | Request::VoiceFxDelete { .. }
            | Request::VoiceFxSettings { .. }
            | Request::VoiceFxRetry) => {
                let strips = self.fx_strips();
                match self.voice_fx.handle(&req, &strips) {
                    Some(answer) => answer.map(|(resp, event)| {
                        let changed = matches!(event, Some(Event::VoiceFxChanged { .. }));
                        self.queue.extend(event.map(Incoming::Event));
                        if changed && self.studio.soundboard.has_fx_pads() {
                            self.sync_pads();
                            let ev = self.studio.soundboard.changed();
                            self.queue.push_back(Incoming::Event(ev));
                        }
                        resp
                    }),
                    None => self.studio.handle(req),
                }
            }
            // --- apply voice effect --- the same effects, on a finished take.
            Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
                job: nv_ipc::ProcessingJobSpec::VoiceFx(a),
                by,
            }) => {
                let name = self.voice_fx.effect_name(&a.effect);
                apply_fx::apply(&mut self.studio, a, by, name)
            }
            other => {
                self.sync_pads();
                let r = self.studio.handle(other);
                self.apply_pads();
                r
            }
        }
    }

    /// The mixer's channels a voice effect can be on.
    fn fx_strips(&mut self) -> Vec<nv_ipc::MixerChannelState> {
        if self.devices.is_empty() {
            Vec::new()
        } else {
            self.mixer_channels()
        }
    }

    /// Shows the soundboard's voice effect pads the effects as they are now.
    fn sync_pads(&mut self) {
        if !self.experimental.voice_fx {
            self.studio.soundboard.fx_switched_off();
            return;
        }
        let strips = self.fx_strips();
        let channels = self.voice_fx.status(&strips, None).channels;
        let effects = self.voice_fx.effect_ids();
        self.studio.soundboard.sync_fx(channels, effects);
    }

    /// Carries out what voice effect pads asked for, on the same effects the Live tab shows.
    fn apply_pads(&mut self) {
        let changes = self.studio.soundboard.take_fx_changes();
        if changes.is_empty() {
            return;
        }
        let strips = self.fx_strips();
        let mut last = None;
        for c in changes {
            let req = Request::VoiceFxSet {
                channel: Some(c.channel),
                effect: c.effect,
                amount: c.amount,
                params: BTreeMap::new(),
                on: Some(c.on),
                by: nv_ipc::StudioCaller::User,
            };
            if let Some(Ok((_, event))) = self.voice_fx.handle(&req, &strips) {
                last = event;
            }
        }
        self.queue.extend(last.map(Incoming::Event));
    }

    fn write(&mut self, device: &str, param: &str, value: Value) -> Result<Value, String> {
        let sentinel = &self.sentinel;
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.id == device)
            .ok_or_else(|| {
                format!("There is no device called {device}. It may have been unplugged.")
            })?;
        let name = d.model.name;
        let dev = d.device.as_mut().ok_or_else(|| {
            format!("{name} can't be controlled yet, so its settings are left alone.")
        })?;
        dev.write(sentinel, param, value)
            .map_err(|e| format!("Can't change {param} on {name}: {e}."))
    }
}

impl Backend for DemoBackend {
    fn mode(&self) -> Mode {
        Mode::Demo
    }

    fn experimental(&self) -> nv_ipc::Experimental {
        self.experimental
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        let r = self.handle(req).map_err(BackendError::Refused);
        let events = self.studio.take_events();
        self.queue.extend(events.into_iter().map(Incoming::Event));
        r
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        if let Some(reading) = self.studio.tester.frame() {
            self.queue.push_back(reading);
        }
        self.queue.drain(..).collect()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        let ended = self.studio.tester.set_stream(stream);
        self.queue.extend(ended);
    }

    fn meter_tick(&self) -> Option<std::time::Duration> {
        self.studio.tester.tick()
    }

    fn waveform(&mut self, ask: WaveformAsk) -> Option<Incoming> {
        let answer = self.call(ask.request());
        let wake = ask.wake;
        let answered = Incoming::Waveform {
            ask,
            answer: Box::new(answer),
        };
        match &self.waker {
            Some(ctx) => {
                self.queue.push_back(answered);
                if wake {
                    ctx.request_repaint();
                }
                None
            }
            None => Some(answered),
        }
    }

    fn set_waker(&mut self, ctx: egui::Context) {
        self.waker = Some(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use norse_rustguard::testkit::FakeSystem;
    use nv_core::Capability;

    fn demo(fake: &FakeSystem, setup: DemoSetup) -> DemoBackend {
        DemoBackend::with_guard(
            GuardBuilder::new("nv-app-test")
                .testkit(fake)
                .start_detached(),
            setup,
        )
    }

    fn devices(b: &mut DemoBackend) -> Vec<DeviceSummary> {
        match b.call(Request::Devices).unwrap() {
            Response::Devices { devices } => devices,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_wireless_micro_never_gets_a_compressor() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        let devs = devices(&mut b);
        let rx = devs.iter().find(|d| d.model == "wireless-micro").unwrap();
        assert!(!rx.allowed.contains(&Capability::Compressor));
        assert!(rx.allowed.contains(&Capability::OutputGain));
        let mic = devs.iter().find(|d| d.model == "podmic-usb").unwrap();
        assert!(mic.allowed.contains(&Capability::Compressor));
        let err = b
            .call(Request::Set {
                device: rx.id.clone(),
                param: "comp.ratio".into(),
                value: Value::Number(3.0),
            })
            .unwrap_err();
        assert!(matches!(err, BackendError::Refused(_)));
    }

    #[test]
    fn a_set_is_read_back_and_announced() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        let r = b
            .call(Request::Set {
                device: "sim-podmic-usb".into(),
                param: "input.gain".into(),
                value: Value::Number(50.0),
            })
            .unwrap();
        assert_eq!(
            r,
            Response::Set {
                value: Value::Number(50.0)
            }
        );
        assert_eq!(b.take_incoming().len(), 1);
        assert!(b.take_incoming().is_empty(), "nothing arrives twice");
        // Out of range is refused, never clamped.
        assert!(
            b.call(Request::Set {
                device: "sim-podmic-usb".into(),
                param: "input.gain".into(),
                value: Value::Number(99.0),
            })
            .is_err()
        );
    }

    #[test]
    fn profiles_save_and_apply_only_to_their_model() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        b.call(Request::SaveProfile {
            device: "sim-podmic-usb".into(),
            name: "Mine".into(),
            create_only: true,
        })
        .unwrap();
        // A second "create only" save of the same name is refused.
        assert!(
            b.call(Request::SaveProfile {
                device: "sim-podmic-usb".into(),
                name: "Mine".into(),
                create_only: true,
            })
            .is_err()
        );
        let r = b
            .call(Request::ApplyProfile {
                device: "sim-podmic-usb".into(),
                name: "Mine".into(),
            })
            .unwrap();
        assert!(matches!(r, Response::Applied { skipped, .. } if skipped.is_empty()));
        assert!(
            b.call(Request::ApplyProfile {
                device: "sim-wireless-micro".into(),
                name: "Mine".into()
            })
            .is_err()
        );
    }

    #[test]
    fn the_demo_tracks_profile_and_edited_like_the_service() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        let mic = |b: &mut DemoBackend| {
            devices(b)
                .into_iter()
                .find(|d| d.id == "sim-podmic-usb")
                .unwrap()
        };
        assert_eq!(mic(&mut b).profile, None);
        let set = |b: &mut DemoBackend| {
            b.call(Request::Set {
                device: "sim-podmic-usb".into(),
                param: "input.gain".into(),
                value: Value::Number(50.0),
            })
            .unwrap();
        };
        // A change without a profile is not "edited".
        set(&mut b);
        assert!(!mic(&mut b).edited);
        b.take_incoming();
        b.call(Request::ApplyProfile {
            device: "sim-podmic-usb".into(),
            name: "Podcast voice".into(),
        })
        .unwrap();
        let d = mic(&mut b);
        assert_eq!(
            (d.profile.as_deref(), d.edited),
            (Some("Podcast voice"), false)
        );
        assert!(
            b.take_incoming()
                .iter()
                .any(|i| matches!(i, Incoming::Event(Event::DeviceChanged { device }) if device.profile.as_deref() == Some("Podcast voice")))
        );
        set(&mut b);
        assert!(mic(&mut b).edited);
        let changed = b
            .take_incoming()
            .into_iter()
            .filter(|i| matches!(i, Incoming::Event(Event::DeviceChanged { .. })))
            .count();
        assert_eq!(changed, 1);
        // A second change announces nothing new about the profile.
        set(&mut b);
        assert!(
            !b.take_incoming()
                .iter()
                .any(|i| matches!(i, Incoming::Event(Event::DeviceChanged { .. })))
        );
        b.call(Request::SaveProfile {
            device: "sim-podmic-usb".into(),
            name: "Mine".into(),
            create_only: false,
        })
        .unwrap();
        let d = mic(&mut b);
        assert_eq!((d.profile.as_deref(), d.edited), (Some("Mine"), false));
    }

    #[test]
    fn defaults_and_deleting_work_like_the_service() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        let default_of = |b: &mut DemoBackend, name: &str| match b.call(Request::Profiles).unwrap()
        {
            Response::Profiles { profiles } => {
                profiles.iter().find(|p| p.name == name).unwrap().default
            }
            other => panic!("{other:?}"),
        };
        b.call(Request::SetDefaultProfile {
            model: "podmic-usb".into(),
            name: Some("Flat".into()),
        })
        .unwrap();
        assert!(default_of(&mut b, "Flat"));
        assert!(!default_of(&mut b, "Podcast voice"));
        // Not for this model.
        assert!(
            b.call(Request::SetDefaultProfile {
                model: "podmic-usb".into(),
                name: Some("Interview".into()),
            })
            .is_err()
        );
        b.call(Request::ApplyProfile {
            device: "sim-podmic-usb".into(),
            name: "Flat".into(),
        })
        .unwrap();
        b.take_incoming();
        assert_eq!(
            b.call(Request::DeleteProfile {
                name: "Flat".into()
            })
            .unwrap(),
            Response::Deleted {
                name: "Flat".into()
            }
        );
        let mic = devices(&mut b)
            .into_iter()
            .find(|d| d.id == "sim-podmic-usb")
            .unwrap();
        assert_eq!(mic.profile, None, "the active profile's marker is cleared");
        assert!(b.take_incoming().iter().any(|i| matches!(
            i,
            Incoming::Event(Event::DeviceChanged { device }) if device.profile.is_none()
        )));
        assert!(b.defaults.is_empty());
        assert!(
            b.call(Request::DeleteProfile {
                name: "Flat".into()
            })
            .is_err()
        );
    }

    #[test]
    fn a_detected_device_is_not_controllable() {
        let fake = FakeSystem::new();
        let mut b = demo(
            &fake,
            DemoSetup {
                detected: true,
                empty: false,
            },
        );
        let devs = devices(&mut b);
        let det = devs.iter().find(|d| !d.controllable).unwrap();
        assert!(det.allowed.is_empty());
        assert!(!det.simulated);
        assert!(det.reason.as_deref().is_some_and(|r| !r.is_empty()));
        assert!(
            devs.iter()
                .filter(|d| d.controllable)
                .all(|d| d.reason.is_none())
        );
        let empty = demo(
            &fake,
            DemoSetup {
                detected: false,
                empty: true,
            },
        )
        .devices
        .len();
        assert_eq!(empty, 0);
    }

    #[test]
    fn every_studio_read_is_answered_and_studio_events_reach_the_window() {
        let fake = FakeSystem::new();
        let mut b = demo(&fake, DemoSetup::default());
        for req in crate::studio::StudioView::refresh_requests() {
            let what = format!("{req:?}");
            assert!(b.call(req).is_ok(), "the demo answers {what}");
        }
        assert!(b.take_incoming().is_empty(), "reading announces nothing");
        b.call(Request::StudioStart {
            name: None,
            sources: vec![],
            count_in_secs: None,
            by: nv_ipc::StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
        let events = b.take_incoming();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Incoming::Event(Event::StudioTransportChanged { .. }))),
            "{events:?}"
        );
        // The device side is untouched by the studio.
        assert_eq!(devices(&mut b).len(), 2);
    }
}
