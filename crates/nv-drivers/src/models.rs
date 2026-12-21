//! The device models Norse Voice knows.
//!
//! A parameter is [`Verification::Unverified`] until our own captures confirm it **and** it has
//! been read (`ReadVerified`) or read and written (`WriteVerified`) from Linux. The Wireless
//! Micro's four settings are verified for firmware 2.3.1 (our Wireless Micro protocol notes).
//!
//! The PodMic USB (firmware 1.1.9) and the NT-USB+ (firmware 1.0.9) were captured with RØDE
//! Central on Windows (19–20 Dec 2026), so their ranges and choices below are Central's own. On
//! 20 Dec 2026 we read and wrote them from Linux
//! and made them controllable on those firmware versions (D17.50):
//!
//! * **Write-verified** is only what was written and read back that day: the PodMic USB's gain,
//!   high-pass filter and compressor ratio; the NT-USB+'s gain, high-pass filter (off, 75 Hz,
//!   100 Hz) and its four processors on or off.
//! * **Read-verified** is what the first read from Linux answered exactly as expected and nothing
//!   more: the rest of the PodMic USB's DSP settings, and its mute (key 03), which is never written.
//! * Everything else stays `Unverified` and is neither read nor written: the monitor and headphone
//!   settings, the PodMic USB's processing mode (two reports, not one setting), and the dials and
//!   the wheel as events.
//!
//! Nothing in this file says how a value is encoded on the wire; the codecs do (`podmic_usb`,
//! `nt_usb_plus`), from our captures only (CONTRIBUTING.md).

use nv_core::{
    Capability as C, DeviceModel, EventSpec, ParamKind, ParamSpec, Unit, UsbMatch, Value,
    Verification,
};

/// RØDE's USB vendor id (public in `usb.ids` and the kernel's quirk table).
pub const RODE_VENDOR: u16 = 0x19F7;

/// RØDE product ids of firmware update modes (the PodMic USB's bootloader, `0x004b`). Never a
/// device: [`by_usb`] refuses them whatever [`ALL`] says, so no driver binds and nothing is opened.
/// The NT-USB+'s update mode has not been seen yet, so it has no entry here: its id is never
/// guessed, and an id we do not know matches no model anyway.
pub const BOOTLOADER_PRODUCTS: &[u16] = &[0x004B];

const U: Verification = Verification::Unverified;
const R: Verification = Verification::ReadVerified;
const W: Verification = Verification::WriteVerified;

/// `p` with the status our own captures gave it.
const fn verified(p: ParamSpec, status: Verification) -> ParamSpec {
    ParamSpec {
        verification: status,
        ..p
    }
}

const fn toggle(id: &'static str, capability: C, label: &'static str, on: bool) -> ParamSpec {
    ParamSpec {
        id,
        capability,
        label,
        kind: ParamKind::Toggle,
        default: Value::Bool(on),
        choices: &[],
        verification: U,
    }
}

#[allow(clippy::too_many_arguments)]
const fn range(
    id: &'static str,
    capability: C,
    label: &'static str,
    min: f32,
    max: f32,
    step: f32,
    unit: Unit,
    default: f32,
) -> ParamSpec {
    ParamSpec {
        id,
        capability,
        label,
        kind: ParamKind::Range {
            min,
            max,
            step,
            unit,
        },
        default: Value::Number(default),
        choices: &[],
        verification: U,
    }
}

const fn choice(
    id: &'static str,
    capability: C,
    label: &'static str,
    choices: &'static [&'static str],
    default: u8,
) -> ParamSpec {
    ParamSpec {
        id,
        capability,
        label,
        kind: ParamKind::Choice,
        default: Value::Choice(default),
        choices,
        verification: U,
    }
}

/// The PodMic USB firmware our own captures are from (W1–W22, 19–20 Dec 2026), and the one read
/// and written from Linux on 20 Dec 2026: the only one in its `verified_firmware` (D17.50).
pub const PODMIC_USB_CAPTURED_FIRMWARE: &str = "1.1.9";

