//! The RØDE PodMic USB driver: the hidraw transport plus [`PodMicCodec`], as the RustGuard feature
//! `driver.podmic-usb`.
//!
//! The codec speaks the RØDE DSP family's grammar ([`rode_dsp`](crate::rode_dsp)) with the
//! settings of our PodMic USB protocol notes (firmware 1.1.9). Every encoding comes from our own
//! captures of 19–20 Dec 2026; nothing is taken from other projects or from RØDE's software
//! (CONTRIBUTING.md). Where the protocol document has a formula that hits every point we
//! have ([U]), the codec uses it. Where it has none (the compressor's threshold, attack, release
//! and make-up, the coefficients of the exciter and bass amounts, the exciter tune's two words,
//! and the gate attack at its minimum), the codec writes only raw values we saw RØDE Central send,
//! with the value Central showed ([`observed`]), and a raw value it has never seen decodes as
//! [`Decoded::Unknown`], never as a guess.
//!
//! **Controllable on firmware 1.1.9 only** (D17.50). What the model marks `WriteVerified` (the
//! high-pass filter and the compressor ratio here, and gain through the sound card) was written and read back from
//! Linux on 20 Dec 2026; what it marks `ReadVerified` was read exactly as expected and is only
//! read. The safety layer ([`Device`](crate::Device)) refuses the rest, and every other firmware.
//! Mute (key 03) is only read, once a second while bound ([`Codec::watched`]), and never written:
//! the codec cannot even build that report.
//!
//! Gain and the headphone level are USB audio controls, not HID. Gain is read and set through the
//! sound card of the same USB device, as the system's own slider does ([`uac`](crate::uac),
//! [`GAIN`]); the headphone level is not verified and is left alone. Central has no monitor
//! settings for this microphone (W6).

pub mod observed;

use crate::codec::{Codec, CodecError, Decoded, Request};
use crate::forbidden::AllowedReport;
use crate::hid::HidDriver;
use crate::hidraw::{Hidraw, HidrawNode};
use crate::models::PODMIC_USB;
use crate::rode_dsp::{self, Addr, Reply, hundredths, number, number_of, round_to, unknown};
use crate::uac::{MIC_CAPTURE_VOLUME, UacDriver, UacVolume, system::AlsaOpener};
use crate::{Driver, DriverError, DriverInfo};
use norse_rustguard::Feature;
use nv_core::{Capability, ParamKind, ParamSpec, Value, Verification};
use observed::{
    AMOUNT, COMP_ATTACK, COMP_MAKEUP, COMP_RELEASE, COMP_THRESHOLD, EXCITER_TUNE,
    GATE_ATTACK_FORMULA_MS, GATE_ATTACK_MIN, Seen,
};

/// The RustGuard feature of this driver.
pub const FEATURE: &str = "driver.podmic-usb";

/// The driver's entry in [`DRIVERS`](crate::DRIVERS).
pub static INFO: DriverInfo = DriverInfo {
    model: &PODMIC_USB,
    feature: FEATURE,
    explain: "Talks to a connected PodMic USB over its HID control interface",
    connect,
    watched: WATCHED,
    write_path: |p| match crate::uac::volume_for(&AUDIO, p.id) {
        Some(_) => Ok(()),
        // Two keys, written by ModeDriver.
        None if p.id == MODE => Ok(()),
        None => PodMicCodec.write_path(p).map_err(|e| e.to_string()),
    },
    audio_controls: &AUDIO,
};

/// Gain: the USB audio interface's feature unit 2, the sound card's `Mic Capture Volume`. Raw 0 to
/// 41 is 22 to 63 dB in whole dB (set and read back from Linux with the system's mixer, and
/// checked that no HID value changed and the audio went on, 20 Dec 2026).
pub const GAIN: UacVolume = UacVolume {
    param: "input.gain",
    control: MIC_CAPTURE_VOLUME,
    raw_min: 0,
    raw_max: 41,
    db_at_min: 22.0,
    db_per_step: 1.0,
};

/// The parameters set through the sound card rather than HID.
const AUDIO: [UacVolume; 1] = [GAIN];

