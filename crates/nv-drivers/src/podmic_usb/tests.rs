//! The PodMic USB codec against every byte vector of our own captures ([`observed::vectors`]), its
//! allow list against chapter 6 of our PodMic USB protocol notes, and the driver against a
//! made-up device. Nothing here opens a device node.

use super::*;
use crate::forbidden::{check_allowed, check_list};
use crate::hidraw::tests::FakeSys;
use crate::rode_dsp::tests::{DspDevice, full, hex};
use crate::rode_dsp::{BLOCK_REPORT_LEN, BLOCK_WIDTHS, KEY_REPORT_LEN};
use crate::transport::{CheckedReport, HidTransport, TransportError};
use crate::{Device, DeviceError};
use norse_rustguard::testkit::FakeSystem;
use norse_rustguard::{Feature, Guard, GuardBuilder};
use nv_guard::Sentinel;
use observed::vectors::{READ, SENT};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A parameter of the model, or one of the codec's own two (processing on or off, the layer).
fn param(id: &str) -> &'static ParamSpec {
    match id {
        "processing.enabled" => &PROCESSING_ON,
        "processing.layer" => &PROCESSING_LAYER,
        _ => PODMIC_USB.param(id).unwrap_or_else(|| panic!("{id}")),
    }
}

/// Every parameter the codec has a report for.
fn every_setting() -> impl Iterator<Item = &'static ParamSpec> {
    SETTINGS.iter().map(|s| param(s.id))
}

fn close(a: Value, b: Value, tolerance: f32) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => (x - y).abs() <= tolerance,
        _ => a == b,
    }
}

/// How far a decoded value may be from what Central showed: half its last digit. Central shows the
/// compressor ratio with one decimal when it reads it back (1.99 as "2.0", 3.39 as "3.4"); we keep
/// two, so a value read and written back stays the same byte.
fn shown_tolerance(param: &str) -> f32 {
    if param == "comp.ratio" { 0.05 } else { 0.005 }
}

/// Where the value ends in a report Central sent (the bytes after it are left over from earlier
/// reports when they are not zero).
fn value_end(central: &[u8]) -> usize {
    let addr = match central[0] {
        0x04 => Addr::block(central[1], central[3]),
        _ if central[1] == 0x0c => Addr::Sub(central[3]),
        _ => Addr::Key(central[1]),
    };
    let head = match addr {
        Addr::Key(_) => 3,
        _ => 4,
    };
    head + addr.width().unwrap()
}

/// Central's bytes as we send them: the same up to the end of the value, zeros after it.
fn zero_filled(central: &[u8]) -> Vec<u8> {
    let mut r = central[..value_end(central).min(central.len())].to_vec();
    r.resize(full_len(central[0]), 0);
    r
}

/// The answer a device gives to a read of what `set` (a write report) wrote.
fn answer_to(set: &[u8]) -> Vec<u8> {
    let mut a = vec![set[0] - 1, set[1], 0x41];
    let end = value_end(set);
    // Report 4 drops the parameter index; report 8 keeps the Basic tone's sub-index.
    let from = if set[0] == 0x04 { 4 } else { 3 };
    a.extend_from_slice(&set[from..end]);
    a.resize(full_len(set[0]), 0);
    a
}

fn full_len(id: u8) -> usize {
    if id == 0x04 {
        BLOCK_REPORT_LEN
    } else {
        KEY_REPORT_LEN
    }
}

#[test]
fn every_write_central_sent_is_encoded_byte_for_byte() {
    let codec = PodMicCodec;
    let mut leftovers = Vec::new();
    let mut checked = 0;
    for v in SENT {
        let p = param(v.param);
        let central = full(v.central);
        let ours = codec.encode_set(p, v.shown);
        // W15: Central showed 75.29 % while the bass drive was being dragged and sent position 191,
        // but 75.29 % is also how Central shows position 192 when it reads it back. We write the
        // position Central reads back as the value (192, which Central also sent), so a value
        // read from the device and written back stays the same. Position 191 reads as 74.9 %.
        if v.param == "bass.amount" && v.session == "W15" && v.shown == Value::Number(75.29) {
            let r = ours.unwrap().report;
            assert_eq!(r[8], 192, "{}", v.central);
            assert!(check_allowed(codec.allowed(), &r).is_ok());
            assert_eq!(
                codec.decode(p, &full("03 03 41 00 6d d4 1e bf")).unwrap(),
                Decoded::Value(Value::Number(74.9))
            );
            continue;
        }
        let ours = ours.unwrap_or_else(|e| panic!("{} {}: {e}", v.param, v.session));
        assert!(ours.await_reply);
        if central != zero_filled(&central) {
            leftovers.push(v.central);
        }
        assert_eq!(
            ours.report,
            zero_filled(&central),
            "{} {} {}",
            v.param,
            v.session,
            v.central
        );
        assert!(
            check_allowed(codec.allowed(), &ours.report).is_ok(),
            "{} {}",
            v.param,
            v.central
        );
        checked += 1;
    }
    // Only two of Central's reports carried bytes of an earlier report after the value, both in W7
    // when it wrote the Basic preset: the ratio after the threshold (`00 97 0a`), and the bass tune
    // after the bass drive (`2e 38 17 a5`). We send zeros there.
    assert_eq!(
        leftovers,
        ["04 00 02 02 2a 00 97 0a", "04 03 02 02 1e 2e 38 17 a5"]
    );
    assert_eq!(checked, SENT.len() - 1);
}

