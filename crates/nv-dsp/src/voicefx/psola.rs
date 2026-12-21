//! Pitch and formant shifting with TD-PSOLA (pitch-synchronous overlap-add), in real time with a
//! fixed latency (research 08, sections 2.1 and 6.1).
//!
//! * **Analysis.** [`PitchTracker`] gives the period. In voiced parts, a pitch mark is placed
//!   one period after the last one, moved to the highest point of the low-passed voice within a
//!   quarter period, so the marks sit on the glottal pulses.
//! * **Synthesis.** Synthesis marks are spaced by the new period (`period / ratio`, pulled
//!   towards the speaker's average period by `flatten`). For each synthesis mark the nearest
//!   analysis mark gives a grain of two periods under a Hann window, which is added at the
//!   synthesis mark. Unvoiced parts (breath, s, f) use grains at the same place in time, so
//!   they pass through unchanged, apart from the formant shift.
//! * **Formants.** Every grain is read `beta` times faster (resampled, Catmull-Rom), which moves
//!   the spectral envelope by `beta` without changing the pitch.
//!
//! Output sample `n` is built from input around `n - latency`. Grains are two periods long but
//! never longer than `2 * t_cap` in the input; voices below about 100 Hz get grains shorter than
//! two periods. Everything is a whole number of samples from the start of the stream, so the
//! output does not depend on the block size.

use super::pitch::PitchTracker;

/// Pitch marks kept for the synthesis (about 0.3 s of a deep voice).
const MARKS: usize = 64;
/// Half length of an unvoiced grain.
const UNVOICED_MS: f32 = 5.0;
/// The formant shift reaches this far, in semitones, either way.
pub(crate) const FORMANT_RANGE_ST: f32 = 6.0;
/// Points in the half Hann table.
const HANN_POINTS: usize = 1024;
/// Group delay of the 1 kHz low-pass in the tracker, at low frequencies (2.613 / ω0 for a 4th
/// order Butterworth filter).
const LOWPASS_DELAY_S: f32 = 2.613 / (2.0 * std::f32::consts::PI * 1000.0);
/// Time constant of the speaker's average pitch (for `flatten`).
const AVERAGE_S: f32 = 2.0;

#[derive(Debug, Clone, Copy, Default)]
struct Mark {
    pos: i64,
    period: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct Psola {
    sample_rate: f32,
    latency: usize,
    t_cap: f32,
    h_out_max: f32,
    unvoiced: f32,
    input: Vec<f32>,
    lowpassed: Vec<f32>,
    mask: usize,
    /// Input samples written.
    written: i64,
    tracker: PitchTracker,
    lowpass_delay: i64,
    marks: [Mark; MARKS],
    first_mark: usize,
    mark_count: usize,
    next_mark: Option<f64>,
    ola: Vec<f32>,
    ola_mask: usize,
    next_grain: f64,
    /// The last grain was voiced.
    last_voiced: bool,
    log_average: f32,
    has_average: bool,
    hann: Vec<f32>,
}

impl Psola {
    /// A shifter whose output is `latency` samples behind its input.
    pub(crate) fn new(sample_rate: u32, latency: usize) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let beta_min = 2f32.powf(-FORMANT_RANGE_ST / 12.0);
        let margin = 4.0;
        // Worst case at placement: the grain's output half `h_out_max`, the nearest mark up to
        // half a period ahead, and that mark's input half `t_cap`.
        let t_cap = ((latency as f32 - margin) / (1.5 + 1.0 / beta_min)).floor();
        let h_out_max = (t_cap / beta_min).ceil();
        let t_max = sr / super::pitch::PITCH_MIN_HZ;
        let ring = (latency + 2 * t_max.ceil() as usize + 64).next_power_of_two();
        let ola = (2 * h_out_max as usize + 8).next_power_of_two();
        let hann = (0..=HANN_POINTS + 1)
            .map(|i| {
                let u = (i as f32 / HANN_POINTS as f32).min(1.0);
                0.5 * (1.0 + (std::f32::consts::PI * u).cos())
            })
            .collect();
        Self {
            sample_rate: sr,
            latency,
            t_cap,
            h_out_max,
            unvoiced: (UNVOICED_MS * 0.001 * sr).min(t_cap).round(),
            input: vec![0.0; ring],
            lowpassed: vec![0.0; ring],
            mask: ring - 1,
            written: 0,
            tracker: PitchTracker::new(sample_rate),
            lowpass_delay: (LOWPASS_DELAY_S * sr).round() as i64,
            marks: [Mark::default(); MARKS],
            first_mark: 0,
            mark_count: 0,
            next_mark: None,
            ola: vec![0.0; ola],
            ola_mask: ola - 1,
            next_grain: 0.0,
            last_voiced: false,
            log_average: 0.0,
            has_average: false,
            hann,
        }
    }

