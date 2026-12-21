//! Settings Norse Voice keeps for a device that forgets them (D13 case 2, D17.50): the NT-USB+
//! keeps a change only until it is unplugged, unless RØDE Central's "Save changes" stores it, and
//! we never send that. So the service keeps what the person set in Norse Voice on this computer
//! (`nv_profile::kept`) and puts it back when the device connects, when the service starts (a
//! device already plugged in is bound then) and after the computer wakes up.
//!
//! The rules:
//!
//! * Only parameters the safety layer would let us write (write-verified, verified firmware, a
//!   write path in the driver) are read, compared or written, one request at a time through
//!   [`Device`](nv_drivers::Device), paced like any other write. The audio stream and interface
//!   are never touched.
//! * Gain is a USB audio control: the driver sets it through the microphone's sound card, the
//!   same control the system's volume slider moves (`nv_drivers::uac`). The system sets it too
//!   (PipeWire puts it to its maximum when the microphone is plugged in), so it is never part of
//!   the "changed elsewhere" check and never remembered as the device's own. It is put back only
//!   when the person set it in Norse Voice, last, once, and only after the system's own setting
//!   on connect has settled ([`AUDIO_SETTLE`]): it is read then, and written only if it differs.
//! * First the device is read; only settings that differ from the person's are written.
//! * With nothing kept yet, nothing is written: the device's settings are taken as they are.
//! * The device's own settings are remembered as they were when it connected ("seen"). When they
//!   are different the next time, for a setting the person has one of their own for, someone
//!   changed the device elsewhere (Central, another computer). Then nothing is written: the
//!   clients get [`Event::SettingsConflict`] and the person chooses
//!   ([`Request::ResolveSettings`](nv_ipc::Request::ResolveSettings)).
//! * After a wake-up the device may still have the person's settings in its memory: what equals
//!   the person's setting is never taken as the device's own, so it never looks like a change.
//! * A device that keeps its own settings (D13 case 1) but not its USB audio controls (the
//!   PodMic USB forgets its gain, D17.53) gets only those kept and put back: its HID settings are
//!   never read, compared or written here, so there is never a conflict for it.

use super::{Event, Handle, Kind, Response, Service, Written, coerce, error, lock, no_device};
use crate::autopause::{LOGIND_INTERFACE, LOGIND_PATH, LOGIND_SERVICE, LogindTarget};
use nv_core::{Capability, Memory, ParamSpec, Value};
use nv_ipc::{KeptChoice, KeptDifference, KeptState, KeptStatus};
use nv_profile::kept::KeptSettings;
use std::collections::BTreeMap;
use std::time::Duration;

/// How long a USB audio control waits after the device is bound before it is put back, so the
/// system's own value on connect (PipeWire sets the capture volume to its maximum) comes first.
pub(super) const AUDIO_SETTLE: Duration = Duration::from_secs(3);

/// How long after the computer wakes up before the devices are read again: USB devices come back
/// a moment after the system does.
const RESUME_SETTLE: Duration = Duration::from_secs(2);

/// Why the kept settings are checked now (for the log).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// The device was bound (plugged in, or found when the service started).
    Connected,
    /// The computer woke up.
    Resumed,
}

/// A USB audio control rather than a HID setting.
fn is_audio_control(spec: &ParamSpec) -> bool {
    matches!(
        spec.capability,
        Capability::InputGain | Capability::HeadphoneLevel
    )
}

/// Whether Norse Voice keeps settings for devices of `model` and puts them back: every setting of
/// one that forgets them (D17.50), and only the USB audio controls of one that keeps the rest
/// itself (D17.53).
pub(crate) fn keeps_settings(model: &nv_core::DeviceModel) -> bool {
    match model.memory {
        Memory::UntilUnplugged => true,
        Memory::Keeps => model.params.iter().any(is_audio_control),
        Memory::Unknown => false,
    }
}

/// Whether Norse Voice keeps `spec` for a device of `model` (see [`keeps_settings`]).
fn keeps_param(model: &nv_core::DeviceModel, spec: &ParamSpec) -> bool {
    match model.memory {
        Memory::UntilUnplugged => true,
        Memory::Keeps => is_audio_control(spec),
        Memory::Unknown => false,
    }
}

/// The same value for `spec` (numbers within half a step), as the safety layer judges it.
fn same(spec: &ParamSpec, a: Value, b: Value) -> bool {
    super::same_value(spec, coerce(spec, a), coerce(spec, b))
}

fn named(spec: &ParamSpec, v: Value) -> String {
    match (coerce(spec, v), spec.kind) {
        (Value::Choice(i), _) => spec
            .choices
            .get(usize::from(i))
            .map_or_else(|| format!("choice {i}"), |c| (*c).to_owned()),
        (Value::Number(n), nv_core::ParamKind::Range { unit, .. }) => {
            format!("{n}{}", unit.suffix())
        }
        (other, _) => other.to_string(),
    }
}

impl Service {
    /// Makes the service listen for the computer waking up (logind's `PrepareForSleep(false)`),
    /// to put kept settings back afterwards. Called once by `run`; tests never call it, so no
    /// test talks to the system's logind. The listener itself starts only when a device that
    /// forgets its settings is bound, and then blocks on D-Bus: it costs nothing while asleep.
    pub fn listen_for_resume(&self, target: LogindTarget) {
        let _ = self.resume_target.set(target);
    }

