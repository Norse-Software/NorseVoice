//! Meters (plan, section 3.3): sample peak, true peak, RMS over 300 ms, LUFS momentary,
//! short-term and integrated, and clip detection, per channel. Plus [`Ballistics`], what a
//! meter shows between readings.
//!
//! Loudness comes from `ebur128` with one mono instance per channel, set to dual mono: a mono
//! voice is heard on both speakers, so a 1 kHz sine at −23 dBFS reads −23 LUFS, as the EBU
//! test signals expect. Integrated loudness uses the histogram mode, which needs fixed memory
//! however long the recording is.

use crate::{SILENCE_DB, lin_to_db};
use ebur128::{Channel, EbuR128, Mode};

/// A sample at or above this level (dBFS) counts as clipped (plan: ≥ −0.1 dBFS). Two equal
/// samples at full scale (the other rule in the plan) are always above it, so this one rule
/// covers both.
pub const CLIP_LEVEL_DB: f32 = -0.1;

/// Length of the sliding RMS window.
pub const RMS_WINDOW_MS: f32 = 300.0;

/// Frames moved to the loudness meters per step (the scratch buffer size).
const CHUNK: usize = 1024;

/// What one channel measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelReading {
    /// Highest sample peak since the last reading, dBFS.
    pub peak_db: f32,
    /// Highest true peak (4× oversampled) since the last reading, dBTP.
    pub true_peak_db: f32,
    /// RMS over the last 300 ms, dBFS.
    pub rms_db: f32,
    /// LUFS over the last 400 ms.
    pub momentary_lufs: f32,
    /// LUFS over the last 3 s.
    pub short_term_lufs: f32,
    /// Gated LUFS since the meter was made or last [`Meter::reset`].
    pub integrated_lufs: f32,
    /// At least one sample reached [`CLIP_LEVEL_DB`] since the last reading.
    pub clipped: bool,
    /// How many samples reached it.
    pub clip_samples: u32,
    /// How many samples were NaN or infinite (measured as 0) since the last reading.
    pub bad_samples: u32,
}

impl ChannelReading {
    const SILENT: Self = Self {
        peak_db: SILENCE_DB,
        true_peak_db: SILENCE_DB,
        rms_db: SILENCE_DB,
        momentary_lufs: SILENCE_DB,
        short_term_lufs: SILENCE_DB,
        integrated_lufs: SILENCE_DB,
        clipped: false,
        clip_samples: 0,
        bad_samples: 0,
    };
}

/// Why a [`Meter`] cannot be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeterError {
    /// Zero channels or a zero sample rate.
    BadFormat { channels: usize, sample_rate: u32 },
    /// The loudness library refused the format.
    Loudness(String),
}

impl std::fmt::Display for MeterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadFormat {
                channels,
                sample_rate,
            } => write!(f, "cannot meter {channels} channels at {sample_rate} Hz"),
            Self::Loudness(e) => write!(f, "loudness meter: {e}"),
        }
    }
}

impl std::error::Error for MeterError {}

#[derive(Debug)]
struct ChannelState {
    ebu: EbuR128,
    /// Sliding RMS: squares of the last `window` samples, and their sum.
    squares: Vec<f64>,
    sum: f64,
    pos: usize,
    peak: f32,
    true_peak: f32,
    clip_samples: u32,
    bad_samples: u32,
}

/// Meters for interleaved `f32` frames, any channel count, any sample rate.
///
/// Call [`Meter::process`] from the audio thread for every block and [`Meter::read`] when a
/// reading is wanted (at most 30 times a second, plan section 3.3). Neither allocates.
#[derive(Debug)]
pub struct Meter {
    sample_rate: u32,
    channels: Vec<ChannelState>,
    readings: Vec<ChannelReading>,
    scratch: Vec<f32>,
    clip_level: f32,
}

impl Meter {
    pub fn new(channels: usize, sample_rate: u32) -> Result<Self, MeterError> {
        if channels == 0 || sample_rate == 0 {
            return Err(MeterError::BadFormat {
                channels,
                sample_rate,
            });
        }
        let window = ((RMS_WINDOW_MS * 0.001 * sample_rate as f32).round() as usize).max(1);
        let mode = Mode::M | Mode::S | Mode::I | Mode::TRUE_PEAK | Mode::HISTOGRAM;
        let mut states = Vec::with_capacity(channels);
        for _ in 0..channels {
            let mut ebu = EbuR128::new(1, sample_rate, mode)
                .map_err(|e| MeterError::Loudness(format!("{e:?}")))?;
            ebu.set_channel(0, Channel::DualMono)
                .map_err(|e| MeterError::Loudness(format!("{e:?}")))?;
            states.push(ChannelState {
                ebu,
                squares: vec![0.0; window],
                sum: 0.0,
                pos: 0,
                peak: 0.0,
                true_peak: 0.0,
                clip_samples: 0,
                bad_samples: 0,
            });
        }
        Ok(Self {
            sample_rate,
            channels: states,
            readings: vec![ChannelReading::SILENT; channels],
            scratch: vec![0.0; CHUNK],
            clip_level: crate::db_to_lin(CLIP_LEVEL_DB),
        })
    }

    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Measures a block of interleaved frames. A trailing partial frame is ignored.
    pub fn process(&mut self, interleaved: &[f32]) {
        let n_ch = self.channels.len();
        let frames = interleaved.len() / n_ch;
        let mut start = 0;
        while start < frames {
            let len = (frames - start).min(CHUNK);
            for (c, st) in self.channels.iter_mut().enumerate() {
                let scratch = &mut self.scratch[..len];
                for (i, s) in scratch.iter_mut().enumerate() {
                    let x = interleaved[(start + i) * n_ch + c];
                    *s = if x.is_finite() {
                        x
                    } else {
                        st.bad_samples = st.bad_samples.saturating_add(1);
                        0.0
                    };
                }
                for &x in scratch.iter() {
                    let a = x.abs();
                    st.peak = st.peak.max(a);
                    if a >= self.clip_level {
                        st.clip_samples = st.clip_samples.saturating_add(1);
                    }
                    let sq = f64::from(x) * f64::from(x);
                    st.sum += sq - st.squares[st.pos];
                    st.squares[st.pos] = sq;
                    st.pos += 1;
                    if st.pos == st.squares.len() {
                        st.pos = 0;
                        // Start the running sum again once per window so rounding never builds up.
                        st.sum = st.squares.iter().sum();
                    }
                }
                // The format was accepted in `new`, so this cannot fail.
                if st.ebu.add_frames_planar_f32(&[scratch]).is_ok()
                    && let Ok(tp) = st.ebu.prev_true_peak(0)
                {
                    st.true_peak = st.true_peak.max(tp as f32);
                }
            }
            start += len;
        }
    }