#[test]
fn every_answer_decodes_to_what_central_showed() {
    let codec = PodMicCodec;
    for v in READ {
        let p = param(v.param);
        let q = codec.encode_query(p).unwrap();
        assert_eq!(q.report, full(v.query), "{} {}", v.param, v.session);
        assert!(
            check_allowed(codec.allowed(), &q.report).is_ok(),
            "{}",
            v.query
        );
        let got = codec.decode(p, &full(v.answer)).unwrap();
        let Decoded::Value(got) = got else {
            panic!("{} {} {}: {got:?}", v.param, v.session, v.answer);
        };
        assert!(
            close(got, v.shown, shown_tolerance(v.param)),
            "{} {}: {got} for {}, Central showed {}",
            v.param,
            v.session,
            v.answer,
            v.shown
        );
    }
}

#[test]
fn central_values_and_their_bytes_round_trip() {
    let codec = PodMicCodec;
    // A value read from the device and written back gives the bytes it was read from, for every
    // read whose bytes Central also sent or a formula gives.
    for v in READ {
        let p = param(v.param);
        if p.id == "input.mute" {
            continue;
        }
        let Decoded::Value(value) = codec.decode(p, &full(v.answer)).unwrap() else {
            unreachable!()
        };
        let Ok(set) = codec.encode_set(p, value) else {
            // Only read back, never sent: the codec refuses rather than guess (checked below).
            continue;
        };
        // The formula settings come back to a value Central shows the same; the table settings
        // to the bytes themselves.
        let again = codec.decode(p, &answer_to(&set.report)).unwrap();
        assert_eq!(again, Decoded::Value(value), "{} {}", v.param, v.session);
    }

    // The 256 positions of the ratio and the bass tune go round exactly.
    for n in 0..=255u8 {
        for (id, addr_byte) in [("comp.ratio", 0x00u8), ("bass.tune", 0x03)] {
            let p = param(id);
            let answer = full(&format!("03 {addr_byte:02x} 41 {n:02x}"));
            let Decoded::Value(v) = codec.decode(p, &answer).unwrap() else {
                unreachable!()
            };
            let set = codec.encode_set(p, v).unwrap();
            assert_eq!(set.report[4], n, "{id} {n}: {v}");
        }
    }
    // Every amount and tune position Central sent goes round exactly too.
    for row in AMOUNT {
        for (id, block) in [("exciter.amount", 2u8), ("bass.amount", 3)] {
            let mut answer = vec![0x03, block, 0x41];
            answer.extend_from_slice(&row.coeff.to_le_bytes());
            answer.push(row.p);
            answer.resize(BLOCK_REPORT_LEN, 0);
            let Decoded::Value(v) = PodMicCodec.decode(param(id), &answer).unwrap() else {
                panic!("{id} {}", row.p)
            };
            match PodMicCodec.encode_set(param(id), v) {
                Ok(set) => {
                    assert!(row.sent_to(block), "{id} {}", row.p);
                    assert_eq!(set.report[4..9], answer[3..8], "{id} {}", row.p);
                }
                Err(e) => assert!(!row.sent_to(block), "{id} {}: {e}", row.p),
            }
        }
    }
    for row in EXCITER_TUNE {
        let mut answer = vec![0x03, 0x02, 0x41];
        answer.extend_from_slice(&row.bytes());
        answer.resize(BLOCK_REPORT_LEN, 0);
        let p = param("exciter.tune");
        let Decoded::Value(v) = codec.decode(p, &answer).unwrap() else {
            panic!("{}", row.p)
        };
        match codec.encode_set(p, v) {
            Ok(set) => assert_eq!(set.report[4..13], row.bytes(), "{}", row.p),
            Err(e) => assert!(!row.sent, "{}: {e}", row.p),
        }
    }
}

#[test]
fn answers_to_writes_are_accepted() {
    // A write is answered with zeros after the 41 (every write of the day), and on the Basic tone
    // without the sub-index. Each must read as an acknowledgement or a value, never as unknown.
    let codec = PodMicCodec;
    let mut settings = 0;
    for p in every_setting() {
        if p.id == "input.mute" {
            continue;
        }
        let v = SENT
            .iter()
            .find(|v| v.param == p.id)
            .unwrap_or_else(|| panic!("{}", p.id));
        let set = codec.encode_set(p, v.shown).unwrap();
        let answer = match set.report[0] {
            0x04 => full(&format!("03 {:02x} 41", set.report[1])),
            _ => full(&format!("07 {:02x} 41", set.report[1])),
        };
        let d = codec.decode(p, &answer).unwrap();
        assert!(
            matches!(d, Decoded::Ack | Decoded::Value(_)),
            "{}: {d:?}",
            p.id
        );
        settings += 1;
    }
    assert_eq!(settings, SETTINGS.len() - 1);
}

