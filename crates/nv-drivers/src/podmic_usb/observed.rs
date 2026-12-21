//! Everything the PodMic USB driver knows from our own USB captures, in one place: the values
//! RØDE Central sent or showed where no formula is known, the allow list, the first read, and
//! (for the tests) every byte vector the codec is checked against.
//!
//! **Source:** our own captures of a PodMic USB on firmware 1.1.9 with RØDE Central 2.2.0 on
//! Windows, 19–20 Dec 2026 (sessions W1–W22; our PodMic USB protocol notes). Nothing here comes
//! from RØDE's software, tables or files: only bytes we saw on the wire and the values Central
//! showed for them, as logged in the capture sidecars and the summary of the day. The maintainer
//! reviews any change to these tables.
//!
//! "Shown" is the value Central showed. Central shows a slider's own value while it is dragged or
//! typed into, and a value worked out from the bytes when it reads them back after opening; the two
//! can differ a little (−23.05 dB typed was read back as −22.82 dB). Each entry says which.

use crate::forbidden::{
    AllowedReport, AllowedValue, ByteOrder, FormulaFit, Number, Stepless, ValueField,
};
use crate::rode_dsp::{Addr, BLOCK_REPORT_LEN, KEY_REPORT_LEN};
use std::sync::LazyLock;

/// A raw value RØDE Central sent or read, and the value it showed for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seen {
    /// The raw value (little endian on the wire).
    pub raw: u32,
    /// The value Central showed.
    pub shown: f32,
    /// True when Central sent exactly these bytes in our captures; only those may be written.
    pub sent: bool,
    /// Where: the capture session, and whether it was a read-back or a write.
    pub from: &'static str,
}

const fn seen(raw: u32, shown: f32, sent: bool, from: &'static str) -> Seen {
    Seen {
        raw,
        shown,
        sent,
        from,
    }
}

/// Compressor threshold (block 0, parameter 1), dB. No formula: the device shows a grid of 256
/// steps on read-back, but the bytes for a step follow no formula we found. The first entry for
/// a raw value is what decoding shows; writing takes the first entry Central sent with that value.
pub const COMP_THRESHOLD: &[Seen] = &[
    seen(
        0x0a97_0000,
        -24.94,
        true,
        "W2 read-back (factory); sent in W7, W8 and W9",
    ),
    seen(
        0x0919_0000,
        -22.82,
        true,
        "W17 read-back (state A); sent in W8 (Punch)",
    ),
    seen(
        0x1629_0000,
        -36.23,
        false,
        "W18 and W20 read-back (state B)",
    ),
    seen(0x0482_0000, -14.35, true, "W22, sent and read back"),
    seen(0x7ffd_0000, -60.0, true, "W10 and W16, written"),
    seen(0x267d_0000, -45.04, true, "W10, written"),
    seen(0x25e8_0000, -44.9, true, "W16, written"),
    seen(0x0f02_0000, -30.12, true, "W9, written"),
    seen(0x0ec7_0000, -30.02, true, "W10, written"),
    seen(
        0x0ec7_0000,
        -29.98,
        true,
        "W16, written (the same bytes as -30.02 in W10)",
    ),
    seen(0x0ac3_0000, -25.2, true, "W9, set by Basic"),
    seen(0x04ee_0000, -15.34, true, "W16, written"),
    seen(0x04b8_0000, -15.01, true, "W10, written"),
    seen(0x0000_0000, 0.0, true, "W10 and W16, written"),
];

/// Compressor attack (block 0, parameter 3), ms. No formula.
pub const COMP_ATTACK: &[Seen] = &[
    seen(
        0x005c_30a3,
        0.69,
        true,
        "W2 read-back (factory); sent in W7",
    ),
    seen(0x0006_828f, 3.38, false, "W17 read-back (state A)"),
    seen(
        0x0002_7333,
        7.1,
        true,
        "W18 read-back (state B); sent in W22",
    ),
    seen(0x0d72_4000, 0.1, true, "W11, written"),
    seen(0x000a_eb85, 2.52, true, "W11, written"),
    seen(0x0003_d999, 5.0, true, "W11, written"),
    seen(0x0002_3d70, 7.5, true, "W11, written"),
    seen(0x0001_1eb8, 10.0, true, "W11, written"),
];

/// Compressor release (block 0, parameter 4), ms. No formula.
pub const COMP_RELEASE: &[Seen] = &[
    seen(
        0x0004_93f0,
        20.94,
        true,
        "W2 read-back (factory); sent in W7",
    ),
    seen(0x0000_f5a1, 72.65, false, "W17 read-back (state A)"),
    seen(
        0x0000_71ae,
        141.34,
        true,
        "W18 read-back (state B); sent in W22",
    ),
    seen(0x001e_0000, 5.0, true, "W11, written"),
    seen(0x0001_5dee, 54.9, true, "W11, written"),
    seen(0x0000_a58c, 101.95, true, "W11, written"),
    seen(0x0000_6aae, 151.37, true, "W11, written"),
    seen(0x0000_4ee3, 200.0, true, "W11, written"),
];

/// Compressor make-up gain (block 0, parameter 5), dB. No formula: Central does not even get
/// back the bytes it read (it read `2e 18 5c 4b` as 6.74 dB and wrote 6.74 dB as `bc 8d cd 4a`).
pub const COMP_MAKEUP: &[Seen] = &[
    seen(
        0x114b_167e,
        1.98,
        true,
        "W2 read-back (factory); sent in W7 and W8",
    ),
    seen(0x2925_3543, 4.2, false, "W17 read-back (state A)"),
    seen(0x4acd_8dbc, 6.74, true, "W22, sent and read back"),
    seen(
        0x4b5c_182e,
        6.74,
        true,
        "W18 read-back (state B); sent in W11 showing 6.76",
    ),
    seen(0x0000_0000, 0.0, true, "W11, written"),
    seen(0x1363_a190, 2.22, true, "W11, written"),
    seen(0x2c84_f8f8, 4.5, true, "W11, written"),
    seen(0x4b5c_182e, 6.76, true, "W11, written"),
    seen(0x74e2_b063, 9.0, true, "W11, written"),
];

/// The noise gate's attack at its minimum (block 1, parameter 2): Central showed 0.1 ms and sent
/// these bytes (W13). The attack formula does not hold there, so this is the only value below
/// [`GATE_ATTACK_FORMULA_MS`] that may be written.
pub const GATE_ATTACK_MIN: Seen = seen(0x4ee5_ee80, 0.1, true, "W13, written (the minimum)");

