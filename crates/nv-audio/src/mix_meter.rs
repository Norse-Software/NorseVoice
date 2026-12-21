//! The meter on the recorded mix (`Mix.wav`): what the writer thread actually writes, after pan,
//! the soundboard, the mix fader and the mix limiter (F6).
//!
//! It runs in the recorder's writer thread, which exists only while a take is open, so it costs
//! nothing at rest. Loudness is measured as stereo (EBU R128, left and right summed as two
//! speakers), so a voice panned hard to one side reads 3 dB lower than the same voice in the
//! middle, as a listener hears it.

use ebur128::{EbuR128, Mode};
use nv_dsp::{SILENCE_DB, lin_to_db};

/// Length of the sliding RMS window (the same as the channel meters).
const RMS_WINDOW_MS: f32 = nv_dsp::RMS_WINDOW_MS;

/// One reading of the recorded mix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixReading {
    /// Highest sample peak of either side since the last reading, dBFS.
    pub peak_db: f32,
    /// RMS over the last 300 ms of the louder side, dBFS.
    pub rms_db: f32,
    /// Momentary loudness (400 ms), LUFS.
    pub lufs_m: f32,
    /// Short-term loudness (3 s), LUFS.
    pub lufs_s: f32,
    /// Gated integrated loudness of the take's mix so far, LUFS.
    pub lufs_i: f32,
    /// Deepest gain reduction of the mix limiter since the last reading, dB (`<= 0`).
    pub limiter_db: f32,
}

impl From<MixReading> for crate::proto::Report {
    fn from(r: MixReading) -> Self {
        Self::MixMeter {
            peak_db: r.peak_db,
            rms_db: r.rms_db,
            lufs_m: r.lufs_m,
            lufs_s: r.lufs_s,
            lufs_i: r.lufs_i,
            limiter_db: r.limiter_db,
        }
    }
}

/// Stereo meter for interleaved mix frames. Not for a real-time thread (it may allocate inside
/// `ebur128` on its first frames); the writer thread is not one.
pub(crate) struct MixMeter {
    ebu: Option<EbuR128>,
    /// Squares of the last window of frames, per side, and their sums.
    squares: Vec<[f64; 2]>,
    sums: [f64; 2],
    pos: usize,
    peak: f32,
    limiter_db: f32,
    frames_since_read: usize,
    read_every: usize,
}

impl MixMeter {
    /// A meter at `rate` Hz that has a reading ready every `1 / readings_per_sec` s of audio.
    pub(crate) fn new(rate: u32, readings_per_sec: u32) -> Self {
        let mode = Mode::M | Mode::S | Mode::I | Mode::HISTOGRAM;
        // Two channels, left and right, are the library's default layout.
        let ebu = EbuR128::new(2, rate.max(1), mode).ok();
        let window = ((RMS_WINDOW_MS * 0.001 * rate as f32).round() as usize).max(1);
        Self {
            ebu,
            squares: vec![[0.0; 2]; window],
            sums: [0.0; 2],
            pos: 0,
            peak: 0.0,
            limiter_db: 0.0,
            frames_since_read: 0,
            read_every: (rate / readings_per_sec.max(1)).max(1) as usize,
        }
    }

    /// Measures one block of interleaved stereo frames and the limiter's reduction after it.
    pub(crate) fn process(&mut self, stereo: &[f32], limiter_db: f32) {
        let frames = stereo.len() / 2;
        if frames == 0 {
            return;
        }
        for side in stereo[..frames * 2].as_chunks::<2>().0 {
            let mut sq = [0.0f64; 2];
            for (c, &x) in side.iter().enumerate() {
                let x = if x.is_finite() { x } else { 0.0 };
                self.peak = self.peak.max(x.abs());
                sq[c] = f64::from(x) * f64::from(x);
            }
            let old = self.squares[self.pos];
            for c in 0..2 {
                self.sums[c] += sq[c] - old[c];
            }
            self.squares[self.pos] = sq;
            self.pos += 1;
            if self.pos == self.squares.len() {
                self.pos = 0;
                // Start the sums again once per window so rounding never builds up.
                self.sums = self
                    .squares
                    .iter()
                    .fold([0.0; 2], |a, s| [a[0] + s[0], a[1] + s[1]]);
            }
        }
        if let Some(ebu) = self.ebu.as_mut() {
            let _ = ebu.add_frames_f32(&stereo[..frames * 2]);
        }
        if limiter_db.is_finite() {
            self.limiter_db = self.limiter_db.min(limiter_db.min(0.0));
        }
        self.frames_since_read = self.frames_since_read.saturating_add(frames);
    }

