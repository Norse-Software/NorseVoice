//! Noise suppression with `nnnoiseless` (RNNoise), blended with the dry signal by "amount".
//!
//! RNNoise works on 48 kHz mono in frames of 480 samples and wants 16-bit scale. This stage
//! takes blocks of any length: it collects 480 samples, runs one frame and hands the result out
//! while it collects the next. The framing costs 480 samples and RNNoise's own overlap another
//! 480, so the latency is 960 samples (20 ms), the same for every block size and every amount.
//! The dry signal is delayed by the same amount before the blend, so at 0 % the output is the
//! input, delayed by [`Stage::latency`] and otherwise bit for bit the same.
//!
//! Other sample rates are refused with [`UnsupportedRate`]: the engine opens its stream at
//! 48 kHz (PipeWire resamples if the device runs at another rate). Resampling inside a stage
//! would add more delay and its own artefacts.

use crate::bandgain::BandGains;
use crate::{Fault, Stage, guarded_stage};
use nnnoiseless::DenoiseState;

pub(crate) const FRAME: usize = DenoiseState::FRAME_SIZE;
/// RNNoise wants samples in the 16-bit range.
const SCALE: f32 = 32768.0;

/// Fills the FFT caches `nnnoiseless` keeps per thread. The first frame on a thread allocates
/// them (plans and scratch buffers, kept for the life of the thread); after this call, frames on
/// this thread allocate nothing. Call it once on the audio thread before real-time work starts,
/// for example when the stream starts. It allocates, so it is not for the hot path.
pub fn prepare_audio_thread() {
    let mut state = DenoiseState::new();
    let mut seed = 0x1234_5678_u32;
    let input: [f32; FRAME] = std::array::from_fn(|_| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 2000.0
    });
    let mut output = [0.0; FRAME];
    for _ in 0..2 {
        state.process_frame(&mut output, &input);
    }
}

/// The noise suppressor only runs at 48 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedRate(pub u32);

impl std::fmt::Display for UnsupportedRate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "noise suppression needs 48000 Hz, the stream runs at {} Hz",
            self.0
        )
    }
}

impl std::error::Error for UnsupportedRate {}

/// How the network's answer is put on the signal. Both have the same latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoiseMethod {
    /// Blend RNNoise's own output with the dry signal. What every preset uses.
    #[default]
    Blend,
    /// Apply only the network's band gains, smoothed, to the dry signal. Leaves out RNNoise's
    /// pitch filter, which colours the voice. Not used by any preset.
    BandGains,
}

/// RNNoise noise suppression for a mono channel at 48 kHz. Latency 960 samples.
pub struct NoiseSuppressor {
    state: Box<DenoiseState<'static>>,
    /// The method asked for, and the one in use. They differ until the next frame.
    method: NoiseMethod,
    running: NoiseMethod,
    bands: BandGains,
    /// Amount as a fraction, 0..=1. `prev_amount` is what the last frame ended on; each frame
    /// ramps from it to `amount`, so moving the slider never clicks.
    amount: f32,
    prev_amount: f32,
    /// Samples collected for the next frame (input scale).
    input: [f32; FRAME],
    /// Dry copy of the frame RNNoise is working on (RNNoise is one frame behind).
    dry_prev: [f32; FRAME],
    /// Scratch for RNNoise, 16-bit scale.
    scaled_in: [f32; FRAME],
    /// RNNoise's output, brought back to the input scale.
    wet: [f32; FRAME],
    /// The finished frame being handed out.
    output: [f32; FRAME],
    /// What was removed (`dry_prev - output`) for "Listen to what is removed".
    removed: [f32; FRAME],
    pos: usize,
    /// Whether the network ran on the last frame. At 0 % it is skipped to save CPU.
    warm: bool,
    /// The network gave NaN or infinity; its state cannot be trusted until [`Self::rebuild`].
    poisoned: bool,
    fault: Option<Fault>,
}

impl NoiseSuppressor {
    /// The only sample rate RNNoise supports.
    pub const SAMPLE_RATE: u32 = 48_000;

    /// `amount_pct` is 0 to 100 %. Allocates the network state (about 100 kB) here, never in
    /// `process`.
    pub fn new(sample_rate: u32, amount_pct: f32) -> Result<Self, UnsupportedRate> {
        if sample_rate != Self::SAMPLE_RATE {
            return Err(UnsupportedRate(sample_rate));
        }
        let amount = Self::fraction(amount_pct);
        Ok(Self {
            state: DenoiseState::new(),
            method: NoiseMethod::default(),
            running: NoiseMethod::default(),
            bands: BandGains::new(),
            amount,
            prev_amount: amount,
            input: [0.0; FRAME],
            dry_prev: [0.0; FRAME],
            scaled_in: [0.0; FRAME],
            wet: [0.0; FRAME],
            output: [0.0; FRAME],
            removed: [0.0; FRAME],
            pos: 0,
            warm: false,
            poisoned: false,
            fault: None,
        })
    }