/// Where the noise gate's attack formula has been checked against values Central sent (W13),
/// in ms. Reads from 30.0 ms up decode by the formula (W2: 30.2 ms; W17: 186.76 ms).
pub const GATE_ATTACK_FORMULA_MS: (f64, f64) = (208.44, 1000.0);

/// Who an [`AmountRow`] was sent to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SentTo {
    /// Both the exciter and the bass.
    Both,
    /// Only the exciter (block 2).
    Exciter,
    /// Only the bass (block 3).
    Bass,
    /// Only read back, never sent.
    Read,
}

const BOTH: SentTo = SentTo::Both;
const EXCITER: SentTo = SentTo::Exciter;
const BASS: SentTo = SentTo::Bass;
const READ: SentTo = SentTo::Read;

/// The exciter's amount and the bass's drive (blocks 2 and 3, parameter 1): a 32-bit coefficient
/// and a position `p`. The position follows a formula (Central shows p / 2.55 %); the coefficient
/// does not, but it is the same for the same position in both blocks (119 positions, no conflict).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmountRow {
    /// The position, 0 to 255.
    pub p: u8,
    /// The coefficient (the first four bytes, little endian).
    pub coeff: u32,
    /// Which blocks Central sent this pair to.
    pub sent: SentTo,
}

impl AmountRow {
    /// True when Central sent this pair to `block` (2 exciter, 3 bass).
    pub fn sent_to(&self, block: u8) -> bool {
        match self.sent {
            SentTo::Both => true,
            SentTo::Exciter => block == 2,
            SentTo::Bass => block == 3,
            SentTo::Read => false,
        }
    }

    /// The five value bytes as a number: the coefficient, then the position as the fifth byte.
    pub fn raw(&self) -> u64 {
        u64::from(self.coeff) | u64::from(self.p) << 32
    }
}

const fn a(p: u8, coeff: u32, sent: SentTo) -> AmountRow {
    AmountRow { p, coeff, sent }
}

/// Every amount position seen in W2–W22: sent by Central (W7–W16, W22) or read back (W2, W17,
/// W18). From all 16 627 question-answer pairs of the day.
pub const AMOUNT: &[AmountRow] = &[
    a(0, 0x0000_0000, BOTH),
    a(2, 0x0010_0000, BOTH),
    a(4, 0x0052_fa00, BOTH),
    a(6, 0x0080_b200, BOTH),
    a(9, 0x00c5_f700, BOTH),
    a(11, 0x00f4_9e00, BOTH),
    a(13, 0x0123_a700, BOTH),
    a(16, 0x016a_f000, BOTH),
    a(18, 0x019a_f600, BOTH),
    a(20, 0x01cb_6400, BOTH),
    a(22, 0x01fc_3c00, BOTH),
    a(25, 0x0246_4b00, BOTH),
    a(27, 0x0278_3400, BOTH),
    a(29, 0x02aa_8d00, BOTH),
    a(32, 0x02f6_eb00, BOTH),
    a(34, 0x032a_6700, BASS),
    a(36, 0x035e_5b00, BOTH),
    a(39, 0x03ad_2e00, BOTH),
    a(41, 0x03e2_5700, BOTH),
    a(43, 0x0418_0000, BOTH),
    a(45, 0x044e_2b00, BOTH),
    a(48, 0x04a0_6500, BOTH),
    a(49, 0x04bc_1200, BASS),
    a(50, 0x04d7_e100, BOTH),
    a(52, 0x050f_e800, BOTH),
    a(55, 0x0564_fd00, BOTH),
    a(57, 0x059e_6c00, BOTH),
    a(59, 0x05d8_7100, BOTH),
    a(60, 0x05f5_ac00, BASS),
    a(61, 0x0613_0e00, BOTH),
    a(63, 0x064e_4600, BOTH),
    a(64, 0x066c_1d00, BOTH),
    a(65, 0x068a_1d00, BOTH),
    a(66, 0x06a8_4500, BOTH),
    a(67, 0x06c6_9600, BASS),
    a(68, 0x06e5_1100, BOTH),
    a(71, 0x0741_7d00, BOTH),
    a(73, 0x077f_f200, BOTH),
    a(74, 0x079f_6e00, READ),
    a(75, 0x07bf_1700, EXCITER),
    a(78, 0x081f_2300, BOTH),
    a(80, 0x0860_1400, BOTH),
    a(82, 0x08a1_c400, BOTH),
    a(84, 0x08e4_3700, BOTH),
    a(87, 0x0949_5d00, BOTH),
    a(89, 0x098d_cd00, BOTH),
    a(91, 0x09d3_1200, BOTH),
    a(94, 0x0a3c_9400, BOTH),
    a(96, 0x0a84_0300, BASS),
    a(98, 0x0acc_5900, BOTH),
    a(100, 0x0b15_9d00, BOTH),
    a(103, 0x0b85_4e00, BOTH),
    a(105, 0x0bd0_ff00, BOTH),
    a(107, 0x0c1d_b500, BOTH),
    a(109, 0x0c6b_7500, READ),
    a(110, 0x0c92_bc00, BOTH),
    a(112, 0x0ce2_1b00, BOTH),
    a(114, 0x0d32_9800, BOTH),
    a(117, 0x0dad_7f00, BOTH),
    a(119, 0x0e00_ec00, BOTH),
    a(121, 0x0e55_9600, BOTH),
    a(123, 0x0eab_8600, BOTH),
    a(124, 0x0ed6_fb00, BOTH),
    a(126, 0x0f2e_e600, BOTH),
    a(127, 0x0f5b_5f00, BASS),
    a(128, 0x0f88_3100, BOTH),
    a(129, 0x0fb5_5e00, EXCITER),
    a(130, 0x0fe2_e700, BOTH),
    a(133, 0x106d_ba00, BOTH),
    a(135, 0x10cc_2f00, BOTH),
    a(137, 0x112c_3b00, BOTH),
    a(139, 0x118d_ec00, BOTH),
    a(142, 0x1223_a800, BOTH),
    a(144, 0x1289_b500, BASS),
    a(146, 0x12f1_9d00, BOTH),
    a(148, 0x135b_7100, READ),
    a(149, 0x1391_1a00, BOTH),
    a(151, 0x13fd_f400, BOTH),
    a(153, 0x146c_ec00, BOTH),
    a(156, 0x1517_8500, BOTH),
    a(158, 0x158c_2600, BOTH),
    a(160, 0x1603_3500, BOTH),
    a(162, 0x167c_cc00, BOTH),
    a(165, 0x1738_2e00, BOTH),
    a(167, 0x17b8_9a00, BOTH),
    a(169, 0x183b_fa00, BASS),
    a(172, 0x1906_e200, BOTH),
    a(174, 0x1992_4500, BOTH),
    a(176, 0x1a21_2500, BOTH),
    a(177, 0x1a69_f100, BASS),
    a(178, 0x1ab3_ae00, EXCITER),
    a(179, 0x1afe_6100, BOTH),
    a(181, 0x1b96_c700, BOTH),
    a(183, 0x1c33_5a00, BOTH),
    a(184, 0x1c83_4600, BASS),
    a(185, 0x1cd4_5500, BOTH),
    a(187, 0x1d79_fc00, BASS),
    a(188, 0x1dce_a500, BOTH),
    a(190, 0x1e7b_d400, BOTH),
    a(191, 0x1ed4_6d00, BOTH),
    a(192, 0x1f2e_6c00, BOTH),
    a(194, 0x1fe6_c700, EXCITER),
    a(195, 0x2045_3c00, BOTH),
    a(197, 0x2106_f700, BOTH),
    a(199, 0x21cf_7e00, BOTH),
    a(201, 0x229f_5100, BOTH),
    a(204, 0x23e5_f200, BOTH),
    a(206, 0x24ca_8e00, BOTH),
    a(208, 0x25b8_b100, BOTH),
    a(211, 0x2731_9b00, BOTH),
    a(213, 0x283b_7100, BOTH),
    a(215, 0x2952_3f00, BOTH),
    a(218, 0x2b0f_c000, BASS),
    a(220, 0x2c4d_4b00, BOTH),
    a(222, 0x2d9d_8700, BOTH),
    a(224, 0x2f02_ca00, BOTH),
    a(227, 0x3148_6700, BOTH),
    a(229, 0x32ef_df00, BOTH),
    a(255, 0x7fff_ffff, BOTH),
];