#[test]
fn raw_values_we_have_not_seen_are_not_guessed() {
    let codec = PodMicCodec;
    let unknown = |id: &str, answer: &str| {
        let d = codec.decode(param(id), &full(answer)).unwrap();
        let Decoded::Unknown(why) = d else {
            panic!("{id} {answer}: {d:?}")
        };
        assert!(why.contains("not guess"), "{why}");
        assert!(why.contains(id), "{why}");
    };
    // The compressor threshold the first read from Linux will most likely find (−36.18 dB, set
    // after W22; its bytes were never captured), and a neighbour of a value we have.
    unknown("comp.threshold", "03 00 41 00 00 27 16");
    unknown("comp.threshold", "03 00 41 00 00 98 0a");
    unknown("comp.attack", "03 00 41 a4 30 5c");
    unknown("comp.release", "03 00 41 f1 93 04");
    unknown("comp.makeup", "03 00 41 7f 16 4b 11");
    // An amount position we have with another coefficient, and a position we do not have.
    unknown("exciter.amount", "03 02 41 00 ae b3 1a b3");
    unknown("bass.amount", "03 03 41 00 00 00 01 01");
    unknown("exciter.tune", "03 02 41 92 24 89 34 db b6 ad 34 a9");
    // The gate attack Basic wrote in W7 (Central did not show it), and one below 30 ms.
    unknown("gate.attack", "03 01 41 00 d3 3c 25");
    unknown("gate.attack", "03 01 41 0c bf c6 02");
    // Levels and times outside Central's ranges.
    unknown("gate.threshold", "03 01 41 00 00 01");
    unknown("gate.hold", "03 01 41 01");
    unknown("gate.hysteresis", "03 01 41 ff ff ff ff");
    // Bytes no switch, choice or percent has.
    unknown("comp.enabled", "03 00 41 02");
    unknown("hpf.enabled", "07 01 41 02");
    unknown("processing.layer", "07 0b 41 02");
    unknown("tone.punch", "07 0c 41 02 65");
    unknown("input.mute", "07 03 41 02");
}

#[test]
fn values_central_never_sent_are_not_written() {
    let codec = PodMicCodec;
    let refused = |id: &str, v: Value| {
        let e = codec.encode_set(param(id), v).unwrap_err();
        assert!(matches!(e, CodecError::Value(_)), "{id} {v}: {e}");
    };
    // No formula: only the values Central sent.
    refused("comp.threshold", Value::Number(-40.0));
    refused("comp.threshold", Value::Number(-36.23)); // only read back (W18)
    refused("comp.attack", Value::Number(3.38)); // only read back (W17)
    refused("comp.attack", Value::Number(4.0));
    refused("comp.release", Value::Number(72.65));
    refused("comp.makeup", Value::Number(4.2));
    // Positions Central never sent: 0.39 % (position 1), 42.75 % (109, only read back), and a
    // tune between the ones we have.
    refused("exciter.amount", Value::Number(0.39));
    refused("exciter.amount", Value::Number(42.75));
    refused("exciter.tune", Value::Number(1000.0));
    refused("exciter.tune", Value::Number(2135.69));
    // The gate attack below the formula's range, except the minimum itself.
    refused("gate.attack", Value::Number(50.0));
    refused("gate.attack", Value::Number(30.2));
    assert!(
        codec
            .encode_set(param("gate.attack"), Value::Number(0.1))
            .is_ok()
    );
    // Outside Central's ranges.
    refused("gate.threshold", Value::Number(-61.0));
    refused("gate.hold", Value::Number(10.0));
    refused("tone.depth", Value::Number(101.0));
    refused("comp.ratio", Value::Number(4.6));
    refused("processing.layer", Value::Choice(2));
    refused("hpf.enabled", Value::Number(1.0));

    // The mute key is only read; gain, headphones and monitoring have no HID report; the
    // processing mode is two keys.
    let e = codec
        .encode_set(param("input.mute"), Value::Bool(true))
        .unwrap_err();
    assert!(matches!(e, CodecError::ReadOnly { .. }), "{e}");
    for id in [
        "input.gain",
        "headphone.level",
        "monitor.direct",
        "monitor.mix",
        "processing.mode",
    ] {
        let p = param(id);
        for e in [
            codec.encode_query(p).unwrap_err(),
            codec.encode_set(p, p.default).unwrap_err(),
            codec.decode(p, &full("03 00 41")).unwrap_err(),
        ] {
            assert!(matches!(e, CodecError::NoReport { .. }), "{id}: {e}");
            assert!(e.to_string().contains("no HID report"), "{e}");
        }
    }
}

#[test]
fn every_parameter_of_the_model_has_a_report_or_says_why_not() {
    let codec = PodMicCodec;
    for p in PODMIC_USB.params {
        match codec.encode_query(p) {
            Ok(q) => assert!(
                check_allowed(codec.allowed(), &q.report).is_ok(),
                "{}",
                p.id
            ),
            Err(CodecError::NoReport { .. }) => {}
            Err(e) => panic!("{}: {e}", p.id),
        }
    }
    // The two settings behind processing.mode are the codec's own, not the model's.
    assert!(PODMIC_USB.param("processing.enabled").is_none());
    assert!(PODMIC_USB.param("processing.layer").is_none());
}

#[test]
fn everything_the_codec_makes_is_on_the_allow_list() {
    let codec = PodMicCodec;
    let allowed = codec.allowed();
    for p in every_setting() {
        assert!(
            check_allowed(allowed, &codec.encode_query(p).unwrap().report).is_ok(),
            "{}",
            p.id
        );
        // Sweep each range in small steps: whatever the codec agrees to write must pass.
        let values: Vec<Value> = match p.kind {
            ParamKind::Toggle => vec![Value::Bool(false), Value::Bool(true)],
            ParamKind::Choice => (0..p.choices.len() as u8).map(Value::Choice).collect(),
            ParamKind::Range { min, max, .. } => {
                let steps = 4000;
                (0..=steps)
                    .map(|i| Value::Number(min + (max - min) * i as f32 / steps as f32))
                    .collect()
            }
        };
        let mut written = 0;
        for v in values {
            if let Ok(set) = codec.encode_set(p, v) {
                assert!(
                    check_allowed(allowed, &set.report).is_ok(),
                    "{} {v}: {:02x?}",
                    p.id,
                    set.report
                );
                written += 1;
            }
        }
        if p.id != "input.mute" {
            assert!(written > 0, "{}", p.id);
        }
    }
    check_list(allowed).unwrap();
}

