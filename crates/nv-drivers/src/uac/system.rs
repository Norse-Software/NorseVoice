//! The real sound card controls: alsa-lib's control interface on `hw:<N>`, through the `alsa`
//! crate (its safe wrappers; the workspace forbids unsafe code of our own). This is what
//! `amixer -c N cget` and `cset` do: open the card's control device, find a control by name, read
//! or write its values. No PCM is opened, no USB transfer is sent by us, and the audio interface
//! is never claimed, detached or reset.
//!
//! Tests never use this: they use [`fake`](super::fake). As a second fence, [`AlsaOpener`] only
//! opens a card whose sysfs folder is in the real `/sys/devices`, so a test's made-up sysfs tree
//! can never lead to a real card.

use super::{CardControls, CardOpener, CardRef, IntegerControl, MixerError};
use alsa::ctl::{ElemId, ElemIface, ElemType};
use alsa::hctl::HCtl;
use alsa::mixer::{Mixer, SelemId};
use std::ffi::CString;
use std::path::Path;

/// The only place a real card may be: below the real sysfs device tree.
const SYSFS_DEVICES: &str = "/sys/devices/";

/// The kernel's USB audio driver, as the card names its driver.
const USB_AUDIO: &str = "USB-Audio";

/// Opens real sound cards (`hw:<N>`).
#[derive(Clone, Copy, Debug, Default)]
pub struct AlsaOpener;

/// What a failed alsa-lib call means for people.
fn failed(card: u32, e: &alsa::Error) -> MixerError {
    let errno = e.errno().abs();
    let denied = [rustix::io::Errno::ACCESS, rustix::io::Errno::PERM]
        .iter()
        .any(|x| x.raw_os_error() == errno);
    if denied {
        MixerError::NoPermission(format!(
            "this user may not open /dev/snd/controlC{card} (the microphone's sound card \
             controls); log in at the computer itself, or add the user to the audio group and \
             log in again"
        ))
    } else {
        MixerError::Failed(format!("sound card {card}: {e}"))
    }
}

impl CardOpener for AlsaOpener {
    fn open(&mut self, card: &CardRef) -> Result<Box<dyn CardControls>, MixerError> {
        if !card.sysfs.starts_with(Path::new(SYSFS_DEVICES)) {
            return Err(MixerError::NotTheDevice(format!(
                "{} is not a sound card of this computer",
                card.sysfs.display()
            )));
        }
        let name = format!("hw:{}", card.number);
        let n = card.number;
        // The card must be the kernel's USB audio driver's, as sysfs said.
        let ctl = alsa::Ctl::new(&name, false).map_err(|e| failed(n, &e))?;
        let info = ctl.card_info().map_err(|e| failed(n, &e))?;
        let driver = info.get_driver().map_err(|e| failed(n, &e))?;
        if driver != USB_AUDIO {
            return Err(MixerError::NotTheDevice(format!(
                "card {n} is run by {driver}, not the USB audio driver"
            )));
        }
        drop(ctl);
        let hctl = HCtl::new(&name, false).map_err(|e| failed(n, &e))?;
        hctl.load().map_err(|e| failed(n, &e))?;
        Ok(Box::new(AlsaCard { number: n, hctl }))
    }
}

/// One open card.
struct AlsaCard {
    number: u32,
    hctl: HCtl,
}

impl AlsaCard {
    fn id(&self, name: &str) -> Result<ElemId, MixerError> {
        let cname = CString::new(name)
            .map_err(|_| MixerError::NoControl(format!("{name:?} is not a control name")))?;
        let mut id = ElemId::new(ElemIface::Mixer);
        id.set_name(&cname);
        id.set_index(0);
        Ok(id)
    }

    fn missing(&self, name: &str) -> MixerError {
        MixerError::NoControl(format!("sound card {} has no control {name}", self.number))
    }

    /// The range of capture volume `name` (`<X> Capture Volume`), from alsa-lib's simple mixer
    /// element `<X>`: the alsa crate does not give an integer control's range on the control
    /// interface itself. Only the range is taken from there.
    fn range(&self, name: &str) -> Result<(i64, i64), MixerError> {
        let selem = name
            .strip_suffix(" Capture Volume")
            .ok_or_else(|| self.missing(name))?;
        let mixer = Mixer::new(&format!("hw:{}", self.number), false)
            .map_err(|e| failed(self.number, &e))?;
        let s = mixer
            .find_selem(&SelemId::new(selem, 0))
            .filter(|s| s.has_capture_volume())
            .ok_or_else(|| self.missing(name))?;
        Ok(s.get_capture_volume_range())
    }
}

impl CardControls for AlsaCard {
    fn integer(&mut self, name: &str) -> Result<IntegerControl, MixerError> {
        let id = self.id(name)?;
        let elem = self.hctl.find_elem(&id).ok_or_else(|| self.missing(name))?;
        let info = elem.info().map_err(|e| failed(self.number, &e))?;
        if info.get_type() != ElemType::Integer {
            return Err(MixerError::Mismatch(format!(
                "{name} on sound card {} is not an integer control",
                self.number
            )));
        }
        let channels = info.get_count();
        let (min, max) = self.range(name)?;
        Ok(IntegerControl { min, max, channels })
    }

    fn read(&mut self, name: &str) -> Result<Vec<i64>, MixerError> {
        let id = self.id(name)?;
        let elem = self.hctl.find_elem(&id).ok_or_else(|| self.missing(name))?;
        let count = elem
            .info()
            .map_err(|e| failed(self.number, &e))?
            .get_count();
        let value = elem.read().map_err(|e| failed(self.number, &e))?;
        (0..count)
            .map(|i| {
                value
                    .get_integer(i)
                    .map(i64::from)
                    .ok_or_else(|| MixerError::Mismatch(format!("{name} has no integer value {i}")))
            })
            .collect()
    }

    fn write(&mut self, name: &str, values: &[i64]) -> Result<(), MixerError> {
        let id = self.id(name)?;
        let elem = self.hctl.find_elem(&id).ok_or_else(|| self.missing(name))?;
        // The value as it is now (right type, count and id), with ours in it: as `cset` does.
        let mut value = elem.read().map_err(|e| failed(self.number, &e))?;
        for (i, v) in values.iter().enumerate() {
            let v = i32::try_from(*v)
                .map_err(|_| MixerError::Mismatch(format!("{v} does not fit {name}")))?;
            let i = u32::try_from(i).map_err(|_| MixerError::Mismatch("too many values".into()))?;
            value
                .set_integer(i, v)
                .ok_or_else(|| MixerError::Mismatch(format!("{name} has no integer value {i}")))?;
        }
        elem.write(&value)
            .map(|_| ())
            .map_err(|e| failed(self.number, &e))
    }
}