/// The microphone says nothing when its wheel mutes or unmutes it, so the service reads key 03
/// once a second while a PodMic USB is bound (D17.50, like D16). Only a read; mute is never
/// written.
const WATCHED: &[&str] = &["input.mute"];

/// Processing on or off (key `0d`). Not a parameter of the model: the model's `processing.mode`
/// (Off, Basic, Advanced) is this and [`PROCESSING_LAYER`] together, which takes two reports
/// ([`ModeDriver`]).
pub static PROCESSING_ON: ParamSpec = ParamSpec {
    id: "processing.enabled",
    capability: Capability::BasicTone,
    label: "Processing",
    kind: ParamKind::Toggle,
    default: Value::Bool(true),
    choices: &[],
    verification: Verification::Unverified,
};

/// Basic or Advanced (key `0b`). See [`PROCESSING_ON`].
pub static PROCESSING_LAYER: ParamSpec = ParamSpec {
    id: "processing.layer",
    capability: Capability::BasicTone,
    label: "Processing layer",
    kind: ParamKind::Choice,
    default: Value::Choice(0),
    choices: &["Basic", "Advanced"],
    verification: Verification::Unverified,
};

/// How a setting's value is written.
#[derive(Clone, Copy, Debug)]
enum Coding {
    /// `00` off, `01` on.
    Toggle,
    /// Key `03`: `01` normally, `00` while muted with the wheel (one capture, W21). Only read.
    MuteStatus,
    /// Key `0b`: `00` Basic, `01` Advanced.
    Layer,
    /// A whole percent, 0 to 100.
    Percent,
    /// Compressor ratio: n, ratio = 1.5 + 3 n / 255.
    Ratio,
    /// No formula: only the raw values in the table.
    Table(&'static [Seen]),
    /// Q31 level in dB, from `min` to 0 dB.
    GateLevel { min: f64 },
    /// Gate hysteresis in percent.
    Hysteresis,
    /// Gate hold or release in ms.
    GateTime,
    /// Gate attack in ms.
    GateAttack,
    /// Exciter amount or bass drive in percent, block 2 or 3.
    Amount { block: u8 },
    /// Exciter tune in Hz.
    ExciterTune,
    /// Bass tune in Hz.
    BassTune,
}

/// One setting: where it lives and how it is written.
struct Setting {
    id: &'static str,
    addr: Addr,
    coding: Coding,
}

const fn s(id: &'static str, addr: Addr, coding: Coding) -> Setting {
    Setting { id, addr, coding }
}

/// Every setting of our PodMic USB protocol notes, chapter 3, by parameter id.
const SETTINGS: &[Setting] = &[
    s("hpf.enabled", Addr::Key(0x01), Coding::Toggle),
    s("input.mute", Addr::Key(0x03), Coding::MuteStatus),
    s("processing.enabled", Addr::Key(0x0d), Coding::Toggle),
    s("processing.layer", Addr::Key(0x0b), Coding::Layer),
    s("tone.depth", Addr::Sub(0), Coding::Percent),
    s("tone.sparkle", Addr::Sub(1), Coding::Percent),
    s("tone.punch", Addr::Sub(2), Coding::Percent),
    s("comp.enabled", Addr::block(0, 0), Coding::Toggle),
    s(
        "comp.threshold",
        Addr::block(0, 1),
        Coding::Table(COMP_THRESHOLD),
    ),
    s("comp.ratio", Addr::block(0, 2), Coding::Ratio),
    s("comp.attack", Addr::block(0, 3), Coding::Table(COMP_ATTACK)),
    s(
        "comp.release",
        Addr::block(0, 4),
        Coding::Table(COMP_RELEASE),
    ),
    s("comp.makeup", Addr::block(0, 5), Coding::Table(COMP_MAKEUP)),
    s("gate.enabled", Addr::block(1, 0), Coding::Toggle),
    s(
        "gate.threshold",
        Addr::block(1, 1),
        Coding::GateLevel { min: -60.0 },
    ),
    s("gate.attack", Addr::block(1, 2), Coding::GateAttack),
    s("gate.hold", Addr::block(1, 3), Coding::GateTime),
    s("gate.release", Addr::block(1, 4), Coding::GateTime),
    s(
        "gate.range",
        Addr::block(1, 5),
        Coding::GateLevel { min: -100.0 },
    ),
    s("gate.hysteresis", Addr::block(1, 6), Coding::Hysteresis),
    s("exciter.enabled", Addr::block(2, 0), Coding::Toggle),
    s(
        "exciter.amount",
        Addr::block(2, 1),
        Coding::Amount { block: 2 },
    ),
    s("exciter.tune", Addr::block(2, 2), Coding::ExciterTune),
    s("bass.enabled", Addr::block(3, 0), Coding::Toggle),
    s(
        "bass.amount",
        Addr::block(3, 1),
        Coding::Amount { block: 3 },
    ),
    s("bass.tune", Addr::block(3, 2), Coding::BassTune),
];

const AUDIO_CONTROL: &str = "it is a USB audio control, not a HID report (gain is set through \
                             the system's sound card controls)";
const HEADPHONES: &str = "it is a USB audio control, not a HID report, and Norse Voice has not \
                          verified it";
const NOT_IN_CENTRAL: &str = "RØDE Central has no such setting for the PodMic USB (capture W6), \
                              and our captures show no report for it";

/// Parameters of the model that are not a HID report of their own, and why.
const NO_REPORT: &[(&str, &str)] = &[
    ("input.gain", AUDIO_CONTROL),
    ("headphone.level", HEADPHONES),
    ("monitor.direct", NOT_IN_CENTRAL),
    ("monitor.mix", NOT_IN_CENTRAL),
    (
        "processing.mode",
        "on the wire it is two settings, processing on or off (key 0x0d) and Basic or Advanced \
         (key 0x0b); ModeDriver reads and writes the pair through the codec's own two settings",
    ),
];

/// 2^31: the scale of the Q31 values.
const Q31: f64 = 2_147_483_648.0;
/// The sample rate the gate's times are counted in.
const RATE: f64 = 48_000.0;

/// Gate threshold and range: `10^(dB/20)·2^31`, worked out in single precision the way that hits
/// every one of our points (W12: 122 writes), truncated, at most `0x7fffffff`.
fn q31_from_db(db: f64) -> u32 {
    let d = db as f32;
    let e = d / 20.0;
    let g = 10f64.powf(f64::from(e)) as f32;
    // `as` saturates and truncates, like Central.
    (f64::from(g) * Q31).min(f64::from(0x7fff_ffff_u32)) as u32
}

fn db_from_q31(raw: u32) -> f64 {
    20.0 * (f64::from(raw) / Q31).log10()
}

/// Gate hysteresis: `10^((−1 − 7·%/100)/20)·2^31` in single precision (W13: every write).
fn q31_from_hysteresis(percent: f64) -> u32 {
    let p = percent as f32;
    let t = p / 100.0;
    let db = -1.0f32 + (-7.0f32 * t);
    let e = db / 20.0;
    let g = 10f64.powf(f64::from(e)) as f32;
    (f64::from(g) * Q31) as u32
}

fn hysteresis_from_q31(raw: u32) -> f64 {
    (-20.0 * (f64::from(raw) / Q31).log10() - 1.0) / 0.07
}

/// Gate hold and release: `floor(2^31 / (T·48000))`, T in seconds (W13: every write).
fn raw_from_time(ms: f64) -> u32 {
    (Q31 / (ms / 1000.0 * RATE)).floor() as u32
}

fn time_from_raw(raw: u32) -> f64 {
    Q31 / f64::from(raw) / RATE * 1000.0
}

/// Gate attack: `floor(2^31·(1 − e^(−5/(T·48000))))`, T in seconds (W13, 208.44 to 1000 ms).
fn raw_from_attack(ms: f64) -> u32 {
    (Q31 * (1.0 - (-5.0 / (ms / 1000.0 * RATE)).exp())).floor() as u32
}

fn attack_from_raw(raw: u32) -> f64 {
    -5.0 / (RATE * (1.0 - f64::from(raw) / Q31).ln()) * 1000.0
}

/// A value on a grid of 256 positions, `shown(n)` for n = 0 to 255, as Central writes it: the
/// position Central shows as `v` when it reads it back, else the position below `v` (Central
/// truncates a slider's value: 75.21 % is position 191). `index(v)` is the exact position of `v`,
/// `slope` how many positions one unit is.
fn grid(v: f64, index: impl Fn(f64) -> f64, shown: impl Fn(u8) -> f64, slope: f64) -> Option<u8> {
    let x = index(v);
    // Half a hundredth either way, so a value read back is written back to the same position.
    let near = (x + 0.005 * slope + 1e-9).floor();
    if (0.0..=255.0).contains(&near) && hundredths(shown(near as u8)) == hundredths(v) {
        return Some(near as u8);
    }
    let below = (x + 1e-9).floor();
    (0.0..=255.0).contains(&below).then_some(below as u8)
}

fn ratio(n: u8) -> f64 {
    1.5 + 3.0 * f64::from(n) / 255.0
}

fn amount(p: u8) -> f64 {
    f64::from(p) / 2.55
}

fn exciter_tune(p: u8) -> f64 {
    600.0 + 4400.0 * f64::from(p) / 255.0
}

fn bass_tune(n: u8) -> f64 {
    60.0 + 252.0 * f64::from(n) / 255.0
}

fn u32_of(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn out_of(param: &str, v: f64, what: &str) -> CodecError {
    CodecError::Value(format!("{param} {v} is outside {what}"))
}

impl Coding {
    /// The value bytes for `value`.
    fn encode(self, param: &'static str, value: Value) -> Result<Vec<u8>, CodecError> {
        match self {
            Coding::Toggle => Ok(vec![rode_dsp::toggle_byte(param, value)?]),
            Coding::MuteStatus => Err(CodecError::ReadOnly {
                param,
                why: "the PodMic USB is muted with its wheel; RØDE Central only reads key 0x03 \
                      and never writes it",
            }),
            Coding::Layer => match value {
                Value::Choice(i @ (0 | 1)) => Ok(vec![i]),
                other => Err(CodecError::Value(format!(
                    "{param} is Basic or Advanced, not {other}"
                ))),
            },
            Coding::Percent => {
                let v = number_of(param, value)?.round();
                if !(0.0..=100.0).contains(&v) {
                    return Err(out_of(param, v, "0 to 100 %"));
                }
                Ok(vec![v as u8])
            }
            Coding::Ratio => {
                let v = number_of(param, value)?;
                grid(v, |r| (r - 1.5) * 85.0, ratio, 85.0)
                    .map(|n| vec![n])
                    .ok_or_else(|| out_of(param, v, "1.5 to 4.5"))
            }
            Coding::Table(table) => {
                let v = number_of(param, value)?;
                table
                    .iter()
                    .find(|s| s.sent && hundredths(f64::from(s.shown)) == hundredths(v))
                    .map(|s| s.raw.to_le_bytes().to_vec())
                    .ok_or_else(|| not_seen(param, v, table))
            }
            Coding::GateLevel { min } => {
                let v = round_to(number_of(param, value)?, 2);
                if !(min..=0.0).contains(&v) {
                    return Err(out_of(param, v, &format!("{min} to 0 dB")));
                }
                Ok(q31_from_db(v).to_le_bytes().to_vec())
            }
            Coding::Hysteresis => {
                let v = number_of(param, value)?.round();
                if !(0.0..=100.0).contains(&v) {
                    return Err(out_of(param, v, "0 to 100 %"));
                }
                Ok(q31_from_hysteresis(v).to_le_bytes().to_vec())
            }
            Coding::GateTime => {
                // Central shows seconds with two decimals: 10 ms steps.
                let v = round_to(number_of(param, value)?, -1);
                if !(50.0..=2000.0).contains(&v) {
                    return Err(out_of(param, v, "50 to 2000 ms"));
                }
                Ok(raw_from_time(v).to_le_bytes().to_vec())
            }
            Coding::GateAttack => {
                let v = round_to(number_of(param, value)?, 2);
                if hundredths(v) == hundredths(f64::from(GATE_ATTACK_MIN.shown)) {
                    return Ok(GATE_ATTACK_MIN.raw.to_le_bytes().to_vec());
                }
                let (lo, hi) = GATE_ATTACK_FORMULA_MS;
                if !(lo..=hi).contains(&v) {
                    return Err(CodecError::Value(format!(
                        "{param} {v} ms: our captures cover the minimum (0.1 ms) and {lo} to \
                         {hi} ms, where the formula hits every value RØDE Central sent"
                    )));
                }
                Ok(raw_from_attack(v).to_le_bytes().to_vec())
            }
            Coding::Amount { block } => {
                let v = number_of(param, value)?;
                let p = grid(v, |x| x * 2.55, amount, 2.55)
                    .ok_or_else(|| out_of(param, v, "0 to 100 %"))?;
                let row = AMOUNT
                    .iter()
                    .find(|r| r.p == p && r.sent_to(block))
                    .ok_or_else(|| {
                        CodecError::Value(format!(
                            "{param} {v} % is position {p}, which our captures never saw RØDE \
                             Central send; only the positions it sent are written"
                        ))
                    })?;
                let mut b = row.coeff.to_le_bytes().to_vec();
                b.push(row.p);
                Ok(b)
            }
            Coding::ExciterTune => {
                let v = number_of(param, value)?;
                let p = grid(
                    v,
                    |f| (f - 600.0) * 255.0 / 4400.0,
                    exciter_tune,
                    255.0 / 4400.0,
                )
                .ok_or_else(|| out_of(param, v, "600 to 5000 Hz"))?;
                let row = EXCITER_TUNE
                    .iter()
                    .find(|r| r.p == p && r.sent)
                    .ok_or_else(|| {
                        CodecError::Value(format!(
                            "{param} {v} Hz is position {p}, which our captures never saw RØDE \
                             Central send; only the {} positions it sent are written",
                            EXCITER_TUNE.iter().filter(|r| r.sent).count()
                        ))
                    })?;
                Ok(row.bytes().to_vec())
            }
            Coding::BassTune => {
                let v = number_of(param, value)?;
                grid(v, |f| (f - 60.0) * 255.0 / 252.0, bass_tune, 255.0 / 252.0)
                    .map(|n| vec![n])
                    .ok_or_else(|| out_of(param, v, "60 to 312 Hz"))
            }
        }
    }

    /// What the value bytes of an answer say.
    fn decode(self, param: &'static str, v: &[u8]) -> Decoded {
        let zero = v.iter().all(|b| *b == 0);
        let num = |x: f64| Decoded::Value(number(x));
        match self {
            Coding::Toggle => rode_dsp::toggle(param, v),
            Coding::MuteStatus => match v {
                [0] => Decoded::Value(Value::Bool(true)),
                [1] => Decoded::Value(Value::Bool(false)),
                _ => unknown(param, v),
            },
            Coding::Layer => match v {
                [i @ (0 | 1)] => Decoded::Value(Value::Choice(*i)),
                _ => unknown(param, v),
            },
            Coding::Percent => match v {
                [p] if *p <= 100 => num(f64::from(*p)),
                _ => unknown(param, v),
            },
            Coding::Ratio => num(round_to(ratio(v[0]), 2)),
            Coding::Table(table) => {
                let raw = u32_of(v);
                match table.iter().find(|s| s.raw == raw) {
                    Some(s) => num(f64::from(s.shown)),
                    // A write is answered with zeros.
                    None if zero => Decoded::Ack,
                    None => unknown(param, v),
                }
            }
            Coding::GateLevel { min } => {
                if zero {
                    return Decoded::Ack;
                }
                let db = round_to(db_from_q31(u32_of(v)), 2);
                if (min..=0.0).contains(&db) {
                    num(db)
                } else {
                    unknown(param, v)
                }
            }
            Coding::Hysteresis => {
                if zero {
                    return Decoded::Ack;
                }
                let p = round_to(hysteresis_from_q31(u32_of(v)), 0);
                if (0.0..=100.0).contains(&p) {
                    num(p)
                } else {
                    unknown(param, v)
                }
            }
            Coding::GateTime => {
                if zero {
                    return Decoded::Ack;
                }
                let ms = round_to(time_from_raw(u32_of(v)), -1);
                if (50.0..=2000.0).contains(&ms) {
                    num(ms)
                } else {
                    unknown(param, v)
                }
            }
            Coding::GateAttack => {
                let raw = u32_of(v);
                if zero {
                    return Decoded::Ack;
                }
                if raw == GATE_ATTACK_MIN.raw {
                    return num(f64::from(GATE_ATTACK_MIN.shown));
                }
                if f64::from(raw) >= Q31 {
                    return unknown(param, v);
                }
                // The formula reads Central's values from 30.0 ms (W2: 30.2 ms) up; below that
                // it is off (W7, W13), so those raw values are not guessed.
                let ms = round_to(attack_from_raw(raw), 2);
                if (30.0..=1000.0).contains(&ms) {
                    num(ms)
                } else {
                    unknown(param, v)
                }
            }
            Coding::Amount { .. } => {
                let (coeff, p) = (u32_of(v), v[4]);
                match AMOUNT.iter().find(|r| r.p == p) {
                    Some(r) if r.coeff == coeff => num(round_to(amount(p), 2)),
                    _ => unknown(param, v),
                }
            }
            Coding::ExciterTune => {
                if zero {
                    return Decoded::Ack;
                }
                match EXCITER_TUNE.iter().find(|r| r.p == v[8]) {
                    Some(r) if r.bytes() == v => num(round_to(exciter_tune(r.p), 2)),
                    _ => unknown(param, v),
                }
            }
            Coding::BassTune => num(round_to(bass_tune(v[0]), 2)),
        }
    }
}

fn not_seen(param: &str, v: f64, table: &[Seen]) -> CodecError {
    let mut shown: Vec<String> = table
        .iter()
        .filter(|s| s.sent)
        .map(|s| s.shown.to_string())
        .collect();
    shown.dedup();
    CodecError::Value(format!(
        "{param} has no formula, and our captures never saw RØDE Central send {v}; the values it \
         sent are {}",
        shown.join(", ")
    ))
}

/// The setting `param` stands for, or why there is none.
fn setting(param: &ParamSpec) -> Result<&'static Setting, CodecError> {
    if let Some(s) = SETTINGS.iter().find(|s| s.id == param.id) {
        return Ok(s);
    }
    match NO_REPORT.iter().find(|(id, _)| *id == param.id) {
        Some((_, why)) => Err(CodecError::NoReport {
            param: param.id,
            why,
        }),
        None => Err(CodecError::NotCaptured { param: param.id }),
    }
}

/// The PodMic USB wire format (firmware 1.1.9), from our own captures.
#[derive(Clone, Copy, Debug, Default)]
pub struct PodMicCodec;

impl Codec for PodMicCodec {
    fn encode_query(&self, param: &ParamSpec) -> Result<Request, CodecError> {
        let s = setting(param)?;
        Ok(Request {
            report: s.addr.query()?,
            await_reply: true,
        })
    }