/// Chapter 6 of our PodMic USB protocol notes, written out by hand: may a report that starts with
/// these four bytes go out at all? (Which values may follow is the allow list's own business.)
fn chapter_6(id: u8, b1: u8, op: u8, b3: u8) -> bool {
    let param_exists = |block: u8, param: u8| {
        BLOCK_WIDTHS
            .get(usize::from(block))
            .is_some_and(|w| usize::from(param) < w.len())
    };
    match (id, op) {
        // b2 p3 (the unknown that reads 0x1f) is outside b2 p0–2: neither read nor written.
        (0x04, 0x02 | 0x03) => param_exists(b1, b3) && (b1, b3) != (2, 3),
        (0x08, 0x01) => {
            matches!(b1, 0x01 | 0x03 | 0x04 | 0x08 | 0x0b | 0x0d) || (b1 == 0x0c && b3 <= 2)
        }
        // Never a write to 03, 04 or 08.
        (0x08, 0x00) => matches!(b1, 0x01 | 0x0b | 0x0d) || (b1 == 0x0c && b3 <= 2),
        _ => false,
    }
}

#[test]
fn the_allow_list_is_chapter_6_and_nothing_else() {
    let allowed = PodMicCodec.allowed();
    // Every report id but 4 and 8, at every length up to 64 bytes: nothing passes.
    for id in 0..=255u8 {
        if id == 0x04 || id == 0x08 {
            continue;
        }
        for len in 1..=64usize {
            for fill in [0x00u8, 0x01, 0x02, 0x03, 0x41, 0xff] {
                let mut r = vec![fill; len];
                r[0] = id;
                assert!(check_allowed(allowed, &r).is_err(), "{r:02x?}");
            }
        }
    }
    // Reports 4 and 8: every block or key, every OP, and the parameter or first value byte from
    // a set that holds every one the protocol knows and their neighbours. Whatever passes must be
    // in chapter 6, and every read chapter 6 allows passes.
    let mut third: Vec<u8> = (0..=0x10).collect();
    third.extend([0x1f, 0x41, 0x64, 0x65, 0x7f, 0x80, 0xfe, 0xff]);
    let mut passed = 0;
    for id in [0x04u8, 0x08] {
        let len = full_len(id);
        for b1 in 0..=255u8 {
            for op in 0..=255u8 {
                for &b3 in &third {
                    let mut r = vec![id, b1, op, b3];
                    r.resize(len, 0);
                    let ok = check_allowed(allowed, &r).is_ok();
                    if ok {
                        passed += 1;
                        assert!(chapter_6(id, b1, op, b3), "{r:02x?}");
                    }
                    let read = (id == 0x04 && op == 0x03) || (id == 0x08 && op == 0x01);
                    let keyed_value = id == 0x08 && b1 != 0x0c;
                    if read && chapter_6(id, b1, op, b3) && (!keyed_value || b3 == 0) {
                        assert!(ok, "a read chapter 6 allows: {r:02x?}");
                    }
                }
            }
        }
    }
    assert!(passed > 0);

    // b2 p3 is not even read.
    assert!(check_allowed(allowed, &full("04 02 03 03")).is_err());
    // The writes chapter 6 forbids, whatever the value: b2 p3, and the keys 03, 04 and 08.
    for v in 0..=255u8 {
        let mut b2p3 = vec![0x04, 0x02, 0x02, 0x03, v];
        b2p3.resize(BLOCK_REPORT_LEN, 0);
        assert!(check_allowed(allowed, &b2p3).is_err());
        for key in [0x03u8, 0x04, 0x08] {
            let mut r = vec![0x08, key, 0x00, v];
            r.resize(KEY_REPORT_LEN, 0);
            assert!(check_allowed(allowed, &r).is_err(), "{r:02x?}");
        }
        // The one-byte values: switches and keys 00/01, Basic tone 0–100, ratio and bass tune
        // every position (a formula covers all 256).
        let one = |prefix: &[u8], len: usize| {
            let mut r = prefix.to_vec();
            r.push(v);
            r.resize(len, 0);
            check_allowed(allowed, &r).is_ok()
        };
        for block in 0..4u8 {
            assert_eq!(one(&[0x04, block, 0x02, 0x00], BLOCK_REPORT_LEN), v <= 1);
        }
        for key in [0x01u8, 0x0b, 0x0d] {
            assert_eq!(one(&[0x08, key, 0x00], KEY_REPORT_LEN), v <= 1);
        }
        for ii in 0..3u8 {
            assert_eq!(one(&[0x08, 0x0c, 0x00, ii], KEY_REPORT_LEN), v <= 100);
        }
        assert!(one(&[0x04, 0x00, 0x02, 0x02], BLOCK_REPORT_LEN));
        assert!(one(&[0x04, 0x03, 0x02, 0x02], BLOCK_REPORT_LEN));
    }

    // The wide values: only what Central sent, or inside a checked formula's range.
    let four = |prefix: [u8; 4], raw: u32| {
        let mut r = prefix.to_vec();
        r.extend_from_slice(&raw.to_le_bytes());
        r.resize(BLOCK_REPORT_LEN, 0);
        check_allowed(allowed, &r).is_ok()
    };
    for (prefix, table) in [
        ([0x04, 0x00, 0x02, 0x01], COMP_THRESHOLD),
        ([0x04, 0x00, 0x02, 0x03], COMP_ATTACK),
        ([0x04, 0x00, 0x02, 0x04], COMP_RELEASE),
        ([0x04, 0x00, 0x02, 0x05], COMP_MAKEUP),
    ] {
        for s in table {
            assert_eq!(four(prefix, s.raw), s.sent, "{prefix:02x?} {:#x}", s.raw);
            if !table.iter().any(|t| t.raw == s.raw + 1) {
                assert!(!four(prefix, s.raw + 1), "{prefix:02x?} {:#x}", s.raw + 1);
            }
        }
    }
    // A pseudo-random sweep of 32-bit values: a table setting lets through only its own.
    let mut x = 0x2545_f491_u32;
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        for (prefix, table) in [
            ([0x04, 0x00, 0x02, 0x01], COMP_THRESHOLD),
            ([0x04, 0x00, 0x02, 0x03], COMP_ATTACK),
        ] {
            let sent = table.iter().any(|s| s.sent && s.raw == x);
            assert_eq!(four(prefix, x), sent, "{x:#x}");
        }
        // Gate threshold: from −60 dB (0x0020c49b) to 0 dB; hold: 2000 to 50 ms.
        assert_eq!(
            four([0x04, 0x01, 0x02, 0x01], x),
            (0x0020_c49b..=0x7fff_ffff).contains(&x)
        );
        assert_eq!(
            four([0x04, 0x01, 0x02, 0x03], x),
            (0x5761..=0x000d_a740).contains(&x)
        );
    }
    // The gate attack: its formula's range and the minimum, nothing between.
    assert!(four([0x04, 0x01, 0x02, 0x02], 0x4ee5_ee80));
    assert!(!four([0x04, 0x01, 0x02, 0x02], 0x0070_d4ce)); // 30.2 ms: read, never sent
    assert!(four([0x04, 0x01, 0x02, 0x02], 0x0010_5f1c));
    assert!(!four([0x04, 0x01, 0x02, 0x02], 0x0010_5f1d));

    // A stray byte after any allowed value, or a report one byte short or long: never.
    for v in SENT {
        let r = zero_filled(&full(v.central));
        for at in value_end(&r)..r.len() {
            let mut bad = r.clone();
            bad[at] = 0x01;
            assert!(
                check_allowed(allowed, &bad).is_err(),
                "{} at {at}",
                v.central
            );
        }
        assert!(check_allowed(allowed, &r[..r.len() - 1]).is_err());
        let mut long = r.clone();
        long.push(0);
        assert!(check_allowed(allowed, &long).is_err());
    }
}

