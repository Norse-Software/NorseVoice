//! The NT-USB+ codec against every byte vector of our own captures ([`observed::vectors`]), and its
//! allow list against chapter 7 of our NT-USB+ protocol notes. Nothing here opens a device node.

use super::*;
use crate::codec::{Codec, CodecError};
use crate::forbidden::{check_allowed, check_list};
use crate::hidraw::tests::FakeSys;
use crate::rode_dsp::tests::{DspDevice, full};
use crate::rode_dsp::{BLOCK_REPORT_LEN, KEY_REPORT_LEN};
use crate::{Device, DeviceError};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_guard::Sentinel;
use observed::vectors::{GATE_DEFAULTS, KEYS_NOT_READ, READ, SENT};
use std::time::Duration;

fn param(id: &str) -> &'static ParamSpec {
    NT_USB_PLUS.param(id).unwrap_or_else(|| panic!("{id}"))
}

#[test]
fn every_write_central_sent_is_encoded_byte_for_byte() {
    let codec = NtUsbPlusCodec;
    for v in SENT {
        let r = codec.encode_set(param(v.param), v.shown).unwrap();
        // Central's NT-USB+ reports had nothing after the value: they are ours exactly.
        assert_eq!(r.report, full(v.central), "{} {}", v.param, v.session);
        assert!(
            check_allowed(codec.allowed(), &r.report).is_ok(),
            "{}",
            v.central
        );
    }
    // The high-pass filter is Off, 75 Hz and 100 Hz (not 150 Hz, as we had assumed).
    assert_eq!(param("hpf.mode").choices, ["Off", "75 Hz", "100 Hz"]);
}

#[test]
fn every_answer_decodes_to_what_central_showed() {
    let codec = NtUsbPlusCodec;
    for v in READ {
        let p = param(v.param);
        assert_eq!(
            codec.encode_query(p).unwrap().report,
            full(v.query),
            "{}",
            v.param
        );
        assert_eq!(
            codec.decode(p, &full(v.answer)).unwrap(),
            Decoded::Value(v.shown),
            "{} {} {}",
            v.param,
            v.session,
            v.answer
        );
    }
    // The answers to writes (zeros) read as off, which a write accepts.
    for p in ["comp.enabled", "hpf.mode"] {
        let answer = if p == "hpf.mode" {
            "07 01 41"
        } else {
            "03 00 41"
        };
        assert!(matches!(
            codec.decode(param(p), &full(answer)).unwrap(),
            Decoded::Value(_)
        ));
    }
    // A high-pass byte or a switch byte we have not seen is not guessed.
    for (p, answer) in [("hpf.mode", "07 01 41 03"), ("gate.enabled", "03 01 41 02")] {
        assert!(matches!(
            codec.decode(param(p), &full(answer)).unwrap(),
            Decoded::Unknown(_)
        ));
    }
    // An answer about another block is not this one.
    assert_eq!(
        codec
            .decode(param("gate.enabled"), &full("03 00 41 01"))
            .unwrap(),
        Decoded::NotMine
    );
}

#[test]
fn only_the_switches_and_the_high_pass_filter_are_written() {
    let codec = NtUsbPlusCodec;
    assert!(
        codec
            .encode_set(param("hpf.mode"), Value::Choice(3))
            .is_err()
    );
    assert!(
        codec
            .encode_set(param("hpf.mode"), Value::Bool(true))
            .is_err()
    );
    assert!(
        codec
            .encode_set(param("comp.enabled"), Value::Choice(1))
            .is_err()
    );
    for id in ["input.gain", "headphone.level"] {
        let e = codec.encode_query(param(id)).unwrap_err();
        assert!(matches!(e, CodecError::NoReport { .. }), "{e}");
    }
    // The model has nothing else: the monitor mix is not in Central (W10), the dials send nothing.
    assert!(NT_USB_PLUS.param("monitor.mix").is_none());
    for p in NT_USB_PLUS.params {
        match codec.encode_query(p) {
            Ok(q) => assert!(check_allowed(codec.allowed(), &q.report).is_ok()),
            Err(CodecError::NoReport { .. }) => {}
            Err(e) => panic!("{}: {e}", p.id),
        }
    }
}

/// Chapter 7 of our NT-USB+ protocol notes, written out by hand: may this report go out? `v` is
/// the byte after the four of report 4 (the switch's value); report 8 carries its value in `b3`.
fn chapter_7(id: u8, b1: u8, op: u8, b3: u8, v: u8) -> bool {
    let widths: [u8; 4] = [6, 7, 4, 3];
    match (id, op) {
        // Every parameter but b2 p3, which the PodMic USB's chapter 6 (and so chapter 7) blocks.
        (0x04, 0x03) => b1 < 4 && b3 < widths[usize::from(b1)] && (b1, b3) != (2, 3) && v == 0,
        // Only parameter 0, the switch, of each block, on or off.
        (0x04, 0x02) => b1 < 4 && b3 == 0 && v <= 1,
        // Report 8 only to key 01: Central also read 03 and 04 once, but chapter 7 blocks them.
        (0x08, 0x01) => b1 == 0x01 && b3 == 0,
        // Only key 01, the high-pass filter: off, 75 Hz, 100 Hz.
        (0x08, 0x00) => b1 == 0x01 && b3 <= 2,
        _ => false,
    }
}

