//! Short-time energy on a 1 ms grid, for snapping and gap detection.

/// Grid step in seconds. Snapped boundaries are multiples of this.
pub const HOP_S: f64 = 0.001;
/// Grid points per second (`1 / HOP_S`, kept exact).
pub const GRID_PER_S: f64 = 1000.0;
/// RMS window in seconds, centred on each grid point.
pub const WINDOW_S: f64 = 0.010;
/// Floor for silence in dBFS.
pub const SILENCE_DB: f32 = -120.0;

/// RMS level in dBFS every [`HOP_S`], over a [`WINDOW_S`] window centred on the grid point.
#[derive(Clone, Debug, PartialEq)]
pub struct Envelope {
    /// Rate of the audio it was made from.
    pub rate: u32,
    /// Level per grid point; index `i` is time `i * HOP_S`.
    pub db: Vec<f32>,
}

fn to_db(mean_sq: f64) -> f32 {
    if mean_sq <= 1e-12 {
        SILENCE_DB
    } else {
        ((10.0 * mean_sq.log10()) as f32).max(SILENCE_DB)
    }
}

impl Envelope {
    /// Builds the envelope of mono `samples` at `rate`.
    pub fn from_samples(samples: &[f32], rate: u32) -> Envelope {
        let rate_f = f64::from(rate.max(1));
        let n = samples.len();
        let mut prefix = Vec::with_capacity(n + 1);
        prefix.push(0.0f64);
        let mut acc = 0.0f64;
        for &s in samples {
            acc += f64::from(s) * f64::from(s);
            prefix.push(acc);
        }
        let half = ((WINDOW_S * rate_f) / 2.0).round() as usize;
        let points = (n as f64 * GRID_PER_S / rate_f).floor() as usize + 1;
        let mut db = Vec::with_capacity(points);
        for i in 0..points {
            let c = (i as f64 * rate_f / GRID_PER_S).round() as usize;
            let a = c.saturating_sub(half).min(n);
            let b = (c + half).min(n);
            let v = if b > a {
                (prefix[b] - prefix[a]) / (b - a) as f64
            } else {
                0.0
            };
            db.push(to_db(v));
        }
        Envelope { rate, db }
    }

    /// Number of grid points.
    pub fn len(&self) -> usize {
        self.db.len()
    }

    /// True when there is no audio.
    pub fn is_empty(&self) -> bool {
        self.db.is_empty()
    }

    /// Time of grid point `i` in seconds, rounded to the millisecond.
    pub fn time_of(&self, i: usize) -> f64 {
        i as f64 / GRID_PER_S
    }

    /// Nearest grid point to `t` seconds (clamped to the envelope).
    pub fn index_of(&self, t: f64) -> usize {
        let i = (t * GRID_PER_S).round();
        if i <= 0.0 {
            0
        } else {
            (i as usize).min(self.db.len().saturating_sub(1))
        }
    }

    /// The 10th percentile of the level: a rough noise floor.
    pub fn noise_floor_db(&self) -> f32 {
        if self.db.is_empty() {
            return SILENCE_DB;
        }
        let mut v = self.db.clone();
        v.sort_by(f32::total_cmp);
        v[v.len() / 10]
    }
}