/// A codec that makes whatever report it is given, with the PodMic USB's allow list.
struct Forger(Vec<u8>);

impl Codec for Forger {
    fn encode_query(&self, _: &ParamSpec) -> Result<Request, CodecError> {
        Ok(Request {
            report: self.0.clone(),
            await_reply: true,
        })
    }
    fn encode_set(&self, p: &ParamSpec, _: Value) -> Result<Request, CodecError> {
        self.encode_query(p)
    }
    fn decode(&self, p: &ParamSpec, r: &[u8]) -> Result<Decoded, CodecError> {
        PodMicCodec.decode(p, r)
    }
    fn allowed(&self) -> &'static [AllowedReport] {
        PodMicCodec.allowed()
    }
}

/// Counts everything that reaches it.
#[derive(Clone, Default)]
struct Witness(Arc<Mutex<usize>>);

impl HidTransport for Witness {
    fn check(&mut self, _: &CheckedReport) -> Result<(), TransportError> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
    fn send_output(&mut self, _: &CheckedReport) -> Result<(), TransportError> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
    fn read_input(&mut self, _: Duration) -> Result<Vec<u8>, TransportError> {
        *self.0.lock().unwrap() += 1;
        Err(TransportError::Timeout)
    }
}

#[test]
fn nothing_off_the_list_reaches_the_transport() {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-podmic-forger")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let mut forged: Vec<Vec<u8>> = vec![
        // Reports 2 and 6, whatever they carry.
        full("04 00 03"),
        vec![0x02; 10],
        vec![0x06; 15],
        // Another OP, a block or parameter that does not exist, an unknown key, writes to the
        // read-only keys and to b2 p3.
        full("04 00 04"),
        full("04 04 03"),
        full("04 00 03 06"),
        full("08 02 01"),
        full("08 03 00 01"),
        full("08 04 00 5b"),
        full("08 08 00"),
        full("04 02 02 03 1f"),
        // The NT-USB+'s gate attack default (W2 there): 30.0 ms is below where the attack formula
        // was checked, and Central never sent these bytes to the PodMic.
        full("04 01 02 02 92 94 71"),
        // A value Central never sent, a stray byte after a value, the wrong length.
        full("04 00 02 01 00 00 98 0a"),
        full("08 01 00 01 01"),
        hex("08 01 00 01"),
    ];
    forged[0][0] = 0x02;
    for r in forged {
        let witness = Witness::default();
        let mut d = HidDriver::new(
            &PODMIC_USB,
            Some("1.1.9".into()),
            witness.clone(),
            Forger(r.clone()),
            feature.clone(),
        );
        let p = param("hpf.enabled");
        let err = d.read(p).unwrap_err();
        assert!(err.0.contains("never sent"), "{r:02x?}: {err}");
        let err = d.write(p, Value::Bool(true)).unwrap_err();
        assert!(err.0.contains("never sent"), "{r:02x?}: {err}");
        assert_eq!(
            *witness.0.lock().unwrap(),
            0,
            "{r:02x?} reached the transport"
        );
    }
    assert!(feature.is_enabled(), "a refusal is not an I/O error");
}

