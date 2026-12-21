//! High-pass filter: Butterworth, 12 dB/octave (one biquad) or 24 dB/octave (two), 80 Hz by
//! default.

use crate::biquad::{BUTTERWORTH4_Q, Biquad};
use crate::{Fault, guarded_stage};
use serde::{Deserialize, Serialize};

/// Slope of the [`HighPass`]. Stored in files as the number of dB per octave (12 or 24); any
/// other number is rounded to the nearest of the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "f64", into = "u8")]
pub enum HighPassSlope {
    /// 12 dB/octave, 2nd order.
    #[default]
    Db12,
    /// 24 dB/octave, 4th order.
    Db24,
}

impl HighPassSlope {
    pub fn db_per_octave(self) -> u8 {
        match self {
            HighPassSlope::Db12 => 12,
            HighPassSlope::Db24 => 24,
        }
    }

    /// The nearest slope to a number of dB per octave (NaN gives 12).
    pub fn from_db_per_octave(db: f64) -> Self {
        if db >= 18.0 {
            HighPassSlope::Db24
        } else {
            HighPassSlope::Db12
        }
    }
}

impl From<f64> for HighPassSlope {
    fn from(db: f64) -> Self {
        Self::from_db_per_octave(db)
    }
}

impl From<HighPassSlope> for u8 {
    fn from(s: HighPassSlope) -> u8 {
        s.db_per_octave()
    }
}

/// Parameters for [`HighPass`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HighPassParams {
    /// Corner frequency in Hz (−3 dB point).
    pub freq_hz: f32,
    #[serde(rename = "slope_db_per_oct")]
    pub slope: HighPassSlope,
}

impl Default for HighPassParams {
    fn default() -> Self {
        Self {
            freq_hz: 80.0,
            slope: HighPassSlope::Db12,
        }
    }
}

/// High-pass for a mono channel. Latency 0.
#[derive(Debug, Clone)]
pub struct HighPass {
    sample_rate: f32,
    params: HighPassParams,
    filters: [Biquad; 2],
    fault: Option<Fault>,
}

impl HighPass {
    /// Q of a 2nd order Butterworth filter.
    const Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

    pub fn new(sample_rate: u32, params: HighPassParams) -> Self {
        let sample_rate = sample_rate as f32;
        let mut hp = Self {
            sample_rate,
            params,
            filters: [Biquad::highpass(params.freq_hz, Self::Q, sample_rate); 2],
            fault: None,
        };
        hp.derive();
        hp
    }

    pub fn params(&self) -> HighPassParams {
        self.params
    }

    pub fn set_params(&mut self, params: HighPassParams) {
        if params != self.params {
            if params.slope != self.params.slope {
                // The second section starts from rest when it comes in.
                self.filters[1].reset();
            }
            self.params = params;
            self.derive();
        }
    }

    fn derive(&mut self) {
        let (f, sr) = (self.params.freq_hz, self.sample_rate);
        match self.params.slope {
            HighPassSlope::Db12 => self.filters[0].set_coefs(&Biquad::highpass(f, Self::Q, sr)),
            HighPassSlope::Db24 => {
                for (filter, q) in self.filters.iter_mut().zip(BUTTERWORTH4_Q) {
                    filter.set_coefs(&Biquad::highpass(f, q, sr));
                }
            }
        }
    }

    fn run(&mut self, buf: &mut [f32]) {
        match self.params.slope {
            HighPassSlope::Db12 => {
                for x in buf {
                    *x = self.filters[0].tick(*x);
                }
            }
            HighPassSlope::Db24 => {
                for x in buf {
                    let y = self.filters[0].tick(*x);
                    *x = self.filters[1].tick(y);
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

guarded_stage!(HighPass);