    fn start_resume_listener(&self) {
        let Some(target) = self.resume_target.get().cloned() else {
            return;
        };
        if target == LogindTarget::Disabled {
            return;
        }
        let me = self.me.clone();
        self.resume_started.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("nv-resume".into())
                .spawn(move || run_resume_listener(&target, &me));
        });
    }

    /// Puts kept settings back on device `id` of `model` in a thread of its own, when the model
    /// forgets its settings and the device is not a plain simulation. Called with the device list
    /// held: the thread takes it once this returns.
    pub(super) fn restore_kept_soon(&self, id: &str, model: &nv_core::DeviceModel) {
        if !keeps_settings(model) || self.kept.is_none() {
            return;
        }
        self.start_resume_listener();
        let me = self.me.clone();
        let id = id.to_owned();
        let _ = std::thread::Builder::new()
            .name("nv-kept".into())
            .spawn(move || {
                if let Some(s) = me.upgrade() {
                    s.restore_kept(&id, Why::Connected);
                }
            });
    }

    /// After the computer woke up: every bound device that forgets its settings is checked again,
    /// a moment later, each in a thread of its own.
    pub fn after_resume(&self) {
        let ids: Vec<String> = lock(&self.devices)
            .iter()
            .filter(|e| {
                matches!(&e.kind, Kind::Driven(d)
                    if !d.is_simulated() && keeps_settings(d.model()))
            })
            .map(|e| e.id.clone())
            .collect();
        for id in ids {
            let me = self.me.clone();
            let _ = std::thread::Builder::new()
                .name("nv-kept".into())
                .spawn(move || {
                    std::thread::sleep(RESUME_SETTLE);
                    if let Some(s) = me.upgrade() {
                        s.restore_kept(&id, Why::Resumed);
                    }
                });
        }
    }

    /// Sets how long a USB audio control waits before it is put back (tests: zero).
    #[doc(hidden)]
    pub fn set_audio_settle(&self, wait: Duration) {
        *lock(&self.audio_settle) = wait;
    }

    /// The driven, non-simulated device `id` if Norse Voice keeps settings for its model.
    fn forgetting(&self, id: &str) -> Option<Handle> {
        let devices = lock(&self.devices);
        let entry = devices.iter().find(|e| e.id == id)?;
        match &entry.kind {
            Kind::Driven(d) if !d.is_simulated() && keeps_settings(d.model()) => Some(d.clone()),
            _ => None,
        }
    }

    /// The parameters of `device` that may be written now (write-verified, verified firmware, a
    /// write path): the only ones kept, compared and put back. HID settings first, USB audio
    /// controls last.
    fn keepable(&self, device: &Handle) -> Vec<&'static ParamSpec> {
        let mut specs: Vec<&'static ParamSpec> = device
            .model()
            .params
            .iter()
            .filter(|p| keeps_param(device.model(), p))
            .filter(|p| device.check_write(&self.sentinel, p.id).is_ok())
            .collect();
        specs.sort_by_key(|p| is_audio_control(p));
        specs
    }

    /// Remembers what the person set on a device that forgets its settings, so it can be put
    /// back. Plain simulated devices are never remembered (a demo must not change the person's
    /// settings), and only values that were written (or were already there) through the safety
    /// layer come here.
    pub(super) fn remember_wanted(&self, device: &Handle, values: &[(&'static ParamSpec, Value)]) {
        let model = device.model();
        let values: Vec<_> = values
            .iter()
            .filter(|(spec, _)| keeps_param(model, spec))
            .collect();
        if values.is_empty() || device.is_simulated() || !keeps_settings(model) {
            return;
        }
        let Some(store) = &self.kept else {
            return;
        };
        let _files = lock(&self.kept_files);
        let mut kept = store
            .load(model.key)
            .unwrap_or_else(|| KeptSettings::new(model.key));
        for (spec, v) in values {
            kept.wanted.insert(spec.id.to_owned(), coerce(spec, *v));
        }
        if let Err(e) = store.save(&kept) {
            self.guard().warn(
                "kept.save",
                format!("Could not keep the {} settings: {e}", model.name),
            );
        }
    }

    /// Sets the entry's kept status and tells the clients.
    fn set_kept_status(&self, id: &str, status: KeptStatus) {
        let mut devices = lock(&self.devices);
        if let Some(entry) = devices.iter_mut().find(|e| e.id == id) {
            if let KeptState::Conflict = status.state {
                self.broadcast(&Event::SettingsConflict {
                    device: id.to_owned(),
                    differences: status.differences.clone(),
                });
            }
            entry.kept = Some(status);
            self.broadcast(&Event::DeviceChanged {
                device: super::summary(entry),
            });
        }
    }

    /// Reads device `id`, compares it with the kept settings and writes back only what differs,
    /// unless the device was changed elsewhere (then the person is asked). Does nothing for a
    /// device that does not forget its settings. Runs without the device list held; one device
    /// at a time.
    pub(crate) fn restore_kept(&self, id: &str, why: Why) {
        let Some(device) = self.forgetting(id) else {
            return;
        };
        let Some(store) = self.kept.clone() else {
            return;
        };
        let model = device.model();
        let _files = lock(&self.kept_files);
        let mut kept = store
            .load(model.key)
            .unwrap_or_else(|| KeptSettings::new(model.key));
        let specs = self.keepable(&device);
        if specs.is_empty() {
            // Nothing may be written to it (not even on this firmware): nothing to keep.
            return;
        }
        // What the device has now, by itself.
        let mut now: BTreeMap<&'static str, Value> = BTreeMap::new();
        let mut unread = Vec::new();
        for spec in &specs {
            // An audio control is read only after the system has settled, when it is put back.
            if is_audio_control(spec) {
                continue;
            }
            match device.read(&self.sentinel, spec.id) {
                Ok(v) => {
                    now.insert(spec.id, coerce(spec, v));
                }
                Err(e) => unread.push(format!("{}: {e}", spec.label)),
            }
        }
        self.guard().note(
            "kept.check",
            format!(
                "{} ({why:?}): read {} settings, {} kept by the person",
                model.name,
                now.len(),
                kept.wanted.len()
            ),
        );
        if kept.wanted.is_empty() && model.memory == Memory::Keeps {
            // Only its audio controls are kept, and the person set none: nothing to say or do.
            return;
        }
        if kept.wanted.is_empty() {
            // Nothing of the person's yet: take the device as it is, write nothing.
            for (param, v) in &now {
                kept.seen.insert((*param).to_owned(), *v);
            }
            self.save_kept(&store, &kept);
            self.set_kept_status(
                id,
                KeptStatus {
                    state: KeptState::Adopted,
                    differences: Vec::new(),
                    message: format!(
                        "Norse Voice has no settings of its own for the {} yet, so it changed \
                         nothing and uses what the microphone has. Settings you change in Norse \
                         Voice are kept and put back each time it is plugged in.",
                        model.name
                    ),
                },
            );
            return;
        }
        // The person's settings that the device does not have now, and whether the device's own
        // value for it differs from last time (changed elsewhere).
        let mut differ: Vec<(&'static ParamSpec, Value, Value)> = Vec::new();
        let mut elsewhere = false;
        for spec in &specs {
            let (Some(want), Some(have)) = (kept.wanted.get(spec.id), now.get(spec.id)) else {
                continue;
            };
            if same(spec, *want, *have) {
                continue;
            }
            if kept
                .seen
                .get(spec.id)
                .is_some_and(|seen| !same(spec, *seen, *have))
            {
                elsewhere = true;
            }
            differ.push((spec, coerce(spec, *want), *have));
        }
        // The device's own settings, as it came up: never a value that is the person's (after a
        // wake-up it may still hold them), so that never looks like a change elsewhere.
        let own = |kept: &mut KeptSettings| {
            for spec in &specs {
                let Some(have) = now.get(spec.id) else {
                    continue;
                };
                let theirs = kept
                    .wanted
                    .get(spec.id)
                    .is_some_and(|w| same(spec, *w, *have));
                if !theirs {
                    kept.seen.insert(spec.id.to_owned(), *have);
                }
            }
        };
        if elsewhere {
            let differences = differ
                .iter()
                .map(|(spec, mine, have)| KeptDifference {
                    param: spec.id.to_owned(),
                    label: spec.label.to_owned(),
                    mine: *mine,
                    on_device: *have,
                    choices: spec.choices.iter().map(|c| (*c).to_owned()).collect(),
                })
                .collect();
            self.guard().note(
                "kept.conflict",
                format!(
                    "{}: its settings were changed elsewhere; nothing written, the person chooses",
                    model.name
                ),
            );
            self.set_kept_status(
                id,
                KeptStatus {
                    state: KeptState::Conflict,
                    differences,
                    message: format!(
                        "The {} has other settings than when Norse Voice last saw it (changed \
                         in RØDE Central or on another computer). Nothing was changed. Choose \
                         whether to use your Norse Voice settings or keep what is on the \
                         microphone.",
                        model.name
                    ),
                },
            );
            return;
        }
        own(&mut kept);
        self.save_kept(&store, &kept);
        drop(_files);
        differ.extend(audio_wanted(&specs, &kept));
        let status = self.write_kept(id, &device, &differ, unread);
        self.set_kept_status(id, status);
    }

    fn save_kept(&self, store: &nv_profile::kept::KeptStore, kept: &KeptSettings) {
        if let Err(e) = store.save(kept) {
            self.guard().warn(
                "kept.save",
                format!("Could not keep the {} settings: {e}", kept.device),
            );
        }
    }

    /// Writes the person's value of each setting in `differ` (spec, mine, on the device), one at
    /// a time and paced, audio controls last and after [`AUDIO_SETTLE`] (each is read first and
    /// written only if it differs). Returns the status.
    fn write_kept(
        &self,
        id: &str,
        device: &Handle,
        differ: &[(&'static ParamSpec, Value, Value)],
        mut failed: Vec<String>,
    ) -> KeptStatus {
        let name = device.model().name;
        let mut written = Vec::new();
        let mut settled = false;
        for (spec, mine, _) in differ {
            if is_audio_control(spec) && !settled {
                std::thread::sleep(*lock(&self.audio_settle));
                settled = true;
            }
            match self.write_if_needed(id, device, spec, *mine, true) {
                Ok(Written { value, changed }) => {
                    if changed {
                        self.broadcast(&Event::ParamChanged {
                            device: id.to_owned(),
                            param: spec.id.to_owned(),
                            value,
                        });
                    }
                    // An audio control that already had the person's value was not put back.
                    if changed || !is_audio_control(spec) {
                        written.push(format!("{} {}", spec.label, named(spec, value)));
                    }
                }
                Err(e) => failed.push(format!("{}: {e}", spec.label)),
            }
        }
        if !failed.is_empty() {
            self.guard().warn(
                "kept.failed",
                format!("{name}: could not put back {}", failed.join("; ")),
            );
            return KeptStatus {
                state: KeptState::Failed,
                differences: Vec::new(),
                message: format!(
                    "Some of your settings could not be put back on the {name}: {}.",
                    failed.join("; ")
                ),
            };
        }
        KeptStatus {
            state: KeptState::Applied,
            differences: Vec::new(),
            message: if written.is_empty() {
                format!("Your Norse Voice settings are on the {name}.")
            } else {
                format!(
                    "Your Norse Voice settings were put back on the {name} ({}).",
                    written.join(", ")
                )
            },
        }
    }

    /// The person's choice in a settings conflict.
    pub(super) fn resolve_settings(&self, id: &str, choice: KeptChoice) -> Response {
        let Some(device) = self.forgetting(id) else {
            return {
                let devices = lock(&self.devices);
                if devices.iter().any(|e| e.id == id) {
                    error(format!(
                        "{id} does not forget its settings, so there is nothing to choose: \
                         Norse Voice keeps no settings for it."
                    ))
                } else {
                    no_device(id)
                }
            };
        };
        let pending = {
            let devices = lock(&self.devices);
            devices
                .iter()
                .find(|e| e.id == id)
                .and_then(|e| e.kept.clone())
                .filter(|k| k.state == KeptState::Conflict)
        };
        let Some(pending) = pending else {
            return error(format!(
                "There is no settings conflict on {id} to choose about; its settings are as \
                 Norse Voice keeps them."
            ));
        };
        let Some(store) = self.kept.clone() else {
            return super::no_store();
        };
        let model = device.model();
        let files = lock(&self.kept_files);
        let mut kept = store
            .load(model.key)
            .unwrap_or_else(|| KeptSettings::new(model.key));
        let specs: Vec<(&'static ParamSpec, Value, Value)> = pending
            .differences
            .iter()
            .filter_map(|d| {
                let spec = model.param(&d.param)?;
                Some((spec, coerce(spec, d.mine), coerce(spec, d.on_device)))
            })
            .collect();
        // Either way, what is on the device now is its own setting.
        for (spec, _, on_device) in &specs {
            kept.seen.insert(spec.id.to_owned(), *on_device);
        }
        let status = match choice {
            KeptChoice::KeepDevice => {
                for (spec, _, on_device) in &specs {
                    kept.wanted.insert(spec.id.to_owned(), *on_device);
                }
                self.save_kept(&store, &kept);
                drop(files);
                KeptStatus {
                    state: KeptState::Applied,
                    differences: Vec::new(),
                    message: format!(
                        "Kept what is on the {}; Norse Voice uses these settings from now on.",
                        model.name
                    ),
                }
            }
            KeptChoice::UseMine => {
                self.save_kept(&store, &kept);
                drop(files);
                let mut specs = specs;
                specs.extend(audio_wanted(&self.keepable(&device), &kept));
                self.write_kept(id, &device, &specs, Vec::new())
            }
        };
        self.set_kept_status(id, status);
        let devices = lock(&self.devices);
        match devices.iter().find(|e| e.id == id) {
            Some(entry) => Response::SettingsResolved {
                device: super::summary(entry),
            },
            None => no_device(id),
        }
    }
}

/// The audio controls among `specs` the person set in Norse Voice, as (spec, theirs, theirs): they
/// are read only when they are put back ([`Service::write_kept`] reads before it writes).
fn audio_wanted(
    specs: &[&'static ParamSpec],
    kept: &KeptSettings,
) -> Vec<(&'static ParamSpec, Value, Value)> {
    specs
        .iter()
        .filter(|spec| is_audio_control(spec))
        .filter_map(|spec| {
            let want = coerce(spec, *kept.wanted.get(spec.id)?);
            Some((*spec, want, want))
        })
        .collect()
}

/// Waits on logind for the computer to wake up, and puts kept settings back each time. Ends
/// when the service is gone or the bus connection ends.
fn run_resume_listener(target: &LogindTarget, me: &std::sync::Weak<Service>) {
    let note = |text: String| {
        if let Some(s) = me.upgrade() {
            s.guard().note("kept.resume", text);
        }
    };
    let conn = match crate::autopause::connect_logind(target) {
        Ok(c) => c,
        Err(e) => {
            note(format!(
                "Settings are not put back after a wake-up: {e} (they still are on connect)"
            ));
            return;
        }
    };
    let signals = zbus::blocking::Proxy::new(&conn, LOGIND_SERVICE, LOGIND_PATH, LOGIND_INTERFACE)
        .and_then(|p| p.receive_signal("PrepareForSleep"));
    let signals = match signals {
        Ok(s) => s,
        Err(e) => {
            note(format!(
                "Settings are not put back after a wake-up: logind: {e} (they still are on \
                 connect)"
            ));
            return;
        }
    };
    for msg in signals {
        let Ok(going_to_sleep) = msg.body().deserialize::<bool>() else {
            continue;
        };
        let Some(service) = me.upgrade() else {
            return;
        };
        if !going_to_sleep {
            service.after_resume();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ClientRole;
    use nv_drivers::models::{NT_USB_PLUS, PODMIC_USB};
    use nv_guard::Sentinel;
    use nv_ipc::Request;
    use nv_profile::Store;
    use nv_profile::kept::KeptStore;
    use nv_sim::{SimDevice, SimHandle};
    use std::collections::HashMap;
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    /// A service with its own profile folder (and so its own kept settings) in a temporary
    /// folder. Nothing here opens a device: the microphones are `nv-sim` devices pretending to
    /// be real, so the safety layer treats them as hardware.
    fn service() -> (tempfile::TempDir, Arc<Service>) {
        let dir = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-kept-test").start_detached();
        let svc = Service::new(
            Sentinel::new(guard),
            Some(Store::new(dir.path().join("profiles"))),
            None,
        );
        svc.set_audio_settle(Duration::ZERO);
        (dir, svc)
    }

    use std::sync::Arc;

    /// Plugs in an NT-USB+ that starts with the settings it has saved (its defaults, with
    /// `saved` on top) and returns its id and handle.
    fn plug(svc: &Service, saved: &[(&'static str, Value)]) -> (String, SimHandle) {
        let sim = SimDevice::pretending_real(&NT_USB_PLUS);
        let h = sim.handle();
        for (p, v) in saved {
            h.set(p, *v);
        }
        (svc.add_sim_as_hardware(sim), h)
    }

    fn unplug(svc: &Service, id: &str) {
        let mut devices = lock(&svc.devices);
        let at = devices.iter().position(|e| e.id == id).unwrap();
        svc.remove_at(&mut devices, at, "test");
    }

    fn kept_status(svc: &Service, id: &str) -> KeptStatus {
        let devices = lock(&svc.devices);
        let e = devices.iter().find(|e| e.id == id).unwrap();
        super::super::summary(e).kept.expect("a kept status")
    }

    fn set(svc: &Service, id: &str, param: &str, value: Value) -> Response {
        svc.handle(Request::Set {
            device: id.into(),
            param: param.into(),
            value,
        })
    }

    fn kept_file(dir: &tempfile::TempDir) -> KeptSettings {
        KeptStore::beside(&dir.path().join("profiles"))
            .load("nt-usb-plus")
            .unwrap()
    }

    fn no_writes(h: &SimHandle) {
        assert_eq!(h.writes(), [], "nothing may be written");
    }

    #[test]
    fn with_nothing_kept_nothing_is_written_and_the_microphone_is_taken_as_it_is() {
        let (dir, svc) = service();
        let (id, h) = plug(&svc, &[("hpf.mode", Value::Choice(2))]);
        no_writes(&h);
        let st = kept_status(&svc, &id);
        assert_eq!(st.state, KeptState::Adopted);
        assert!(st.message.contains("changed nothing"), "{}", st.message);
        // Its own settings are remembered; gain (an audio control the person never set) is not
        // even read.
        let k = kept_file(&dir);
        assert!(k.wanted.is_empty());
        assert!(matches!(
            k.seen["hpf.mode"],
            Value::Choice(2) | Value::Number(2.0)
        ));
        assert!(!k.seen.contains_key("input.gain"));
        assert_eq!(h.reads_of("input.gain"), 0);
        // The headphone level is not verified: never read.
        assert_eq!(h.reads_of("headphone.level"), 0);
    }

    #[test]
    fn on_reconnect_only_the_settings_that_differ_are_written_one_at_a_time() {
        let (dir, svc) = service();
        let saved = [
            ("hpf.mode", Value::Choice(2)),
            ("comp.enabled", Value::Bool(true)),
        ];
        let (id, h) = plug(&svc, &saved);
        // The person changes two settings in Norse Voice.
        assert!(matches!(
            set(&svc, &id, "hpf.mode", Value::Choice(1)),
            Response::Set { .. }
        ));
        assert!(matches!(
            set(&svc, &id, "gate.enabled", Value::Bool(true)),
            Response::Set { .. }
        ));
        let k = kept_file(&dir);
        assert_eq!(k.wanted.len(), 2);
        unplug(&svc, &id);

        // Plugged in again: it is back on its saved settings (RAM forgotten).
        let (id, h2) = plug(&svc, &saved);
        assert_eq!(
            h2.writes(),
            [
                ("hpf.mode", Value::Choice(1)),
                ("gate.enabled", Value::Bool(true))
            ]
        );
        assert_eq!(kept_status(&svc, &id).state, KeptState::Applied);
        // The compressor, which the person never touched, was read and not written.
        assert!(h2.reads_of("comp.enabled") >= 1);
        drop(h);

        // The service restarts (the device stays plugged in, still holding the person's settings
        // in RAM): read, nothing differs, nothing written.
        h2.clear_log();
        svc.restore_kept(&id, Why::Connected);
        no_writes(&h2);
        assert_eq!(kept_status(&svc, &id).state, KeptState::Applied);
    }

    #[test]
    fn after_a_wake_up_settings_still_in_ram_are_left_and_never_look_changed() {
        let (dir, svc) = service();
        let saved = [("hpf.mode", Value::Choice(2))];
        let (id, _) = plug(&svc, &saved);
        set(&svc, &id, "hpf.mode", Value::Choice(0));
        unplug(&svc, &id);
        let (id, h) = plug(&svc, &saved);
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(0))]);
        let seen_before = kept_file(&dir).seen;
        // Woke up: the microphone kept the person's value in RAM.
        h.clear_log();
        svc.restore_kept(&id, Why::Resumed);
        no_writes(&h);
        assert_eq!(
            kept_file(&dir).seen,
            seen_before,
            "the person's value is not 'seen'"
        );
        // Woke up after it lost power: back on its saved settings, put back without asking.
        h.set("hpf.mode", Value::Choice(2));
        svc.restore_kept(&id, Why::Resumed);
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(0))]);
        assert_eq!(kept_status(&svc, &id).state, KeptState::Applied);
    }

    #[test]
    fn a_microphone_changed_elsewhere_is_not_overwritten_and_the_person_chooses() {
        let (dir, svc) = service();
        let (ours, theirs) = UnixStream::pair().unwrap();
        svc.subscribe(&theirs).unwrap();
        let mut events = BufReader::new(ours);
        let _: Option<Response> = nv_ipc::recv(&mut events).unwrap(); // Subscribed

        let saved = [
            ("hpf.mode", Value::Choice(2)),
            ("bass.enabled", Value::Bool(true)),
        ];
        let (id, _) = plug(&svc, &saved);
        set(&svc, &id, "hpf.mode", Value::Choice(1));
        unplug(&svc, &id);
        // "Save changes" in Central stored the filter off and Big Bottom off.
        let changed = [
            ("hpf.mode", Value::Choice(0)),
            ("bass.enabled", Value::Bool(false)),
        ];
        let (id, h) = plug(&svc, &changed);
        no_writes(&h);
        let st = kept_status(&svc, &id);
        assert_eq!(st.state, KeptState::Conflict);
        assert_eq!(
            st.differences.len(),
            1,
            "only settings the person has one of"
        );
        let d = &st.differences[0];
        assert_eq!(
            (d.param.as_str(), d.mine, d.on_device),
            ("hpf.mode", Value::Choice(1), Value::Choice(0))
        );
        // The clients were told, with a dedicated event.
        let mut got_conflict = false;
        while let Ok(Some(ev)) = nv_ipc::recv::<Event>(&mut events) {
            if let Event::SettingsConflict {
                device,
                differences,
            } = ev
            {
                assert_eq!(device, id);
                assert_eq!(differences.len(), 1);
                got_conflict = true;
                break;
            }
        }
        assert!(got_conflict);

        // The assistant may not choose for the person.
        let req = Request::ResolveSettings {
            device: id.clone(),
            choice: KeptChoice::UseMine,
        };
        let Response::Error { message } = svc.handle_for_client(req.clone(), "mcp") else {
            panic!("the assistant chose")
        };
        assert!(message.contains("Refused"), "{message}");
        assert_eq!(ClientRole::from_hello("mcp"), ClientRole::Mcp);
        no_writes(&h);

        // The person: "Use my Norse Voice settings".
        let Response::SettingsResolved { device } = svc.handle(req) else {
            panic!("not resolved")
        };
        assert_eq!(device.kept.unwrap().state, KeptState::Applied);
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(1))]);
        // Its own settings are now what Central saved: next time it is put back silently.
        let k = kept_file(&dir);
        assert!(matches!(
            k.seen["hpf.mode"],
            Value::Choice(0) | Value::Number(0.0)
        ));
        unplug(&svc, &id);
        let (id, h) = plug(&svc, &changed);
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(1))]);
        assert_eq!(kept_status(&svc, &id).state, KeptState::Applied);
        // Nothing to choose about now.
        assert!(matches!(
            svc.handle(Request::ResolveSettings {
                device: id,
                choice: KeptChoice::KeepDevice
            }),
            Response::Error { .. }
        ));
    }

    #[test]
    fn keeping_what_is_on_the_microphone_writes_nothing_and_makes_it_the_persons() {
        let (dir, svc) = service();
        let (id, _) = plug(&svc, &[("comp.enabled", Value::Bool(true))]);
        set(&svc, &id, "comp.enabled", Value::Bool(false));
        unplug(&svc, &id);
        let (id, h) = plug(
            &svc,
            &[
                ("comp.enabled", Value::Bool(true)),
                ("hpf.mode", Value::Choice(1)),
            ],
        );
        // The compressor reads on, as it did last time: not a change elsewhere. Put back.
        assert_eq!(h.writes(), [("comp.enabled", Value::Bool(false))]);
        unplug(&svc, &id);
        // The person sets the high-pass too; then Central saves another one.
        let (id, _) = plug(
            &svc,
            &[
                ("comp.enabled", Value::Bool(true)),
                ("hpf.mode", Value::Choice(1)),
            ],
        );
        set(&svc, &id, "hpf.mode", Value::Choice(0));
        unplug(&svc, &id);
        let (id, h) = plug(
            &svc,
            &[
                ("comp.enabled", Value::Bool(true)),
                ("hpf.mode", Value::Choice(2)),
            ],
        );
        assert_eq!(kept_status(&svc, &id).state, KeptState::Conflict);
        no_writes(&h);
        let Response::SettingsResolved { device } = svc.handle(Request::ResolveSettings {
            device: id.clone(),
            choice: KeptChoice::KeepDevice,
        }) else {
            panic!("not resolved")
        };
        assert_eq!(device.kept.unwrap().state, KeptState::Applied);
        no_writes(&h);
        let k = kept_file(&dir);
        assert!(matches!(
            k.wanted["hpf.mode"],
            Value::Choice(2) | Value::Number(2.0)
        ));
        // Everything that differed was shown, and all of it is kept as it is on the microphone.
        assert!(matches!(k.wanted["comp.enabled"], Value::Bool(true)));
        assert!(h.writes().is_empty());
    }

    #[test]
    fn firmware_1_0_0_gets_nothing_not_even_a_question() {
        let (dir, svc) = service();
        let sim = SimDevice::pretending_real(&NT_USB_PLUS).on_firmware("1.0.0");
        let h = sim.handle();
        let id = svc.add_sim_as_hardware(sim);
        let Response::Error { message } = set(&svc, &id, "hpf.mode", Value::Choice(1)) else {
            panic!("written on 1.0.0")
        };
        assert!(message.contains("firmware 1.0.0"), "{message}");
        no_writes(&h);
        for p in NT_USB_PLUS.params {
            assert_eq!(h.reads_of(p.id), 0, "{}", p.id);
        }
        assert!(
            KeptStore::beside(&dir.path().join("profiles"))
                .load("nt-usb-plus")
                .is_none()
        );
    }

    /// [`plug`] with the system's gain on its sound card (PipeWire puts it to its maximum, 24 dB,
    /// when the microphone is plugged in).
    fn plug_with_gain(svc: &Service, gain: f32) -> (String, SimHandle) {
        let sim = SimDevice::pretending_real(&NT_USB_PLUS);
        let h = sim.handle();
        h.set("input.gain", Value::Number(gain));
        (svc.add_sim_as_hardware(sim), h)
    }

    #[test]
    fn gain_set_in_norse_voice_goes_to_the_sound_card_and_is_kept() {
        let (dir, svc) = service();
        let (id, h) = plug_with_gain(&svc, 24.0);
        let r = set(&svc, &id, "input.gain", Value::Number(12.0));
        assert_eq!(
            r,
            Response::Set {
                value: Value::Number(12.0)
            }
        );
        assert_eq!(h.card().raw("Mic Capture Volume"), Some(vec![12]));
        assert!(kept_file(&dir).wanted.contains_key("input.gain"));
        // The app's live value is the one read back.
        let Response::State { params, .. } = svc.handle(Request::State { device: id }) else {
            panic!("state")
        };
        let gain = params.iter().find(|p| p.id == "input.gain").unwrap();
        assert_eq!(gain.value, Some(Value::Number(12.0)));
        assert!(gain.writable);
    }

    #[test]
    fn gain_moved_by_the_system_is_shown_and_never_a_change_elsewhere() {
        let (dir, svc) = service();
        let (id, h) = plug_with_gain(&svc, 24.0);
        set(&svc, &id, "hpf.mode", Value::Choice(1));
        set(&svc, &id, "input.gain", Value::Number(12.0));
        // The system's slider moves it: the next read shows it.
        h.card().set_raw("Mic Capture Volume", 18);
        let Response::State { params, .. } = svc.handle(Request::State { device: id.clone() })
        else {
            panic!("state")
        };
        let gain = params.iter().find(|p| p.id == "input.gain").unwrap();
        assert_eq!(gain.value, Some(Value::Number(18.0)));
        unplug(&svc, &id);
        // Plugged in again with whatever gain the system gives it, twice: never a conflict, and
        // gain is never taken as the microphone's own.
        for system in [24.0, 20.0] {
            let (id, h) = plug_with_gain(&svc, system);
            let st = kept_status(&svc, &id);
            assert_eq!(st.state, KeptState::Applied, "{}", st.message);
            assert_eq!(h.get("input.gain"), Some(Value::Number(12.0)));
            assert!(!kept_file(&dir).seen.contains_key("input.gain"));
            unplug(&svc, &id);
        }
        // Already at the person's value: read, not written again.
        let (_, h) = plug_with_gain(&svc, 12.0);
        assert!(h.writes().iter().all(|(p, _)| *p != "input.gain"));
        assert_eq!(h.reads_of("input.gain"), 1);
    }

    #[test]
    fn gain_is_put_back_only_when_the_person_set_it_and_last() {
        let (dir, svc) = service();
        let (id, _) = plug_with_gain(&svc, 24.0);
        set(&svc, &id, "hpf.mode", Value::Choice(1));
        unplug(&svc, &id);
        // The system put gain to its maximum on connect; the person never set gain: left alone.
        let (id, h) = plug_with_gain(&svc, 24.0);
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(1))]);
        assert_eq!(h.reads_of("input.gain"), 0);
        // Now the person sets gain in Norse Voice (through the sound card).
        set(&svc, &id, "input.gain", Value::Number(12.0));
        assert!(kept_file(&dir).wanted.contains_key("input.gain"));
        unplug(&svc, &id);
        let (_, h) = plug_with_gain(&svc, 24.0);
        assert_eq!(
            h.writes(),
            [
                ("hpf.mode", Value::Choice(1)),
                ("input.gain", Value::Number(12.0))
            ],
            "HID settings first, the audio control last"
        );
    }

    #[test]
    fn a_plain_simulation_never_changes_the_persons_kept_settings() {
        let (dir, svc) = service();
        let id = svc.add_simulated(&NT_USB_PLUS);
        set(&svc, &id, "hpf.mode", Value::Choice(1));
        assert!(
            KeptStore::beside(&dir.path().join("profiles"))
                .load("nt-usb-plus")
                .is_none()
        );
        // And a PodMic USB (not known to forget) gets nothing put back.
        let sim = SimDevice::pretending_real(&PODMIC_USB);
        let h = sim.handle();
        let pid = svc.add_sim_as_hardware(sim);
        set(&svc, &pid, "hpf.enabled", Value::Bool(true));
        assert!(
            KeptStore::beside(&dir.path().join("profiles"))
                .load("podmic-usb")
                .is_none()
        );
        let devices = lock(&svc.devices);
        assert!(devices.iter().find(|e| e.id == pid).unwrap().kept.is_none());
        drop(devices);
        assert_eq!(h.writes(), [("hpf.enabled", Value::Bool(true))]);
    }

    #[test]
    fn the_podmic_mute_is_watched_and_never_written() {
        let (_dir, svc) = service();
        let sim = SimDevice::pretending_real(&PODMIC_USB);
        let h = sim.handle();
        let id = svc.add_sim_as_hardware(sim);
        assert!(svc.needs_watch(), "a bound PodMic USB is watched (D17.50)");
        let mut last = HashMap::new();
        let ev = svc.watch_events(&mut last);
        assert!(
            matches!(&ev[..], [Event::ParamChanged { param, value: Value::Bool(false), .. }] if param == "input.mute"),
            "{ev:?}"
        );
        assert!(svc.watch_events(&mut last).is_empty(), "nothing new");
        // The wheel mutes it: noticed on the next round.
        h.set("input.mute", Value::Bool(true));
        let ev = svc.watch_events(&mut last);
        assert!(
            matches!(&ev[..], [Event::ParamChanged { param, value: Value::Bool(true), .. }] if param == "input.mute"),
            "{ev:?}"
        );
        assert!(h.reads_of("input.mute") >= 3);
        // Shown read-only, and no client can write it.
        let Response::State { params, .. } = svc.handle(Request::State { device: id.clone() })
        else {
            panic!("state")
        };
        let mute = params.iter().find(|p| p.id == "input.mute").unwrap();
        assert_eq!(mute.value, Some(Value::Bool(true)));
        assert!(!mute.writable);
        for client in ["app", "cli", "mcp"] {
            let r = svc.handle_for_client(
                Request::Set {
                    device: id.clone(),
                    param: "input.mute".into(),
                    value: Value::Bool(false),
                },
                client,
            );
            assert!(matches!(r, Response::Error { .. }), "{client}: {r:?}");
        }
        assert!(h.writes().iter().all(|(p, _)| *p != "input.mute"));
        // Unplugged: nothing left to watch.
        unplug(&svc, &id);
        assert!(!svc.needs_watch());
    }

    fn plug_podmic(svc: &Service, gain: f32, hpf: bool) -> (String, SimHandle) {
        let sim = SimDevice::pretending_real(&PODMIC_USB);
        let h = sim.handle();
        h.set("input.gain", Value::Number(gain));
        h.set("hpf.enabled", Value::Bool(hpf));
        (svc.add_sim_as_hardware(sim), h)
    }

    #[test]
    fn the_podmic_keeps_its_own_settings_and_only_gain_is_put_back() {
        let (dir, svc) = service();
        // Plugged in: the system sets gain to its maximum (63 dB). Nothing of the person's yet:
        // nothing read but what the safety layer reads anyway, nothing written, nothing to say.
        let (id, h) = plug_podmic(&svc, 63.0, false);
        no_writes(&h);
        {
            let devices = lock(&svc.devices);
            let e = devices.iter().find(|e| e.id == id).unwrap();
            assert!(super::super::summary(e).kept.is_none());
        }
        // The person sets the high-pass filter and gain in Norse Voice.
        set(&svc, &id, "hpf.enabled", Value::Bool(true));
        set(&svc, &id, "input.gain", Value::Number(50.0));
        let k = KeptStore::beside(&dir.path().join("profiles"))
            .load("podmic-usb")
            .unwrap();
        // Only gain is kept: the microphone keeps the filter itself.
        assert_eq!(k.wanted.keys().collect::<Vec<_>>(), ["input.gain"]);
        unplug(&svc, &id);
        // Plugged in again: the filter is still on in the microphone, gain at the system's 63 dB.
        let (id, h) = plug_podmic(&svc, 63.0, true);
        assert_eq!(h.writes(), [("input.gain", Value::Number(50.0))]);
        assert_eq!(
            h.reads_of("hpf.enabled"),
            0,
            "its own settings are never compared"
        );
        let st = kept_status(&svc, &id);
        assert_eq!(st.state, KeptState::Applied, "{}", st.message);
        assert!(st.message.contains("Gain"), "{}", st.message);
        // Nothing to choose about on a microphone that keeps its settings.
        let r = svc.handle(Request::ResolveSettings {
            device: id.clone(),
            choice: KeptChoice::UseMine,
        });
        assert!(matches!(r, Response::Error { .. }), "{r:?}");
    }
}
