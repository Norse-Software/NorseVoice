//! USB audio volumes (gain) through the kernel's ALSA control interface: what `amixer -c N cget`
//! and `cset` do, and nothing else.
//!
//! On the PodMic USB and the NT-USB+, gain is not a HID report: it is the volume of feature unit 2
//! of the standard USB audio interface. The kernel's `snd-usb-audio` driver owns that interface and
//! offers the volume as the mixer control `Mic Capture Volume` of the microphone's sound card. The
//! system's own volume slider (PipeWire) moves the same control, so PipeWire follows a change made
//! here, and we follow PipeWire's when we read.
//!
//! What this module never does: claim, detach or reset the audio interface, send USB control
//! transfers of its own, or use hidraw for gain. It only asks the kernel's ALSA control device of
//! the microphone's own card (`/dev/snd/controlC<N>`) to read or set one control, the way any
//! mixer does. The audio stream is not interrupted (checked by hand on both microphones,
//! 20 Dec 2026).
//!
//! # Finding the card
//!
//! Never by name. The card is the one sysfs shows below the same USB device as the bound HID
//! control node: `<usb device>/<port>:<config>.<interface>/sound/card<N>`. The USB device is found
//! again from the node each time a card is opened, and must still be the RØDE device in the same
//! port with the model's product id. Two microphones are two USB devices, so each gets its own
//! card. More than one card below one device is refused, not guessed.
//!
//! # Finding the control
//!
//! By name, on the mixer interface, index 0 (`Mic Capture Volume`), as an integer control whose
//! range must be exactly the one we saw on the tested firmware ([`UacVolume`]); anything else is
//! refused before a value is read or written. dB and raw steps are mapped per model, rounded to
//! whole steps.
//!
//! # The seam
//!
//! [`CardControls`] is one card's control interface and [`CardOpener`] opens one. The real ones
//! ([`system`]) use alsa-lib through the `alsa` crate (the workspace forbids unsafe code of our
//! own, so there are no ioctls here). [`fake`] is a made-up card for tests and `nv-sim`: no test
//! opens `/dev/snd` or a real device.

pub mod fake;
pub mod system;
#[cfg(test)]
mod tests;

use crate::{Driver, DriverError};
use norse_rustguard::Feature;
use nv_core::{DeviceModel, ParamSpec, Value};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// The name of the gain control on the PodMic USB and the NT-USB+.
pub const MIC_CAPTURE_VOLUME: &str = "Mic Capture Volume";

/// Why a sound card control could not be used. The text is for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MixerError {
    /// sysfs shows no sound card for the device (yet: the kernel adds it a moment after the
    /// device, or the audio driver is not loaded).
    NoCard,
    /// More than one sound card below one USB device; none is used.
    AmbiguousCard(Vec<u32>),
    /// The USB device is not the one the driver was bound to any more.
    NotTheDevice(String),
    /// The card has no such control.
    NoControl(String),
    /// The control is not what we tested (another type or range); left alone.
    Mismatch(String),
    /// This user may not open the card's control device.
    NoPermission(String),
    /// Opening, reading or writing failed.
    Failed(String),
}

impl fmt::Display for MixerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MixerError::NoCard => f.write_str(
                "the system shows no sound card for this microphone (the kernel's USB audio \
                 driver may still be starting); try again in a moment",
            ),
            MixerError::AmbiguousCard(cards) => write!(
                f,
                "the microphone has more than one sound card ({}), so none is used",
                cards
                    .iter()
                    .map(|c| format!("card {c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            MixerError::NotTheDevice(why) => write!(
                f,
                "the microphone is no longer where it was ({why}); unplug it and plug it in again"
            ),
            MixerError::NoControl(why)
            | MixerError::Mismatch(why)
            | MixerError::NoPermission(why)
            | MixerError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for MixerError {}

/// An integer control as the card declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntegerControl {
    /// The lowest raw value.
    pub min: i64,
    /// The highest raw value.
    pub max: i64,
    /// How many values it has (one per channel).
    pub channels: u32,
}

/// The ALSA control interface of one sound card: what `amixer -c N` uses. Every control is named
/// on the mixer interface, index 0.
pub trait CardControls: Send {
    /// The integer control `name`: its range and channels. An error when there is none, or it is
    /// not an integer control.
    fn integer(&mut self, name: &str) -> Result<IntegerControl, MixerError>;
    /// The values of integer control `name`, one per channel (`cget`).
    fn read(&mut self, name: &str) -> Result<Vec<i64>, MixerError>;
    /// Sets integer control `name`, one value per channel (`cset`).
    fn write(&mut self, name: &str, values: &[i64]) -> Result<(), MixerError>;
}

/// A sound card found in sysfs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardRef {
    /// The card number (`N` in `/dev/snd/controlC<N>`).
    pub number: u32,
    /// Its folder in sysfs (`…/<port>:1.0/sound/card<N>`), with links resolved.
    pub sysfs: PathBuf,
}