/// RØDE PodMic USB. Product id `0x004a` (`0x004b` is its bootloader, which we never touch). The
/// ranges, steps and defaults are RØDE Central's (2.2.0, firmware 1.1.9): the defaults are what a
/// new microphone reported in W2, and the steps follow what Central shows (two decimals, the gate's
/// hold and release in hundredths of a second).
pub static PODMIC_USB: DeviceModel = DeviceModel {
    key: "podmic-usb",
    name: "PodMic USB",
    usb: UsbMatch {
        vendor: RODE_VENDOR,
        product: Some(0x004A),
    },
    // Read and written from Linux on 20 Dec 2026 (D17.50).
    verified_firmware: &[PODMIC_USB_CAPTURED_FIRMWARE],
    // Keeps its settings by itself (D13 case 1): W20 and W22 on Windows, and from Linux on 20 Dec
    // 2026 the high-pass filter stayed on after the microphone was unplugged for 10 s. Gain is a
    // USB audio control it does not keep (W20); the service puts that back on connect (D17.53).
    memory: nv_core::Memory::Keeps,
    params: &[
        // A USB audio control (feature unit 2): 22 to 63 dB in whole dB (raw 0 to 41).
        // Written and read back from Linux through the system's mixer (28 -> 27 -> 28, 20 Dec).
        // Not a HID report: set through the sound card's `Mic Capture Volume` (`podmic_usb::GAIN`).
        verified(
            range(
                "input.gain",
                C::InputGain,
                "Gain",
                22.0,
                63.0,
                1.0,
                Unit::Db,
                40.0,
            ),
            W,
        ),
        // Read only, never written (D17.50): key 03 reads 01 normally and 00 while the wheel has
        // muted the microphone (W21, and read from Linux with the LED red and green, 20 Dec).
        // Central has no mute button for it (W6).
        verified(toggle("input.mute", C::Mute, "Mute", false), R),
        // Written 01 and back to 00 from Linux (step hpf-on, 20 Dec).
        verified(toggle("hpf.enabled", C::HighPass, "High-pass", false), W),
        verified(toggle("gate.enabled", C::NoiseGate, "Noise gate", false), W),
        verified(
            range(
                "gate.threshold",
                C::NoiseGate,
                "Threshold",
                -60.0,
                0.0,
                0.01,
                Unit::Db,
                -38.0,
            ),
            W,
        ),
        verified(
            range(
                "gate.range",
                C::NoiseGate,
                "Range",
                -100.0,
                0.0,
                0.01,
                Unit::Db,
                -9.0,
            ),
            W,
        ),
        verified(
            range(
                "gate.attack",
                C::NoiseGate,
                "Attack",
                0.1,
                1000.0,
                0.01,
                Unit::Ms,
                30.2,
            ),
            W,
        ),
        // Central shows hold and release in seconds with two decimals.
        verified(
            range(
                "gate.hold",
                C::NoiseGate,
                "Hold",
                50.0,
                2000.0,
                10.0,
                Unit::Ms,
                300.0,
            ),
            W,
        ),
        verified(
            range(
                "gate.release",
                C::NoiseGate,
                "Release",
                50.0,
                2000.0,
                10.0,
                Unit::Ms,
                200.0,
            ),
            W,
        ),
        verified(
            range(
                "gate.hysteresis",
                C::NoiseGate,
                "Hysteresis",
                0.0,
                100.0,
                1.0,
                Unit::Percent,
                20.0,
            ),
            W,
        ),
        verified(toggle("comp.enabled", C::Compressor, "Compressor", true), W),
        verified(
            range(
                "comp.threshold",
                C::Compressor,
                "Threshold",
                -60.0,
                0.0,
                0.01,
                Unit::Db,
                -24.94,
            ),
            W,
        ),
        // Written 7f and back to a1 from Linux (step comp-ratio, 20 Dec). The byte is a position n
        // from 0 to 255 with ratio = 1.5 + 3 n / 255, which every write and read in our captures
        // sits on; the codec writes only whole positions and says which one it chose.
        verified(
            range(
                "comp.ratio",
                C::Compressor,
                "Ratio",
                1.5,
                4.5,
                0.01,
                Unit::Ratio,
                1.99,
            ),
            W,
        ),
        verified(
            range(
                "comp.attack",
                C::Compressor,
                "Attack",
                0.1,
                10.0,
                0.01,
                Unit::Ms,
                0.69,
            ),
            W,
        ),
        verified(
            range(
                "comp.release",
                C::Compressor,
                "Release",
                5.0,
                200.0,
                0.01,
                Unit::Ms,
                20.94,
            ),
            W,
        ),
        // Central calls it Gain.
        verified(
            range(
                "comp.makeup",
                C::Compressor,
                "Make-up",
                0.0,
                9.0,
                0.01,
                Unit::Db,
                1.98,
            ),
            W,
        ),
        // Central calls it Aural Exciter; the amount is Harmonics.
        verified(toggle("exciter.enabled", C::Exciter, "Exciter", true), W),
        verified(
            range(
                "exciter.amount",
                C::Exciter,
                "Amount",
                0.0,
                100.0,
                0.01,
                Unit::Percent,
                69.8,
            ),
            W,
        ),
        verified(
            range(
                "exciter.tune",
                C::Exciter,
                "Tune",
                600.0,
                5000.0,
                0.01,
                Unit::Hz,
                3498.82,
            ),
            W,
        ),
        // Central calls it Big Bottom; the amount is Drive.
        verified(toggle("bass.enabled", C::BassEnhancer, "Bass", true), W),
        verified(
            range(
                "bass.amount",
                C::BassEnhancer,
                "Amount",
                0.0,
                100.0,
                0.01,
                Unit::Percent,
                64.71,
            ),
            W,
        ),
        verified(
            range(
                "bass.tune",
                C::BassEnhancer,
                "Tune",
                60.0,
                312.0,
                0.01,
                Unit::Hz,
                89.65,
            ),
            W,
        ),
        // Off, Basic or Advanced processing (capture W7). Replaces the old `tone.mode`, which
        // had no Off. The panel reads the mode by its choice names. On the wire it is two keys,
        // processing on or off (0d) and Basic or Advanced (0b); the driver reads and writes the
        // pair as one setting (`podmic_usb`). Both keys written and read back from Linux (steps
        // processing-off and layer-basic, 20 Dec).
        verified(
            choice(
                "processing.mode",
                C::BasicTone,
                "Processing",
                PROCESSING_MODES,
                1,
            ),
            W,
        ),
        verified(
            range(
                "tone.depth",
                C::BasicTone,
                "Depth",
                0.0,
                100.0,
                1.0,
                Unit::Percent,
                75.0,
            ),
            W,
        ),
        verified(
            range(
                "tone.sparkle",
                C::BasicTone,
                "Sparkle",
                0.0,
                100.0,
                1.0,
                Unit::Percent,
                80.0,
            ),
            W,
        ),
        verified(
            range(
                "tone.punch",
                C::BasicTone,
                "Punch",
                0.0,
                100.0,
                1.0,
                Unit::Percent,
                70.0,
            ),
            W,
        ),
        // Central has no monitoring settings for the PodMic USB (W6): these two are not on the
        // wire, and the codec says so. Unverified.
        toggle(
            "monitor.direct",
            C::DirectMonitor,
            "Direct monitoring",
            true,
        ),
        range(
            "monitor.mix",
            C::MonitorMix,
            "Mix",
            0.0,
            100.0,
            1.0,
            Unit::Percent,
            50.0,
        ),
        // Like gain, a USB audio volume (feature unit 6), not HID. Placeholder range. Never
        // written from Linux: Unverified.
        range(
            "headphone.level",
            C::HeadphoneLevel,
            "Headphones",
            0.0,
            100.0,
            1.0,
            Unit::Percent,
            50.0,
        ),
    ],
};

