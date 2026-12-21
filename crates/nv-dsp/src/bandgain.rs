//! Noise reduction by smooth band gains: what the noise-reduction network decided, applied to the
//! clean dry spectrum.
//!
//! `nnnoiseless` does two things to the voice. It turns noisy frequency bands down, which is the
//! noise reduction, and it mixes in a copy of the voice delayed by one pitch period in the bands
//! it finds noisy (its pitch filter), which colours the voice. The crate has no switch for the
//! second. [`BandGains`] therefore compares the band energies of the network's output with those
//! of its input, smooths the ratios and applies only them to the dry signal. A pitch filter keeps
//! the energy of each band, so the ratio is the gain alone.
//!
//! Analysis and synthesis use a sine window of 960 samples with half overlap, which gives the
//! input back exactly at unity gain. The gains are those of one frame (10 ms) earlier, so that
//! this needs no more latency than the network itself.

use crate::denoise::FRAME;
use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

const WINDOW: usize = 2 * FRAME;
const BINS: usize = FRAME + 1;
/// Share of the way to a new gain per frame, going up (a word starts) and down.
const RISE: f32 = 0.7;
const FALL: f32 = 0.35;
/// Frames after a reset before the network's output can be compared with the input.
const SETTLE_FRAMES: u8 = 3;
/// Band energy (full scale 1.0) below which there is nothing to compare.
const SILENCE: f32 = 1.0e-9;

pub(crate) struct BandGains {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    /// For each bin: the band below it and how far it is towards the next one (0 to 1).
    place: Vec<(usize, f32)>,
    time: Vec<f32>,
    spectrum: Vec<Complex32>,
    scratch: Vec<Complex32>,
    /// The network's previous output frame.
    wet_prev: [f32; FRAME],
    /// Second half of the last synthesis window.
    tail: [f32; FRAME],
    dry_energy: Vec<f32>,
    wet_energy: Vec<f32>,
    gain: Vec<f32>,
    settle: u8,
}

impl BandGains {
    pub(crate) fn new() -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(WINDOW);
        let inverse = planner.plan_fft_inverse(WINDOW);
        // Bands 200 Hz apart at the bottom, 18 % apart above about 1.1 kHz.
        let bin_hz = 24_000.0 / FRAME as f32;
        let mut centres = vec![0.0f32];
        while let Some(&c) = centres.last()
            && c < 24_000.0
        {
            centres.push((c + (0.18 * c).max(200.0)).min(24_000.0));
        }
        let place = (0..BINS)
            .map(|k| {
                let f = k as f32 * bin_hz;
                let hi = centres.partition_point(|&c| c <= f).min(centres.len() - 1);
                let (a, b) = (centres[hi - 1], centres[hi]);
                (hi - 1, ((f - a) / (b - a)).clamp(0.0, 1.0))
            })
            .collect();
        let scratch = forward.get_scratch_len().max(inverse.get_scratch_len());
        Self {
            forward,
            inverse,
            window: (0..WINDOW)
                .map(|i| (std::f64::consts::PI * (i as f64 + 0.5) / WINDOW as f64).sin() as f32)
                .collect(),
            place,
            time: vec![0.0; WINDOW],
            spectrum: vec![Complex32::default(); BINS],
            scratch: vec![Complex32::default(); scratch],
            wet_prev: [0.0; FRAME],
            tail: [0.0; FRAME],
            dry_energy: vec![0.0; centres.len()],
            wet_energy: vec![0.0; centres.len()],
            gain: vec![1.0; centres.len()],
            settle: SETTLE_FRAMES,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.wet_prev.fill(0.0);
        self.tail.fill(0.0);
        self.dry_energy.fill(0.0);
        self.gain.fill(1.0);
        self.settle = SETTLE_FRAMES;
    }

    /// One frame. `prev` and `cur` are the last two input frames, `wet` is the network's version
    /// of `prev` (same scale). Writes the processed `prev` to `out`. Never allocates.
    pub(crate) fn process(
        &mut self,
        prev: &[f32; FRAME],
        cur: &[f32; FRAME],
        wet: &[f32; FRAME],
        amount: f32,
        out: &mut [f32; FRAME],
    ) {
        // The network's output over the same window as `dry_energy` (the frame before `prev`,
        // and `prev`).
        let wet_prev = self.wet_prev;
        let ok = self.analyse(&wet_prev, wet);
        band_energy(&self.spectrum, &self.place, &mut self.wet_energy);
        self.wet_prev = *wet;
        if self.settle > 0 {
            self.settle -= 1;
        } else if ok {
            for ((g, w), d) in self
                .gain
                .iter_mut()
                .zip(&self.wet_energy)
                .zip(&self.dry_energy)
            {
                let new = if *d > SILENCE {
                    (w / d).sqrt().min(1.0)
                } else {
                    1.0
                };
                *g += (new - *g) * if new > *g { RISE } else { FALL };
            }
        }

        let ok = self.analyse(prev, cur);
        band_energy(&self.spectrum, &self.place, &mut self.dry_energy);
        for (x, &(b, t)) in self.spectrum.iter_mut().zip(&self.place) {
            let g = self.gain[b] + t * (self.gain[b + 1] - self.gain[b]);
            *x *= 1.0 + amount * (g - 1.0);
        }
        let n = self.inverse.get_scratch_len();
        let ok = ok
            && self
                .inverse
                .process_with_scratch(&mut self.spectrum, &mut self.time, &mut self.scratch[..n])
                .is_ok();
        if !ok {
            // Cannot happen: the lengths are fixed. The dry signal is the safe answer.
            *out = *prev;
            self.tail.fill(0.0);
            return;
        }
        for (x, w) in self.time.iter_mut().zip(&self.window) {
            *x *= w / WINDOW as f32;
        }
        let (head, tail) = self.time.split_at(FRAME);
        for ((o, t), h) in out.iter_mut().zip(&self.tail).zip(head) {
            *o = t + h;
        }
        self.tail.copy_from_slice(tail);
    }

    /// Spectrum of the windowed frames `a` then `b`.
    fn analyse(&mut self, a: &[f32; FRAME], b: &[f32; FRAME]) -> bool {
        for ((t, x), w) in self
            .time
            .iter_mut()
            .zip(a.iter().chain(b))
            .zip(&self.window)
        {
            *t = x * w;
        }
        let n = self.forward.get_scratch_len();
        self.forward
            .process_with_scratch(&mut self.time, &mut self.spectrum, &mut self.scratch[..n])
            .is_ok()
    }
}

/// Energy per band; each bin is shared between its two nearest bands.
fn band_energy(spectrum: &[Complex32], place: &[(usize, f32)], energy: &mut [f32]) {
    energy.fill(0.0);
    for (x, &(b, t)) in spectrum.iter().zip(place) {
        let e = x.norm_sqr() / WINDOW as f32;
        energy[b] += (1.0 - t) * e;
        energy[b + 1] += t * e;
    }
}
