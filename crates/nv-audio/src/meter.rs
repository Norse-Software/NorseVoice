//! Engine metering backed by [`nv_dsp::Meter`] (peak, true peak, 300 ms RMS, momentary and
//! short-term LUFS, and clip detection per channel).

use nv_dsp::{ChannelReading, Meter as DspMeter, MeterError, RMS_WINDOW_MS};
use nv_ipc::{METER_FLOOR_DB, MeterPoint};

/// Per-capture meter wrapping [`nv_dsp::Meter`] and formatting [`MeterPoint`] snapshots.
pub(crate) struct Meter {
    inner: DspMeter,
    window_frames: usize,
    frames_seen: usize,
    has_samples: bool,
    labels: Vec<String>,
}

impl Meter {
    /// Creates a meter for `channels` at `rate` Hz.
    pub(crate) fn new(rate: u32, channels: u16) -> Result<Meter, MeterError> {
        let ch = usize::from(channels.max(1));
        let inner = DspMeter::new(ch, rate)?;
        let window_frames = ((RMS_WINDOW_MS * 0.001 * rate as f32).round() as usize).max(1);
        let labels = (0..ch).map(|c| format!("in.{}", c + 1)).collect();
        Ok(Meter {
            inner,
            window_frames,
            frames_seen: 0,
            has_samples: false,
            labels,
        })
    }

    /// Processes interleaved `f32` frames without allocating.
    pub(crate) fn process(&mut self, samples: &[f32]) {
        let ch = self.inner.channels();
        let frames = samples.len() / ch;
        if frames == 0 {
            return;
        }
        self.inner.process(samples);
        self.frames_seen = self
            .frames_seen
            .saturating_add(frames)
            .min(self.window_frames);
        self.has_samples = true;
    }

    /// Reads raw [`ChannelReading`]s without allocating (returns empty slice when no frames arrived).
    pub(crate) fn read_raw(&mut self) -> &[ChannelReading] {
        if !self.has_samples {
            return &[];
        }
        self.has_samples = false;
        self.inner.read()
    }

    /// Reads one [`MeterPoint`] per channel since the last read, or `None` when no frames arrived.
    pub(crate) fn read_points(&mut self) -> Option<Vec<MeterPoint>> {
        if !self.has_samples {
            return None;
        }
        self.has_samples = false;
        let frames_seen = self.frames_seen;
        let window_frames = self.window_frames;
        let readings = self.inner.read();
        Some(
            self.labels
                .iter()
                .zip(readings.iter())
                .map(|(id, r)| MeterPoint {
                    id: id.clone(),
                    peak_db: r.peak_db.max(METER_FLOOR_DB),
                    true_peak_db: Some(r.true_peak_db.max(METER_FLOOR_DB)),
                    rms_db: effective_rms_db(r.rms_db, frames_seen, window_frames),
                    lufs_m: Some(r.momentary_lufs.max(METER_FLOOR_DB)),
                    lufs_s: Some(r.short_term_lufs.max(METER_FLOOR_DB)),
                    clip: r.clipped,
                })
                .collect(),
        )
    }

    /// Convenience helper for tests: feeds `samples` and immediately reads [`MeterPoint`]s.
    #[cfg(test)]
    pub(crate) fn feed(&mut self, samples: &[f32]) -> Option<Vec<MeterPoint>> {
        self.process(samples);
        self.read_points()
    }

    /// Resets all channel state (including integrated loudness and RMS window).
    pub(crate) fn reset(&mut self) {
        self.inner.reset();
        self.frames_seen = 0;
        self.has_samples = false;
    }
}

/// Adjusts `nv_dsp::Meter`'s fixed-300 ms RMS denominator during the initial warm-up so partial
/// initial ticks report the RMS of the frames actually received so far.
fn effective_rms_db(rms_db: f32, frames_seen: usize, window_frames: usize) -> f32 {
    let base = rms_db.max(METER_FLOOR_DB);
    if base <= METER_FLOOR_DB || frames_seen == 0 || frames_seen >= window_frames {
        return base;
    }
    let boost = 10.0 * (window_frames as f32 / frames_seen as f32).log10();
    (base + boost).clamp(METER_FLOOR_DB, 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine(rate: u32, hz: f64, dbfs: f64, frames: usize, channels: usize) -> Vec<f32> {
        let amp = 10f64.powf(dbfs / 20.0);
        (0..frames)
            .flat_map(|n| {
                let x = (amp * (TAU * hz * n as f64 / f64::from(rate)).sin()) as f32;
                std::iter::repeat_n(x, channels)
            })
            .collect()
    }

    #[test]
    fn a_sine_at_minus_20_reads_minus_20_peak_and_minus_23_rms_from_first_tick() {
        let mut m = Meter::new(48_000, 2).unwrap();
        // First tick (33.3 ms = 1600 frames) matches full-window RMS during warm-up too.
        let points = m.feed(&sine(48_000, 1000.0, -20.0, 1600, 2)).unwrap();
        assert_eq!(points.len(), 2);
        for p in &points {
            assert!((p.peak_db + 20.0).abs() < 0.01, "{p:?}");
            let tp = p.true_peak_db.expect("true_peak_db populated");
            assert!((tp + 20.0).abs() < 0.1, "expected ~-20 dBTP, got {tp:?}");
            assert!((p.rms_db + 23.01).abs() < 0.02, "{p:?}");
            assert!(p.lufs_m.is_some());
            assert!(p.lufs_s.is_some());
            assert!(!p.clip);
        }
        assert_eq!(points[0].id, "in.1");
        assert_eq!(points[1].id, "in.2");
    }

    #[test]
    fn silence_is_the_floor_and_full_scale_clips() {
        let mut m = Meter::new(48_000, 1).unwrap();
        let p = &m.feed(&[0.0; 480]).unwrap()[0];
        assert_eq!((p.peak_db, p.rms_db), (METER_FLOOR_DB, METER_FLOOR_DB));
        assert_eq!(p.true_peak_db, Some(METER_FLOOR_DB));
        assert!(m.feed(&[]).is_none());
        let p = &m.feed(&[1.0, -1.0, 1.0, -1.0]).unwrap()[0];
        assert!(p.clip);
        assert_eq!(p.peak_db, 0.0);
        let p = &m.feed(&[f32::NAN; 4]).unwrap()[0];
        assert!(!p.clip);
        assert_eq!(p.peak_db, METER_FLOOR_DB);
    }

    #[test]
    fn rms_forgets_what_is_older_than_300_ms() {
        let mut m = Meter::new(48_000, 1).unwrap();
        m.feed(&sine(48_000, 1000.0, 0.0, 14_400, 1));
        for _ in 0..9 {
            m.feed(&[0.0; 1600]);
        }
        let p = &m.feed(&[0.0; 1600]).unwrap()[0];
        assert_eq!(p.rms_db, METER_FLOOR_DB, "{p:?}");
    }

    #[test]
    fn lufs_tracks_ebu_1khz_minus_23_dbfs() {
        let mut m = Meter::new(48_000, 1).unwrap();
        let points = m.feed(&sine(48_000, 1000.0, -23.0, 48_000 * 4, 1)).unwrap();
        let p = &points[0];
        assert!((p.lufs_m.unwrap() + 23.0).abs() < 0.2, "{p:?}");
        assert!((p.lufs_s.unwrap() + 23.0).abs() < 0.2, "{p:?}");
    }
}