/// The choices of the PodMic USB's `processing.mode`, in order.
pub const PROCESSING_MODES: &[&str] = &["Off", "Basic", "Advanced"];

/// Things the PodMic USB may report by itself, not settings. None is read or acted on before our
/// own captures (L4, W19) show how.
pub static PODMIC_USB_EVENTS: &[EventSpec] = &[EventSpec {
    id: "wheel.press",
    label: "Wheel pressed",
    verification: U,
}];

/// Where each row of a coverage table (our capture plan section 8 for the PodMic USB,
/// [`NT_USB_PLUS_COVERAGE`] for the NT-USB+) lives in its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// A parameter of the model with this id.
    Param(&'static str),
    /// An event of the model (for the PodMic USB, [`PODMIC_USB_EVENTS`]) with this id.
    Event(&'static str),
}

/// Every row of the PodMic USB coverage table, in its order, and where it lives. The harvest fills
/// the table; this says the model has a place for each row. Their status is in the model.
pub const PODMIC_USB_COVERAGE: &[Slot] = &[
    Slot::Param("input.gain"),
    Slot::Param("input.mute"),
    Slot::Param("hpf.enabled"),
    Slot::Param("monitor.direct"),
    Slot::Param("monitor.mix"),
    Slot::Param("processing.mode"),
    Slot::Param("tone.depth"),
    Slot::Param("tone.sparkle"),
    Slot::Param("tone.punch"),
    Slot::Param("comp.enabled"),
    Slot::Param("comp.threshold"),
    Slot::Param("comp.ratio"),
    Slot::Param("comp.attack"),
    Slot::Param("comp.release"),
    Slot::Param("comp.makeup"),
    Slot::Param("gate.enabled"),
    Slot::Param("gate.threshold"),
    Slot::Param("gate.range"),
    Slot::Param("gate.attack"),
    Slot::Param("gate.hold"),
    Slot::Param("gate.release"),
    Slot::Param("gate.hysteresis"),
    Slot::Param("exciter.enabled"),
    Slot::Param("exciter.amount"),
    Slot::Param("exciter.tune"),
    Slot::Param("bass.enabled"),
    Slot::Param("bass.amount"),
    Slot::Param("bass.tune"),
    Slot::Event("wheel.press"),
    Slot::Param("headphone.level"),
];

/// RØDE Wireless Micro (USB-C receiver). Matched on the bus by the product id from our own
/// captures; its settings are write-verified on firmware 2.3.1, and a simulated device exists for
/// tests and the panel.
pub static WIRELESS_MICRO: DeviceModel = DeviceModel {
    key: "wireless-micro",
    name: "Wireless Micro",
    // The USB-C receiver, from our own captures (12 Dec 2026).
    usb: UsbMatch {
        vendor: RODE_VENDOR,
        product: Some(0x006A),
    },
    // Receiver and both transmitters were on 2.3.1 in every capture (`bcdDevice` 0x0231).
    verified_firmware: &["2.3.1"],
    // Case 1 in D13: it keeps the last settings itself (captures E1 and E2).
    memory: nv_core::Memory::Keeps,
    params: &[
        verified(
            choice(
                "output.level",
                C::OutputGain,
                "Output level",
                &["Low", "Medium", "High"],
                1,
            ),
            W,
        ),
        verified(
            choice(
                "tx1.noise",
                C::NoiseReduction,
                "Noise reduction TX 1",
                &["Off", "Low", "High"],
                0,
            ),
            W,
        ),
        verified(
            choice(
                "tx2.noise",
                C::NoiseReduction,
                "Noise reduction TX 2",
                &["Off", "Low", "High"],
                0,
            ),
            W,
        ),
        verified(
            choice(
                "routing",
                C::ChannelRouting,
                "Channels",
                &["Merged", "Split"],
                0,
            ),
            W,
        ),
    ],
};

/// The NT-USB+ firmware our own captures of its settings are from (W1–W15, 20 Dec 2026), and the
/// one read and written from Linux the same day: the only one in its `verified_firmware`
/// (D17.50). Central would not control 1.0.0 and updated it first; 1.0.0 gets nothing (D14).
pub const NT_USB_PLUS_CAPTURED_FIRMWARE: &str = "1.0.9";

/// RØDE NT-USB+ (D17.49). Product id `0x0035` and the layout below are from our own look at the
/// device on Linux (19 Dec 2026, firmware 1.0.0): a USB audio class microphone with a headphone
/// output, a HID interface whose report descriptor is byte for byte the PodMic USB's, and a vendor
/// interface with no driver that we never touch. The settings are what RØDE Central 2.2.0 offers
/// for it on firmware 1.0.9 (our captures of 20 Dec 2026): gain, a high-pass filter (off, 75 Hz,
/// 100 Hz), and the noise gate, compressor and the two APHEX processors, which Central only
/// switches on or off. Every one of them was written and read back from Linux on firmware 1.0.9
/// (20 Dec 2026), so they are `WriteVerified` there (D17.50); the headphone level was not, and
/// stays `Unverified`.
///
/// Gain and headphone level are USB audio volumes (feature units 2 and 6). Gain is read and set
/// through the sound card's controls, as the system's slider does (`nt_usb_plus::GAIN`); the
/// headphone level is not verified. The ranges here are the ones the device itself declares. The two dials on the body ([`NT_USB_PLUS_EVENTS`]) work inside the microphone and
/// send nothing over USB (W10); Central has no monitor mix. There is no mute.
pub static NT_USB_PLUS: DeviceModel = DeviceModel {
    key: "nt-usb-plus",
    name: "NT-USB+",
    usb: UsbMatch {
        vendor: RODE_VENDOR,
        product: Some(0x0035),
    },
    // Read and written from Linux on 20 Dec 2026 (D17.50).
    verified_firmware: &[NT_USB_PLUS_CAPTURED_FIRMWARE],
    // A change stays only until it is unplugged, unless Central's "Save changes" stores it (W14,
    // W15): D13 case 2. We never send that command (its bytes were not even captured), so Norse
    // Voice keeps the settings itself and puts them back on connect (D17.50).
    memory: nv_core::Memory::UntilUnplugged,
    params: &[
        // `Mic Capture Volume`, 0 to 24 dB in 1 dB steps; 10 dB from the factory. Written and
        // read back from Linux through the system's mixer (24 -> 23 -> 24, 20 Dec). Not a HID
        // report: set through the sound card (`nt_usb_plus::GAIN`).
        verified(
            range(
                "input.gain",
                C::InputGain,
                "Gain",
                0.0,
                24.0,
                1.0,
                Unit::Db,
                10.0,
            ),
            W,
        ),
        // Off, or one of the two corner frequencies (W4, W11). Written 01 and 00 and back to 02
        // from Linux (steps hpf-75 and hpf-off, 20 Dec).
        verified(
            choice("hpf.mode", C::HighPass, "High-pass", HPF_MODES, 0),
            W,
        ),
        // Only on or off in Central; after the firmware update all four read off (W2). Each was
        // switched and switched back from Linux (steps comp-off, gate-on, exciter-on, bass-off).
        verified(toggle("gate.enabled", C::NoiseGate, "Noise gate", false), W),
        verified(
            toggle("comp.enabled", C::Compressor, "Compressor", false),
            W,
        ),
        verified(
            toggle("exciter.enabled", C::Exciter, "Aural Exciter", false),
            W,
        ),
        verified(
            toggle("bass.enabled", C::BassEnhancer, "Big Bottom", false),
            W,
        ),
        // `PCM Playback Volume`, -60 to 0 dB; -12 dB from the factory. Not written from Linux,
        // and the dial on the body sends nothing (W10): Unverified.
        range(
            "headphone.level",
            C::HeadphoneLevel,
            "Headphones",
            -60.0,
            0.0,
            1.0,
            Unit::Db,
            -12.0,
        ),
    ],
};

/// The choices of the NT-USB+'s `hpf.mode`, in order: key 01 bytes 00, 01 and 02 (W4).
pub const HPF_MODES: &[&str] = &["Off", "75 Hz", "100 Hz"];

/// The NT-USB+'s two dials on the body. RØDE's guide names the top one the monitor mix and the
/// bottom one the headphone level; turning them sent nothing over USB in our captures (W10), so
/// nothing is read or acted on. Session L4 on Linux listens once more.
pub static NT_USB_PLUS_EVENTS: &[EventSpec] = &[
    EventSpec {
        id: "dial.top",
        label: "Top dial turned",
        verification: U,
    },
    EventSpec {
        id: "dial.bottom",
        label: "Bottom dial turned",
        verification: U,
    },
];

/// Every row of the NT-USB+ coverage table, in the order the harvest takes them. Each has a place
/// in [`NT_USB_PLUS`] or [`NT_USB_PLUS_EVENTS`]; their status is in the model.
pub const NT_USB_PLUS_COVERAGE: &[Slot] = &[
    Slot::Param("input.gain"),
    Slot::Param("hpf.mode"),
    Slot::Param("gate.enabled"),
    Slot::Param("comp.enabled"),
    Slot::Param("exciter.enabled"),
    Slot::Param("bass.enabled"),
    Slot::Param("headphone.level"),
    Slot::Event("dial.top"),
    Slot::Event("dial.bottom"),
];

/// Every model, in the order the device list shows them.
pub static ALL: [&DeviceModel; 3] = [&PODMIC_USB, &WIRELESS_MICRO, &NT_USB_PLUS];

/// The model with this key (`"podmic-usb"`).
pub fn by_key(key: &str) -> Option<&'static DeviceModel> {
    ALL.iter().copied().find(|m| m.key == key)
}

