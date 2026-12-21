//! Pitch tracking with YIN (de Cheveigné and Kawahara, 2002), on a low-passed copy of the voice
//! decimated to about 12 kHz.
//!
//! * The voice is low-passed at 1 kHz (24 dB/octave) and every `factor`-th sample is kept.
//! * Every [`HOP_DECIMATED`] decimated samples (about 5 ms) the tracker runs YIN on the last
//!   25 ms: the difference function, its cumulative mean normalised form, the first dip under
//!   the threshold and a parabola through the dip for a period finer than one sample.
//! * A frame is voiced when the dip is clear and the frame is louder than −60 dBFS.
//!
//! The analysis runs at fixed sample positions (counted from the start of the stream), so the
//! result never depends on the block size. All memory is taken in [`PitchTracker::new`].

use crate::biquad::{BUTTERWORTH4_Q, Biquad};

/// The lowest fundamental the tracker reports.
pub const PITCH_MIN_HZ: f32 = 55.0;
/// The highest fundamental the tracker reports.
pub const PITCH_MAX_HZ: f32 = 500.0;
/// The rate the analysis runs at (about; the decimation factor is a whole number).
const ANALYSIS_RATE: f32 = 12_000.0;
/// The analysis window.
const WINDOW_MS: f32 = 25.0;
/// Decimated samples between two analyses.
pub(crate) const HOP_DECIMATED: usize = 64;
/// YIN's absolute threshold on the normalised difference.
const THRESHOLD: f32 = 0.2;
/// A dip above this is not a pitch.
const VOICED_MAX: f32 = 0.35;
/// A frame quieter than this (mean square of the low-passed voice) is not voiced.
const FLOOR_DB: f32 = -60.0;
/// Corner of the low-pass in front of the analysis.
const LOWPASS_HZ: f32 = 1000.0;

/// A streaming pitch tracker for one mono voice.
#[derive(Debug, Clone)]
pub struct PitchTracker {
    factor: usize,
    lowpass: [Biquad; 2],
    /// Input samples since the last decimated sample.
    phase: usize,
    ring: Vec<f32>,
    mask: usize,
    /// Decimated samples written.
    written: usize,
    window: usize,
    tau_min: usize,
    tau_max: usize,
    frame: Vec<f32>,
    diff: Vec<f32>,
    floor: f32,
    /// Period in input samples, when voiced.
    period: f32,
    voiced: bool,
    /// The normalised difference at the chosen dip (0 is a perfect period).
    clarity: f32,
    sample_rate: f32,
}

impl PitchTracker {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let factor = ((sr / ANALYSIS_RATE).round() as usize).max(1);
        let rate = sr / factor as f32;
        let window = (WINDOW_MS * 0.001 * rate).round() as usize;
        let tau_min = ((rate / PITCH_MAX_HZ).floor() as usize).max(2);
        let tau_max = (rate / PITCH_MIN_HZ).ceil() as usize;
        let frame_len = window + tau_max + 2;
        let ring_len = (frame_len + HOP_DECIMATED).next_power_of_two();
        let lp = |q| Biquad::lowpass(LOWPASS_HZ, q, sr);
        Self {
            factor,
            lowpass: [lp(BUTTERWORTH4_Q[0]), lp(BUTTERWORTH4_Q[1])],
            phase: 0,
            ring: vec![0.0; ring_len],
            mask: ring_len - 1,
            written: 0,
            window,
            tau_min,
            tau_max,
            frame: vec![0.0; frame_len],
            diff: vec![0.0; tau_max + 2],
            floor: 10f32.powf(FLOOR_DB / 10.0),
            period: 0.0,
            voiced: false,
            clarity: 1.0,
            sample_rate: sr,
        }
    }

    /// Feeds a block of the voice.
    pub fn process(&mut self, buf: &[f32]) {
        for &x in buf {
            self.push(x);
        }
    }

    /// The pitch in Hz, if the voice is voiced right now.
    pub fn pitch_hz(&self) -> Option<f32> {
        self.voiced.then(|| self.sample_rate / self.period)
    }

    /// The period in input samples, if voiced.
    pub fn period(&self) -> Option<f32> {
        self.voiced.then_some(self.period)
    }

    /// How clear the last voiced period was: the normalised YIN dip, 0 (perfect) to 1.
    pub fn clarity(&self) -> f32 {
        self.clarity
    }

    /// The input samples between two analyses.
    pub fn hop(&self) -> usize {
        HOP_DECIMATED * self.factor
    }

    pub fn reset(&mut self) {
        for b in &mut self.lowpass {
            b.reset();
        }
        self.phase = 0;
        self.ring.fill(0.0);
        self.written = 0;
        self.period = 0.0;
        self.voiced = false;
        self.clarity = 1.0;
    }

    /// One input sample. Returns the low-passed sample (the pitch marks are placed on it).
    #[inline]
    pub(crate) fn push(&mut self, x: f32) -> f32 {
        let [l0, l1] = &mut self.lowpass;
        let lp = l1.tick(l0.tick(x));
        self.phase += 1;
        if self.phase >= self.factor {
            self.phase = 0;
            self.ring[self.written & self.mask] = lp;
            self.written += 1;
            if self.written.is_multiple_of(HOP_DECIMATED) && self.written >= self.frame.len() {
                self.analyse();
            }
        }
        lp
    }

    fn analyse(&mut self) {
        let n = self.frame.len();
        let start = self.written - n;
        for (i, f) in self.frame.iter_mut().enumerate() {
            *f = self.ring[(start + i) & self.mask];
        }
        let w = self.window;
        let energy = self.frame[..w].iter().map(|v| v * v).sum::<f32>() / w as f32;
        if energy <= self.floor {
            self.voiced = false;
            self.clarity = 1.0;
            return;
        }
        // Difference function and its cumulative mean normalised form, in place.
        self.diff[0] = 1.0;
        let mut running = 0.0f32;
        for tau in 1..=self.tau_max + 1 {
            let (a, b) = (&self.frame[..w], &self.frame[tau..tau + w]);
            let d: f32 = a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum();
            running += d;
            self.diff[tau] = if running > 0.0 {
                d * tau as f32 / running
            } else {
                1.0
            };
        }
        // The first dip under the threshold, followed to its bottom; else the deepest dip.
        let mut best = None;
        let mut tau = self.tau_min;
        while tau <= self.tau_max {
            if self.diff[tau] < THRESHOLD {
                while tau < self.tau_max && self.diff[tau + 1] < self.diff[tau] {
                    tau += 1;
                }
                best = Some(tau);
                break;
            }
            tau += 1;
        }
        let tau = best.unwrap_or_else(|| {
            (self.tau_min..=self.tau_max)
                .min_by(|&a, &b| self.diff[a].total_cmp(&self.diff[b]))
                .unwrap_or(self.tau_min)
        });
        let dip = self.diff[tau];
        if dip >= VOICED_MAX || tau <= self.tau_min || tau >= self.tau_max {
            self.voiced = false;
            self.clarity = dip.min(1.0);
            return;
        }
        let (a, b, c) = (self.diff[tau - 1], dip, self.diff[tau + 1]);
        let den = a - 2.0 * b + c;
        let shift = if den > 1.0e-9 {
            (0.5 * (a - c) / den).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        self.period = (tau as f32 + shift) * self.factor as f32;
        self.voiced = true;
        self.clarity = dip;
    }
}