    fn encode_set(&self, param: &ParamSpec, value: Value) -> Result<Request, CodecError> {
        let s = setting(param)?;
        let bytes = s.coding.encode(s.id, value)?;
        Ok(Request {
            report: s.addr.set(&bytes)?,
            await_reply: true,
        })
    }

    fn decode(&self, param: &ParamSpec, report: &[u8]) -> Result<Decoded, CodecError> {
        let s = setting(param)?;
        Ok(match s.addr.reply(report)? {
            Reply::NotMine => Decoded::NotMine,
            Reply::SubWritten => Decoded::Ack,
            Reply::Value(v) => s.coding.decode(s.id, v),
        })
    }

    fn allowed(&self) -> &'static [AllowedReport] {
        &observed::ALLOWED
    }

    fn watched(&self) -> &'static [&'static str] {
        WATCHED
    }

    fn write_path(&self, param: &ParamSpec) -> Result<(), CodecError> {
        let s = setting(param)?;
        match s.coding {
            Coding::MuteStatus => Coding::MuteStatus
                .encode(s.id, Value::Bool(false))
                .map(|_| ()),
            _ => Ok(()),
        }
    }

    /// The compressor ratio is a position n on a grid of 256 (ratio = 1.5 + 3 n / 255), and the
    /// codec sends the position Central would (see [`grid`]): the value it really sets is that
    /// position's ratio, which is also what the device reads back.
    fn quantize(&self, param: &ParamSpec, value: Value) -> Value {
        let Ok(s) = setting(param) else {
            return value;
        };
        match (s.coding, s.coding.encode(s.id, value)) {
            (Coding::Ratio, Ok(bytes)) => number(round_to(ratio(bytes[0]), 2)),
            _ => value,
        }
    }
}