fn driver_on(
    dev: DspDevice,
    timeout: Duration,
) -> (Guard, Feature, HidDriver<DspDevice, PodMicCodec>) {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-podmic-dsp")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let d = HidDriver::new(
        &PODMIC_USB,
        Some("1.1.9".into()),
        dev,
        PodMicCodec,
        feature.clone(),
    )
    .with_reply_timeout(timeout);
    (guard, feature, d)
}

#[test]
fn the_driver_reads_and_writes_a_made_up_device_in_the_captured_shapes() {
    // State B (W18) on a made-up device: the driver's questions and changes are the captured
    // reports, zero-filled, and the answers are read as Central showed them.
    let dev = DspDevice::with(
        &[
            (Addr::block(1, 1), &[0x60, 0xa1, 0x87, 0x05]),
            (Addr::block(0, 5), &[0x2e, 0x18, 0x5c, 0x4b]),
            (Addr::Sub(1), &[0x50]),
            (Addr::Key(0x03), &[0x01]),
        ],
        &[],
    );
    let (_g, f, mut d) = driver_on(dev.clone(), Duration::from_millis(100));
    assert_eq!(
        d.read(param("gate.threshold")).unwrap(),
        Value::Number(-27.29)
    );
    assert_eq!(d.read(param("comp.makeup")).unwrap(), Value::Number(6.74));
    assert_eq!(d.read(param("tone.sparkle")).unwrap(), Value::Number(80.0));
    assert_eq!(d.read(param("input.mute")).unwrap(), Value::Bool(false));
    d.write(param("tone.sparkle"), Value::Number(100.0))
        .unwrap();
    d.write(param("comp.makeup"), Value::Number(6.74)).unwrap();
    d.write(param("gate.hold"), Value::Number(530.0)).unwrap();
    assert_eq!(d.read(param("gate.hold")).unwrap(), Value::Number(530.0));
    assert_eq!(d.read(param("comp.makeup")).unwrap(), Value::Number(6.74));
    let sent = dev.state().sent.clone();
    assert_eq!(
        sent,
        [
            full("04 01 03 01"),
            full("04 00 03 05"),
            full("08 0c 01 01"),
            full("08 03 01"),
            full("08 0c 00 01 64"),
            // Central's own encoding of 6.74 dB (W22), not the bytes it was read from.
            full("04 00 02 05 bc 8d cd 4a"),
            full("04 01 02 03 bd 49 01"),
            full("04 01 03 03"),
            full("04 00 03 05"),
        ]
    );
    // Values the codec does not know are refused before anything is sent.
    assert!(
        d.write(param("comp.threshold"), Value::Number(-40.0))
            .is_err()
    );
    assert!(d.write(param("input.mute"), Value::Bool(true)).is_err());
    assert_eq!(dev.state().sent.len(), 9);
    assert!(f.is_enabled());
}

#[test]
fn a_late_answer_is_never_read_as_the_next_one() {
    // The gate's threshold and range live in the same block, so the threshold's answer has the
    // same shape as the range's (`03 01 41 v`): nothing in it says which question it answers.
    // The first answer comes 80 ms after its question, long after the 20 ms timeout but while
    // the second question would be waiting; the driver waits for the device to fall quiet, so
    // the second question gets its own answer.
    let ms = Duration::from_millis;
    let dev = DspDevice::with(
        &[
            (Addr::block(1, 1), &[0x52, 0x86, 0x9c, 0x01]),
            (Addr::block(1, 5), &[0x80, 0x86, 0x6a, 0x2d]),
        ],
        &[ms(80), ms(1)],
    );
    let (_g, f, mut d) = driver_on(dev.clone(), ms(20));
    let err = d.read(param("gate.threshold")).unwrap_err();
    assert!(err.0.contains("in time"), "{err}");
    // −38 dB would be the threshold's late answer; −9 dB is the range's own.
    assert_eq!(d.read(param("gate.range")).unwrap(), Value::Number(-9.0));
    assert!(dev.state().queue.is_empty());
    assert!(f.is_enabled(), "one timeout does not switch the driver off");
}

#[test]
fn the_first_read_is_central_s_and_on_the_list() {
    use observed::FIRST_READ;
    // Central's 29 questions but b2 p3.
    assert_eq!(FIRST_READ.len(), 28);
    assert!(!FIRST_READ.contains(&Addr::block(2, 3)));
    for a in FIRST_READ {
        let q = a.query().unwrap();
        assert!(check_allowed(PodMicCodec.allowed(), &q).is_ok(), "{a:?}");
    }
    // Every read the allow list has is in the first read.
    let reads = PodMicCodec
        .allowed()
        .iter()
        .filter(|a| matches!(a.prefix, [0x04, _, 0x03, ..] | [0x08, _, 0x01, ..]))
        .count();
    assert_eq!(reads, FIRST_READ.len());
}

