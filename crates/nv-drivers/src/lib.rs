//! Device models, the [`Driver`] trait, the safety layer ([`Device`]) and read-only detection.
//!
//! Every read and write goes through [`Device`], never straight to a driver. It checks, in order:
//! the value fits the parameter (never clamped), the sentinel allows the capability on this device
//! (D4), and for real hardware: RustGuard is on (not `RUSTGUARD=off`), the parameter is verified
//! for the access asked for, and the firmware is one we have captured (CONTRIBUTING.md; reads
//! too, since a query is also a report sent to the device). Then the driver call runs inside the
//! capability's RustGuard feature, a write is read back, and every value a driver reports must fit
//! the parameter.
//!
//! Real drivers are built from a transport ([`hidraw`], or [`replay`] in tests) and a [`codec`],
//! joined by [`hid::HidDriver`], which runs as a RustGuard feature `driver.<model>` with a breaker.
//! Every outgoing report is a [`transport::CheckedReport`], which only exists after the block list
//! in [`forbidden`] has passed it.

pub mod codec;
pub mod descriptor;
pub mod detect;
pub mod forbidden;
pub mod hid;
pub mod hidraw;
pub mod models;
pub mod nt_usb_plus;
pub mod podmic_usb;
pub mod replay;
pub mod rode_dsp;
pub mod transport;
pub mod uac;
pub mod wireless_micro;

use norse_rustguard::Feature;
use nv_core::{DeviceModel, ParamKind, ParamSpec, Value, ValueError};
use nv_guard::{Denied, Sentinel};
use std::fmt;

/// A real driver: which model it speaks, its RustGuard feature, and how to bind it to a device.
pub struct DriverInfo {
    /// The model.
    pub model: &'static DeviceModel,
    /// The RustGuard feature id (`driver.<model>`).
    pub feature: &'static str,
    /// One sentence for the feature list.
    pub explain: &'static str,
    /// Binds a driver to the device's control node. Must not open or send anything.
    pub connect: fn(&hidraw::HidrawNode, Option<String>, Feature) -> Box<dyn Driver>,
    /// The parameters its driver reports as [`Driver::watched`] (D16, D17.50), so a simulated
    /// device that stands in for this model in tests is watched the same way.
    pub watched: &'static [&'static str],
    /// Its driver's [`Driver::write_path`] (the codec's answer, no device needed), so a simulated
    /// device that stands in for this model in tests can write only what the real one can.
    pub write_path: fn(&ParamSpec) -> Result<(), String>,
    /// The parameters that are volumes of the device's USB audio interface, set through the
    /// system's sound card controls rather than HID ([`uac`]), so a simulated device that stands
    /// in for this model in tests keeps them the same way.
    pub audio_controls: &'static [uac::UacVolume],
}

/// Every real driver.
pub static DRIVERS: [&DriverInfo; 3] =
    [&podmic_usb::INFO, &wireless_micro::INFO, &nt_usb_plus::INFO];

/// The real driver for `model`, if there is one.
pub fn driver_for(model: &DeviceModel) -> Option<&'static DriverInfo> {
    DRIVERS.iter().copied().find(|d| d.model.key == model.key)
}

/// An error from a driver (the transport or the device).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverError(pub String);

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DriverError {}