/// The model matching a USB vendor and product id. A model whose product id we have not seen
/// ourselves never matches.
pub fn by_usb(vendor: u16, product: u16) -> Option<&'static DeviceModel> {
    if vendor == RODE_VENDOR && BOOTLOADER_PRODUCTS.contains(&product) {
        return None;
    }
    ALL.iter()
        .copied()
        .find(|m| m.usb.vendor == vendor && m.usb.product == Some(product))
}

/// A wireless link between a receiver and one transmitter. The parameters that belong to it start
/// with its key and a dot (`tx1.noise`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Link {
    /// Short key (`"tx1"`), the prefix of its parameters.
    pub key: &'static str,
    /// Name for people (`"TX1"`).
    pub name: &'static str,
}

/// The links of each model that has any, by model key.
const LINKS: &[(&str, &[Link])] = &[(
    "wireless-micro",
    &[
        Link {
            key: "tx1",
            name: "TX1",
        },
        Link {
            key: "tx2",
            name: "TX2",
        },
    ],
)];

/// The links of `model` (none for a microphone with a cable).
pub fn links(model: &str) -> &'static [Link] {
    LINKS
        .iter()
        .find(|(m, _)| *m == model)
        .map_or(&[], |(_, l)| l)
}

/// The link a parameter of `model` stands for, or `None` for a parameter of the device itself.
pub fn link_of(model: &str, param: &str) -> Option<Link> {
    let prefix = param.split_once('.')?.0;
    links(model).iter().find(|l| l.key == prefix).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmitter_parameters_stand_for_their_link() {
        let tx1 = link_of("wireless-micro", "tx1.noise").unwrap();
        assert_eq!((tx1.key, tx1.name), ("tx1", "TX1"));
        assert_eq!(link_of("wireless-micro", "tx2.noise").unwrap().name, "TX2");
        assert_eq!(link_of("wireless-micro", "output.level"), None);
        assert_eq!(link_of("wireless-micro", "routing"), None);
        assert_eq!(link_of("podmic-usb", "tx1.noise"), None);
        // Every parameter named like a link belongs to a link.
        for p in WIRELESS_MICRO.params {
            assert_eq!(
                p.id.starts_with("tx"),
                link_of("wireless-micro", p.id).is_some(),
                "{}",
                p.id
            );
        }
    }

    #[test]
    fn defaults_fit_their_own_parameters_and_ids_are_unique() {
        for model in ALL {
            let mut ids: Vec<_> = model.params.iter().map(|p| p.id).collect();
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), model.params.len(), "{}", model.key);
            for p in model.params {
                assert!(p.check(p.default).is_ok(), "{}.{}", model.key, p.id);
            }
        }
    }

    /// What was written and read back from Linux on 20 Dec 2026 (D17.50, D17.53), per model.
    /// On the PodMic USB that is everything Central sets, except mute (read only).
    const PODMIC_READ_ONLY: &[&str] = &["input.mute"];
    const PODMIC_UNVERIFIED: &[&str] = &["monitor.direct", "monitor.mix", "headphone.level"];
    const NT_WRITTEN: &[&str] = &[
        "input.gain",
        "hpf.mode",
        "gate.enabled",
        "comp.enabled",
        "exciter.enabled",
        "bass.enabled",
    ];

    #[test]
    fn only_what_our_own_captures_showed_is_verified() {
        assert_eq!(PODMIC_USB_CAPTURED_FIRMWARE, "1.1.9");
        assert_eq!(NT_USB_PLUS_CAPTURED_FIRMWARE, "1.0.9");
        assert_eq!(PODMIC_USB.verified_firmware, ["1.1.9"]);
        assert_eq!(NT_USB_PLUS.verified_firmware, ["1.0.9"]);
        for p in PODMIC_USB.params {
            let want = if PODMIC_READ_ONLY.contains(&p.id) {
                Verification::ReadVerified
            } else if PODMIC_UNVERIFIED.contains(&p.id) {
                Verification::Unverified
            } else {
                // Every other setting was written, read back and restored from Linux.
                Verification::WriteVerified
            };
            assert_eq!(p.verification, want, "podmic-usb {}", p.id);
        }
        for p in NT_USB_PLUS.params {
            let want = if NT_WRITTEN.contains(&p.id) {
                Verification::WriteVerified
            } else {
                Verification::Unverified
            };
            assert_eq!(p.verification, want, "nt-usb-plus {}", p.id);
        }
        // The headphone dial sends nothing over USB, and nothing about it was confirmed.
        assert_eq!(
            NT_USB_PLUS.param("headphone.level").unwrap().verification,
            Verification::Unverified
        );
        assert_eq!(WIRELESS_MICRO.verified_firmware, ["2.3.1"]);
        for p in WIRELESS_MICRO.params {
            assert_eq!(p.verification, Verification::WriteVerified, "{}", p.id);
        }
    }

    #[test]
    fn the_podmic_mute_is_read_and_never_written() {
        let mute = PODMIC_USB.param("input.mute").unwrap();
        assert_eq!(mute.verification, Verification::ReadVerified);
        assert!(mute.verification.may_read() && !mute.verification.may_write());
    }

    #[test]
    fn what_each_device_remembers_by_itself() {
        // The PodMic USB keeps its settings: tried from Linux on 20 Dec 2026 (power test).
        assert_eq!(PODMIC_USB.memory, nv_core::Memory::Keeps);
        // The NT-USB+ forgets everything not saved with "Save changes", which we never send.
        assert_eq!(NT_USB_PLUS.memory, nv_core::Memory::UntilUnplugged);
        assert_eq!(WIRELESS_MICRO.memory, nv_core::Memory::Keeps);
    }

    #[test]
    fn every_row_of_the_podmic_coverage_table_has_a_place() {
        // The keys of our capture plan, section 8, in order.
        assert_eq!(PODMIC_USB_COVERAGE.len(), 30);
        let mut params = 0;
        for slot in PODMIC_USB_COVERAGE {
            match *slot {
                Slot::Param(id) => {
                    assert!(PODMIC_USB.param(id).is_some(), "{id}");
                    params += 1;
                }
                Slot::Event(id) => {
                    // The wheel is not read as an event: only its effect, the mute key, is.
                    let e = PODMIC_USB_EVENTS.iter().find(|e| e.id == id).unwrap();
                    assert_eq!(e.verification, Verification::Unverified, "{id}");
                }
            }
        }
        // And nothing in the model that the table does not have.
        assert_eq!(params, PODMIC_USB.params.len());
        assert!(
            PODMIC_USB.param("tone.mode").is_none(),
            "replaced by processing.mode"
        );
        let mode = PODMIC_USB.param("processing.mode").unwrap();
        assert_eq!(mode.choices, ["Off", "Basic", "Advanced"]);
        assert_eq!(mode.default, Value::Choice(1), "Basic, as before");
    }

    #[test]
    fn usb_ids_match_their_models_and_never_a_bootloader() {
        assert_eq!(
            by_usb(RODE_VENDOR, 0x004A).map(|m| m.key),
            Some("podmic-usb")
        );
        assert_eq!(
            by_usb(RODE_VENDOR, 0x006A).map(|m| m.key),
            Some("wireless-micro")
        );
        assert!(
            by_usb(RODE_VENDOR, 0x004B).is_none(),
            "the bootloader is never a device"
        );
        assert_eq!(
            by_usb(RODE_VENDOR, 0x0035).map(|m| m.key),
            Some("nt-usb-plus")
        );
        assert!(by_usb(RODE_VENDOR, 0x006B).is_none());
        assert!(by_usb(0x046D, 0x0035).is_none(), "only RØDE's 0x0035");
        assert!(!WIRELESS_MICRO.has(nv_core::Capability::Compressor));
    }

    #[test]
    fn every_row_of_the_nt_usb_plus_coverage_table_has_a_place() {
        let mut params = 0;
        for slot in NT_USB_PLUS_COVERAGE {
            match *slot {
                Slot::Param(id) => {
                    assert!(NT_USB_PLUS.param(id).is_some(), "{id}");
                    params += 1;
                }
                Slot::Event(id) => {
                    let e = NT_USB_PLUS_EVENTS.iter().find(|e| e.id == id).unwrap();
                    assert_eq!(e.verification, Verification::Unverified, "{id}");
                }
            }
        }
        // Two dials on the body, both unverified.
        assert_eq!(NT_USB_PLUS_EVENTS.len(), 2);
        assert_eq!(
            params,
            NT_USB_PLUS.params.len(),
            "nothing outside the table"
        );
        assert_eq!(NT_USB_PLUS.name, "NT-USB+");
    }

    #[test]
    fn the_nt_usb_plus_has_what_its_own_apps_offer_and_nothing_else() {
        use nv_core::Capability as Cap;
        let m = &NT_USB_PLUS;
        for c in [
            Cap::InputGain,
            Cap::HighPass,
            Cap::NoiseGate,
            Cap::Compressor,
            Cap::Exciter,
            Cap::BassEnhancer,
            Cap::HeadphoneLevel,
        ] {
            assert!(m.has(c), "{c:?}");
        }
        // No mute button, no direct-monitor switch, no monitor mix in Central (W10), no basic tone
        // mode; nothing wireless.
        for c in [
            Cap::Mute,
            Cap::MonitorMix,
            Cap::DirectMonitor,
            Cap::BasicTone,
            Cap::OutputGain,
            Cap::NoiseReduction,
            Cap::ChannelRouting,
        ] {
            assert!(!m.has(c), "{c:?}");
        }
        // Gain and headphones: the ranges the device's own audio controls declare.
        let gain = m.param("input.gain").unwrap();
        assert_eq!(
            gain.kind,
            ParamKind::Range {
                min: 0.0,
                max: 24.0,
                step: 1.0,
                unit: Unit::Db
            }
        );
        assert_eq!(gain.default, Value::Number(10.0));
        let hp = m.param("headphone.level").unwrap();
        assert!(matches!(hp.kind, ParamKind::Range { min, max, .. } if min == -60.0 && max == 0.0));
        assert_eq!(hp.default, Value::Number(-12.0));
        let hpf = m.param("hpf.mode").unwrap();
        assert_eq!(hpf.choices, ["Off", "75 Hz", "100 Hz"]);
        // Its parameters are its own: the PodMic USB's ranges are not borrowed.
        assert_ne!(
            m.param("input.gain").unwrap().kind,
            PODMIC_USB.param("input.gain").unwrap().kind
        );
    }
}
