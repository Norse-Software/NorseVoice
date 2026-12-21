//! Everything the NT-USB+ driver knows from our own USB captures, in one place: the allow list, the
//! first read, and (for the tests) every byte vector the codec is checked against.
//!
//! **Source:** our own captures of an NT-USB+ on firmware 1.0.9 with RØDE Central 2.2.0 on Windows,
//! 20 Dec 2026 (sessions W1–W15; our NT-USB+ protocol notes), and of firmware 1.0.0 on Linux,
//! 19 Dec 2026. Nothing here comes from RØDE's software, tables or files: only bytes we saw on the
//! wire and what Central showed for them. The maintainer reviews any change to
//! these tables.
//!
//! Central has nothing but these for the NT-USB+: the high-pass filter (off, 75 Hz, 100 Hz) and
//! four processors that are only on or off. The noise gate's parameters 1–6 exist on the device
//! and Central wrote its defaults once, right after the firmware update (W2); we never write them.
//! The "Save changes" button stores the settings in the microphone; its bytes were not captured,
//! so it cannot be sent (our NT-USB+ protocol notes, chapter 4).

use crate::forbidden::{AllowedReport, AllowedValue};
use crate::rode_dsp::{Addr, BLOCK_REPORT_LEN, KEY_REPORT_LEN};

const fn block(prefix: &'static [u8], value: AllowedValue) -> AllowedReport {
    AllowedReport {
        prefix,
        value,
        len: BLOCK_REPORT_LEN,
    }
}

const fn key(prefix: &'static [u8], value: AllowedValue) -> AllowedReport {
    AllowedReport {
        prefix,
        value,
        len: KEY_REPORT_LEN,
    }
}

const NONE: AllowedValue = AllowedValue::None;
const OFF_ON: AllowedValue = AllowedValue::Byte(&[0, 1]);

/// Every report the NT-USB+ driver may send: exactly chapter 7 of our NT-USB+ protocol notes.
/// Reads of the block parameters Central read (W2, W12, W13) but b2 p3, and of key 01; writes
/// only of the four switches (`00`/`01`) and of the high-pass filter (`00`, `01`, `02`). Nothing
/// else: no report 2 or 6, no write to parameter 1 or above of any block, no other key, no save,
/// reset or firmware command.
///
/// Chapter 7 blocks report 8 to every key but 01, so the keys 03 and 04, which Central read once
/// in W2 and which no setting of ours needs, are not read either (the careful reading of the
/// chapter; the tests keep Central's answers in `vectors::KEYS_NOT_READ`).
pub static ALLOWED: [AllowedReport; 25] = [
    block(&[0x04, 0x00, 0x03, 0x00], NONE),
    block(&[0x04, 0x00, 0x03, 0x01], NONE),
    block(&[0x04, 0x00, 0x03, 0x02], NONE),
    block(&[0x04, 0x00, 0x03, 0x03], NONE),
    block(&[0x04, 0x00, 0x03, 0x04], NONE),
    block(&[0x04, 0x00, 0x03, 0x05], NONE),
    block(&[0x04, 0x01, 0x03, 0x00], NONE),
    block(&[0x04, 0x01, 0x03, 0x01], NONE),
    block(&[0x04, 0x01, 0x03, 0x02], NONE),
    block(&[0x04, 0x01, 0x03, 0x03], NONE),
    block(&[0x04, 0x01, 0x03, 0x04], NONE),
    block(&[0x04, 0x01, 0x03, 0x05], NONE),
    block(&[0x04, 0x01, 0x03, 0x06], NONE),
    block(&[0x04, 0x02, 0x03, 0x00], NONE),
    block(&[0x04, 0x02, 0x03, 0x01], NONE),
    block(&[0x04, 0x02, 0x03, 0x02], NONE),
    block(&[0x04, 0x03, 0x03, 0x00], NONE),
    block(&[0x04, 0x03, 0x03, 0x01], NONE),
    block(&[0x04, 0x03, 0x03, 0x02], NONE),
    key(&[0x08, 0x01, 0x01], NONE),
    // Writes: the four switches and the high-pass filter.
    block(&[0x04, 0x00, 0x02, 0x00], OFF_ON),
    block(&[0x04, 0x01, 0x02, 0x00], OFF_ON),
    block(&[0x04, 0x02, 0x02, 0x00], OFF_ON),
    block(&[0x04, 0x03, 0x02, 0x00], OFF_ON),
    key(&[0x08, 0x01, 0x00], AllowedValue::Byte(&[0, 1, 2])),
];

/// The questions RØDE Central asked when it opened (W2), in its order, without the gate defaults
/// it wrote in between, and without b2 p3 and the keys 03 and 04 (chapter 7 blocks them, b2 p3 by
/// way of the PodMic USB's chapter 6). The first read from
/// Linux asks only these, one at a time (our NT-USB+ protocol notes, chapter 8).
pub const FIRST_READ: &[Addr] = &[
    Addr::block(0, 0),
    Addr::block(0, 1),
    Addr::block(0, 2),
    Addr::block(0, 3),
    Addr::block(0, 4),
    Addr::block(0, 5),
    Addr::block(1, 0),
    Addr::block(1, 1),
    Addr::block(1, 2),
    Addr::block(1, 3),
    Addr::block(1, 4),
    Addr::block(1, 5),
    Addr::block(1, 6),
    Addr::block(2, 0),
    Addr::block(2, 1),
    Addr::block(2, 2),
    Addr::block(3, 0),
    Addr::block(3, 1),
    Addr::block(3, 2),
    Addr::Key(0x01),
];