    /// A reading when enough audio has passed since the last one. Peak and limiter restart.
    pub(crate) fn take_reading(&mut self) -> Option<MixReading> {
        if self.frames_since_read < self.read_every {
            return None;
        }
        self.frames_since_read = 0;
        let n = self.squares.len() as f64;
        let rms = |s: f64| (s.max(0.0) / n).sqrt() as f32;
        let lufs = |r: Option<Result<f64, ebur128::Error>>| match r {
            Some(Ok(v)) if v.is_finite() => (v as f32).max(SILENCE_DB),
            _ => SILENCE_DB,
        };
        let ebu = self.ebu.as_ref();
        let reading = MixReading {
            peak_db: lin_to_db(self.peak).max(SILENCE_DB),
            rms_db: lin_to_db(rms(self.sums[0]).max(rms(self.sums[1]))).max(SILENCE_DB),
            lufs_m: lufs(ebu.map(EbuR128::loudness_momentary)),
            lufs_s: lufs(ebu.map(EbuR128::loudness_shortterm)),
            lufs_i: lufs(ebu.map(EbuR128::loudness_global)),
            limiter_db: self.limiter_db,
        };
        self.peak = 0.0;
        self.limiter_db = 0.0;
        Some(reading)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine(amp: f64, hz: f64, n: usize) -> impl Iterator<Item = f32> {
        (0..n).map(move |i| (amp * (TAU * hz * i as f64 / 48_000.0).sin()) as f32)
    }

    #[test]
    fn a_full_scale_sine_in_the_middle_reads_its_level_and_one_side_three_db_less() {
        let n = 48_000 * 2;
        let amp = 10f64.powf(-20.0 / 20.0);
        let both: Vec<f32> = sine(amp, 1000.0, n).flat_map(|x| [x, x]).collect();
        let left: Vec<f32> = sine(amp, 1000.0, n).flat_map(|x| [x, 0.0]).collect();
        let mut m = MixMeter::new(48_000, 10);
        m.process(&both, 0.0);
        let r = m.take_reading().unwrap();
        assert!((r.peak_db + 20.0).abs() < 0.1, "{r:?}");
        assert!((r.rms_db + 23.0).abs() < 0.2, "{r:?}");
        // A 1 kHz sine at -20 dBFS on both speakers reads -20 LUFS (EBU).
        assert!((r.lufs_m + 20.0).abs() < 0.5, "{r:?}");
        assert!((r.lufs_i + 20.0).abs() < 0.5, "{r:?}");
        let mut m = MixMeter::new(48_000, 10);
        m.process(&left, 0.0);
        let r = m.take_reading().unwrap();
        assert!((r.lufs_m + 23.0).abs() < 0.5, "{r:?}");
    }

    #[test]
    fn a_reading_comes_only_after_its_share_of_audio_and_keeps_the_deepest_reduction() {
        let mut m = MixMeter::new(48_000, 10);
        m.process(&[0.1; 2 * 2_400], -1.0);
        assert!(m.take_reading().is_none());
        m.process(&[0.1; 2 * 2_400], -4.0);
        m.process(&[0.1; 2 * 100], -2.0);
        let r = m.take_reading().unwrap();
        assert_eq!(r.limiter_db, -4.0);
        assert!(m.take_reading().is_none());
        // Silence reads the floor, never NaN.
        let mut m = MixMeter::new(48_000, 10);
        m.process(&[0.0; 2 * 4_800], 0.0);
        let r = m.take_reading().unwrap();
        assert_eq!(r.peak_db, SILENCE_DB);
        assert_eq!(r.lufs_i, SILENCE_DB);
    }
}