/// Opens the control interface of a sound card.
pub trait CardOpener: Send {
    /// Opens `card`'s control interface.
    fn open(&mut self, card: &CardRef) -> Result<Box<dyn CardControls>, MixerError>;
}

/// The sound card of the USB device `usb_dir` (a sysfs USB device folder named after its port):
/// the one `card<N>` in a `sound` folder of one of its own interfaces. Reads sysfs only.
pub fn card_of(usb_dir: &Path) -> Result<CardRef, MixerError> {
    let port = usb_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(MixerError::NoCard)?;
    let prefix = format!("{port}:");
    let mut cards: Vec<CardRef> = Vec::new();
    let Ok(entries) = fs::read_dir(usb_dir) else {
        return Err(MixerError::NoCard);
    };
    for intf in entries.filter_map(Result::ok) {
        let is_intf = intf
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(&prefix));
        if !is_intf {
            continue;
        }
        let Ok(sound) = fs::read_dir(intf.path().join("sound")) else {
            continue;
        };
        for card in sound.filter_map(Result::ok) {
            let number = card
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("card"))
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse::<u32>().ok());
            let (Some(number), Ok(sysfs)) = (number, fs::canonicalize(card.path())) else {
                continue;
            };
            if !cards.iter().any(|c| c.number == number) {
                cards.push(CardRef { number, sysfs });
            }
        }
    }
    cards.sort_by_key(|c| c.number);
    match cards.len() {
        0 => Err(MixerError::NoCard),
        1 => Ok(cards.remove(0)),
        _ => Err(MixerError::AmbiguousCard(
            cards.iter().map(|c| c.number).collect(),
        )),
    }
}

/// One parameter that is an integer volume control of the microphone's sound card, with the raw
/// range seen on the tested firmware and its dB mapping: dB = `db_at_min` + raw × `db_per_step`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UacVolume {
    /// The parameter id (`input.gain`).
    pub param: &'static str,
    /// The control's name on the mixer interface.
    pub control: &'static str,
    /// The lowest raw value the control must declare.
    pub raw_min: i64,
    /// The highest raw value the control must declare.
    pub raw_max: i64,
    /// dB at `raw_min`.
    pub db_at_min: f32,
    /// dB per raw step.
    pub db_per_step: f32,
}

impl UacVolume {
    /// The dB value of raw value `raw`.
    pub fn db(&self, raw: i64) -> f32 {
        self.db_at_min + (raw - self.raw_min) as f32 * self.db_per_step
    }

    /// The raw value nearest to `db`, or `None` outside the range.
    pub fn raw(&self, db: f32) -> Option<i64> {
        if !db.is_finite() {
            return None;
        }
        let raw = self.raw_min + ((db - self.db_at_min) / self.db_per_step).round() as i64;
        (self.raw_min..=self.raw_max).contains(&raw).then_some(raw)
    }

    /// The dB value a write of `db` really sets (the nearest whole step).
    pub fn quantize(&self, db: f32) -> f32 {
        self.raw(db).map_or(db, |r| self.db(r))
    }

    /// The control as the card declares it, when it is exactly the one we tested.
    fn checked(&self, card: &mut dyn CardControls) -> Result<IntegerControl, MixerError> {
        let c = card.integer(self.control)?;
        if c.min != self.raw_min || c.max != self.raw_max || c.channels == 0 {
            return Err(MixerError::Mismatch(format!(
                "the microphone's {} runs from {} to {} ({} channels), not {} to {} as on the \
                 firmware Norse Voice has tested, so it is left alone",
                self.control, c.min, c.max, c.channels, self.raw_min, self.raw_max
            )));
        }
        Ok(c)
    }

    /// Reads the value in dB (the first channel; these microphones have one).
    pub fn read(&self, card: &mut dyn CardControls) -> Result<f32, MixerError> {
        self.checked(card)?;
        let values = card.read(self.control)?;
        let raw = *values.first().ok_or_else(|| {
            MixerError::Failed(format!("the card gave no value for {}", self.control))
        })?;
        if !(self.raw_min..=self.raw_max).contains(&raw) {
            return Err(MixerError::Mismatch(format!(
                "the card reports {raw} for {}, outside {} to {}",
                self.control, self.raw_min, self.raw_max
            )));
        }
        Ok(self.db(raw))
    }

    /// Sets the value to the whole step nearest `db`, on every channel.
    pub fn write(&self, card: &mut dyn CardControls, db: f32) -> Result<(), MixerError> {
        let raw = self.raw(db).ok_or_else(|| {
            MixerError::Mismatch(format!(
                "{db} dB is outside {} to {} dB",
                self.db(self.raw_min),
                self.db(self.raw_max)
            ))
        })?;
        let c = self.checked(card)?;
        card.write(self.control, &vec![raw; c.channels as usize])
    }
}

/// The volume for `param` in `volumes`, if it is one.
pub fn volume_for<'a>(volumes: &'a [UacVolume], param: &str) -> Option<&'a UacVolume> {
    volumes.iter().find(|v| v.param == param)
}