/// The model's `processing.mode` (Off, Basic, Advanced) as the two keys it is on the wire:
/// processing on or off (`0d`) and Basic or Advanced (`0b`). Off is `0d` = 00; Basic and Advanced
/// are `0d` = 01 and `0b` = 00 or 01, written in that order, as Central did (W7). Reading Off
/// leaves the layer unread (the microphone keeps it for when processing is switched on again).
/// Every other setting goes straight to the HID driver; the reports are the codec's own and the
/// safety layer has already allowed `processing.mode`.
pub struct ModeDriver {
    inner: Box<dyn Driver>,
}

impl ModeDriver {
    /// Wraps the PodMic USB's HID driver.
    pub fn new(inner: Box<dyn Driver>) -> Self {
        Self { inner }
    }
}

/// The id of the model's processing mode.
const MODE: &str = "processing.mode";

/// The mode `value` stands for: 0 Off, 1 Basic, 2 Advanced.
fn mode_of(value: Value) -> Result<u8, DriverError> {
    let i = match value {
        Value::Choice(i) => i,
        Value::Number(n) if n.fract() == 0.0 && (0.0..=2.0).contains(&n) => n as u8,
        other => {
            return Err(DriverError(format!(
                "{MODE} is Off, Basic or Advanced, not {other}"
            )));
        }
    };
    if i > 2 {
        return Err(DriverError(format!("{MODE} has no choice {i}")));
    }
    Ok(i)
}

