//! Gain through the sound card, against made-up sysfs trees and [`FakeCard`]s. Nothing here opens
//! `/dev/snd`, a real sound card or any device node.

use super::fake::{FakeCard, FakeOpener};
use super::system::AlsaOpener;
use super::*;
use crate::hidraw::tests::FakeSys;
use crate::models::{NT_USB_PLUS, PODMIC_USB, WIRELESS_MICRO};
use crate::{Device, DeviceError, nt_usb_plus, podmic_usb};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_core::ParamKind;
use nv_guard::Sentinel;

const PODMIC: UacVolume = podmic_usb::GAIN;
const NT: UacVolume = nt_usb_plus::GAIN;

/// A HID driver stand-in: it answers every other parameter with its default and, like the real
/// HID codecs, has no way to write gain. Opens nothing.
struct Hid {
    model: &'static DeviceModel,
    firmware: &'static str,
    writes: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl Driver for Hid {
    fn model(&self) -> &'static DeviceModel {
        self.model
    }
    fn firmware(&self) -> Option<String> {
        Some(self.firmware.into())
    }
    fn is_simulated(&self) -> bool {
        false
    }
    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError> {
        Ok(param.default)
    }
    fn write(&mut self, param: &ParamSpec, _: Value) -> Result<(), DriverError> {
        self.writes.lock().unwrap().push(param.id);
        Ok(())
    }
    fn write_path(&self, param: &ParamSpec) -> Result<(), DriverError> {
        match param.id {
            "input.gain" => Err(DriverError("no HID report".into())),
            _ => Ok(()),
        }
    }
}

struct Rig {
    _fake: FakeSystem,
    sentinel: Sentinel,
    feature: Feature,
}

fn rig(name: &str, model: &'static DeviceModel) -> Rig {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new(name).testkit(&fake).start_detached();
    let feature = crate::hid::register_feature(&guard, "driver.test", "test");
    let sentinel = Sentinel::new(guard);
    sentinel.connected(model);
    Rig {
        _fake: fake,
        sentinel,
        feature,
    }
}

/// A microphone of `model` in `port` with a HID control node and sound card `card`.
fn mic(sys: &FakeSys, port: &str, model: &'static DeviceModel, card: u32) {
    let node = format!("hidraw{card}");
    sys.hidraw(port, 3, &node, &crate::rode_dsp::tests::DESCRIPTOR, false);
    sys.sound_card(port, 0, card);
    sys.product(port, model.usb.product.unwrap());
}

fn driver(
    sys: &FakeSys,
    port: &str,
    model: &'static DeviceModel,
    firmware: &'static str,
    volumes: &'static [UacVolume],
    opener: &FakeOpener,
    feature: &Feature,
) -> UacDriver {
    let node = crate::hidraw::control_node(&sys.roots(), port).unwrap();
    let hid = Hid {
        model,
        firmware,
        writes: Default::default(),
    };
    UacDriver::new(
        Box::new(hid),
        volumes,
        &node,
        Box::new(opener.clone()),
        feature.clone(),
    )
}

static PODMIC_AUDIO: [UacVolume; 1] = [PODMIC];
static NT_AUDIO: [UacVolume; 1] = [NT];

#[test]
fn db_and_raw_steps_map_per_model_in_whole_steps() {
    assert_eq!(PODMIC.db(0), 22.0);
    assert_eq!(PODMIC.db(41), 63.0);
    assert_eq!(PODMIC.raw(22.0), Some(0));
    assert_eq!(PODMIC.raw(63.0), Some(41));
    assert_eq!(PODMIC.raw(40.4), Some(18));
    assert_eq!(PODMIC.raw(40.6), Some(19));
    assert_eq!(PODMIC.quantize(40.4), 40.0);
    assert_eq!(PODMIC.raw(21.0), None);
    assert_eq!(PODMIC.raw(64.0), None);
    assert_eq!(PODMIC.raw(f32::NAN), None);
    assert_eq!(NT.db(0), 0.0);
    assert_eq!(NT.db(24), 24.0);
    assert_eq!(NT.raw(10.0), Some(10));
    assert_eq!(NT.raw(25.0), None);
    assert_eq!(NT.raw(-1.0), None);
    for v in [PODMIC, NT] {
        assert_eq!(v.control, "Mic Capture Volume");
    }
}

#[test]
fn the_mapping_covers_exactly_the_models_gain_range_and_step() {
    for (model, v) in [(&PODMIC_USB, PODMIC), (&NT_USB_PLUS, NT)] {
        let spec = model.param(v.param).unwrap();
        let ParamKind::Range { min, max, step, .. } = spec.kind else {
            panic!("{} gain is a range", model.name)
        };
        assert_eq!(
            (v.db(v.raw_min), v.db(v.raw_max)),
            (min, max),
            "{}",
            model.name
        );
        assert_eq!(v.db_per_step, step, "{}", model.name);
        // The driver lists it, so a simulated stand-in keeps it the same way.
        let info = crate::driver_for(model).unwrap();
        assert_eq!(info.audio_controls, [v]);
        assert_eq!((info.write_path)(spec), Ok(()), "{}", model.name);
        // The headphone level stays without a way to write.
        assert!((info.write_path)(model.param("headphone.level").unwrap()).is_err());
    }
    assert!(
        crate::driver_for(&WIRELESS_MICRO)
            .unwrap()
            .audio_controls
            .is_empty()
    );
}