/// Talks to one device. Implementations do the wire format only; safety is in [`Device`].
pub trait Driver: Send {
    /// The model this driver speaks.
    fn model(&self) -> &'static DeviceModel;
    /// Firmware version as `major.minor.patch`, when known.
    fn firmware(&self) -> Option<String>;
    /// True for the simulated device (`nv-sim`): it may be written without verification.
    fn is_simulated(&self) -> bool;
    /// Reads one parameter.
    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError>;
    /// Writes one parameter. Must never be called except through [`Device`].
    fn write(&mut self, param: &ParamSpec, value: Value) -> Result<(), DriverError>;
    /// Parameters the service must read again now and then, because the device changes them
    /// without telling (D16). Default: none.
    fn watched(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether the driver has a way to write `param` at all (`Err` says why not, in plain
    /// English). A parameter that is neither a HID report of the device nor one of its USB audio
    /// controls ([`uac`]) has none, however verified it is. Default: yes.
    fn write_path(&self, _param: &ParamSpec) -> Result<(), DriverError> {
        Ok(())
    }
    /// The value a write of `value` really puts on the device (see
    /// [`Codec::quantize`](codec::Codec::quantize)). Default: `value`.
    fn quantize(&self, _param: &ParamSpec, value: Value) -> Value {
        value
    }
}

/// Why [`Device`] refused or failed.
#[derive(Clone, Debug, PartialEq)]
pub enum DeviceError {
    /// The model has no parameter with this id.
    NoSuchParam(String),
    /// The value does not fit the parameter.
    Value(ValueError),
    /// The sentinel said no.
    Denied(Denied),
    /// Not verified for real hardware yet (see CONTRIBUTING.md).
    NotVerified {
        /// The parameter id.
        param: &'static str,
    },
    /// The firmware is not one we have our own captures from.
    FirmwareNotVerified(Option<String>),
    /// The driver has no way to write this parameter (the text says why, in plain English).
    NoWritePath(String),
    /// The driver failed.
    Driver(DriverError),
    /// The device reported a value that does not fit the parameter (wrong kind, out of range,
    /// not a number). It is never passed on.
    ImpossibleValue {
        /// The parameter id.
        param: &'static str,
        /// What the device reported.
        value: Value,
    },
    /// The value read back differs from the one written.
    ReadBackMismatch {
        /// What was written.
        wrote: Value,
        /// What was read back.
        read: Value,
    },
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceError::NoSuchParam(id) => write!(f, "this device has no setting called {id}"),
            DeviceError::Value(e) => e.fmt(f),
            DeviceError::Denied(d) => d.fmt(f),
            DeviceError::NotVerified { param } => write!(
                f,
                "{param} is not verified on real hardware yet, so it is left alone"
            ),
            DeviceError::FirmwareNotVerified(v) => write!(
                f,
                "firmware {} is not verified yet, so settings are left alone",
                v.as_deref().unwrap_or("(unknown)")
            ),
            DeviceError::NoWritePath(why) => f.write_str(why),
            DeviceError::Driver(e) => write!(f, "the device did not answer: {e}"),
            DeviceError::ImpossibleValue { param, value } => write!(
                f,
                "the device reported {value} for {param}, which does not fit the setting"
            ),
            DeviceError::ReadBackMismatch { wrote, read } => {
                write!(f, "wrote {wrote}, but the device reports {read}")
            }
        }
    }
}

impl std::error::Error for DeviceError {}

/// Which access is asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// One connected device behind the safety layer.
pub struct Device {
    driver: Box<dyn Driver>,
}

impl Device {
    /// Wraps a driver.
    pub fn new(driver: Box<dyn Driver>) -> Self {
        Device { driver }
    }