/// Every byte vector the codec is tested against, from the same captures (see the PodMic USB's
/// `observed::vectors` for the format). Central's NT-USB+ reports had no bytes after the value.
#[cfg(test)]
pub(crate) mod vectors {
    use nv_core::Value;

    /// A report Central sent, and the value Central showed for it.
    pub(crate) struct Sent {
        pub param: &'static str,
        pub session: &'static str,
        pub central: &'static str,
        pub shown: Value,
    }

    /// A question, the device's answer, and the value Central showed.
    pub(crate) struct Read {
        pub param: &'static str,
        pub session: &'static str,
        pub query: &'static str,
        pub answer: &'static str,
        pub shown: Value,
    }

    const fn sent(
        param: &'static str,
        session: &'static str,
        central: &'static str,
        shown: Value,
    ) -> Sent {
        Sent {
            param,
            session,
            central,
            shown,
        }
    }

    const fn read(
        param: &'static str,
        session: &'static str,
        query: &'static str,
        answer: &'static str,
        shown: Value,
    ) -> Read {
        Read {
            param,
            session,
            query,
            answer,
            shown,
        }
    }

    const fn b(on: bool) -> Value {
        Value::Bool(on)
    }

    const fn ch(i: u8) -> Value {
        Value::Choice(i)
    }

    /// The high-pass filter (W4) and the four switches (W6–W9).
    pub(crate) const SENT: &[Sent] = &[
        sent("hpf.mode", "W4", "08 01 00", ch(0)),
        sent("hpf.mode", "W4", "08 01 00 01", ch(1)),
        sent("hpf.mode", "W4", "08 01 00 02", ch(2)),
        sent("gate.enabled", "W6", "04 01 02", b(false)),
        sent("gate.enabled", "W6", "04 01 02 00 01", b(true)),
        sent("comp.enabled", "W7", "04 00 02", b(false)),
        sent("comp.enabled", "W7", "04 00 02 00 01", b(true)),
        sent("exciter.enabled", "W8", "04 02 02", b(false)),
        sent("exciter.enabled", "W8", "04 02 02 00 01", b(true)),
        sent("bass.enabled", "W9", "04 03 02", b(false)),
        sent("bass.enabled", "W9", "04 03 02 00 01", b(true)),
    ];

    /// The state after the firmware update (W2), state A (W12), state B (W13) and state B after
    /// unplugging (W14).
    pub(crate) const READ: &[Read] = &[
        read("comp.enabled", "W2", "04 00 03", "03 00 41", b(false)),
        read("gate.enabled", "W2", "04 01 03", "03 01 41", b(false)),
        read("exciter.enabled", "W2", "04 02 03", "03 02 41", b(false)),
        read("bass.enabled", "W2", "04 03 03", "03 03 41", b(false)),
        read("hpf.mode", "W2", "08 01 01", "07 01 41", ch(0)),
        read("comp.enabled", "W12", "04 00 03", "03 00 41", b(false)),
        read("gate.enabled", "W12", "04 01 03", "03 01 41 01", b(true)),
        read("exciter.enabled", "W12", "04 02 03", "03 02 41 01", b(true)),
        read("bass.enabled", "W12", "04 03 03", "03 03 41", b(false)),
        read("hpf.mode", "W12", "08 01 01", "07 01 41 01", ch(1)),
        read("comp.enabled", "W13", "04 00 03", "03 00 41 01", b(true)),
        read("gate.enabled", "W13", "04 01 03", "03 01 41", b(false)),
        read("exciter.enabled", "W13", "04 02 03", "03 02 41", b(false)),
        read("bass.enabled", "W13", "04 03 03", "03 03 41 01", b(true)),
        read("hpf.mode", "W13", "08 01 01", "07 01 41 02", ch(2)),
        read("hpf.mode", "W14", "08 01 01", "07 01 41 02", ch(2)),
    ];

    /// Keys Central read once (W2), with the answers: `03` 01, `04` 0x52 (the PodMic USB: 0x5b).
    /// Chapter 7 blocks report 8 to every key but 01, so we never ask them.
    pub(crate) const KEYS_NOT_READ: &[(&str, &str)] =
        &[("08 03 01", "07 03 41 01"), ("08 04 01", "07 04 41 52")];

    /// The gate defaults Central wrote once after the firmware update (W2). Never sent by us.
    pub(crate) const GATE_DEFAULTS: &[&str] = &[
        "04 01 02 01 14 ae 47 01",
        "04 01 02 02 92 94 71",
        "04 01 02 03 40 a7 0d",
        "04 01 02 04 d0 69 03",
        "04 01 02 05 80 86 6a 2d",
        "04 01 02 06 00 12 19 61",
    ];
}