/// The exciter's tune (block 2, parameter 2): two 32-bit words and a position `p`. The position
/// follows a formula (Central shows 600 + 4400·p/255 Hz); the two words do not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TuneRow {
    /// The position, 0 to 255.
    pub p: u8,
    /// The first word (bytes 0–3 of the value, little endian).
    pub low: u32,
    /// The second word (bytes 4–7).
    pub high: u32,
    /// True when Central sent these bytes; false when they were only read back.
    pub sent: bool,
}

impl TuneRow {
    /// The nine value bytes.
    pub fn bytes(&self) -> [u8; 9] {
        let mut b = [0u8; 9];
        b[..4].copy_from_slice(&self.low.to_le_bytes());
        b[4..8].copy_from_slice(&self.high.to_le_bytes());
        b[8] = self.p;
        b
    }
}

const SENT: bool = true;
const ONLY_READ: bool = false;

const fn t(p: u8, low: u32, high: u32, sent: bool) -> TuneRow {
    TuneRow { p, low, high, sent }
}

/// Every exciter tune position seen in W2–W22.
pub const EXCITER_TUNE: &[TuneRow] = &[
    t(0, 0x0b00_0000, 0x2400_0000, SENT),
    t(8, 0x0bdb_6db6, 0x2400_0000, SENT),
    t(9, 0x0bf6_db6d, 0x2400_0000, SENT),
    t(61, 0x138d_3dcb, 0x24b0_8d3d, SENT),
    t(63, 0x142c_234f, 0x24f7_2c23, SENT),
    t(89, 0x1bb0_8d3d, 0x2800_0000, ONLY_READ),
    t(114, 0x1f52_4924, 0x2824_9249, SENT),
    t(123, 0x2236_db6d, 0x296d_b6db, SENT),
    t(126, 0x232d_b6db, 0x29db_6db6, SENT),
    t(127, 0x237f_ffff, 0x2a00_0000, SENT),
    t(128, 0x23d2_4924, 0x2a24_9249, SENT),
    t(168, 0x3489_2492, 0x34ad_b6db, SENT),
    t(176, 0x37a7_b961, 0x3996_11a7, ONLY_READ),
    t(188, 0x3c34_f72c, 0x4172_c234, SENT),
    t(190, 0x3cf7_2c23, 0x42c2_34f7, SENT),
    t(191, 0x3d58_469e, 0x4369_ee58, SENT),
    t(192, 0x3db9_611a, 0x4411_a7b9, SENT),
    t(195, 0x3edc_b08d, 0x4608_d3dc, SENT),
    t(198, 0x4000_0000, 0x4800_0000, SENT),
    t(199, 0x406d_b6db, 0x48c9_2492, SENT),
    t(255, 0x5400_0000, 0x7fff_ffff, SENT),
];

/// The questions RØDE Central asked when it opened (W2), in its order, without b2 p3 (the unknown
/// that always reads 0x1f), which chapter 6 blocks with every parameter outside b2 p0–2. The first
/// read from Linux asks only these, one at a time (our PodMic USB protocol notes, chapter 7).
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
    Addr::Sub(0),
    Addr::Sub(1),
    Addr::Sub(2),
    Addr::Key(0x0b),
    Addr::Key(0x0d),
    Addr::Key(0x08),
    Addr::Key(0x03),
    Addr::Key(0x04),
    Addr::Key(0x01),
];

/// Keys that are only ever read: `03` (the mute from the wheel, probably), `04` (a constant,
/// 0x5b) and `08` (polled by Central, always 00). Never written.
pub const READ_ONLY_KEYS: &[u8] = &[0x03, 0x04, 0x08];

/// Keys that may be written: high-pass (`01`), Basic or Advanced (`0b`), processing on or off
/// (`0d`), each `00` or `01`. The sub-key `0c` (Basic tone) takes 0 to 100.
pub const WRITABLE_KEYS: &[u8] = &[0x01, 0x0b, 0x0d];

/// The value field of a 32-bit setting: four bytes, little endian.
const U32: ValueField = ValueField {
    width: 4,
    order: ByteOrder::Little,
    number: Number::Unsigned,
};

/// The value field of the amounts: coefficient and position, five bytes, little endian.
const AMOUNT_FIELD: ValueField = ValueField {
    width: 5,
    order: ByteOrder::Little,
    number: Number::Unsigned,
};