/// The microphone's sound card, found again through sysfs from the bound HID node and opened on
/// first use. A failure closes it, so the next use finds it again.
struct Card {
    node: crate::hidraw::HidrawNode,
    product: Option<u16>,
    opener: Box<dyn CardOpener>,
    open: Option<Box<dyn CardControls>>,
}

impl Card {
    fn locate(&self) -> Result<CardRef, MixerError> {
        let (usb_dir, product) = crate::hidraw::usb_device_dir(&self.node).ok_or_else(|| {
            MixerError::NotTheDevice(format!("nothing RØDE in USB port {}", self.node.port))
        })?;
        if product.is_none() || product != self.product {
            return Err(MixerError::NotTheDevice("another product id".into()));
        }
        let card = card_of(&usb_dir)?;
        // Below that USB device, by construction; checked once more with links resolved.
        let usb = fs::canonicalize(&usb_dir).map_err(|e| MixerError::Failed(e.to_string()))?;
        if !card.sysfs.starts_with(&usb) {
            return Err(MixerError::NotTheDevice(format!(
                "card {} is not below the microphone",
                card.number
            )));
        }
        Ok(card)
    }

    fn with<R>(
        &mut self,
        f: impl FnOnce(&mut dyn CardControls) -> Result<R, MixerError>,
    ) -> Result<R, MixerError> {
        if self.open.is_none() {
            let card = self.locate()?;
            self.open = Some(self.opener.open(&card)?);
        }
        let Some(open) = self.open.as_mut() else {
            return Err(MixerError::NoCard);
        };
        let r = f(open.as_mut());
        if r.is_err() {
            self.open = None;
        }
        r
    }
}

/// A driver whose USB audio volumes ([`UacVolume`]) go to the microphone's sound card, and
/// everything else to the HID driver inside it. The safety layer ([`Device`](crate::Device)) sees
/// one driver: verification, firmware, sentinel and read-back apply to gain as to any setting.
pub struct UacDriver {
    inner: Box<dyn Driver>,
    volumes: &'static [UacVolume],
    card: Card,
    feature: Feature,
}

impl UacDriver {
    /// Wraps `inner` (the HID driver bound to `node`) so that `volumes` go to the sound card of
    /// the same USB device, opened through `opener`. Opens nothing yet.
    pub fn new(
        inner: Box<dyn Driver>,
        volumes: &'static [UacVolume],
        node: &crate::hidraw::HidrawNode,
        opener: Box<dyn CardOpener>,
        feature: Feature,
    ) -> Self {
        let product = inner.model().usb.product;
        UacDriver {
            inner,
            volumes,
            card: Card {
                node: node.clone(),
                product,
                opener,
                open: None,
            },
            feature,
        }
    }

    fn enabled(&self) -> Result<(), DriverError> {
        if self.feature.is_enabled() {
            return Ok(());
        }
        let name = self.inner.model().name;
        Err(DriverError(match self.feature.reason() {
            Some(r) => format!("the {name} driver is switched off: {r}"),
            None => format!("the {name} driver is switched off"),
        }))
    }
}

fn number(param: &ParamSpec, value: Value) -> Result<f32, DriverError> {
    match value {
        Value::Number(n) => Ok(n),
        other => Err(DriverError(format!(
            "{} is a number, not {other}",
            param.id
        ))),
    }
}

impl Driver for UacDriver {
    fn model(&self) -> &'static DeviceModel {
        self.inner.model()
    }

    fn firmware(&self) -> Option<String> {
        self.inner.firmware()
    }

    fn is_simulated(&self) -> bool {
        false
    }

    fn read(&mut self, param: &ParamSpec) -> Result<Value, DriverError> {
        let Some(v) = volume_for(self.volumes, param.id).copied() else {
            return self.inner.read(param);
        };
        self.enabled()?;
        self.card
            .with(|card| v.read(card))
            .map(Value::Number)
            .map_err(|e| DriverError(e.to_string()))
    }

    fn write(&mut self, param: &ParamSpec, value: Value) -> Result<(), DriverError> {
        let Some(v) = volume_for(self.volumes, param.id).copied() else {
            return self.inner.write(param, value);
        };
        let db = number(param, value)?;
        self.enabled()?;
        self.card
            .with(|card| v.write(card, db))
            .map_err(|e| DriverError(e.to_string()))
    }

    fn watched(&self) -> &'static [&'static str] {
        self.inner.watched()
    }

    fn write_path(&self, param: &ParamSpec) -> Result<(), DriverError> {
        match volume_for(self.volumes, param.id) {
            Some(_) => Ok(()),
            None => self.inner.write_path(param),
        }
    }

    fn quantize(&self, param: &ParamSpec, value: Value) -> Value {
        match (volume_for(self.volumes, param.id), value) {
            (Some(v), Value::Number(n)) => Value::Number(v.quantize(n)),
            _ => self.inner.quantize(param, value),
        }
    }
}