#[test]
fn the_allow_list_is_chapter_7_and_nothing_else() {
    let allowed = NtUsbPlusCodec.allowed();
    check_list(allowed).unwrap();
    for id in 0..=255u8 {
        if id == 0x04 || id == 0x08 {
            continue;
        }
        for len in 1..=64usize {
            for fill in [0x00u8, 0x01, 0x02, 0x41, 0xff] {
                let mut r = vec![fill; len];
                r[0] = id;
                assert!(check_allowed(allowed, &r).is_err(), "{r:02x?}");
            }
        }
    }
    let mut third: Vec<u8> = (0..=0x10).collect();
    third.extend([0x41, 0x52, 0x5b, 0x7f, 0x80, 0xff]);
    for id in [0x04u8, 0x08] {
        let len = if id == 0x04 {
            BLOCK_REPORT_LEN
        } else {
            KEY_REPORT_LEN
        };
        for b1 in 0..=255u8 {
            for op in 0..=255u8 {
                let values: &[u8] = if id == 0x04 { &[0, 1, 2] } else { &[0] };
                for &b3 in &third {
                    for &v in values {
                        let mut r = vec![id, b1, op, b3, v];
                        r.resize(len, 0);
                        let want = chapter_7(id, b1, op, b3, v);
                        assert_eq!(check_allowed(allowed, &r).is_ok(), want, "{r:02x?}");
                    }
                }
            }
        }
    }
    // The gate defaults Central wrote after the firmware update are never sent by us.
    for g in GATE_DEFAULTS {
        assert!(check_allowed(allowed, &full(g)).is_err(), "{g}");
    }
    // The first read: every question passes, and asks every read the list has.
    for a in observed::FIRST_READ {
        assert!(check_allowed(allowed, &a.query().unwrap()).is_ok(), "{a:?}");
    }
    assert_eq!(observed::FIRST_READ.len(), 20);
    assert_eq!(observed::ALLOWED.len(), 20 + 5);
    // The keys Central read once but chapter 7 blocks: neither read nor written.
    for (q, _answer) in KEYS_NOT_READ {
        assert!(check_allowed(allowed, &full(q)).is_err(), "{q}");
        let mut write = full(q);
        write[2] = 0x00;
        assert!(check_allowed(allowed, &write).is_err(), "{q}");
    }
}

#[test]
fn the_driver_reads_and_writes_a_made_up_device_in_the_captured_shapes() {
    let dev = DspDevice::with(
        &[(Addr::Key(0x01), &[0x02]), (Addr::block(0, 0), &[0x01])],
        &[],
    );
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-ntusbplus-dsp")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let mut d = HidDriver::new(
        &NT_USB_PLUS,
        Some("1.0.9".into()),
        dev.clone(),
        NtUsbPlusCodec,
        feature.clone(),
    )
    .with_reply_timeout(Duration::from_millis(100));
    // State B (W13): 100 Hz, compressor on.
    assert_eq!(d.read(param("hpf.mode")).unwrap(), Value::Choice(2));
    assert_eq!(d.read(param("comp.enabled")).unwrap(), Value::Bool(true));
    d.write(param("hpf.mode"), Value::Choice(1)).unwrap();
    d.write(param("gate.enabled"), Value::Bool(true)).unwrap();
    assert_eq!(
        dev.state().sent,
        [
            full("08 01 01"),
            full("04 00 03"),
            full("08 01 00 01"),
            full("04 01 02 00 01"),
        ]
    );
    assert!(feature.is_enabled());
}

#[test]
fn the_service_reports_are_never_sent_whatever_the_device() {
    for id in [0x02u8, 0x06] {
        let blocked = crate::forbidden::check_hid_output(&[id, 0, 0, 0]).unwrap_err();
        assert_eq!(blocked.report_id, id);
    }
}