/// 0 to 100: the Basic tone controls.
static PERCENTS: [u8; 101] = {
    let mut p = [0u8; 101];
    let mut i = 0;
    while i < 101 {
        p[i] = i as u8;
        i += 1;
    }
    p
};

/// A stepless 32-bit or 8-bit range whose formula hits every point we have.
fn stepless(
    field: ValueField,
    min: u64,
    max: u64,
    seen: &'static [u64],
    formula: &'static str,
    captures: &'static str,
) -> AllowedValue {
    AllowedValue::Stepless(Stepless {
        field,
        min: min as f64,
        max: max as f64,
        step: 1.0,
        seen,
        formula: FormulaFit::FitsEveryOwnPoint { formula, captures },
    })
}

/// The raw values written by the formula settings in the test vectors below (W10, W12, W13, W15):
/// each holds the smallest and the largest raw value Central sent.
pub const GATE_THRESHOLD_POINTS: &[u64] = &[
    0x0020_c49b,
    0x00a6_b49d,
    0x0403_e5d8,
    0x16bc_5c60,
    0x7fff_ffff,
];
/// See [`GATE_THRESHOLD_POINTS`].
pub const GATE_RANGE_POINTS: &[u64] = &[
    0x0000_53e2,
    0x0005_6366,
    0x0061_d333,
    0x072e_7118,
    0x7fff_ffff,
];
/// See [`GATE_THRESHOLD_POINTS`]: 1000, 751.38, 502.76, 244.07 and 208.44 ms.
pub const GATE_ATTACK_POINTS: &[u64] = &[
    0x0003_69c4,
    0x0004_8add,
    0x0006_c9da,
    0x000d_fb69,
    0x0010_5f1c,
];
/// See [`GATE_THRESHOLD_POINTS`]: 2000, 1520, 1020, 530 and 50 ms.
pub const GATE_HOLD_POINTS: &[u64] = &[
    0x0000_5761,
    0x0000_72f9,
    0x0000_ab56,
    0x0001_49bd,
    0x000d_a740,
];
/// See [`GATE_THRESHOLD_POINTS`]: 2000, 1510, 1020, 530 and 50 ms.
pub const GATE_RELEASE_POINTS: &[u64] = &[
    0x0000_5761,
    0x0000_73bc,
    0x0000_ab56,
    0x0001_49bd,
    0x000d_a740,
];
/// See [`GATE_THRESHOLD_POINTS`]: 100, 75, 50, 25 and 0 %.
pub const GATE_HYSTERESIS_POINTS: &[u64] = &[
    0x32f5_2d00,
    0x3e54_f3c0,
    0x4c3e_a880,
    0x5d43_5c00,
    0x7214_8280,
];
/// See [`GATE_THRESHOLD_POINTS`].
pub const COMP_RATIO_POINTS: &[u64] = &[0x00, 0x2a, 0x3c, 0x7f, 0xc3, 0xff];
/// See [`GATE_THRESHOLD_POINTS`].
pub const BASS_TUNE_POINTS: &[u64] = &[0x00, 0x1e, 0x3f, 0x7e, 0xbf, 0xff];

fn leak<T>(v: Vec<T>) -> &'static [T] {
    // Built once per process (a LazyLock), so this is a fixed, small amount of memory.
    Box::leak(v.into_boxed_slice())
}

fn sent_raws(table: &[Seen]) -> &'static [u64] {
    let mut raws: Vec<u64> = table
        .iter()
        .filter(|s| s.sent)
        .map(|s| u64::from(s.raw))
        .collect();
    raws.sort_unstable();
    raws.dedup();
    leak(raws)
}

fn report(prefix: &'static [u8], value: AllowedValue) -> AllowedReport {
    let len = match prefix[0] {
        0x04 => BLOCK_REPORT_LEN,
        _ => KEY_REPORT_LEN,
    };
    AllowedReport { prefix, value, len }
}