#[test]
fn the_tables_are_consistent() {
    // Positions in order, each once; the coefficient grows with the position; the shown value of
    // every amount Central showed is p / 2.55.
    for w in AMOUNT.windows(2) {
        assert!(w[0].p < w[1].p && w[0].coeff < w[1].coeff, "{w:?}");
    }
    for w in EXCITER_TUNE.windows(2) {
        assert!(
            w[0].p < w[1].p && w[0].low <= w[1].low && w[0].high <= w[1].high,
            "{w:?}"
        );
    }
    for table in [COMP_THRESHOLD, COMP_ATTACK, COMP_RELEASE, COMP_MAKEUP] {
        assert!(table.iter().any(|s| s.sent));
        for s in table {
            assert!(!s.from.is_empty());
        }
    }
    assert_eq!(AMOUNT.len(), 119);
    assert_eq!(EXCITER_TUNE.len(), 21);
    assert_eq!(EXCITER_TUNE.iter().filter(|r| r.sent).count(), 19);
}

#[test]
fn the_driver_opens_nothing_and_the_safety_layer_refuses_every_parameter() {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-podmic-test")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let sys = FakeSys::new();
    // No dev node at all: if the driver tried to open it, the error would say so.
    sys.hidraw(
        "3-2",
        3,
        "hidraw3",
        &crate::rode_dsp::tests::DESCRIPTOR,
        false,
    );
    let node = crate::hidraw::control_node(&sys.roots(), "3-2").unwrap();
    let mut driver = (INFO.connect)(&node, Some("1.1.9".into()), feature.clone());
    // A parameter without a HID report is refused by the codec, before the node.
    let hp = PODMIC_USB.param("headphone.level").unwrap();
    let err = driver.read(hp).unwrap_err();
    assert!(err.0.contains("no HID report"), "{err}");
    // Gain goes to the sound card below the same USB device; this made-up tree has none, so
    // nothing is opened.
    let gain = PODMIC_USB.param("input.gain").unwrap();
    let err = driver.read(gain).unwrap_err();
    assert!(err.0.contains("no sound card"), "{err}");
    assert!(feature.is_enabled(), "not an I/O error, nothing counted");

    // Behind the safety layer, nothing that is not verified reaches the driver, and mute (only
    // read) is refused before any I/O: the node is never opened.
    let sentinel = Sentinel::new(guard.clone());
    sentinel.connected(&PODMIC_USB);
    let mut dev = Device::new(driver);
    for p in PODMIC_USB.params {
        if p.verification.may_read() {
            continue;
        }
        assert!(
            matches!(
                dev.read(&sentinel, p.id),
                Err(DeviceError::NotVerified { .. })
            ),
            "{}",
            p.id
        );
        assert!(
            matches!(
                dev.write(&sentinel, p.id, p.default),
                Err(DeviceError::NotVerified { .. })
            ),
            "{}",
            p.id
        );
    }
    assert_eq!(
        dev.write(&sentinel, "input.mute", Value::Bool(true)),
        Err(DeviceError::NotVerified {
            param: "input.mute"
        })
    );
    // Gain has a write path (the sound card), which this tree does not have.
    assert!(dev.check_write(&sentinel, "input.gain").is_ok());
    let err = dev
        .write(&sentinel, "input.gain", Value::Number(40.0))
        .unwrap_err();
    assert!(
        matches!(&err, DeviceError::Driver(e) if e.0.contains("no sound card")),
        "{err}"
    );
    assert!(feature.is_enabled());
}

/// A PodMic USB behind the safety layer on `firmware`, talking to a made-up device in state B.
fn guarded(firmware: &str) -> (FakeSystem, Sentinel, Device, DspDevice) {
    let dsp = DspDevice::with(
        &[
            (Addr::Key(0x01), &[0x00]),
            (Addr::Key(0x03), &[0x01]),
            (Addr::block(0, 2), &[0xa1]),
        ],
        &[],
    );
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-podmic-guarded")
        .testkit(&fake)
        .start_detached();
    let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
    let driver = HidDriver::new(
        &PODMIC_USB,
        Some(firmware.into()),
        dsp.clone(),
        PodMicCodec,
        feature,
    )
    .with_reply_timeout(Duration::from_millis(100));
    let sentinel = Sentinel::new(guard);
    sentinel.connected(&PODMIC_USB);
    (fake, sentinel, Device::new(Box::new(driver)), dsp)
}

