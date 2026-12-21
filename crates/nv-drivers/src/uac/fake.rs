//! A made-up sound card for tests and `nv-sim`. It holds integer controls in memory and logs every
//! value written; nothing here opens `/dev/snd` or touches a real mixer.

use super::{CardControls, CardOpener, CardRef, IntegerControl, MixerError, UacVolume};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Debug)]
struct Control {
    info: IntegerControl,
    values: Vec<i64>,
}

#[derive(Default)]
struct State {
    controls: BTreeMap<String, Control>,
    writes: Vec<(String, Vec<i64>)>,
    reads: usize,
    fail: Option<MixerError>,
}

/// A made-up sound card. Clones share the same card, so a test keeps one and hands the driver
/// another (the "system slider" in a test is [`set_raw`](Self::set_raw)).
#[derive(Clone, Default)]
pub struct FakeCard(Arc<Mutex<State>>);

impl FakeCard {
    /// A card without controls.
    pub fn new() -> Self {
        Self::default()
    }

    /// A card with `volume`'s control as the tested firmware declares it (one channel), at raw
    /// value `raw`.
    pub fn with_volume(volume: &UacVolume, raw: i64) -> Self {
        let card = Self::new();
        card.add(volume.control, volume.raw_min, volume.raw_max, 1, raw);
        card
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds (or replaces) integer control `name` with `channels` channels, all at `raw`.
    pub fn add(&self, name: &str, min: i64, max: i64, channels: u32, raw: i64) {
        self.state().controls.insert(
            name.to_owned(),
            Control {
                info: IntegerControl { min, max, channels },
                values: vec![raw; channels as usize],
            },
        );
    }

    /// Sets control `name` from outside the driver, as the system's slider does.
    pub fn set_raw(&self, name: &str, raw: i64) {
        if let Some(c) = self.state().controls.get_mut(name) {
            c.values.iter_mut().for_each(|v| *v = raw);
        }
    }

    /// The values of control `name`, if it exists.
    pub fn raw(&self, name: &str) -> Option<Vec<i64>> {
        self.state().controls.get(name).map(|c| c.values.clone())
    }

    /// Every write so far, in order.
    pub fn writes(&self) -> Vec<(String, Vec<i64>)> {
        self.state().writes.clone()
    }

    /// How many reads of values there were.
    pub fn reads(&self) -> usize {
        self.state().reads
    }

    /// Makes the next call fail with `error`.
    pub fn fail_next(&self, error: MixerError) {
        self.state().fail = Some(error);
    }
}

impl CardControls for FakeCard {
    fn integer(&mut self, name: &str) -> Result<IntegerControl, MixerError> {
        let mut s = self.state();
        if let Some(e) = s.fail.take() {
            return Err(e);
        }
        s.controls
            .get(name)
            .map(|c| c.info)
            .ok_or_else(|| MixerError::NoControl(format!("the card has no control {name}")))
    }

    fn read(&mut self, name: &str) -> Result<Vec<i64>, MixerError> {
        let mut s = self.state();
        if let Some(e) = s.fail.take() {
            return Err(e);
        }
        s.reads += 1;
        s.controls
            .get(name)
            .map(|c| c.values.clone())
            .ok_or_else(|| MixerError::NoControl(format!("the card has no control {name}")))
    }

    fn write(&mut self, name: &str, values: &[i64]) -> Result<(), MixerError> {
        let mut s = self.state();
        if let Some(e) = s.fail.take() {
            return Err(e);
        }
        let c = s
            .controls
            .get_mut(name)
            .ok_or_else(|| MixerError::NoControl(format!("the card has no control {name}")))?;
        if values.len() != c.values.len()
            || values
                .iter()
                .any(|v| !(c.info.min..=c.info.max).contains(v))
        {
            // The kernel refuses such a write (EINVAL); the fake does too.
            return Err(MixerError::Failed(format!(
                "invalid values {values:?} for {name}"
            )));
        }
        c.values = values.to_vec();
        s.writes.push((name.to_owned(), values.to_vec()));
        Ok(())
    }
}

/// Opens [`FakeCard`]s and remembers which card numbers were asked for.
#[derive(Clone, Default)]
pub struct FakeOpener {
    card: FakeCard,
    opened: Arc<Mutex<Vec<u32>>>,
}

impl FakeOpener {
    /// An opener that hands out `card` for any card number.
    pub fn new(card: FakeCard) -> Self {
        FakeOpener {
            card,
            opened: Arc::default(),
        }
    }

    /// The card numbers opened so far, in order.
    pub fn opened(&self) -> Vec<u32> {
        self.opened
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl CardOpener for FakeOpener {
    fn open(&mut self, card: &CardRef) -> Result<Box<dyn CardControls>, MixerError> {
        self.opened
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(card.number);
        Ok(Box::new(self.card.clone()))
    }
}