/// Every report the PodMic USB driver may send: exactly chapter 6 of
/// our PodMic USB protocol notes. Reads of the parameters b0 p0–5, b1 p0–6, b2 p0–2 and b3 p0–2
/// and of the keys 01, 03, 04, 08, 0b, 0d and 0c (0–2); writes only of what Central wrote, and of
/// a value only when Central sent it or a formula that hits every point we have gives it. Nothing
/// else: no report 2 or 6, no other OP, block, parameter or key, nothing to b2 p3 (Central read it
/// once, but chapter 6 lists b2 p0–2 only), no write to the keys 03, 04 and 08. There is no save,
/// reset or firmware command in it, and none can be built.
pub static ALLOWED: LazyLock<Vec<AllowedReport>> = LazyLock::new(|| {
    let mut list = Vec::new();
    // Reads: every block parameter but b2 p3, then the keys.
    for (block, widths) in crate::rode_dsp::BLOCK_WIDTHS.iter().enumerate() {
        for param in 0..widths.len() {
            if (block, param) == (2, 3) {
                continue;
            }
            let head = leak(vec![0x04, block as u8, 0x03, param as u8]);
            list.push(report(head, AllowedValue::None));
        }
    }
    for key in [0x01u8, 0x03, 0x04, 0x08, 0x0b, 0x0d] {
        list.push(report(leak(vec![0x08, key, 0x01]), AllowedValue::None));
    }
    for ii in 0..crate::rode_dsp::SUB_INDICES {
        list.push(report(leak(vec![0x08, 0x0c, 0x01, ii]), AllowedValue::None));
    }

    // Writes: the four switches.
    for block in 0..4u8 {
        list.push(report(
            leak(vec![0x04, block, 0x02, 0x00]),
            AllowedValue::Byte(&[0, 1]),
        ));
    }
    // Compressor.
    let seen = |table: &[Seen]| AllowedValue::Seen {
        field: U32,
        seen: sent_raws(table),
    };
    list.push(report(&[0x04, 0x00, 0x02, 0x01], seen(COMP_THRESHOLD)));
    list.push(report(
        &[0x04, 0x00, 0x02, 0x02],
        stepless(
            ValueField::U8,
            0,
            255,
            COMP_RATIO_POINTS,
            "ratio = 1.5 + 3 n / 255",
            "W2, W7, W10, W16, W17, W18",
        ),
    ));
    list.push(report(&[0x04, 0x00, 0x02, 0x03], seen(COMP_ATTACK)));
    list.push(report(&[0x04, 0x00, 0x02, 0x04], seen(COMP_RELEASE)));
    list.push(report(&[0x04, 0x00, 0x02, 0x05], seen(COMP_MAKEUP)));
    // Noise gate.
    let q31 = "raw = 10^(dB / 20) * 2^31 in single precision, at most 0x7fffffff";
    list.push(report(
        &[0x04, 0x01, 0x02, 0x01],
        stepless(
            U32,
            0x0020_c49b,
            0x7fff_ffff,
            GATE_THRESHOLD_POINTS,
            q31,
            "W2, W12, W17, W18",
        ),
    ));
    list.push(report(
        &[0x04, 0x01, 0x02, 0x02],
        stepless(
            U32,
            0x0003_69c4,
            0x0010_5f1c,
            GATE_ATTACK_POINTS,
            "raw = floor(2^31 (1 - e^(-5 / (T 48000)))), T in s, 208.44 to 1000 ms",
            "W13, W17, W18",
        ),
    ));
    list.push(report(
        &[0x04, 0x01, 0x02, 0x02],
        AllowedValue::Seen {
            field: U32,
            seen: &[0x4ee5_ee80],
        },
    ));
    let time = "raw = floor(2^31 / (T 48000)), T in s";
    list.push(report(
        &[0x04, 0x01, 0x02, 0x03],
        stepless(
            U32,
            0x0000_5761,
            0x000d_a740,
            GATE_HOLD_POINTS,
            time,
            "W2, W13, W17, W18",
        ),
    ));
    list.push(report(
        &[0x04, 0x01, 0x02, 0x04],
        stepless(
            U32,
            0x0000_5761,
            0x000d_a740,
            GATE_RELEASE_POINTS,
            time,
            "W2, W13, W17, W18",
        ),
    ));
    list.push(report(
        &[0x04, 0x01, 0x02, 0x05],
        stepless(
            U32,
            0x0000_53e2,
            0x7fff_ffff,
            GATE_RANGE_POINTS,
            q31,
            "W2, W12, W17, W18",
        ),
    ));
    list.push(report(
        &[0x04, 0x01, 0x02, 0x06],
        stepless(
            U32,
            0x32f5_2d00,
            0x7214_8280,
            GATE_HYSTERESIS_POINTS,
            "raw = 10^((-1 - 7 % / 100) / 20) * 2^31 in single precision",
            "W2, W13, W17, W18",
        ),
    ));
    // Exciter and bass amounts: only the pairs Central sent to that block.
    for block in [2u8, 3] {
        let mut raws: Vec<u64> = AMOUNT
            .iter()
            .filter(|r| r.sent_to(block))
            .map(AmountRow::raw)
            .collect();
        raws.sort_unstable();
        let prefix = leak(vec![0x04, block, 0x02, 0x01]);
        list.push(report(
            prefix,
            AllowedValue::Seen {
                field: AMOUNT_FIELD,
                seen: leak(raws),
            },
        ));
    }
    // Exciter tune: nine bytes, wider than a value field, so each report Central sent is listed
    // whole.
    for row in EXCITER_TUNE.iter().filter(|r| r.sent) {
        let mut whole = vec![0x04, 0x02, 0x02, 0x02];
        whole.extend_from_slice(&row.bytes());
        list.push(report(leak(whole), AllowedValue::None));
    }
    list.push(report(
        &[0x04, 0x03, 0x02, 0x02],
        stepless(
            ValueField::U8,
            0,
            255,
            BASS_TUNE_POINTS,
            "tune = 60 + 252 n / 255 Hz",
            "W2, W7, W15, W17, W18",
        ),
    ));
    // Keys.
    for key in WRITABLE_KEYS {
        list.push(report(
            leak(vec![0x08, *key, 0x00]),
            AllowedValue::Byte(&[0, 1]),
        ));
    }
    for ii in 0..crate::rode_dsp::SUB_INDICES {
        list.push(report(
            leak(vec![0x08, 0x0c, 0x00, ii]),
            AllowedValue::Byte(&PERCENTS),
        ));
    }
    list
});

/// Every byte vector the codec is tested against, from the same captures. A `sent` vector is a
/// report Central sent (up to its last non-zero byte) and the value it showed; a `read` vector is
/// a question Central asked, the device's answer, and the value Central showed for it. Answers
/// were zero after the value in all 16 627 pairs of the day, so the tests fill them with zeros.
#[cfg(test)]
pub(crate) mod vectors {
    use nv_core::Value;

    /// A report Central sent, and the value Central showed for it.
    pub(crate) struct Sent {
        pub param: &'static str,
        pub session: &'static str,
        /// Central's bytes, up to the last one that is not zero.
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

    const fn n(x: f32) -> Value {
        Value::Number(x)
    }