#[test]
fn the_driver_opens_nothing_and_the_safety_layer_refuses_every_parameter() {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-ntusbplus-test")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let sys = FakeSys::new();
    // The HID control interface is interface 3 on this microphone; no dev node at all, so an
    // open would show as an error.
    sys.hidraw(
        "3-2",
        3,
        "hidraw3",
        &crate::rode_dsp::tests::DESCRIPTOR,
        false,
    );
    sys.product("3-2", 0x0035);
    let node = crate::hidraw::control_node(&sys.roots(), "3-2").unwrap();
    assert_eq!(node.name, "hidraw3");
    let mut driver = (INFO.connect)(&node, Some("1.0.9".into()), feature.clone());
    assert_eq!(driver.model().key, "nt-usb-plus");
    let err = driver.read(param("headphone.level")).unwrap_err();
    assert!(err.0.contains("no HID report"), "{err}");
    // Gain goes to the sound card below the same USB device; this made-up tree has none.
    let err = driver.read(param("input.gain")).unwrap_err();
    assert!(err.0.contains("no sound card"), "{err}");
    assert!(feature.is_enabled(), "not an I/O error, nothing counted");

    // Behind the safety layer the headphone level (never verified) is refused before any I/O,
    // and gain finds no card: the node is never opened.
    let sentinel = Sentinel::new(guard.clone());
    sentinel.connected(&NT_USB_PLUS);
    let mut dev = Device::new(driver);
    assert!(matches!(
        dev.read(&sentinel, "headphone.level"),
        Err(DeviceError::NotVerified { .. })
    ));
    let err = dev
        .write(&sentinel, "input.gain", Value::Number(10.0))
        .unwrap_err();
    assert!(
        matches!(&err, DeviceError::Driver(e) if e.0.contains("no sound card")),
        "{err}"
    );
    assert!(feature.is_enabled());
}

/// An NT-USB+ behind the safety layer on `firmware`, talking to a made-up device in state B.
fn guarded(firmware: &str) -> (FakeSystem, Sentinel, Device, DspDevice) {
    let dsp = DspDevice::with(
        &[
            (Addr::Key(0x01), &[0x02]),
            (Addr::block(0, 0), &[0x01]),
            (Addr::block(3, 0), &[0x01]),
        ],
        &[],
    );
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-ntusbplus-guarded")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let driver = HidDriver::new(
        &NT_USB_PLUS,
        Some(firmware.into()),
        dsp.clone(),
        NtUsbPlusCodec,
        feature,
    )
    .with_reply_timeout(Duration::from_millis(100));
    let sentinel = Sentinel::new(guard);
    sentinel.connected(&NT_USB_PLUS);
    (fake, sentinel, Device::new(Box::new(driver)), dsp)
}

#[test]
fn on_1_0_9_every_step_of_20_december_is_written_in_its_own_bytes() {
    let (_f, s, mut dev, dsp) = guarded("1.0.9");
    // The steps in the order of our own write session, each set back.
    let steps: [(&str, Value, Value); 6] = [
        ("hpf.mode", Value::Choice(1), Value::Choice(2)),
        ("hpf.mode", Value::Choice(0), Value::Choice(2)),
        ("comp.enabled", Value::Bool(false), Value::Bool(true)),
        ("gate.enabled", Value::Bool(true), Value::Bool(false)),
        ("exciter.enabled", Value::Bool(true), Value::Bool(false)),
        ("bass.enabled", Value::Bool(false), Value::Bool(true)),
    ];
    for (id, to, back) in steps {
        assert_eq!(dev.write(&s, id, to), Ok(to), "{id}");
        assert_eq!(dev.write(&s, id, back), Ok(back), "{id}");
    }
    let sent = dsp.state().sent.clone();
    let writes: Vec<_> = sent
        .iter()
        .filter(|r| (r[0] == 0x04 && r[2] == 0x02) || (r[0] == 0x08 && r[2] == 0x00))
        .cloned()
        .collect();
    assert_eq!(
        writes,
        [
            full("08 01 00 01"),
            full("08 01 00 02"),
            full("08 01 00 00"),
            full("08 01 00 02"),
            full("04 00 02 00 00"),
            full("04 00 02 00 01"),
            full("04 01 02 00 01"),
            full("04 01 02 00 00"),
            full("04 02 02 00 01"),
            full("04 02 02 00 00"),
            full("04 03 02 00 00"),
            full("04 03 02 00 01"),
        ]
    );
    // Only reports 4 and 8 ever went out: never 2 or 6, never a save.
    for r in &sent {
        assert!(matches!(r[0], 0x04 | 0x08), "{r:02x?}");
    }
}

#[test]
fn firmware_1_0_0_gets_nothing_not_even_a_question() {
    for fw in ["1.0.0", "1.0.8", "1.1.0"] {
        let (_f, s, mut dev, dsp) = guarded(fw);
        for p in NT_USB_PLUS.params {
            assert!(
                matches!(
                    dev.write(&s, p.id, p.default),
                    Err(DeviceError::FirmwareNotVerified(_) | DeviceError::NotVerified { .. })
                ),
                "{fw} {}",
                p.id
            );
            assert!(dev.read(&s, p.id).is_err(), "{fw} {}", p.id);
        }
        assert!(dsp.state().sent.is_empty(), "{fw}");
    }
}

#[test]
fn it_is_registered_and_found_for_its_model() {
    assert!(std::ptr::eq(
        crate::driver_for(&NT_USB_PLUS).unwrap(),
        &INFO
    ));
    let mut features: Vec<_> = crate::DRIVERS.iter().map(|d| d.feature).collect();
    features.sort_unstable();
    features.dedup();
    assert_eq!(
        features.len(),
        crate::DRIVERS.len(),
        "one feature per driver"
    );
}
