//! The device model of Norse Voice.
//!
//! A device model ([`DeviceModel`]) lists what a device can do as [`Capability`]s and the
//! parameters ([`ParamSpec`]) behind them. Every parameter carries a [`Verification`] status:
//! nothing is written to real hardware before we have seen it in our own USB captures and checked
//! it on Linux (CONTRIBUTING.md). The model holds no I/O; drivers live in `nv-drivers`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Something a device can do. Each capability is a Norse RustGuard feature (D4): the panel only
/// shows, and the service only touches, capabilities the connected device has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    /// Input gain (on the PodMic USB a USB Audio volume control).
    InputGain,
    /// Mute the microphone.
    Mute,
    /// The fixed high-pass filter.
    HighPass,
    /// Noise gate.
    NoiseGate,
    /// Compressor.
    Compressor,
    /// Harmonic exciter.
    Exciter,
    /// Bass enhancer.
    BassEnhancer,
    /// The three "basic mode" tone controls (depth, sparkle, punch).
    BasicTone,
    /// Direct (zero-latency) headphone monitoring.
    DirectMonitor,
    /// The mix between microphone and computer in the headphones.
    MonitorMix,
    /// Headphone level.
    HeadphoneLevel,
    /// Output level of a wireless receiver.
    OutputGain,
    /// Noise reduction in a wireless transmitter.
    NoiseReduction,
    /// Merged or split channels on a wireless receiver.
    ChannelRouting,
}

impl Capability {
    /// Every capability, in the order the panel shows them.
    pub const ALL: [Capability; 14] = [
        Capability::InputGain,
        Capability::Mute,
        Capability::HighPass,
        Capability::NoiseGate,
        Capability::Compressor,
        Capability::Exciter,
        Capability::BassEnhancer,
        Capability::BasicTone,
        Capability::DirectMonitor,
        Capability::MonitorMix,
        Capability::HeadphoneLevel,
        Capability::OutputGain,
        Capability::NoiseReduction,
        Capability::ChannelRouting,
    ];

    /// Stable key, used as the RustGuard feature id and fact key (`cap.<key>`).
    pub const fn key(self) -> &'static str {
        match self {
            Capability::InputGain => "cap.input-gain",
            Capability::Mute => "cap.mute",
            Capability::HighPass => "cap.high-pass",
            Capability::NoiseGate => "cap.noise-gate",
            Capability::Compressor => "cap.compressor",
            Capability::Exciter => "cap.exciter",
            Capability::BassEnhancer => "cap.bass-enhancer",
            Capability::BasicTone => "cap.basic-tone",
            Capability::DirectMonitor => "cap.direct-monitor",
            Capability::MonitorMix => "cap.monitor-mix",
            Capability::HeadphoneLevel => "cap.headphone-level",
            Capability::OutputGain => "cap.output-gain",
            Capability::NoiseReduction => "cap.noise-reduction",
            Capability::ChannelRouting => "cap.channel-routing",
        }
    }

    /// Plain English name for the user interface.
    pub const fn label(self) -> &'static str {
        match self {
            Capability::InputGain => "Input gain",
            Capability::Mute => "Mute",
            Capability::HighPass => "High-pass",
            Capability::NoiseGate => "Noise gate",
            Capability::Compressor => "Compressor",
            Capability::Exciter => "Exciter",
            Capability::BassEnhancer => "Bass",
            Capability::BasicTone => "Tone",
            Capability::DirectMonitor => "Direct monitoring",
            Capability::MonitorMix => "Monitor mix",
            Capability::HeadphoneLevel => "Headphones",
            Capability::OutputGain => "Output level",
            Capability::NoiseReduction => "Noise reduction",
            Capability::ChannelRouting => "Channels",
        }
    }

    /// One sentence for RustGuard's log and the tooltip.
    pub const fn explain(self) -> &'static str {
        match self {
            Capability::InputGain => "Sets the microphone's input gain",
            Capability::Mute => "Mutes the microphone",
            Capability::HighPass => "Switches the high-pass filter that removes rumble",
            Capability::NoiseGate => "Controls the noise gate that silences the mic between words",
            Capability::Compressor => {
                "Controls the compressor that evens out loud and quiet speech"
            }
            Capability::Exciter => "Controls the exciter that adds clarity",
            Capability::BassEnhancer => "Controls the bass enhancer that adds warmth",
            Capability::BasicTone => "Sets depth, sparkle and punch in basic mode",
            Capability::DirectMonitor => "Switches direct headphone monitoring",
            Capability::MonitorMix => "Sets the mix of mic and computer in the headphones",
            Capability::HeadphoneLevel => "Sets the headphone level",
            Capability::OutputGain => "Sets the output level of the wireless receiver",
            Capability::NoiseReduction => "Switches noise reduction in a transmitter",
            Capability::ChannelRouting => "Chooses merged or split channels on the receiver",
        }
    }
}

/// How far a parameter is verified against our own captures (CONTRIBUTING.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verification {
    /// Known only from other people's work or a guess. Never read or written on real hardware.
    Unverified,
    /// Seen in our own captures and read back on Linux; still never written.
    ReadVerified,
    /// Written and read back on Linux, on the firmware versions listed in the driver.
    WriteVerified,
}

