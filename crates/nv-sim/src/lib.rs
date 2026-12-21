//! Simulated devices. They keep their settings in memory, start from the model's defaults and are
//! marked as simulated, so the safety layer lets them be written without verification. Used by the
//! service with `--sim podmic-usb,wireless-micro` and in tests.
//!
//! A test can also have one pretend to be real hardware ([`SimDevice::pretending_real`]): it then
//! meets every check a real device meets (verified parameters and firmware only, read-back, the
//! write rate), which a plain simulated device skips. That only ever adds checks; nothing in this
//! crate can take one away from a real device.
//!
//! The parameters a real driver sets through the system's sound card rather than HID (gain on the
//! PodMic USB and the NT-USB+, `nv_drivers::uac`) live on a made-up sound card
//! ([`FakeCard`]) in raw steps, read and written with the real driver's mapping and checks. The
//! system's own slider is [`SimHandle::card`] with [`FakeCard::set_raw`]. Nothing here opens
//! `/dev/snd`.

use nv_core::{DeviceModel, ParamSpec, Value};
use nv_drivers::uac::{UacVolume, fake::FakeCard, volume_for};
use nv_drivers::{Driver, DriverError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// What a simulated device holds, shared with its [`SimHandle`].
#[derive(Default)]
struct SimState {
    values: HashMap<&'static str, Value>,
    /// The made-up sound card that holds the model's USB audio volumes.
    card: FakeCard,
    /// Those volumes (the real driver's `audio_controls`).
    volumes: &'static [UacVolume],
    /// Every write through the driver, in order.
    writes: Vec<(&'static str, Value)>,
    /// Every read through the driver, in order.
    reads: Vec<&'static str>,
}

/// Whether the driver of a model has a way to write a parameter (see `Driver::write_path`).
type WritePath = fn(&ParamSpec) -> Result<(), String>;

/// A simulated device of one model.
pub struct SimDevice {
    model: &'static DeviceModel,
    state: Arc<Mutex<SimState>>,
    /// Pretends to be real hardware (tests): the safety layer treats it as such.
    as_hardware: bool,
    /// The firmware it reports when it pretends to be real hardware.
    firmware: Option<String>,
    /// The parameters the service reads again now and then (D16, D17.50).
    watched: &'static [&'static str],
    /// What the real driver can write at all (`None`: everything, as a plain simulation).
    write_path: Option<WritePath>,
}

/// A test's view of a simulated device from outside the driver: what was written and read, and
/// changes the person makes on the device itself (a wheel, RØDE Central, another computer).
#[derive(Clone)]
pub struct SimHandle(Arc<Mutex<SimState>>);

impl SimHandle {
    fn state(&self) -> MutexGuard<'_, SimState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes a value on the device, as the person does on it (no driver call, nothing logged).
    /// A USB audio volume is set on the sound card, as the system's slider does (a value outside
    /// its range changes nothing).
    pub fn set(&self, param: &'static str, value: Value) {
        let mut s = self.state();
        match (volume_for(s.volumes, param), value) {
            (Some(v), Value::Number(db)) => {
                if let Some(raw) = v.raw(db) {
                    s.card.set_raw(v.control, raw);
                }
            }
            _ => {
                s.values.insert(param, value);
            }
        }
    }

    /// The value the device holds now.
    pub fn get(&self, param: &str) -> Option<Value> {
        let s = self.state();
        match volume_for(s.volumes, param) {
            Some(v) => v.read(&mut s.card.clone()).ok().map(Value::Number),
            None => s.values.get(param).copied(),
        }
    }

    /// The made-up sound card behind the USB audio volumes (gain), as the system sees it.
    pub fn card(&self) -> FakeCard {
        self.state().card.clone()
    }

    /// Every write through the driver so far, in order.
    pub fn writes(&self) -> Vec<(&'static str, Value)> {
        self.state().writes.clone()
    }

    /// How often `param` was read through the driver.
    pub fn reads_of(&self, param: &str) -> usize {
        self.state().reads.iter().filter(|p| **p == param).count()
    }

    /// Forgets what was written and read (the values stay).
    pub fn clear_log(&self) {
        let mut s = self.state();
        s.writes.clear();
        s.reads.clear();
    }
}

impl SimDevice {
    /// A simulated device with the model's default values. The volumes the real driver sets
    /// through the sound card start there, at their defaults.
    pub fn new(model: &'static DeviceModel) -> Self {
        let volumes = nv_drivers::driver_for(model).map_or(&[][..], |d| d.audio_controls);
        let card = FakeCard::new();
        for v in volumes {
            let raw = model
                .param(v.param)
                .and_then(|p| match p.default {
                    Value::Number(db) => v.raw(db),
                    _ => None,
                })
                .unwrap_or(v.raw_max);
            card.add(v.control, v.raw_min, v.raw_max, 1, raw);
        }
        SimDevice {
            model,
            state: Arc::new(Mutex::new(SimState {
                values: model
                    .params
                    .iter()
                    .filter(|p| volume_for(volumes, p.id).is_none())
                    .map(|p| (p.id, p.default))
                    .collect(),
                card,
                volumes,
                ..SimState::default()
            })),
            as_hardware: false,
            firmware: None,
            watched: &[],
            write_path: None,
        }
    }

    /// A device that says it is real hardware, on the first firmware the model has verified (or
    /// on a made-up one when it has none), watched like the model's real driver and able to
    /// write only what that driver can (gain through the sound card, the rest over HID). The
    /// safety layer
    /// then refuses what it refuses on a real device: unverified parameters, unverified firmware,
    /// parameters without a write path, and writes that are not read back. For end-to-end tests
    /// of those rules; it is stricter than [`new`](Self::new), never looser.
    pub fn pretending_real(model: &'static DeviceModel) -> Self {
        let driver = nv_drivers::driver_for(model);
        SimDevice {
            write_path: driver.map(|d| d.write_path),
            as_hardware: true,
            firmware: Some(
                model
                    .verified_firmware
                    .first()
                    .copied()
                    .unwrap_or("0.0.0-simulated")
                    .to_owned(),
            ),
            watched: driver.map_or(&[], |d| d.watched),
            ..Self::new(model)
        }
    }

    /// The same device reporting another firmware (only matters when it pretends to be real).
    pub fn on_firmware(mut self, firmware: &str) -> Self {
        self.firmware = Some(firmware.to_owned());
        self
    }

    /// A handle to look at and change the device from outside the driver.
    pub fn handle(&self) -> SimHandle {
        SimHandle(Arc::clone(&self.state))
    }

    fn state(&self) -> MutexGuard<'_, SimState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Driver for SimDevice {
    fn model(&self) -> &'static DeviceModel {
        self.model
    }

    fn firmware(&self) -> Option<String> {
        if self.as_hardware {
            self.firmware.clone()
        } else {
            Some("simulated".into())
        }
    }

    fn is_simulated(&self) -> bool {
        !self.as_hardware
    }

    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError> {
        let mut s = self.state();
        s.reads.push(param.id);
        if let Some(v) = volume_for(s.volumes, param.id) {
            return v
                .read(&mut s.card)
                .map(Value::Number)
                .map_err(|e| DriverError(e.to_string()));
        }
        s.values
            .get(param.id)
            .copied()
            .ok_or_else(|| DriverError(format!("no value for {}", param.id)))
    }

    fn write(&mut self, param: &ParamSpec, value: Value) -> Result<(), DriverError> {
        let mut s = self.state();
        s.writes.push((param.id, value));
        if let Some(v) = volume_for(s.volumes, param.id) {
            let Value::Number(db) = value else {
                return Err(DriverError(format!("{} is a number", param.id)));
            };
            return v
                .write(&mut s.card, db)
                .map_err(|e| DriverError(e.to_string()));
        }
        s.values.insert(param.id, value);
        Ok(())
    }

    fn quantize(&self, param: &ParamSpec, value: Value) -> Value {
        match (volume_for(self.state().volumes, param.id), value) {
            (Some(v), Value::Number(db)) => Value::Number(v.quantize(db)),
            _ => value,
        }
    }

    fn watched(&self) -> &'static [&'static str] {
        self.watched
    }

    fn write_path(&self, param: &ParamSpec) -> Result<(), DriverError> {
        match (self.as_hardware, self.write_path) {
            (true, Some(path)) => path(param).map_err(DriverError),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_drivers::models::{
        NT_USB_PLUS, NT_USB_PLUS_COVERAGE, PODMIC_USB, PODMIC_USB_COVERAGE, Slot,
    };

    #[test]
    fn a_simulated_podmic_has_every_setting_of_the_coverage_table() {
        let mut sim = SimDevice::new(&PODMIC_USB);
        for slot in PODMIC_USB_COVERAGE {
            if let Slot::Param(id) = *slot {
                let p = PODMIC_USB.param(id).unwrap();
                assert_eq!(sim.read(p).unwrap(), p.default, "{id}");
            }
        }
        let mode = PODMIC_USB.param("processing.mode").unwrap();
        sim.write(mode, Value::Choice(0)).unwrap();
        assert_eq!(sim.read(mode).unwrap(), Value::Choice(0), "Off");
    }

    #[test]
    fn a_simulated_nt_usb_plus_has_every_setting_of_its_coverage_table() {
        let mut sim = SimDevice::new(&NT_USB_PLUS);
        for slot in NT_USB_PLUS_COVERAGE {
            if let Slot::Param(id) = *slot {
                let p = NT_USB_PLUS.param(id).unwrap();
                assert_eq!(sim.read(p).unwrap(), p.default, "{id}");
            }
        }
        let hpf = NT_USB_PLUS.param("hpf.mode").unwrap();
        sim.write(hpf, Value::Choice(2)).unwrap();
        assert_eq!(sim.read(hpf).unwrap(), Value::Choice(2), "100 Hz");
        assert!(NT_USB_PLUS.param("processing.mode").is_none());
    }

    #[test]
    fn a_device_pretending_to_be_real_is_watched_like_its_driver_and_logs_its_calls() {
        let sim = SimDevice::pretending_real(&PODMIC_USB);
        assert_eq!(sim.watched(), ["input.mute"]);
        assert_eq!(sim.firmware().as_deref(), Some("1.1.9"));
        assert!(SimDevice::new(&PODMIC_USB).watched().is_empty());
        let mut nt = SimDevice::pretending_real(&NT_USB_PLUS).on_firmware("1.0.0");
        assert_eq!(nt.firmware().as_deref(), Some("1.0.0"));
        let h = nt.handle();
        let hpf = NT_USB_PLUS.param("hpf.mode").unwrap();
        h.set("hpf.mode", Value::Choice(2));
        assert_eq!(nt.read(hpf).unwrap(), Value::Choice(2));
        nt.write(hpf, Value::Choice(1)).unwrap();
        assert_eq!(h.writes(), [("hpf.mode", Value::Choice(1))]);
        assert_eq!(h.reads_of("hpf.mode"), 1);
        assert_eq!(h.get("hpf.mode"), Some(Value::Choice(1)));
        // Like the real driver, it writes gain (through the sound card) but never mute, and
        // not the unverified headphone level's missing HID report.
        let gain = NT_USB_PLUS.param("input.gain").unwrap();
        assert!(nt.write_path(gain).is_ok());
        assert!(nt.write_path(hpf).is_ok());
        assert!(
            nt.write_path(NT_USB_PLUS.param("headphone.level").unwrap())
                .is_err()
        );
        let sim = SimDevice::pretending_real(&PODMIC_USB);
        assert!(
            sim.write_path(PODMIC_USB.param("input.mute").unwrap())
                .is_err()
        );
    }

    #[test]
    fn gain_lives_on_a_made_up_sound_card_in_raw_steps() {
        let mut sim = SimDevice::pretending_real(&PODMIC_USB);
        let h = sim.handle();
        let card = h.card();
        let gain = PODMIC_USB.param("input.gain").unwrap();
        // The default 40 dB is raw 18 (22 dB at raw 0).
        assert_eq!(card.raw("Mic Capture Volume"), Some(vec![18]));
        assert_eq!(sim.read(gain).unwrap(), Value::Number(40.0));
        assert_eq!(sim.quantize(gain, Value::Number(45.4)), Value::Number(45.0));
        sim.write(gain, Value::Number(45.0)).unwrap();
        assert_eq!(card.raw("Mic Capture Volume"), Some(vec![23]));
        assert_eq!(h.writes(), [("input.gain", Value::Number(45.0))]);
        // The system's slider moves it.
        card.set_raw("Mic Capture Volume", 41);
        assert_eq!(sim.read(gain).unwrap(), Value::Number(63.0));
        assert_eq!(h.get("input.gain"), Some(Value::Number(63.0)));
        h.set("input.gain", Value::Number(30.0));
        assert_eq!(card.raw("Mic Capture Volume"), Some(vec![8]));
        // The NT-USB+: 0 to 24 dB, 10 dB from the factory.
        let nt = SimDevice::new(&NT_USB_PLUS);
        assert_eq!(nt.handle().card().raw("Mic Capture Volume"), Some(vec![10]));
        // A model without such volumes has an empty card.
        let wm = SimDevice::new(&nv_drivers::models::WIRELESS_MICRO);
        assert_eq!(wm.handle().card().raw("Mic Capture Volume"), None);
    }
}