    /// The smallest formant ratio the latency allows.
    pub(crate) fn beta_range() -> (f32, f32) {
        let r = 2f32.powf(FORMANT_RANGE_ST / 12.0);
        (1.0 / r, r)
    }

    pub(crate) fn reset(&mut self) {
        self.input.fill(0.0);
        self.lowpassed.fill(0.0);
        self.written = 0;
        self.tracker.reset();
        self.first_mark = 0;
        self.mark_count = 0;
        self.next_mark = None;
        self.ola.fill(0.0);
        self.next_grain = 0.0;
        self.last_voiced = false;
        self.log_average = 0.0;
        self.has_average = false;
    }

    /// The tracker's current pitch (for tests and the UI).
    pub(crate) fn tracker(&self) -> &PitchTracker {
        &self.tracker
    }

    /// One sample in, one sample out (`latency` samples later).
    ///
    /// `ratio` is the pitch ratio (2 is an octave up), `beta` the formant ratio, `flatten` 0 to
    /// 1 pulls the pitch towards the speaker's average (1 is a monotone).
    #[inline]
    pub(crate) fn tick(&mut self, x: f32, ratio: f32, beta: f32, flatten: f32) -> f32 {
        let i = self.written;
        let lp = self.tracker.push(x);
        let at = self.idx(i);
        self.input[at] = x;
        self.lowpassed[at] = lp;
        self.written += 1;
        self.place_mark();
        let p = self.written - 1 - self.latency as i64;
        let (lo, hi) = Self::beta_range();
        let beta = beta.clamp(lo, hi);
        let ratio = ratio.clamp(0.25, 4.0);
        while self.next_grain - f64::from(self.h_out_max) <= p as f64 {
            self.grain(p, ratio, beta, flatten.clamp(0.0, 1.0));
        }
        let k = (p as usize) & self.ola_mask;
        let y = self.ola[k];
        self.ola[k] = 0.0;
        y
    }

    #[inline]
    fn idx(&self, i: i64) -> usize {
        (i as usize) & self.mask
    }

    fn last_mark(&self) -> Option<Mark> {
        (self.mark_count > 0).then(|| self.marks[(self.first_mark + self.mark_count - 1) % MARKS])
    }