#[test]
fn on_1_1_9_only_the_steps_of_20_december_are_written_in_their_own_bytes() {
    let (_f, s, mut dev, dsp) = guarded("1.1.9");
    // The high-pass filter: 08 01 00 01 and back, as in step hpf-on.
    assert_eq!(
        dev.write(&s, "hpf.enabled", Value::Bool(true)),
        Ok(Value::Bool(true))
    );
    assert_eq!(
        dev.write(&s, "hpf.enabled", Value::Bool(false)),
        Ok(Value::Bool(false))
    );
    // The ratio: 3.0 is not a position; the codec sends position 127 (7f), the byte of step
    // comp-ratio, and the device reads back that position's ratio. Then back to a1.
    assert_eq!(
        dev.quantize("comp.ratio", Value::Number(3.0)),
        Value::Number(2.99)
    );
    assert_eq!(
        dev.write(&s, "comp.ratio", Value::Number(3.0)),
        Ok(Value::Number(2.99))
    );
    let back = PodMicCodec
        .decode(param("comp.ratio"), &full("03 00 41 a1"))
        .unwrap();
    let Decoded::Value(back) = back else {
        unreachable!()
    };
    assert_eq!(dev.write(&s, "comp.ratio", back), Ok(back));
    // Mute is read, never written.
    assert_eq!(dev.read(&s, "input.mute"), Ok(Value::Bool(false)));
    assert!(dev.write(&s, "input.mute", Value::Bool(true)).is_err());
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
            full("08 01 00 00"),
            full("04 00 02 02 7f"),
            full("04 00 02 02 a1"),
        ]
    );
    // Every report was a question or one of those writes: never report 2 or 6, no save, and
    // nothing to key 03.
    for r in &sent {
        assert!(matches!(r[0], 0x04 | 0x08), "{r:02x?}");
        assert!(
            !(r[0] == 0x08 && r[1] == 0x03 && r[2] == 0x00),
            "mute written"
        );
    }
}

#[test]
fn other_firmware_gets_nothing_not_even_a_question() {
    for fw in ["1.1.8", "1.2.0", "1.0.0"] {
        let (_f, s, mut dev, dsp) = guarded(fw);
        assert!(matches!(
            dev.read(&s, "input.mute"),
            Err(DeviceError::FirmwareNotVerified(_))
        ));
        assert!(matches!(
            dev.write(&s, "hpf.enabled", Value::Bool(true)),
            Err(DeviceError::FirmwareNotVerified(_))
        ));
        assert!(dsp.state().sent.is_empty(), "{fw}");
    }
}

#[test]
fn the_wheel_mute_is_the_one_parameter_watched() {
    assert_eq!(PodMicCodec.watched(), ["input.mute"]);
    assert_eq!(INFO.watched, ["input.mute"]);
    assert!(PodMicCodec.write_path(param("input.mute")).is_err());
    assert!(PodMicCodec.write_path(param("input.gain")).is_err());
    assert!(PodMicCodec.write_path(param("hpf.enabled")).is_ok());
}

/// A stand-in for the HID driver: holds the two processing keys and logs every write.
struct Keys {
    on: bool,
    layer: u8,
    log: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
}

impl crate::Driver for Keys {
    fn model(&self) -> &'static nv_core::DeviceModel {
        &PODMIC_USB
    }
    fn firmware(&self) -> Option<String> {
        Some("1.1.9".into())
    }
    fn is_simulated(&self) -> bool {
        false
    }
    fn read(&mut self, p: &ParamSpec) -> Result<Value, crate::DriverError> {
        match p.id {
            "processing.enabled" => Ok(Value::Bool(self.on)),
            "processing.layer" => Ok(Value::Choice(self.layer)),
            other => Err(crate::DriverError(format!("not here: {other}"))),
        }
    }
    fn write(&mut self, p: &ParamSpec, v: Value) -> Result<(), crate::DriverError> {
        // Only what the codec itself would send.
        PodMicCodec
            .encode_set(p, v)
            .map_err(|e| crate::DriverError(e.to_string()))?;
        self.log.lock().unwrap().push((p.id.to_owned(), v));
        match (p.id, v) {
            ("processing.enabled", Value::Bool(b)) => self.on = b,
            ("processing.layer", Value::Choice(i)) => self.layer = i,
            _ => return Err(crate::DriverError(format!("not here: {}", p.id))),
        }
        Ok(())
    }
}

#[test]
fn the_processing_mode_is_two_keys_written_as_central_did() {
    use crate::Driver;
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut d = ModeDriver::new(Box::new(Keys {
        on: true,
        layer: 1,
        log: log.clone(),
    }));
    let mode = param("processing.mode");
    assert!(d.write_path(mode).is_ok());
    // Advanced, as state B.
    assert_eq!(d.read(mode).unwrap(), Value::Choice(2));
    // Off: only key 0d.
    d.write(mode, Value::Choice(0)).unwrap();
    assert_eq!(d.read(mode).unwrap(), Value::Choice(0));
    // Basic: 0d on first, then 0b (W7 35.13 and 35.14 s).
    d.write(mode, Value::Choice(1)).unwrap();
    assert_eq!(d.read(mode).unwrap(), Value::Choice(1));
    d.write(mode, Value::Number(2.0)).unwrap();
    assert_eq!(d.read(mode).unwrap(), Value::Choice(2));
    assert_eq!(
        *log.lock().unwrap(),
        [
            ("processing.enabled".to_owned(), Value::Bool(false)),
            ("processing.enabled".to_owned(), Value::Bool(true)),
            ("processing.layer".to_owned(), Value::Choice(0)),
            ("processing.enabled".to_owned(), Value::Bool(true)),
            ("processing.layer".to_owned(), Value::Choice(1)),
        ]
    );
    // Nothing else is a mode, and nothing is written for it.
    log.lock().unwrap().clear();
    assert!(d.write(mode, Value::Choice(3)).is_err());
    assert!(d.write(mode, Value::Bool(true)).is_err());
    assert!(log.lock().unwrap().is_empty());
    // Every other setting goes to the driver underneath as it is.
    assert!(d.read(param("hpf.enabled")).is_err());
}
