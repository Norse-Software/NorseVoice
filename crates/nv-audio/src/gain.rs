//! Following a microphone's gain when it is an ordinary USB audio volume, not a HID setting.
//!
//! On the PodMic USB and the NT-USB+, gain is the capture volume of the USB audio interface
//! (`Mic Capture Volume` on the microphone's sound card). Reading and setting it is done in
//! `nv_drivers::uac`, through the safety layer, on the same ALSA control the system's slider
//! (PipeWire) moves, so the two always agree. This module is a seam for *following* outside
//! changes without polling, and has no backend yet: the service reads gain when a client asks.
//!
//! * [`VolumeSource`] reads the value and **blocks** until the system reports a change. There is
//!   no polling: a real source would wait on PipeWire's events for the device (or ALSA control
//!   events), and cost nothing while nobody moves the slider (CONTRIBUTING.md).
//! * It has no way to write: writes go through `nv_drivers::uac`.
//! * [`VolumeFollower`] turns a source into "tell me when it really changed".
//! * [`FakeVolume`] is a made-up device for tests: nothing here touches a real mixer.

use crate::backend::AudioError;
use std::sync::mpsc;

/// One reading of a capture volume, as the system reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureVolume {
    /// The system's volume, `0.0..=1.0` (what its slider shows).
    pub volume: f32,
    /// The same in dB, when the control declares a dB range (the PodMic's gain is expected to:
    /// 22 to 63 dB is a hypothesis until capture L2).
    pub db: Option<f32>,
    /// Muted by the system (not the microphone's own mute, which is a HID setting).
    pub muted: bool,
}

/// Where a capture volume comes from. Read only, on purpose: see the module documentation.
pub trait VolumeSource: Send {
    /// The value now.
    fn current(&mut self) -> Result<CaptureVolume, AudioError>;
    /// Blocks until the system reports a change, and returns the new value. `Ok(None)` when the
    /// device went away (the follower stops). Never wakes on a timer.
    fn wait_change(&mut self) -> Result<Option<CaptureVolume>, AudioError>;
}

/// Follows a [`VolumeSource`]: reports the first value, then every value that differs from the
/// last one reported. Events that change nothing (a write of the same value, a change to another
/// control on the same card) are dropped.
pub struct VolumeFollower<S: VolumeSource> {
    source: S,
    last: Option<CaptureVolume>,
}

impl<S: VolumeSource> VolumeFollower<S> {
    /// A follower that has reported nothing yet.
    pub fn new(source: S) -> Self {
        VolumeFollower { source, last: None }
    }

    /// The last value reported, if any.
    pub fn last(&self) -> Option<CaptureVolume> {
        self.last
    }

    /// Reports the current value, then blocks and reports each real change until the device goes
    /// away (returns `Ok(())`) or the source fails.
    pub fn follow(&mut self, mut on_change: impl FnMut(&CaptureVolume)) -> Result<(), AudioError> {
        let now = self.source.current()?;
        self.report(now, &mut on_change);
        while let Some(v) = self.source.wait_change()? {
            self.report(v, &mut on_change);
        }
        Ok(())
    }

    fn report(&mut self, v: CaptureVolume, on_change: &mut impl FnMut(&CaptureVolume)) {
        if self.last != Some(v) {
            self.last = Some(v);
            on_change(&v);
        }
    }
}

/// A made-up capture volume for tests. [`FakeVolume::new`] returns the source and a handle that
/// plays "the system": moving the slider, unplugging. The source blocks on a channel, so a test
/// also shows that following needs no polling.
pub struct FakeVolume {
    now: CaptureVolume,
    events: mpsc::Receiver<CaptureVolume>,
    waits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// The system's side of a [`FakeVolume`]. Dropping it unplugs the device.
pub struct FakeSystemVolume {
    tx: mpsc::Sender<CaptureVolume>,
    waits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeVolume {
    /// A fake control at `start`, and the handle that moves it.
    pub fn new(start: CaptureVolume) -> (FakeVolume, FakeSystemVolume) {
        let (tx, events) = mpsc::channel();
        let waits = std::sync::Arc::default();
        (
            FakeVolume {
                now: start,
                events,
                waits: std::sync::Arc::clone(&waits),
            },
            FakeSystemVolume { tx, waits },
        )
    }
}

impl FakeSystemVolume {
    /// Someone else (the system's slider, `wpctl`, a hotkey) sets the volume.
    pub fn set(&self, v: CaptureVolume) {
        let _ = self.tx.send(v);
    }

    /// How many times the source has waited for an event (one per event, plus the last).
    pub fn waits(&self) -> usize {
        self.waits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl VolumeSource for FakeVolume {
    fn current(&mut self) -> Result<CaptureVolume, AudioError> {
        Ok(self.now)
    }

    fn wait_change(&mut self) -> Result<Option<CaptureVolume>, AudioError> {
        self.waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.events.recv() {
            Ok(v) => {
                self.now = v;
                Ok(Some(v))
            }
            // The system's side is gone: the device was unplugged.
            Err(mpsc::RecvError) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn vol(volume: f32, db: f32) -> CaptureVolume {
        CaptureVolume {
            volume,
            db: Some(db),
            muted: false,
        }
    }

    #[test]
    fn the_app_follows_changes_made_by_others_without_polling() {
        let (source, system) = FakeVolume::new(vol(0.5, 40.0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let follower = {
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut f = VolumeFollower::new(source);
                f.follow(|v| seen.lock().unwrap().push(*v)).unwrap();
                f.last()
            })
        };
        system.set(vol(0.6, 45.0));
        // The same value again (an event for another control on the card): not a change.
        system.set(vol(0.6, 45.0));
        system.set(CaptureVolume {
            muted: true,
            ..vol(0.6, 45.0)
        });
        system.set(vol(0.25, 30.0));
        drop(system);
        let last = follower.join().unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                vol(0.5, 40.0),
                vol(0.6, 45.0),
                CaptureVolume {
                    muted: true,
                    ..vol(0.6, 45.0)
                },
                vol(0.25, 30.0),
            ]
        );
        assert_eq!(last, Some(vol(0.25, 30.0)));
    }

    #[test]
    fn waiting_happens_once_per_event_and_never_on_a_timer() {
        let (source, system) = FakeVolume::new(vol(0.5, 40.0));
        let waits = Arc::clone(&source.waits);
        system.set(vol(0.7, 50.0));
        system.set(vol(0.7, 50.0));
        // Unplugged: the follower reads what is queued, then stops.
        drop(system);
        let mut reported = 0;
        VolumeFollower::new(source)
            .follow(|_| reported += 1)
            .unwrap();
        // Two events and the unplug: three waits. Two reports: the start and one real change.
        assert_eq!(waits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(reported, 2);
    }
}