    fn place_mark(&mut self) {
        let Some(period) = self.tracker.period() else {
            self.next_mark = None;
            return;
        };
        let newest = (self.written - 1) as f64;
        let last = self.last_mark();
        let (pred, reach) = match self.next_mark {
            Some(p) => (p, 0.25 * period),
            None => match last {
                // Voicing came back soon after the last mark: keep the rhythm.
                Some(m) if newest - (m.pos as f64) < 2.0 * f64::from(period) => {
                    (m.pos as f64 + f64::from(period), 0.25 * period)
                }
                _ => (
                    newest - f64::from(period) - self.lowpass_delay as f64,
                    0.5 * period,
                ),
            },
        };
        self.next_mark = Some(pred);
        let reach = f64::from(reach);
        if pred + reach + self.lowpass_delay as f64 > newest {
            return;
        }
        let mut lo = (pred - reach).ceil() as i64;
        let hi = (pred + reach).floor() as i64;
        if let Some(m) = last {
            lo = lo.max(m.pos + (0.5 * period) as i64);
        }
        let mut pos = pred.round() as i64;
        let mut best = f32::NEG_INFINITY;
        for k in lo..=hi {
            let v = self.lowpassed[self.idx(k + self.lowpass_delay)];
            if v > best {
                best = v;
                pos = k;
            }
        }
        if let Some(m) = last
            && pos <= m.pos
        {
            pos = m.pos + period.round().max(1.0) as i64;
        }
        if self.mark_count == MARKS {
            self.first_mark = (self.first_mark + 1) % MARKS;
            self.mark_count -= 1;
        }
        // The local period is the distance to the last mark when it agrees with the tracker
        // (the tracker looks about 20 ms back, the marks sit on the pulses).
        let period = match last {
            Some(m) if ((pos - m.pos) as f32 / period - 1.0).abs() < 0.1 => (pos - m.pos) as f32,
            _ => period,
        };
        self.marks[(self.first_mark + self.mark_count) % MARKS] = Mark { pos, period };
        self.mark_count += 1;
        self.next_mark = Some(pos as f64 + f64::from(period));
        let lp = period.ln();
        if self.has_average {
            let c = 1.0 - (-period / (AVERAGE_S * self.sample_rate)).exp();
            self.log_average += c * (lp - self.log_average);
        } else {
            self.log_average = lp;
            self.has_average = true;
        }
    }

    /// Adds the grain for the next synthesis mark and moves the mark on.
    fn grain(&mut self, p: i64, ratio: f32, beta: f32, flatten: f32) {
        let mut s = self.next_grain;
        let newest = (self.written - 1) as f64;
        let mut best: Option<Mark> = None;
        let mut best_dist = f64::INFINITY;
        for j in 0..self.mark_count {
            let m = self.marks[(self.first_mark + j) % MARKS];
            let h_in = f64::from(m.period.min(self.t_cap));
            if m.pos as f64 + h_in + 3.0 > newest {
                continue;
            }
            let d = (m.pos as f64 - s).abs();
            if d <= f64::from(m.period) && d < best_dist {
                best = Some(m);
                best_dist = d;
            }
        }
        let (centre, h_in, spacing) = match best {
            Some(m) => {
                // Voicing starts: put the synthesis mark on the pulse, so voiced parts come out
                // at the same time as unvoiced ones (no offset of up to half a period).
                let h_out = f64::from(m.period.min(self.t_cap) / beta);
                if !self.last_voiced && m.pos as f64 - h_out >= p as f64 {
                    s = m.pos as f64;
                }
                self.last_voiced = true;
                let period = if flatten > 0.0 && self.has_average {
                    ((1.0 - flatten) * m.period.ln() + flatten * self.log_average).exp()
                } else {
                    m.period
                };
                let spacing = (period / ratio).max(16.0);
                (m.pos as f64, m.period.min(self.t_cap), f64::from(spacing))
            }
            None => {
                self.last_voiced = false;
                (s, self.unvoiced, f64::from(self.unvoiced / beta))
            }
        };
        let h_out = f64::from(h_in / beta);
        let k0 = ((s - h_out).ceil() as i64).max(p);
        let k1 = (s + h_out).floor() as i64;
        let scale = HANN_POINTS as f64 / h_out;
        let beta = f64::from(beta);
        for k in k0..=k1 {
            let t = k as f64 - s;
            let u = (t.abs() * scale).min(HANN_POINTS as f64);
            let ui = u as usize;
            let uf = (u - ui as f64) as f32;
            let w = self.hann[ui] + uf * (self.hann[ui + 1] - self.hann[ui]);
            let v = self.read(centre + t * beta);
            self.ola[(k as usize) & self.ola_mask] += w * v;
        }
        self.next_grain = s + spacing;
    }

    /// The input at a fractional position (Catmull-Rom).
    #[inline]
    fn read(&self, pos: f64) -> f32 {
        let i = pos.floor();
        let f = (pos - i) as f32;
        let i = i as i64;
        let y0 = self.input[self.idx(i - 1)];
        let y1 = self.input[self.idx(i)];
        let y2 = self.input[self.idx(i + 1)];
        let y3 = self.input[self.idx(i + 2)];
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        ((c3 * f + c2) * f + c1) * f + y1
    }
}
