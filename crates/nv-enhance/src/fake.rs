//! A small spectral gate behind the [`Denoiser`] trait, so the whole pipeline (chunks, threads,
//! delay, resampling, blending, cancel and resume) can be tested without model weights.
//!
//! It uses the same STFT as DeepFilterNet (960-point Vorbis window, hop 480), so it has a real
//! delay of 480 samples that the engine must remove. Per frame it tracks a noise floor per ERB
//! band (taken from the first full frame with sound, then fast down, slower up) and applies a Wiener-like gain with a floor. It is deterministic and
//! turns digital silence into digital silence. It is not meant to sound good.

use num_complex::Complex32;

use crate::df::DfState;
use crate::error::Result;
use crate::model::{DenoiseSession, Denoiser};

const FFT: usize = 960;
const HOP: usize = 480;
const BANDS: usize = 32;

/// The fake model. `floor_db` is the strongest attenuation (a positive number of dB).
#[derive(Clone, Debug)]
pub struct FakeModel {
    floor: f32,
}

impl FakeModel {
    pub fn new(floor_db: f32) -> Self {
        let db = if floor_db.is_finite() {
            floor_db.clamp(0.0, 80.0)
        } else {
            20.0
        };
        FakeModel {
            floor: 10f32.powf(-db / 20.0),
        }
    }
}

impl Default for FakeModel {
    fn default() -> Self {
        FakeModel::new(20.0)
    }
}

impl Denoiser for FakeModel {
    fn name(&self) -> &str {
        "Fake spectral gate"
    }
    fn hop_size(&self) -> usize {
        HOP
    }
    fn delay(&self) -> usize {
        FFT - HOP
    }
    fn session(&self) -> Result<Box<dyn DenoiseSession>> {
        Ok(Box::new(FakeSession {
            stft: DfState::new(48_000, FFT, HOP, BANDS, 2)?,
            spec: vec![Complex32::default(); FFT / 2 + 1],
            power: vec![0.0; BANDS],
            smooth: vec![0.0; BANDS],
            noise: vec![0.0; BANDS],
            primed: false,
            frames: 0,
            gains: vec![1.0; BANDS],
            floor: self.floor,
        }))
    }
}

struct FakeSession {
    stft: DfState,
    spec: Vec<Complex32>,
    power: Vec<f32>,
    smooth: Vec<f32>,
    noise: Vec<f32>,
    primed: bool,
    frames: u64,
    gains: Vec<f32>,
    floor: f32,
}

impl DenoiseSession for FakeSession {
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        self.stft.analysis(input, &mut self.spec)?;
        self.stft.band_power(&self.spec, &mut self.power);
        // The first frame only half covers the input (the window starts on zeros).
        let sound = self.frames > 0 && self.power.iter().any(|&p| p > 1e-20);
        self.frames += 1;
        for (((&p, ps), n), g) in self
            .power
            .iter()
            .zip(self.smooth.iter_mut())
            .zip(self.noise.iter_mut())
            .zip(self.gains.iter_mut())
        {
            // Smoothed band power, so the few-bin bands at the bottom do not flicker.
            *ps = if self.primed { 0.7 * *ps + 0.3 * p } else { p };
            // Noise floor: starts at the first frame with sound, follows drops at once and
            // rises by about 13 dB per second.
            *n = if !self.primed || *ps < *n {
                *ps
            } else {
                *n * 1.03
            };
            let target = if *ps > 1e-20 {
                ((*ps - 2.0 * *n) / *ps).max(0.0).sqrt().max(self.floor)
            } else {
                self.floor
            };
            // Gains open at once and close over a few frames (less musical noise).
            *g = target.max(0.6 * *g + 0.4 * target);
        }
        self.primed |= sound;
        self.stft.apply_mask(&mut self.spec, &self.gains);
        self.stft.synthesis(&mut self.spec, output)?;
        Ok(())
    }
}