impl Verification {
    /// True when the parameter may be written to real hardware.
    pub fn may_write(self) -> bool {
        self == Verification::WriteVerified
    }

    /// True when the parameter may be read from real hardware.
    pub fn may_read(self) -> bool {
        self >= Verification::ReadVerified
    }
}

/// What kind of value a parameter takes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum ParamKind {
    /// On or off.
    Toggle,
    /// A number in `min..=max`, moved in `step`s.
    Range {
        /// Lowest value.
        min: f32,
        /// Highest value.
        max: f32,
        /// Smallest change.
        step: f32,
        /// Unit shown after the number.
        unit: Unit,
    },
    /// One of a fixed list of choices (indices into [`ParamSpec::choices`]).
    Choice,
}

/// Units shown in the interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unit {
    /// Decibels.
    Db,
    /// Percent.
    Percent,
    /// Hertz.
    Hz,
    /// Milliseconds.
    Ms,
    /// A ratio (compressor), shown as `n:1`.
    Ratio,
    /// No unit.
    None,
}

impl Unit {
    /// The suffix after a number.
    pub const fn suffix(self) -> &'static str {
        match self {
            Unit::Db => " dB",
            Unit::Percent => " %",
            Unit::Hz => " Hz",
            Unit::Ms => " ms",
            Unit::Ratio => ":1",
            Unit::None => "",
        }
    }
}

/// A parameter value.
///
/// Untagged in JSON and TOML: `true`, `1` (a choice: integers without a fraction) and `40.0` (a
/// number: always written with a fraction). The order of the variants is what makes this work. A
/// hand-written file may still say `gain = 42`; [`ParamSpec::normalize`] turns such values into
/// the kind the parameter takes, and every write goes through it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    /// For [`ParamKind::Toggle`].
    Bool(bool),
    /// For [`ParamKind::Choice`]: the index of the choice.
    Choice(u8),
    /// For [`ParamKind::Range`].
    Number(f32),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Bool(true) => f.write_str("on"),
            Value::Bool(false) => f.write_str("off"),
            Value::Number(n) => write!(f, "{n}"),
            Value::Choice(c) => write!(f, "#{c}"),
        }
    }
}

/// One parameter of a device model.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ParamSpec {
    /// Stable id, also the key in profile files (for example `"compressor.amount"`).
    pub id: &'static str,
    /// The capability this parameter belongs to.
    pub capability: Capability,
    /// Label in the interface.
    pub label: &'static str,
    /// Kind and range.
    pub kind: ParamKind,
    /// Value used by the simulated device and as the profile default.
    pub default: Value,
    /// Names of the choices for [`ParamKind::Choice`].
    pub choices: &'static [&'static str],
    /// How far we have verified this parameter.
    pub verification: Verification,
}

/// Something a device reports by itself (a button press, for example), not a setting. Like a
/// parameter it carries a [`Verification`]; nothing acts on an `Unverified` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct EventSpec {
    /// Stable id (`"wheel.press"`).
    pub id: &'static str,
    /// Name for people.
    pub label: &'static str,
    /// How far we have verified it.
    pub verification: Verification,
}

/// Why a value does not fit a parameter.
#[derive(Clone, Debug, PartialEq)]
pub enum ValueError {
    /// Wrong kind of value (a number for a toggle, ...).
    WrongKind,
    /// Outside the range.
    OutOfRange {
        /// The value that was given.
        value: f32,
        /// Lowest allowed.
        min: f32,
        /// Highest allowed.
        max: f32,
    },
    /// Not a known choice.
    NoSuchChoice(u8),
    /// Not a number (NaN or infinite).
    NotANumber,
}

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValueError::WrongKind => f.write_str("this setting takes another kind of value"),
            ValueError::OutOfRange { value, min, max } => {
                write!(f, "{value} is outside {min} to {max}")
            }
            ValueError::NoSuchChoice(c) => write!(f, "choice {c} does not exist"),
            ValueError::NotANumber => f.write_str("the value is not a number"),
        }
    }
}

impl std::error::Error for ValueError {}

impl ParamSpec {
    /// Turns a value of the wrong but obvious kind into the kind this parameter takes: a whole
    /// number for a choice becomes that choice, a choice index for a range becomes that number.
    /// Anything else is returned unchanged (and [`check`](Self::check) refuses it).
    pub fn normalize(&self, value: Value) -> Value {
        match (self.kind, value) {
            (ParamKind::Choice, Value::Number(n))
                if n.fract() == 0.0 && (0.0..=255.0).contains(&n) =>
            {
                Value::Choice(n as u8)
            }
            (ParamKind::Range { .. }, Value::Choice(c)) => Value::Number(f32::from(c)),
            _ => value,
        }
    }