impl Driver for ModeDriver {
    fn model(&self) -> &'static nv_core::DeviceModel {
        self.inner.model()
    }

    fn firmware(&self) -> Option<String> {
        self.inner.firmware()
    }

    fn is_simulated(&self) -> bool {
        self.inner.is_simulated()
    }

    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError> {
        if param.id != MODE {
            return self.inner.read(param);
        }
        match self.inner.read(&PROCESSING_ON)? {
            Value::Bool(false) => Ok(Value::Choice(0)),
            Value::Bool(true) => match self.inner.read(&PROCESSING_LAYER)? {
                Value::Choice(layer @ (0 | 1)) => Ok(Value::Choice(layer + 1)),
                other => Err(DriverError(format!("the processing layer read {other}"))),
            },
            other => Err(DriverError(format!("processing on or off read {other}"))),
        }
    }

    fn write(&mut self, param: &ParamSpec, value: Value) -> Result<(), DriverError> {
        if param.id != MODE {
            return self.inner.write(param, value);
        }
        match mode_of(value)? {
            0 => self.inner.write(&PROCESSING_ON, Value::Bool(false)),
            m => {
                self.inner.write(&PROCESSING_ON, Value::Bool(true))?;
                self.inner.write(&PROCESSING_LAYER, Value::Choice(m - 1))
            }
        }
    }

    fn watched(&self) -> &'static [&'static str] {
        self.inner.watched()
    }

    fn write_path(&self, param: &ParamSpec) -> Result<(), DriverError> {
        if param.id == MODE {
            return Ok(());
        }
        self.inner.write_path(param)
    }

    fn quantize(&self, param: &ParamSpec, value: Value) -> Value {
        self.inner.quantize(param, value)
    }
}

/// A PodMic USB driver on `node`: HID for its settings, the sound card of the same USB device for
/// gain ([`GAIN`]). Opens nothing: the node and the card are opened on their first read or write,
/// and the safety layer allows only what is verified, on firmware 1.1.9.
pub fn connect(node: &HidrawNode, firmware: Option<String>, feature: Feature) -> Box<dyn Driver> {
    let hid = HidDriver::new(
        &PODMIC_USB,
        firmware,
        Hidraw::new(node),
        PodMicCodec,
        feature.clone(),
    );
    Box::new(UacDriver::new(
        Box::new(ModeDriver::new(Box::new(hid))),
        &AUDIO,
        node,
        Box::new(AlsaOpener),
        feature,
    ))
}

#[cfg(test)]
mod tests;