    /// One reading per channel. Peaks, clips and bad samples restart from here.
    pub fn read(&mut self) -> &[ChannelReading] {
        for (st, r) in self.channels.iter_mut().zip(self.readings.iter_mut()) {
            let rms = (st.sum.max(0.0) / st.squares.len() as f64).sqrt() as f32;
            *r = ChannelReading {
                peak_db: lin_to_db(st.peak),
                true_peak_db: lin_to_db(st.true_peak),
                rms_db: lin_to_db(rms),
                momentary_lufs: lufs(st.ebu.loudness_momentary()),
                short_term_lufs: lufs(st.ebu.loudness_shortterm()),
                integrated_lufs: lufs(st.ebu.loudness_global()),
                clipped: st.clip_samples > 0,
                clip_samples: st.clip_samples,
                bad_samples: st.bad_samples,
            };
            st.peak = 0.0;
            st.true_peak = 0.0;
            st.clip_samples = 0;
            st.bad_samples = 0;
        }
        &self.readings
    }

    /// Starts everything again, integrated loudness included (for example when a recording
    /// starts).
    pub fn reset(&mut self) {
        for st in &mut self.channels {
            st.ebu.reset();
            st.squares.fill(0.0);
            st.sum = 0.0;
            st.pos = 0;
            st.peak = 0.0;
            st.true_peak = 0.0;
            st.clip_samples = 0;
            st.bad_samples = 0;
        }
        self.readings.fill(ChannelReading::SILENT);
    }
}

fn lufs(r: Result<f64, ebur128::Error>) -> f32 {
    match r {
        Ok(v) if v.is_finite() => (v as f32).max(SILENCE_DB),
        _ => SILENCE_DB,
    }
}

/// What a meter bar shows: it jumps up at once, falls at a fixed rate in dB per second, and a
/// peak-hold marker stays for a while before it falls too. Driven by the real time between
/// frames, as research 03 asks (no timer of its own).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ballistics {
    /// Fall rate of the bar in dB/s (the plan: 24 dB/s).
    pub release_db_per_s: f32,
    /// How long the peak-hold marker stays, in seconds.
    pub hold_s: f32,
    level: f32,
    hold: f32,
    hold_left: f32,
}

/// The bar and the peak-hold marker, both dB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BallisticsOutput {
    pub level_db: f32,
    pub hold_db: f32,
}

impl Default for Ballistics {
    fn default() -> Self {
        Self::new(24.0, 1.5)
    }
}

impl Ballistics {
    pub fn new(release_db_per_s: f32, hold_s: f32) -> Self {
        Self {
            release_db_per_s: release_db_per_s.max(0.0),
            hold_s: hold_s.max(0.0),
            level: SILENCE_DB,
            hold: SILENCE_DB,
            hold_left: 0.0,
        }
    }

    /// Feeds a new level (dB) that came `dt_s` seconds after the previous one.
    pub fn update(&mut self, input_db: f32, dt_s: f32) -> BallisticsOutput {
        let input = if input_db.is_finite() {
            input_db.max(SILENCE_DB)
        } else {
            SILENCE_DB
        };
        let dt = if dt_s.is_finite() { dt_s.max(0.0) } else { 0.0 };
        let fall = self.release_db_per_s * dt;
        self.level = input.max((self.level - fall).max(SILENCE_DB));
        if input >= self.hold {
            self.hold = input;
            self.hold_left = self.hold_s;
        } else if self.hold_left > dt {
            self.hold_left -= dt;
        } else {
            let over = dt - self.hold_left;
            self.hold_left = 0.0;
            self.hold = input.max(self.hold - self.release_db_per_s * over);
        }
        self.output()
    }

    pub fn output(&self) -> BallisticsOutput {
        BallisticsOutput {
            level_db: self.level,
            hold_db: self.hold.max(self.level),
        }
    }

    pub fn reset(&mut self) {
        self.level = SILENCE_DB;
        self.hold = SILENCE_DB;
        self.hold_left = 0.0;
    }
}