#[test]
fn the_card_is_the_one_below_the_same_usb_device_and_never_guessed() {
    let sys = FakeSys::new();
    let usb = sys.usb("3-2");
    assert_eq!(card_of(&usb), Err(MixerError::NoCard));
    // A device behind a hub in that port is another device (3-2.1), not one of its interfaces.
    std::fs::create_dir_all(usb.join("3-2.1/3-2.1:1.0/sound/card5")).unwrap();
    // A folder that is not a card number.
    std::fs::create_dir_all(usb.join("3-2:1.0/sound/cardx")).unwrap();
    assert_eq!(card_of(&usb), Err(MixerError::NoCard));
    let dir = sys.sound_card("3-2", 0, 2);
    let card = card_of(&usb).unwrap();
    assert_eq!(card.number, 2);
    assert_eq!(card.sysfs, std::fs::canonicalize(dir).unwrap());
    // Two cards below one device: none is used.
    sys.sound_card("3-2", 1, 4);
    assert_eq!(card_of(&usb), Err(MixerError::AmbiguousCard(vec![2, 4])));
}

#[test]
fn gain_is_read_and_set_on_the_microphones_own_card_in_whole_db() {
    let r = rig("nv-uac-podmic", &PODMIC_USB);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 2);
    // PipeWire set it to its maximum when it was plugged in.
    let card = FakeCard::with_volume(&PODMIC, 41);
    let opener = FakeOpener::new(card.clone());
    let d = driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    );
    assert!(opener.opened().is_empty(), "nothing opened when bound");
    let mut dev = Device::new(Box::new(d));
    assert!(dev.check_write(&r.sentinel, "input.gain").is_ok());
    assert_eq!(dev.read(&r.sentinel, "input.gain"), Ok(Value::Number(63.0)));
    assert_eq!(opener.opened(), [2]);
    // A value between steps is set to the nearest whole dB and read back.
    assert_eq!(
        dev.quantize("input.gain", Value::Number(40.4)),
        Value::Number(40.0)
    );
    assert_eq!(
        dev.write(&r.sentinel, "input.gain", Value::Number(40.4)),
        Ok(Value::Number(40.0))
    );
    assert_eq!(card.writes(), [("Mic Capture Volume".to_owned(), vec![18])]);
    // The system's slider moves it: the next read shows it.
    card.set_raw("Mic Capture Volume", 6);
    assert_eq!(dev.read(&r.sentinel, "input.gain"), Ok(Value::Number(28.0)));
    // Out of range is refused before anything is written.
    assert!(matches!(
        dev.write(&r.sentinel, "input.gain", Value::Number(64.0)),
        Err(DeviceError::Value(_))
    ));
    assert_eq!(card.writes().len(), 1);
    // The card was opened once and kept.
    assert_eq!(opener.opened(), [2]);
    // Every other setting still goes to HID.
    assert_eq!(dev.read(&r.sentinel, "hpf.enabled"), Ok(Value::Bool(false)));
}

#[test]
fn every_channel_is_set_and_the_nt_usb_plus_maps_0_to_24_db() {
    let r = rig("nv-uac-nt", &NT_USB_PLUS);
    let sys = FakeSys::new();
    mic(&sys, "1-4", &NT_USB_PLUS, 3);
    let card = FakeCard::new();
    card.add("Mic Capture Volume", 0, 24, 2, 24);
    let opener = FakeOpener::new(card.clone());
    let d = driver(
        &sys,
        "1-4",
        &NT_USB_PLUS,
        "1.0.9",
        &NT_AUDIO,
        &opener,
        &r.feature,
    );
    let mut dev = Device::new(Box::new(d));
    assert_eq!(dev.read(&r.sentinel, "input.gain"), Ok(Value::Number(24.0)));
    assert_eq!(
        dev.write(&r.sentinel, "input.gain", Value::Number(10.0)),
        Ok(Value::Number(10.0))
    );
    assert_eq!(card.raw("Mic Capture Volume"), Some(vec![10, 10]));
}