    fn fraction(pct: f32) -> f32 {
        if pct.is_finite() {
            (pct / 100.0).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Amount in percent, 0 to 100.
    pub fn amount_pct(&self) -> f32 {
        self.amount * 100.0
    }

    pub fn set_amount_pct(&mut self, amount_pct: f32) {
        self.amount = Self::fraction(amount_pct);
    }

    pub fn method(&self) -> NoiseMethod {
        self.method
    }

    /// Changes the method. One frame fades to the dry signal and the next fades in again, so it
    /// does not click. Never allocates.
    pub fn set_method(&mut self, method: NoiseMethod) {
        self.method = method;
    }

    fn run(&mut self, buf: &mut [f32]) {
        for x in buf {
            let y = self.output[self.pos];
            self.input[self.pos] = *x;
            *x = y;
            self.pos += 1;
            if self.pos == FRAME {
                self.pos = 0;
                self.frame();
            }
        }
    }

    /// Like [`crate::Stage::process`], and writes what the noise suppressor removes
    /// (`delayed_in - out`) to `removed`, for "Listen to what is removed". `buf` gets
    /// exactly what `process` would give. `removed` must be at least as long as `buf`; extra
    /// samples are left alone.
    pub fn process_split(&mut self, buf: &mut [f32], removed: &mut [f32]) {
        let n = buf.len().min(removed.len());
        if !crate::all_finite(buf) {
            buf.fill(0.0);
            removed[..n].fill(0.0);
            self.reset_state();
            self.fault.get_or_insert(Fault::NonFiniteInput);
            return;
        }
        for (i, x) in buf.iter_mut().enumerate() {
            let y = self.output[self.pos];
            let r = self.removed[self.pos];
            self.input[self.pos] = *x;
            *x = y;
            if i < n {
                removed[i] = r;
            }
            self.pos += 1;
            if self.pos == FRAME {
                self.pos = 0;
                self.frame();
            }
        }
        if !crate::all_finite(buf) {
            buf.fill(0.0);
            removed[..n].fill(0.0);
            self.reset_state();
            self.fault.get_or_insert(Fault::NonFiniteOutput);
        }
    }

    /// Runs one full frame from `input` into `output`.
    fn frame(&mut self) {
        let from = self.prev_amount;
        let switching = self.warm && self.method != self.running;
        let to = if switching { 0.0 } else { self.amount };
        if from == 0.0 && self.amount == 0.0 {
            // Pure delay. The network is not run while the amount is 0 %.
            self.warm = false;
            self.hand_out_dry();
            return;
        }
        if self.poisoned {
            self.output.fill(0.0);
            self.removed.fill(0.0);
            self.dry_prev.copy_from_slice(&self.input);
            return;
        }
        for (s, x) in self.scaled_in.iter_mut().zip(&self.input) {
            *s = x * SCALE;
        }
        self.state.process_frame(&mut self.wet, &self.scaled_in);
        if !crate::all_finite(&self.wet) {
            self.poisoned = true;
            self.fault.get_or_insert(Fault::NonFiniteOutput);
            self.output.fill(0.0);
            self.removed.fill(0.0);
            self.dry_prev.copy_from_slice(&self.input);
            return;
        }
        for w in &mut self.wet {
            *w /= SCALE;
        }
        if !self.warm {
            // The network was idle or just reset, so its overlap buffer holds old audio. This
            // frame flushes it; the dry signal goes out and the next frame ramps up from 0.
            self.warm = true;
            self.prev_amount = 0.0;
            self.running = self.method;
            if self.running == NoiseMethod::BandGains {
                self.start_bands();
            }
            self.hand_out_dry();
            return;
        }
        self.prev_amount = to;
        if self.running == NoiseMethod::BandGains {
            // The overlapping windows ramp a change of amount.
            self.bands
                .process(&self.dry_prev, &self.input, &self.wet, to, &mut self.output);
            for ((rem, dry), y) in self
                .removed
                .iter_mut()
                .zip(&self.dry_prev)
                .zip(&self.output)
            {
                *rem = dry - y;
            }
            if switching {
                self.running = self.method;
            }
            self.dry_prev.copy_from_slice(&self.input);
            return;
        }
        let step = (to - from) / FRAME as f32;
        for (i, (((out, rem), wet), dry)) in self
            .output
            .iter_mut()
            .zip(&mut self.removed)
            .zip(&self.wet)
            .zip(&self.dry_prev)
            .enumerate()
        {
            let a = from + step * (i + 1) as f32;
            let y = dry + a * (wet - dry);
            *out = y;
            *rem = dry - y;
        }
        if switching {
            self.running = self.method;
            self.start_bands();
        }
        self.dry_prev.copy_from_slice(&self.input);
    }

    /// Starts the band gains from rest and fills their overlap with the dry signal.
    fn start_bands(&mut self) {
        let mut unused = [0.0; FRAME];
        self.bands.reset();
        self.bands
            .process(&self.dry_prev, &self.input, &self.wet, 0.0, &mut unused);
    }

    fn hand_out_dry(&mut self) {
        self.output.copy_from_slice(&self.dry_prev);
        self.removed.fill(0.0);
        self.dry_prev.copy_from_slice(&self.input);
    }

    fn reset_state(&mut self) {
        self.input.fill(0.0);
        self.dry_prev.fill(0.0);
        self.output.fill(0.0);
        self.removed.fill(0.0);
        self.pos = 0;
        self.bands.reset();
        self.warm = false;
        self.prev_amount = self.amount;
    }

    /// Replaces the network state with a fresh one. Allocates: call it outside the audio
    /// thread, for example when the breaker turns the stage back on after a fault.
    pub fn rebuild(&mut self) {
        self.state = DenoiseState::new();
        self.poisoned = false;
        self.reset_state();
    }

    fn latency_samples(&self) -> usize {
        2 * FRAME
    }
}

guarded_stage!(NoiseSuppressor);

impl std::fmt::Debug for NoiseSuppressor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseSuppressor")
            .field("amount_pct", &self.amount_pct())
            .field("latency", &self.latency())
            .finish_non_exhaustive()
    }
}
