//! The RØDE NT-USB+ driver: the hidraw transport plus [`NtUsbPlusCodec`], as the RustGuard feature
//! `driver.nt-usb-plus` (D17.49).
//!
//! Our own captures (19–20 Dec 2026, our NT-USB+ protocol notes) show the NT-USB+ speaks the
//! same protocol family as the PodMic USB ([`rode_dsp`](crate::rode_dsp)): the same HID report
//! descriptor byte for byte, the same report pairs, OP bytes and answers. Its settings are its own,
//! so it has its own codec: the high-pass filter (key `01`: off, 75 Hz, 100 Hz) and four
//! processors that RØDE Central only switches on or off. Nothing else is written.
//!
//! **Controllable on firmware 1.0.9 only** (D17.50). Every setting below was written and read back
//! from Linux on 20 Dec 2026, so the model marks them `WriteVerified` there; the safety layer
//! refuses every other firmware, 1.0.0 included (D14), which Central itself refused to control.
//! The microphone keeps a change only until it is unplugged ("Save changes" stores it, and we
//! never send that), so the service keeps the person's settings and puts them back on connect.
//!
//! Gain is not HID: it is the USB audio interface's capture volume, read and set through the sound
//! card of the same USB device ([`uac`](crate::uac), [`GAIN`]), as the system's own slider does.
//!
//! What is never done here: reports 2 and 6 are blocked in the transport
//! ([`forbidden`](crate::forbidden)); only the HID control node is used, so the vendor-class
//! interface (the likely firmware path, which has no kernel driver) is never opened or claimed;
//! and "Save changes", whose bytes we have not captured, cannot be built.

pub mod observed;

use crate::codec::{Codec, CodecError, Decoded, Request};
use crate::forbidden::AllowedReport;
use crate::hid::HidDriver;
use crate::hidraw::{Hidraw, HidrawNode};
use crate::models::NT_USB_PLUS;
use crate::rode_dsp::{self, Addr, Reply, unknown};
use crate::uac::{MIC_CAPTURE_VOLUME, UacDriver, UacVolume, system::AlsaOpener};
use crate::{Driver, DriverInfo};
use norse_rustguard::Feature;
use nv_core::{ParamSpec, Value};

/// The RustGuard feature of this driver.
pub const FEATURE: &str = "driver.nt-usb-plus";

/// The driver's entry in [`DRIVERS`](crate::DRIVERS).
pub static INFO: DriverInfo = DriverInfo {
    model: &NT_USB_PLUS,
    feature: FEATURE,
    explain: "Talks to a connected NT-USB+ over its HID control interface",
    connect,
    // It never changes a setting by itself: its dials work inside the microphone (W10).
    watched: &[],
    write_path: |p| match crate::uac::volume_for(&AUDIO, p.id) {
        Some(_) => Ok(()),
        None => NtUsbPlusCodec.write_path(p).map_err(|e| e.to_string()),
    },
    audio_controls: &AUDIO,
};

/// Gain: the USB audio interface's feature unit 2, the sound card's `Mic Capture Volume`. Raw 0 to
/// 24 is 0 to 24 dB in whole dB (set and read back from Linux with the system's mixer, and checked
/// that no HID value changed and the audio went on, 20 Dec 2026).
pub const GAIN: UacVolume = UacVolume {
    param: "input.gain",
    control: MIC_CAPTURE_VOLUME,
    raw_min: 0,
    raw_max: 24,
    db_at_min: 0.0,
    db_per_step: 1.0,
};

/// The parameters set through the sound card rather than HID.
const AUDIO: [UacVolume; 1] = [GAIN];

/// The high-pass filter's bytes, in the order of [`HPF_MODES`](crate::models::HPF_MODES): off,
/// 75 Hz, 100 Hz (W4, W11).
const HPF_BYTES: [u8; 3] = [0x00, 0x01, 0x02];