    /// Checks that `value` fits this parameter. Never clamps: a value that does not fit is refused.
    pub fn check(&self, value: Value) -> Result<(), ValueError> {
        match (self.kind, value) {
            (ParamKind::Toggle, Value::Bool(_)) => Ok(()),
            (ParamKind::Range { min, max, .. }, Value::Number(n)) => {
                if !n.is_finite() {
                    Err(ValueError::NotANumber)
                } else if n < min || n > max {
                    Err(ValueError::OutOfRange { value: n, min, max })
                } else {
                    Ok(())
                }
            }
            (ParamKind::Choice, Value::Choice(c)) => {
                if usize::from(c) < self.choices.len() {
                    Ok(())
                } else {
                    Err(ValueError::NoSuchChoice(c))
                }
            }
            _ => Err(ValueError::WrongKind),
        }
    }
}

/// How a device is found on the USB bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct UsbMatch {
    /// USB vendor id.
    pub vendor: u16,
    /// USB product id, or `None` while we have not seen the device ourselves.
    pub product: Option<u16>,
}

/// A kind of device Norse Voice knows.
#[derive(Debug, PartialEq, Serialize)]
pub struct DeviceModel {
    /// Stable key (`"podmic-usb"`), used in profiles and on the command line.
    pub key: &'static str,
    /// Name shown in the interface.
    pub name: &'static str,
    /// How it is found on the bus.
    pub usb: UsbMatch,
    /// Firmware versions (`bcdDevice`, as `major.minor.patch`) we have our own captures from.
    /// Real hardware is written to only on these.
    pub verified_firmware: &'static [&'static str],
    /// Every parameter.
    pub params: &'static [ParamSpec],
    /// Whether the device keeps its settings itself after it is unplugged, as our own captures
    /// show (D13).
    pub memory: Memory,
}

/// Does a device keep its settings itself (D13)?
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Memory {
    /// Not captured yet: we do not know.
    Unknown,
    /// It keeps the last settings by itself, with no save command (case 1 in D13).
    Keeps,
    /// It keeps a change only in its working memory until a save command that Norse Voice never
    /// sends (case 2 in D13): unplugged, it goes back to the settings it has saved. Norse Voice
    /// keeps the person's settings on this computer instead and puts them back when the device
    /// connects (D17.50).
    UntilUnplugged,
}

impl DeviceModel {
    /// The capabilities of this model, each once, in [`Capability::ALL`] order.
    pub fn capabilities(&self) -> Vec<Capability> {
        Capability::ALL
            .into_iter()
            .filter(|c| self.params.iter().any(|p| p.capability == *c))
            .collect()
    }

    /// The parameter with this id.
    pub fn param(&self, id: &str) -> Option<&'static ParamSpec> {
        self.params.iter().find(|p| p.id == id)
    }

    /// True when this model has the capability.
    pub fn has(&self, cap: Capability) -> bool {
        self.params.iter().any(|p| p.capability == cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAIN: ParamSpec = ParamSpec {
        id: "input.gain",
        capability: Capability::InputGain,
        label: "Gain",
        kind: ParamKind::Range {
            min: 0.0,
            max: 60.0,
            step: 0.5,
            unit: Unit::Db,
        },
        default: Value::Number(30.0),
        choices: &[],
        verification: Verification::Unverified,
    };

    #[test]
    fn values_outside_the_range_are_refused_not_clamped() {
        assert!(GAIN.check(Value::Number(60.0)).is_ok());
        assert!(matches!(
            GAIN.check(Value::Number(60.5)),
            Err(ValueError::OutOfRange { .. })
        ));
        assert_eq!(
            GAIN.check(Value::Number(f32::NAN)),
            Err(ValueError::NotANumber)
        );
        assert_eq!(GAIN.check(Value::Bool(true)), Err(ValueError::WrongKind));
    }

    #[test]
    fn integers_read_as_choices_and_fractions_as_numbers() {
        let v: Value = serde_json_like("1");
        assert_eq!(v, Value::Choice(1));
        assert_eq!(serde_json_like::<Value>("40.5"), Value::Number(40.5));
        assert_eq!(GAIN.normalize(Value::Choice(42)), Value::Number(42.0));
        assert!(GAIN.check(GAIN.normalize(Value::Choice(42))).is_ok());
    }

    /// Minimal untagged parse without pulling serde_json into nv-core: the same rules serde uses.
    fn serde_json_like<T: for<'de> Deserialize<'de>>(s: &str) -> T {
        use serde::de::IntoDeserializer;
        use serde::de::value::Error;
        if let Ok(i) = s.parse::<u64>() {
            T::deserialize(IntoDeserializer::<Error>::into_deserializer(i)).unwrap()
        } else {
            let f: f64 = s.parse().unwrap();
            T::deserialize(IntoDeserializer::<Error>::into_deserializer(f)).unwrap()
        }
    }

    #[test]
    fn only_write_verified_may_write() {
        assert!(!Verification::Unverified.may_write());
        assert!(!Verification::ReadVerified.may_write());
        assert!(Verification::WriteVerified.may_write());
        assert!(!Verification::Unverified.may_read());
    }

    #[test]
    fn capability_keys_are_unique() {
        let mut keys: Vec<_> = Capability::ALL.iter().map(|c| c.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), Capability::ALL.len());
    }
}