#[test]
fn two_microphones_each_get_their_own_card() {
    let r = rig("nv-uac-two", &PODMIC_USB);
    r.sentinel.connected(&NT_USB_PLUS);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 1);
    mic(&sys, "3-3", &NT_USB_PLUS, 4);
    let podmic = FakeOpener::new(FakeCard::with_volume(&PODMIC, 41));
    let nt = FakeOpener::new(FakeCard::with_volume(&NT, 24));
    let mut a = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &podmic,
        &r.feature,
    )));
    let mut b = Device::new(Box::new(driver(
        &sys,
        "3-3",
        &NT_USB_PLUS,
        "1.0.9",
        &NT_AUDIO,
        &nt,
        &r.feature,
    )));
    assert_eq!(a.read(&r.sentinel, "input.gain"), Ok(Value::Number(63.0)));
    assert_eq!(b.read(&r.sentinel, "input.gain"), Ok(Value::Number(24.0)));
    assert_eq!(podmic.opened(), [1]);
    assert_eq!(nt.opened(), [4]);
}

#[test]
fn a_control_with_another_range_or_none_is_left_alone() {
    let r = rig("nv-uac-range", &PODMIC_USB);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 2);
    let card = FakeCard::new();
    card.add("Mic Capture Volume", 0, 100, 1, 50);
    let opener = FakeOpener::new(card.clone());
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    let err = dev.read(&r.sentinel, "input.gain").unwrap_err();
    assert!(err.to_string().contains("0 to 100"), "{err}");
    let err = dev
        .write(&r.sentinel, "input.gain", Value::Number(40.0))
        .unwrap_err();
    assert!(err.to_string().contains("left alone"), "{err}");
    assert!(card.writes().is_empty());
    assert_eq!(card.reads(), 0, "not even read");
    // No such control at all.
    let opener = FakeOpener::new(FakeCard::new());
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    let err = dev.read(&r.sentinel, "input.gain").unwrap_err();
    assert!(err.to_string().contains("Mic Capture Volume"), "{err}");
}

#[test]
fn other_firmware_gets_nothing_and_the_card_is_never_opened() {
    let r = rig("nv-uac-fw", &PODMIC_USB);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 2);
    let card = FakeCard::with_volume(&PODMIC, 41);
    let opener = FakeOpener::new(card.clone());
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.8",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    assert!(matches!(
        dev.read(&r.sentinel, "input.gain"),
        Err(DeviceError::FirmwareNotVerified(_))
    ));
    assert!(matches!(
        dev.write(&r.sentinel, "input.gain", Value::Number(40.0)),
        Err(DeviceError::FirmwareNotVerified(_))
    ));
    assert!(opener.opened().is_empty());
    assert!(card.writes().is_empty());
}

#[test]
fn another_device_in_the_port_or_no_card_opens_nothing() {
    let r = rig("nv-uac-moved", &PODMIC_USB);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 2);
    let opener = FakeOpener::new(FakeCard::with_volume(&PODMIC, 41));
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    // Unplugged and an NT-USB+ plugged into the same port, with the old node name.
    sys.product("3-2", NT_USB_PLUS.usb.product.unwrap());
    let err = dev.read(&r.sentinel, "input.gain").unwrap_err();
    assert!(err.to_string().contains("no longer where it was"), "{err}");
    assert!(opener.opened().is_empty());
    // The PodMic again, but its sound card is not there (yet).
    let sys = FakeSys::new();
    sys.hidraw(
        "3-2",
        3,
        "hidraw2",
        &crate::rode_dsp::tests::DESCRIPTOR,
        false,
    );
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    let err = dev.read(&r.sentinel, "input.gain").unwrap_err();
    assert!(err.to_string().contains("no sound card"), "{err}");
    assert!(opener.opened().is_empty());
}

#[test]
fn a_failure_closes_the_card_and_the_next_use_finds_it_again() {
    let r = rig("nv-uac-fail", &PODMIC_USB);
    let sys = FakeSys::new();
    mic(&sys, "3-2", &PODMIC_USB, 2);
    let card = FakeCard::with_volume(&PODMIC, 41);
    let opener = FakeOpener::new(card.clone());
    let mut dev = Device::new(Box::new(driver(
        &sys,
        "3-2",
        &PODMIC_USB,
        "1.1.9",
        &PODMIC_AUDIO,
        &opener,
        &r.feature,
    )));
    card.fail_next(MixerError::NoPermission(
        "this user may not open /dev/snd/controlC2".into(),
    ));
    let err = dev.read(&r.sentinel, "input.gain").unwrap_err();
    assert!(err.to_string().contains("may not open"), "{err}");
    assert_eq!(dev.read(&r.sentinel, "input.gain"), Ok(Value::Number(63.0)));
    assert_eq!(opener.opened(), [2, 2]);
    // A failure is not an I/O error of the HID driver: it stays on.
    assert!(r.feature.is_enabled());
}

#[test]
fn the_real_opener_never_opens_a_card_outside_the_systems_sysfs() {
    // A made-up tree (any test's) can never lead to a real card: refused before alsa-lib is
    // asked for anything.
    let sys = FakeSys::new();
    let dir = sys.sound_card("3-2", 0, 0);
    let card = CardRef {
        number: 0,
        sysfs: std::fs::canonicalize(dir).unwrap(),
    };
    let err = AlsaOpener.open(&card).err().unwrap();
    assert!(matches!(err, MixerError::NotTheDevice(_)), "{err}");
}