    /// Writes, by setting. Two of them (W7: comp.ratio and bass.tune) carry bytes of the report
    /// before them after the value; the tests explain them.
    pub(crate) const SENT: &[Sent] = &[
        sent("hpf.enabled", "W4", "08 01 00", b(false)),
        sent("hpf.enabled", "W4", "08 01 00 01", b(true)),
        sent("processing.enabled", "W7", "08 0d 00", b(false)),
        sent("processing.enabled", "W7", "08 0d 00 01", b(true)),
        sent("processing.layer", "W7", "08 0b 00", ch(0)),
        sent("processing.layer", "W9", "08 0b 00 01", ch(1)),
        sent("tone.depth", "W8", "08 0c 00", n(0.0)),
        sent("tone.depth", "W8", "08 0c 00 00 4b", n(75.0)),
        sent("tone.depth", "W8", "08 0c 00 00 64", n(100.0)),
        sent("tone.sparkle", "W8", "08 0c 00 01", n(0.0)),
        sent("tone.sparkle", "W8", "08 0c 00 01 50", n(80.0)),
        sent("tone.sparkle", "W8", "08 0c 00 01 64", n(100.0)),
        sent("tone.punch", "W8", "08 0c 00 02", n(0.0)),
        sent("tone.punch", "W8", "08 0c 00 02 46", n(70.0)),
        sent("tone.punch", "W8", "08 0c 00 02 64", n(100.0)),
        sent("comp.enabled", "W10", "04 00 02", b(false)),
        sent("comp.enabled", "W10", "04 00 02 00 01", b(true)),
        sent("gate.enabled", "W12", "04 01 02", b(false)),
        sent("gate.enabled", "W12", "04 01 02 00 01", b(true)),
        sent("exciter.enabled", "W14", "04 02 02", b(false)),
        sent("exciter.enabled", "W14", "04 02 02 00 01", b(true)),
        sent("bass.enabled", "W15", "04 03 02", b(false)),
        sent("bass.enabled", "W15", "04 03 02 00 01", b(true)),
        sent("comp.threshold", "W10", "04 00 02 01 00 00 fd 7f", n(-60.0)),
        sent(
            "comp.threshold",
            "W10",
            "04 00 02 01 00 00 7d 26",
            n(-45.04),
        ),
        sent("comp.threshold", "W16", "04 00 02 01 00 00 e8 25", n(-44.9)),
        sent("comp.threshold", "W9", "04 00 02 01 00 00 02 0f", n(-30.12)),
        sent(
            "comp.threshold",
            "W10",
            "04 00 02 01 00 00 c7 0e",
            n(-30.02),
        ),
        sent(
            "comp.threshold",
            "W16",
            "04 00 02 01 00 00 c7 0e",
            n(-29.98),
        ),
        sent("comp.threshold", "W9", "04 00 02 01 00 00 c3 0a", n(-25.2)),
        sent("comp.threshold", "W7", "04 00 02 01 00 00 97 0a", n(-24.94)),
        sent("comp.threshold", "W8", "04 00 02 01 00 00 19 09", n(-22.82)),
        sent(
            "comp.threshold",
            "W16",
            "04 00 02 01 00 00 ee 04",
            n(-15.34),
        ),
        sent(
            "comp.threshold",
            "W10",
            "04 00 02 01 00 00 b8 04",
            n(-15.01),
        ),
        sent(
            "comp.threshold",
            "W22",
            "04 00 02 01 00 00 82 04",
            n(-14.35),
        ),
        sent("comp.threshold", "W10", "04 00 02 01", n(0.0)),
        sent("comp.ratio", "W10", "04 00 02 02", n(1.5)),
        sent("comp.ratio", "W7", "04 00 02 02 2a 00 97 0a", n(2.0)),
        sent("comp.ratio", "W10", "04 00 02 02 3c", n(2.21)),
        sent("comp.ratio", "W10", "04 00 02 02 7f", n(3.0)),
        sent("comp.ratio", "W10", "04 00 02 02 c3", n(3.8)),
        sent("comp.ratio", "W10", "04 00 02 02 ff", n(4.5)),
        sent("comp.attack", "W11", "04 00 02 03 00 40 72 0d", n(0.1)),
        sent("comp.attack", "W7", "04 00 02 03 a3 30 5c", n(0.69)),
        sent("comp.attack", "W11", "04 00 02 03 85 eb 0a", n(2.52)),
        sent("comp.attack", "W11", "04 00 02 03 99 d9 03", n(5.0)),
        sent("comp.attack", "W22", "04 00 02 03 33 73 02", n(7.1)),
        sent("comp.attack", "W11", "04 00 02 03 70 3d 02", n(7.5)),
        sent("comp.attack", "W11", "04 00 02 03 b8 1e 01", n(10.0)),
        sent("comp.release", "W11", "04 00 02 04 00 00 1e", n(5.0)),
        sent("comp.release", "W7", "04 00 02 04 f0 93 04", n(20.94)),
        sent("comp.release", "W11", "04 00 02 04 ee 5d 01", n(54.9)),
        sent("comp.release", "W11", "04 00 02 04 8c a5", n(101.95)),
        sent("comp.release", "W22", "04 00 02 04 ae 71", n(141.34)),
        sent("comp.release", "W11", "04 00 02 04 ae 6a", n(151.37)),
        sent("comp.release", "W11", "04 00 02 04 e3 4e", n(200.0)),
        sent("comp.makeup", "W11", "04 00 02 05", n(0.0)),
        sent("comp.makeup", "W7", "04 00 02 05 7e 16 4b 11", n(1.98)),
        sent("comp.makeup", "W11", "04 00 02 05 90 a1 63 13", n(2.22)),
        sent("comp.makeup", "W11", "04 00 02 05 f8 f8 84 2c", n(4.5)),
        sent("comp.makeup", "W22", "04 00 02 05 bc 8d cd 4a", n(6.74)),
        sent("comp.makeup", "W11", "04 00 02 05 2e 18 5c 4b", n(6.76)),
        sent("comp.makeup", "W11", "04 00 02 05 63 b0 e2 74", n(9.0)),
        sent("gate.threshold", "W12", "04 01 02 01 9b c4 20", n(-60.0)),
        sent("gate.threshold", "W12", "04 01 02 01 9d b4 a6", n(-45.87)),
        sent(
            "gate.threshold",
            "W12",
            "04 01 02 01 d8 e5 03 04",
            n(-30.07),
        ),
        sent(
            "gate.threshold",
            "W12",
            "04 01 02 01 60 5c bc 16",
            n(-15.01),
        ),
        sent("gate.threshold", "W12", "04 01 02 01 ff ff ff 7f", n(0.0)),
        sent("gate.range", "W12", "04 01 02 05 e2 53", n(-100.0)),
        sent("gate.range", "W12", "04 01 02 05 66 63 05", n(-75.68)),
        sent("gate.range", "W12", "04 01 02 05 33 d3 61", n(-50.5)),
        sent("gate.range", "W12", "04 01 02 05 18 71 2e 07", n(-25.02)),
        sent("gate.range", "W12", "04 01 02 05 ff ff ff 7f", n(0.0)),
        sent("gate.attack", "W13", "04 01 02 02 80 ee e5 4e", n(0.1)),
        sent("gate.attack", "W13", "04 01 02 02 69 fb 0d", n(244.07)),
        sent("gate.attack", "W13", "04 01 02 02 da c9 06", n(502.76)),
        sent("gate.attack", "W13", "04 01 02 02 dd 8a 04", n(751.38)),
        sent("gate.attack", "W13", "04 01 02 02 c4 69 03", n(1000.0)),
        sent("gate.hold", "W13", "04 01 02 03 40 a7 0d", n(50.0)),
        sent("gate.hold", "W13", "04 01 02 03 bd 49 01", n(530.0)),
        sent("gate.hold", "W13", "04 01 02 03 56 ab", n(1020.0)),
        sent("gate.hold", "W13", "04 01 02 03 f9 72", n(1520.0)),
        sent("gate.hold", "W13", "04 01 02 03 61 57", n(2000.0)),
        sent("gate.release", "W13", "04 01 02 04 40 a7 0d", n(50.0)),
        sent("gate.release", "W13", "04 01 02 04 bd 49 01", n(530.0)),
        sent("gate.release", "W13", "04 01 02 04 56 ab", n(1020.0)),
        sent("gate.release", "W13", "04 01 02 04 bc 73", n(1510.0)),
        sent("gate.release", "W13", "04 01 02 04 61 57", n(2000.0)),
        sent("gate.hysteresis", "W13", "04 01 02 06 80 82 14 72", n(0.0)),
        sent("gate.hysteresis", "W13", "04 01 02 06 00 5c 43 5d", n(25.0)),
        sent("gate.hysteresis", "W13", "04 01 02 06 80 a8 3e 4c", n(50.0)),
        sent("gate.hysteresis", "W13", "04 01 02 06 c0 f3 54 3e", n(75.0)),
        sent(
            "gate.hysteresis",
            "W13",
            "04 01 02 06 00 2d f5 32",
            n(100.0),
        ),
        sent("exciter.amount", "W14", "04 02 02 01", n(0.0)),
        sent(
            "exciter.amount",
            "W14",
            "04 02 02 01 00 1d 6c 06 40",
            n(25.1),
        ),
        sent(
            "exciter.amount",
            "W14",
            "04 02 02 01 00 5e b5 0f 81",
            n(50.89),
        ),
        sent(
            "exciter.amount",
            "W14",
            "04 02 02 01 00 6d d4 1e bf",
            n(75.21),
        ),
        sent(
            "exciter.amount",
            "W14",
            "04 02 02 01 ff ff ff 7f ff",
            n(100.0),
        ),
        sent(
            "exciter.tune",
            "W14",
            "04 02 02 02 00 00 00 0b 00 00 00 24",
            n(600.0),
        ),
        sent(
            "exciter.tune",
            "W14",
            "04 02 02 02 4f 23 2c 14 23 2c f7 24 3f",
            n(1694.04),
        ),
        sent(
            "exciter.tune",
            "W14",
            "04 02 02 02 24 49 d2 23 49 92 24 2a 80",
            n(2818.75),
        ),
        sent(
            "exciter.tune",
            "W14",
            "04 02 02 02 9e 46 58 3d 58 ee 69 43 bf",
            n(3912.78),
        ),
        sent(
            "exciter.tune",
            "W14",
            "04 02 02 02 00 00 00 54 ff ff ff 7f ff",
            n(5000.0),
        ),
        sent("bass.amount", "W15", "04 03 02 01", n(0.0)),
        sent("bass.amount", "W15", "04 03 02 01 00 1d 6c 06 40", n(25.41)),
        sent("bass.amount", "W15", "04 03 02 01 00 5f 5b 0f 7f", n(50.12)),
        sent("bass.amount", "W15", "04 03 02 01 00 6d d4 1e bf", n(75.29)),
        sent("bass.amount", "W15", "04 03 02 01 ff ff ff 7f ff", n(100.0)),
        sent("bass.tune", "W15", "04 03 02 02", n(60.0)),
        sent("bass.tune", "W15", "04 03 02 02 3f", n(122.66)),
        sent("bass.tune", "W15", "04 03 02 02 7e", n(185.32)),
        sent("bass.tune", "W15", "04 03 02 02 bf", n(248.76)),
        sent("bass.tune", "W15", "04 03 02 02 ff", n(312.0)),
        sent("bass.tune", "W7", "04 03 02 02 1e 2e 38 17 a5", n(89.65)),
    ];

