//! Voice EQ: four named controls instead of bands (research 05, section 5.2).
//!
//! | Control | Band | Default | Range |
//! |---|---|---|---|
//! | Warmth | low shelf | 180 Hz | 100–300 Hz, −6 to +6 dB |
//! | Mud cut | bell | 350 Hz, Q 1.2 | 200–600 Hz, Q 0.5–3, 0 to −9 dB (cut only) |
//! | Presence | bell | 3.5 kHz, Q 1.0 | 2–6 kHz, Q 0.5–3, −6 to +6 dB |
//! | Air | high shelf | 11 kHz | 8–14 kHz, −6 to +6 dB |
//!
//! Simple sliders move only the gains; the Advanced view reads the raw bands with
//! [`VoiceEqParams::bands`] and draws the curve with [`VoiceEqParams::response_db`]. A band at
//! 0 dB is skipped, so a flat EQ passes the input bit for bit.

use crate::biquad::Biquad;
use crate::{Fault, guarded_stage};
use serde::{Deserialize, Serialize};

/// The shape of one band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BandShape {
    LowShelf,
    Bell,
    HighShelf,
}

/// One raw band, for the Advanced view. `q` is `None` for the shelves (fixed slope S = 1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct EqBand {
    /// The control's name: "Warmth", "Mud cut", "Presence" or "Air".
    pub label: &'static str,
    pub shape: BandShape,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: Option<f32>,
}

/// Parameters for [`VoiceEq`]. Gains in dB, frequencies in Hz.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceEqParams {
    pub warmth_db: f32,
    pub warmth_hz: f32,
    /// 0 or negative: Mud cut only cuts.
    pub mud_cut_db: f32,
    pub mud_cut_hz: f32,
    pub mud_cut_q: f32,
    pub presence_db: f32,
    pub presence_hz: f32,
    pub presence_q: f32,
    pub air_db: f32,
    pub air_hz: f32,
}

impl Default for VoiceEqParams {
    /// Flat, with the default frequencies and widths of section 5.2.
    fn default() -> Self {
        Self {
            warmth_db: 0.0,
            warmth_hz: 180.0,
            mud_cut_db: 0.0,
            mud_cut_hz: 350.0,
            mud_cut_q: 1.2,
            presence_db: 0.0,
            presence_hz: 3500.0,
            presence_q: 1.0,
            air_db: 0.0,
            air_hz: 11_000.0,
        }
    }
}

impl VoiceEqParams {
    /// The four bands, in order: Warmth, Mud cut, Presence, Air.
    pub fn bands(&self) -> [EqBand; 4] {
        [
            EqBand {
                label: "Warmth",
                shape: BandShape::LowShelf,
                freq_hz: self.warmth_hz,
                gain_db: self.warmth_db,
                q: None,
            },
            EqBand {
                label: "Mud cut",
                shape: BandShape::Bell,
                freq_hz: self.mud_cut_hz,
                gain_db: self.mud_cut_db.min(0.0),
                q: Some(self.mud_cut_q),
            },
            EqBand {
                label: "Presence",
                shape: BandShape::Bell,
                freq_hz: self.presence_hz,
                gain_db: self.presence_db,
                q: Some(self.presence_q),
            },
            EqBand {
                label: "Air",
                shape: BandShape::HighShelf,
                freq_hz: self.air_hz,
                gain_db: self.air_db,
                q: None,
            },
        ]
    }

    /// Whether every band is at 0 dB.
    pub fn is_flat(&self) -> bool {
        self.bands().iter().all(|b| b.gain_db == 0.0)
    }

    /// The response of all four bands at `freq` in dB, for the curve in the Advanced view.
    pub fn response_db(&self, freq: f32, sample_rate: u32) -> f32 {
        let sr = sample_rate as f32;
        self.bands()
            .iter()
            .filter(|b| b.gain_db != 0.0)
            .map(|b| filter_for(b, sr).response_db(freq, sr))
            .sum()
    }
}

fn filter_for(b: &EqBand, sample_rate: f32) -> Biquad {
    match b.shape {
        BandShape::LowShelf => Biquad::low_shelf(b.freq_hz, b.gain_db, sample_rate),
        BandShape::HighShelf => Biquad::high_shelf(b.freq_hz, b.gain_db, sample_rate),
        BandShape::Bell => Biquad::peaking(b.freq_hz, b.q.unwrap_or(1.0), b.gain_db, sample_rate),
    }
}

/// The Voice EQ for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct VoiceEq {
    sample_rate: f32,
    params: VoiceEqParams,
    filters: [Biquad; 4],
    /// Which bands are not at 0 dB (and run).
    active: [bool; 4],
    fault: Option<Fault>,
}

impl VoiceEq {
    pub fn new(sample_rate: u32, params: VoiceEqParams) -> Self {
        let sr = sample_rate as f32;
        let mut eq = Self {
            sample_rate: sr,
            params,
            filters: [Biquad::peaking(1000.0, 1.0, 0.0, sr); 4],
            active: [false; 4],
            fault: None,
        };
        eq.derive();
        eq
    }

    pub fn params(&self) -> VoiceEqParams {
        self.params
    }

    pub fn set_params(&mut self, params: VoiceEqParams) {
        if params != self.params {
            self.params = params;
            self.derive();
        }
    }

    /// The raw bands, for the Advanced view.
    pub fn bands(&self) -> [EqBand; 4] {
        self.params.bands()
    }

    fn derive(&mut self) {
        for (i, band) in self.params.bands().iter().enumerate() {
            let on = band.gain_db != 0.0 && band.gain_db.is_finite();
            if on && !self.active[i] {
                // A band that comes back starts from rest.
                self.filters[i].reset();
            }
            self.active[i] = on;
            if on {
                self.filters[i].set_coefs(&filter_for(band, self.sample_rate));
            }
        }
    }

    fn run(&mut self, buf: &mut [f32]) {
        for (filter, on) in self.filters.iter_mut().zip(self.active) {
            if on {
                for x in buf.iter_mut() {
                    *x = filter.tick(*x);
                }
            }
        }
    }

    fn reset_state(&mut self) {
        for f in &mut self.filters {
            f.reset();
        }
    }

    fn latency_samples(&self) -> usize {
        0
    }
}

guarded_stage!(VoiceEq);