    /// The model.
    pub fn model(&self) -> &'static DeviceModel {
        self.driver.model()
    }

    /// True for a simulated device.
    pub fn is_simulated(&self) -> bool {
        self.driver.is_simulated()
    }

    /// Firmware version, when known.
    pub fn firmware(&self) -> Option<String> {
        self.driver.firmware()
    }

    /// Parameters the service must read again now and then (D16).
    pub fn watched(&self) -> &'static [&'static str] {
        self.driver.watched()
    }

    fn spec(&self, id: &str) -> Result<&'static ParamSpec, DeviceError> {
        self.model()
            .param(id)
            .ok_or_else(|| DeviceError::NoSuchParam(id.to_owned()))
    }

    fn allow(
        &self,
        sentinel: &Sentinel,
        spec: &ParamSpec,
        access: Access,
    ) -> Result<(), DeviceError> {
        sentinel
            .check(self.model(), spec.capability)
            .map_err(DeviceError::Denied)?;
        if self.driver.is_simulated() {
            return Ok(());
        }
        sentinel.check_hardware().map_err(DeviceError::Denied)?;
        let verified = match access {
            Access::Read => spec.verification.may_read(),
            Access::Write => spec.verification.may_write(),
        };
        if !verified {
            return Err(DeviceError::NotVerified { param: spec.id });
        }
        // Reads too: on firmware we have not captured, even a query may mean something else.
        let fw = self.driver.firmware();
        if !fw
            .as_deref()
            .is_some_and(|v| self.model().verified_firmware.contains(&v))
        {
            return Err(DeviceError::FirmwareNotVerified(fw));
        }
        if access == Access::Write {
            self.driver
                .write_path(spec)
                .map_err(|e| DeviceError::NoWritePath(e.0))?;
        }
        Ok(())
    }

    /// The value a write of `value` to `id` would really put on the device (a codec may only be
    /// able to send a nearby value). Unknown parameters and simulated devices get `value` back.
    pub fn quantize(&self, id: &str, value: Value) -> Value {
        match self.model().param(id) {
            Some(spec) if !self.driver.is_simulated() => self.driver.quantize(spec, value),
            _ => value,
        }
    }

    /// A value the driver reported, in the parameter's kind, or an error when it does not fit.
    fn reported(spec: &'static ParamSpec, value: Value) -> Result<Value, DeviceError> {
        let value = spec.normalize(value);
        match spec.check(value) {
            Ok(()) => Ok(value),
            Err(_) => Err(DeviceError::ImpossibleValue {
                param: spec.id,
                value,
            }),
        }
    }

    /// Would a write of `id` be allowed now (sentinel, verification, firmware)? Writes nothing.
    /// The value itself is checked only by [`write`](Self::write).
    pub fn check_write(&self, sentinel: &Sentinel, id: &str) -> Result<(), DeviceError> {
        let spec = self.spec(id)?;
        self.allow(sentinel, spec, Access::Write)
    }

    /// Reads one parameter.
    pub fn read(&mut self, sentinel: &Sentinel, id: &str) -> Result<Value, DeviceError> {
        let spec = self.spec(id)?;
        self.allow(sentinel, spec, Access::Read)?;
        let model = self.model();
        let driver = &mut self.driver;
        let value = sentinel
            .run(model, spec.capability, || driver.read(spec))
            .map_err(DeviceError::Denied)?
            .map_err(DeviceError::Driver)?;
        Self::reported(spec, value)
    }

    /// Writes one parameter and reads it back. Returns the value the device reports.
    pub fn write(
        &mut self,
        sentinel: &Sentinel,
        id: &str,
        value: Value,
    ) -> Result<Value, DeviceError> {
        let spec = self.spec(id)?;
        let value = spec.normalize(value);
        spec.check(value).map_err(DeviceError::Value)?;
        self.allow(sentinel, spec, Access::Write)?;
        // What the codec can really send; the read-back is compared with this.
        let value = spec.normalize(self.driver.quantize(spec, value));
        spec.check(value).map_err(DeviceError::Value)?;
        let model = self.model();
        let driver = &mut self.driver;
        let read = sentinel
            .run(model, spec.capability, || {
                driver.write(spec, value)?;
                driver.read(spec)
            })
            .map_err(DeviceError::Denied)?
            .map_err(DeviceError::Driver)?;
        let read = Self::reported(spec, read)?;
        if same(spec, value, read) {
            Ok(read)
        } else {
            Err(DeviceError::ReadBackMismatch { wrote: value, read })
        }
    }
}