    /// Reads: the factory state (W2), state A (W17), state B (W18), the wheel's mute (W21) and
    /// the value written just before unplugging (W22).
    pub(crate) const READ: &[Read] = &[
        read("comp.enabled", "W2", "04 00 03", "03 00 41 01", b(true)),
        read(
            "comp.threshold",
            "W2",
            "04 00 03 01",
            "03 00 41 00 00 97 0a",
            n(-24.94),
        ),
        read("comp.ratio", "W2", "04 00 03 02", "03 00 41 2a", n(2.0)),
        read(
            "comp.attack",
            "W2",
            "04 00 03 03",
            "03 00 41 a3 30 5c",
            n(0.69),
        ),
        read(
            "comp.release",
            "W2",
            "04 00 03 04",
            "03 00 41 f0 93 04",
            n(20.94),
        ),
        read(
            "comp.makeup",
            "W2",
            "04 00 03 05",
            "03 00 41 7e 16 4b 11",
            n(1.98),
        ),
        read("gate.enabled", "W2", "04 01 03", "03 01 41", b(false)),
        read(
            "gate.threshold",
            "W2",
            "04 01 03 01",
            "03 01 41 52 86 9c 01",
            n(-38.0),
        ),
        read(
            "gate.attack",
            "W2",
            "04 01 03 02",
            "03 01 41 ce d4 70",
            n(30.2),
        ),
        read(
            "gate.hold",
            "W2",
            "04 01 03 03",
            "03 01 41 6a 3d 02",
            n(300.0),
        ),
        read(
            "gate.release",
            "W2",
            "04 01 03 04",
            "03 01 41 d0 69 03",
            n(200.0),
        ),
        read(
            "gate.range",
            "W2",
            "04 01 03 05",
            "03 01 41 80 86 6a 2d",
            n(-9.0),
        ),
        read(
            "gate.hysteresis",
            "W2",
            "04 01 03 06",
            "03 01 41 00 12 19 61",
            n(20.0),
        ),
        read("exciter.enabled", "W2", "04 02 03", "03 02 41 01", b(true)),
        read(
            "exciter.amount",
            "W2",
            "04 02 03 01",
            "03 02 41 00 ae b3 1a b2",
            n(69.8),
        ),
        read(
            "exciter.tune",
            "W2",
            "04 02 03 02",
            "03 02 41 92 24 89 34 db b6 ad 34 a8",
            n(3498.82),
        ),
        read("bass.enabled", "W2", "04 03 03", "03 03 41 01", b(true)),
        read(
            "bass.amount",
            "W2",
            "04 03 03 01",
            "03 03 41 00 2e 38 17 a5",
            n(64.71),
        ),
        read("bass.tune", "W2", "04 03 03 02", "03 03 41 1e", n(89.65)),
        read("tone.depth", "W2", "08 0c 01", "07 0c 41 00 4b", n(75.0)),
        read(
            "tone.sparkle",
            "W2",
            "08 0c 01 01",
            "07 0c 41 01 50",
            n(80.0),
        ),
        read("tone.punch", "W2", "08 0c 01 02", "07 0c 41 02 46", n(70.0)),
        read("processing.layer", "W2", "08 0b 01", "07 0b 41", ch(0)),
        read(
            "processing.enabled",
            "W2",
            "08 0d 01",
            "07 0d 41 01",
            b(true),
        ),
        read("input.mute", "W2", "08 03 01", "07 03 41 01", b(false)),
        read("hpf.enabled", "W2", "08 01 01", "07 01 41", b(false)),
        read("comp.enabled", "W17", "04 00 03", "03 00 41 01", b(true)),
        read(
            "comp.threshold",
            "W17",
            "04 00 03 01",
            "03 00 41 00 00 19 09",
            n(-22.82),
        ),
        read("comp.ratio", "W17", "04 00 03 02", "03 00 41 66", n(2.7)),
        read(
            "comp.attack",
            "W17",
            "04 00 03 03",
            "03 00 41 8f 82 06",
            n(3.38),
        ),
        read(
            "comp.release",
            "W17",
            "04 00 03 04",
            "03 00 41 a1 f5",
            n(72.65),
        ),
        read(
            "comp.makeup",
            "W17",
            "04 00 03 05",
            "03 00 41 43 35 25 29",
            n(4.2),
        ),
        read("gate.enabled", "W17", "04 01 03", "03 01 41 01", b(true)),
        read(
            "gate.threshold",
            "W17",
            "04 01 03 01",
            "03 01 41 ea b4 1f 01",
            n(-41.13),
        ),
        read(
            "gate.attack",
            "W17",
            "04 01 03 02",
            "03 01 41 7f 45 12",
            n(186.76),
        ),
        read(
            "gate.hold",
            "W17",
            "04 01 03 03",
            "03 01 41 66 15 01",
            n(630.0),
        ),
        read(
            "gate.release",
            "W17",
            "04 01 03 04",
            "03 01 41 f7 97",
            n(1150.0),
        ),
        read(
            "gate.range",
            "W17",
            "04 01 03 05",
            "03 01 41 0e ff 13",
            n(-64.29),
        ),
        read(
            "gate.hysteresis",
            "W17",
            "04 01 03 06",
            "03 01 41 00 f5 bc 56",
            n(34.0),
        ),
        read("exciter.enabled", "W17", "04 02 03", "03 02 41 01", b(true)),
        read(
            "exciter.amount",
            "W17",
            "04 02 03 01",
            "03 02 41 00 75 6b 0c 6d",
            n(42.75),
        ),
        read(
            "exciter.tune",
            "W17",
            "04 02 03 02",
            "03 02 41 3d 8d b0 1b 00 00 00 28 59",
            n(2135.69),
        ),
        read("bass.enabled", "W17", "04 03 03", "03 03 41 01", b(true)),
        read(
            "bass.amount",
            "W17",
            "04 03 03 01",
            "03 03 41 00 71 5b 13 94",
            n(58.04),
        ),
        read("bass.tune", "W17", "04 03 03 02", "03 03 41 52", n(141.04)),
        read("processing.layer", "W17", "08 0b 01", "07 0b 41 01", ch(1)),
        read(
            "processing.enabled",
            "W17",
            "08 0d 01",
            "07 0d 41 01",
            b(true),
        ),
        read("hpf.enabled", "W17", "08 01 01", "07 01 41 01", b(true)),
        read("comp.enabled", "W18", "04 00 03", "03 00 41 01", b(true)),
        read(
            "comp.threshold",
            "W18",
            "04 00 03 01",
            "03 00 41 00 00 29 16",
            n(-36.23),
        ),
        read("comp.ratio", "W18", "04 00 03 02", "03 00 41 a1", n(3.4)),
        read(
            "comp.attack",
            "W18",
            "04 00 03 03",
            "03 00 41 33 73 02",
            n(7.1),
        ),
        read(
            "comp.release",
            "W18",
            "04 00 03 04",
            "03 00 41 ae 71",
            n(141.34),
        ),
        read(
            "comp.makeup",
            "W18",
            "04 00 03 05",
            "03 00 41 2e 18 5c 4b",
            n(6.74),
        ),
        read("gate.enabled", "W18", "04 01 03", "03 01 41", b(false)),
        read(
            "gate.threshold",
            "W18",
            "04 01 03 01",
            "03 01 41 60 a1 87 05",
            n(-27.29),
        ),
        read(
            "gate.attack",
            "W18",
            "04 01 03 02",
            "03 01 41 9f 96 05",
            n(610.74),
        ),
        read(
            "gate.hold",
            "W18",
            "04 01 03 03",
            "03 01 41 80 80",
            n(1360.0),
        ),
        read(
            "gate.release",
            "W18",
            "04 01 03 04",
            "03 01 41 a8 64 01",
            n(490.0),
        ),
        read(
            "gate.range",
            "W18",
            "04 01 03 05",
            "03 01 41 58 ac 2d 03",
            n(-32.1),
        ),
        read(
            "gate.hysteresis",
            "W18",
            "04 01 03 06",
            "03 01 41 80 9f 7b 42",
            n(67.0),
        ),
        read("exciter.enabled", "W18", "04 02 03", "03 02 41 01", b(true)),
        read(
            "exciter.amount",
            "W18",
            "04 02 03 01",
            "03 02 41 00 c7 96 1b b5",
            n(70.98),
        ),
        read(
            "exciter.tune",
            "W18",
            "04 02 03 02",
            "03 02 41 61 b9 a7 37 a7 11 96 39 b0",
            n(3636.86),
        ),
        read("bass.enabled", "W18", "04 03 03", "03 03 41", b(false)),
        read(
            "bass.amount",
            "W18",
            "04 03 03 01",
            "03 03 41 00 6e 9f 07 4a",
            n(29.02),
        ),
        read("bass.tune", "W18", "04 03 03 02", "03 03 41 aa", n(228.0)),
        read("processing.layer", "W18", "08 0b 01", "07 0b 41 01", ch(1)),
        read(
            "processing.enabled",
            "W18",
            "08 0d 01",
            "07 0d 41 01",
            b(true),
        ),
        read("hpf.enabled", "W18", "08 01 01", "07 01 41", b(false)),
        read("input.mute", "W18", "08 03 01", "07 03 41 01", b(false)),
        read("input.mute", "W21", "08 03 01", "07 03 41", b(true)),
        read(
            "comp.threshold",
            "W22",
            "04 00 03 01",
            "03 00 41 00 00 82 04",
            n(-14.35),
        ),
        read(
            "comp.makeup",
            "W22",
            "04 00 03 05",
            "03 00 41 bc 8d cd 4a",
            n(6.74),
        ),
    ];
}