/// Where each parameter lives: key 01 is the high-pass choice, parameter 0 of each block a switch.
const SETTINGS: &[(&str, Addr)] = &[
    ("hpf.mode", Addr::Key(0x01)),
    ("comp.enabled", Addr::block(0, 0)),
    ("gate.enabled", Addr::block(1, 0)),
    ("exciter.enabled", Addr::block(2, 0)),
    ("bass.enabled", Addr::block(3, 0)),
];

const AUDIO_CONTROL: &str = "it is a USB audio control, not a HID report (gain is set through \
                             the system's sound card controls)";
const HEADPHONES: &str = "it is a USB audio control, not a HID report, and Norse Voice has not \
                          verified it";

/// Parameters of the model that are not a HID report, and why.
const NO_REPORT: &[(&str, &str)] = &[
    ("input.gain", AUDIO_CONTROL),
    ("headphone.level", HEADPHONES),
];

fn addr(param: &ParamSpec) -> Result<Addr, CodecError> {
    if let Some((_, a)) = SETTINGS.iter().find(|(id, _)| *id == param.id) {
        return Ok(*a);
    }
    match NO_REPORT.iter().find(|(id, _)| *id == param.id) {
        Some((_, why)) => Err(CodecError::NoReport {
            param: param.id,
            why,
        }),
        None => Err(CodecError::NotCaptured { param: param.id }),
    }
}

/// The NT-USB+ wire format (firmware 1.0.9), from our own captures.
#[derive(Clone, Copy, Debug, Default)]
pub struct NtUsbPlusCodec;

impl Codec for NtUsbPlusCodec {
    fn encode_query(&self, param: &ParamSpec) -> Result<Request, CodecError> {
        Ok(Request {
            report: addr(param)?.query()?,
            await_reply: true,
        })
    }

    fn encode_set(&self, param: &ParamSpec, value: Value) -> Result<Request, CodecError> {
        let a = addr(param)?;
        let byte = match (a, value) {
            (Addr::Key(_), Value::Choice(i)) => *HPF_BYTES
                .get(usize::from(i))
                .ok_or_else(|| CodecError::Value(format!("{} has no choice {i}", param.id)))?,
            (Addr::Key(_), other) => {
                return Err(CodecError::Value(format!(
                    "{} is a choice, not {other}",
                    param.id
                )));
            }
            (_, v) => rode_dsp::toggle_byte(param.id, v)?,
        };
        Ok(Request {
            report: a.set(&[byte])?,
            await_reply: true,
        })
    }

    fn decode(&self, param: &ParamSpec, report: &[u8]) -> Result<Decoded, CodecError> {
        let a = addr(param)?;
        Ok(match a.reply(report)? {
            Reply::NotMine | Reply::SubWritten => Decoded::NotMine,
            Reply::Value(v) => match a {
                Addr::Key(_) => match HPF_BYTES.iter().position(|b| v == [*b]) {
                    Some(i) => Decoded::Value(Value::Choice(i as u8)),
                    None => unknown(param.id, v),
                },
                _ => rode_dsp::toggle(param.id, v),
            },
        })
    }

    fn allowed(&self) -> &'static [AllowedReport] {
        &observed::ALLOWED
    }
}

/// An NT-USB+ driver on `node`: HID for its settings, the sound card of the same USB device for
/// gain ([`GAIN`]). Opens nothing: the node and the card are opened on their first read or write,
/// and the safety layer allows only what is verified, on firmware 1.0.9.
pub fn connect(node: &HidrawNode, firmware: Option<String>, feature: Feature) -> Box<dyn Driver> {
    let hid = HidDriver::new(
        &NT_USB_PLUS,
        firmware,
        Hidraw::new(node),
        NtUsbPlusCodec,
        feature.clone(),
    );
    Box::new(UacDriver::new(
        Box::new(hid),
        &AUDIO,
        node,
        Box::new(AlsaOpener),
        feature,
    ))
}

#[cfg(test)]
mod tests;