/// True when `a` and `b` are the same value for `spec` (numbers within half a step).
fn same(spec: &ParamSpec, a: Value, b: Value) -> bool {
    match (spec.kind, a, b) {
        (ParamKind::Range { step, .. }, Value::Number(x), Value::Number(y)) => {
            (x - y).abs() <= step / 2.0
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use norse_rustguard::GuardBuilder;
    use norse_rustguard::testkit::FakeSystem;
    use std::collections::HashMap;

    /// A driver that pretends to be real hardware (not simulated).
    struct FakeHardware {
        values: HashMap<&'static str, Value>,
        writes: usize,
    }

    impl Driver for FakeHardware {
        fn model(&self) -> &'static DeviceModel {
            &models::PODMIC_USB
        }
        fn firmware(&self) -> Option<String> {
            Some("1.1.9".into())
        }
        fn is_simulated(&self) -> bool {
            false
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            Ok(*self.values.get(p.id).unwrap_or(&p.default))
        }
        fn write(&mut self, p: &ParamSpec, v: Value) -> Result<(), DriverError> {
            self.writes += 1;
            self.values.insert(p.id, v);
            Ok(())
        }
    }

    #[test]
    fn unverified_parameters_are_never_written_to_real_hardware() {
        // The PodMic USB's monitor mix is not on the wire and was never verified.
        let fake = FakeSystem::new();
        let sentinel = Sentinel::new(
            GuardBuilder::new("nv-drivers-test")
                .testkit(&fake)
                .start_detached(),
        );
        sentinel.connected(&models::PODMIC_USB);
        let mut dev = Device::new(Box::new(FakeHardware {
            values: HashMap::new(),
            writes: 0,
        }));
        let err = dev
            .write(&sentinel, "monitor.mix", Value::Number(30.0))
            .unwrap_err();
        assert_eq!(
            err,
            DeviceError::NotVerified {
                param: "monitor.mix"
            }
        );
        assert!(matches!(
            dev.read(&sentinel, "monitor.mix"),
            Err(DeviceError::NotVerified { .. })
        ));
        // Read-verified only: read, never written.
        assert!(dev.read(&sentinel, "input.mute").is_ok());
        assert_eq!(
            dev.write(&sentinel, "input.mute", Value::Bool(true)),
            Err(DeviceError::NotVerified {
                param: "input.mute"
            })
        );
    }

    #[test]
    fn values_are_checked_before_anything_else() {
        let fake = FakeSystem::new();
        let sentinel = Sentinel::new(
            GuardBuilder::new("nv-drivers-test")
                .testkit(&fake)
                .start_detached(),
        );
        sentinel.connected(&models::PODMIC_USB);
        let mut dev = Device::new(Box::new(FakeHardware {
            values: HashMap::new(),
            writes: 0,
        }));
        assert!(matches!(
            dev.write(&sentinel, "input.gain", Value::Number(99.0)),
            Err(DeviceError::Value(_))
        ));
        assert!(matches!(
            dev.write(&sentinel, "nope", Value::Bool(true)),
            Err(DeviceError::NoSuchParam(_))
        ));
    }

    // ----- a made-up model with verified parameters (not any real device) -----------------------

    use nv_core::{Capability, Unit, UsbMatch, Verification};
    use std::sync::{Arc, Mutex};

    const fn spec(
        id: &'static str,
        capability: Capability,
        kind: ParamKind,
        default: Value,
        verification: Verification,
    ) -> ParamSpec {
        ParamSpec {
            id,
            capability,
            label: id,
            kind,
            default,
            choices: &["A", "B"],
            verification,
        }
    }

    const GAIN: ParamKind = ParamKind::Range {
        min: 0.0,
        max: 10.0,
        step: 0.5,
        unit: Unit::Db,
    };

    static VERIFIED: DeviceModel = DeviceModel {
        key: "verified-test",
        name: "Verified test mic",
        usb: UsbMatch {
            vendor: 1,
            product: Some(1),
        },
        verified_firmware: &["1.1.9"],
        memory: nv_core::Memory::Unknown,
        params: &[
            spec(
                "gain",
                Capability::InputGain,
                GAIN,
                Value::Number(5.0),
                Verification::WriteVerified,
            ),
            spec(
                "mode",
                Capability::ChannelRouting,
                ParamKind::Choice,
                Value::Choice(0),
                Verification::WriteVerified,
            ),
            spec(
                "mute",
                Capability::Mute,
                ParamKind::Toggle,
                Value::Bool(false),
                Verification::ReadVerified,
            ),
        ],
    };

    /// Every call that would reach the wire, in order.
    type Log = Arc<Mutex<Vec<String>>>;

    /// A real-hardware driver for [`VERIFIED`] that logs every call and can misbehave.
    struct Scripted {
        firmware: Option<&'static str>,
        log: Log,
        values: HashMap<&'static str, Value>,
        /// Report this instead of the stored value.
        lie: Option<Value>,
        panic: bool,
    }

    impl Driver for Scripted {
        fn model(&self) -> &'static DeviceModel {
            &VERIFIED
        }
        fn firmware(&self) -> Option<String> {
            self.firmware.map(str::to_owned)
        }
        fn is_simulated(&self) -> bool {
            false
        }
        fn read(&mut self, p: &ParamSpec) -> Result<Value, DriverError> {
            self.log.lock().unwrap().push(format!("read {}", p.id));
            if self.panic {
                panic!("driver bug");
            }
            Ok(self
                .lie
                .unwrap_or(*self.values.get(p.id).unwrap_or(&p.default)))
        }
        fn write(&mut self, p: &ParamSpec, v: Value) -> Result<(), DriverError> {
            self.log.lock().unwrap().push(format!("write {} {v}", p.id));
            self.values.insert(p.id, v);
            Ok(())
        }
    }

    fn setup(firmware: Option<&'static str>) -> (FakeSystem, Sentinel, Device, Log) {
        let fake = FakeSystem::new();
        let sentinel = Sentinel::new(
            GuardBuilder::new("nv-drivers-test")
                .testkit(&fake)
                .start_detached(),
        );
        sentinel.connected(&VERIFIED);
        let log = Log::default();
        let dev = Device::new(Box::new(Scripted {
            firmware,
            log: log.clone(),
            values: HashMap::new(),
            lie: None,
            panic: false,
        }));
        (fake, sentinel, dev, log)
    }

    fn calls(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[test]
    fn a_verified_write_is_read_back_on_verified_firmware() {
        let (_f, s, mut dev, log) = setup(Some("1.1.9"));
        assert_eq!(
            dev.write(&s, "gain", Value::Number(7.5)),
            Ok(Value::Number(7.5))
        );
        // A whole number for a choice becomes the choice.
        assert_eq!(
            dev.write(&s, "mode", Value::Number(1.0)),
            Ok(Value::Choice(1))
        );
        assert_eq!(
            calls(&log),
            ["write gain 7.5", "read gain", "write mode #1", "read mode"]
        );
        // Read-verified only: read, never written.
        assert_eq!(dev.read(&s, "mute"), Ok(Value::Bool(false)));
        assert_eq!(
            dev.write(&s, "mute", Value::Bool(true)),
            Err(DeviceError::NotVerified { param: "mute" })
        );
        assert_eq!(calls(&log).len(), 5);
    }

    #[test]
    fn unknown_firmware_gets_no_report_at_all() {
        for fw in [None, Some("1.2.0"), Some("")] {
            let (_f, s, mut dev, log) = setup(fw);
            assert!(matches!(
                dev.write(&s, "gain", Value::Number(1.0)),
                Err(DeviceError::FirmwareNotVerified(_))
            ));
            assert!(matches!(
                dev.read(&s, "gain"),
                Err(DeviceError::FirmwareNotVerified(_))
            ));
            assert!(dev.check_write(&s, "gain").is_err());
            assert!(calls(&log).is_empty(), "{fw:?}");
        }
    }

    #[test]
    fn bad_values_never_reach_the_driver() {
        let (_f, s, mut dev, log) = setup(Some("1.1.9"));
        for v in [
            Value::Number(f32::NAN),
            Value::Number(f32::INFINITY),
            Value::Number(f32::NEG_INFINITY),
            Value::Number(10.000_001),
            Value::Number(-0.000_001),
            Value::Bool(true),
        ] {
            assert!(
                matches!(dev.write(&s, "gain", v), Err(DeviceError::Value(_))),
                "{v:?}"
            );
        }
        for v in [
            Value::Choice(2),
            Value::Choice(255),
            Value::Number(2.0),
            Value::Number(0.5),
            Value::Number(-1.0),
            Value::Number(f32::NAN),
            Value::Bool(false),
        ] {
            assert!(
                matches!(dev.write(&s, "mode", v), Err(DeviceError::Value(_))),
                "{v:?}"
            );
        }
        assert!(calls(&log).is_empty());
        // The edges themselves are allowed.
        assert!(dev.write(&s, "gain", Value::Number(0.0)).is_ok());
        assert!(dev.write(&s, "gain", Value::Number(10.0)).is_ok());
    }

    #[test]
    fn values_the_device_reports_must_fit_and_match() {
        for (lie, impossible) in [
            (Value::Number(f32::NAN), true),
            (Value::Number(11.0), true),
            (Value::Bool(true), true),
            (Value::Number(9.0), false),
        ] {
            let (_f, s, _, _) = setup(Some("1.1.9"));
            let mut dev = Device::new(Box::new(Scripted {
                firmware: Some("1.1.9"),
                log: Log::default(),
                values: HashMap::new(),
                lie: Some(lie),
                panic: false,
            }));
            let read = dev.read(&s, "gain");
            let wrote = dev.write(&s, "gain", Value::Number(5.0));
            if impossible {
                assert!(
                    matches!(read, Err(DeviceError::ImpossibleValue { .. })),
                    "{lie:?}"
                );
                assert!(
                    matches!(wrote, Err(DeviceError::ImpossibleValue { .. })),
                    "{lie:?}"
                );
            } else {
                assert_eq!(read, Ok(lie));
                assert!(matches!(wrote, Err(DeviceError::ReadBackMismatch { .. })));
            }
        }
        // Within half a step is the same value; a step away is not.
        let r = |a: f32, b: f32| {
            same(
                VERIFIED.param("gain").unwrap(),
                Value::Number(a),
                Value::Number(b),
            )
        };
        assert!(r(5.0, 5.25) && !r(5.0, 5.5) && !r(5.0, f32::NAN));
    }

    #[test]
    fn a_panicking_driver_switches_the_capability_off() {
        let (_f, s, _, _) = setup(Some("1.1.9"));
        let log = Log::default();
        let mut dev = Device::new(Box::new(Scripted {
            firmware: Some("1.1.9"),
            log: log.clone(),
            values: HashMap::new(),
            lie: None,
            panic: true,
        }));
        assert!(matches!(
            dev.read(&s, "gain"),
            Err(DeviceError::Denied(Denied::SwitchedOff { .. }))
        ));
        assert!(matches!(
            dev.write(&s, "gain", Value::Number(1.0)),
            Err(DeviceError::Denied(_))
        ));
        // The panic happened on the first read; nothing has run since.
        assert_eq!(calls(&log), ["read gain"]);
        // Other capabilities of the device are still on.
        assert!(dev.read(&s, "mute").is_err()); // panics again, so it goes off too
        assert!(s.check(&VERIFIED, Capability::ChannelRouting).is_ok());
    }

    #[test]
    fn nothing_runs_once_the_device_has_left_or_rustguard_is_off() {
        let (_f, s, mut dev, log) = setup(Some("1.1.9"));
        s.disconnected(&VERIFIED);
        assert!(matches!(
            dev.write(&s, "gain", Value::Number(1.0)),
            Err(DeviceError::Denied(_))
        ));
        assert!(dev.read(&s, "gain").is_err());

        let fake = FakeSystem::new();
        fake.set_env("RUSTGUARD", "off");
        let off = Sentinel::new(
            GuardBuilder::new("nv-drivers-test")
                .testkit(&fake)
                .start_detached(),
        );
        off.connected(&VERIFIED);
        assert_eq!(
            dev.write(&off, "gain", Value::Number(1.0)),
            Err(DeviceError::Denied(Denied::GuardOff))
        );
        assert!(dev.read(&off, "gain").is_err());
        assert!(calls(&log).is_empty());
    }
}
