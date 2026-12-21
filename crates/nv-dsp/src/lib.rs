//! Norse Voice: meters (peak, RMS, LUFS), the voice channel strip, voice presets and parameter
//! metadata, pure Rust.
//!
//! Plan: our design notes (D17), section 3.3 (meters), section 6.2
//! (processing) and phases 2, 13 and 14 in section 10; and our design notes,
//! sections 5.1-5.6 and phases S10 and S11 (the strip, Voice EQ, Body, Shine, Pop guard, Listen,
//! A/B and the eight voice presets).
//!
//! # Shape
//!
//! * [`Meter`] measures interleaved `f32` frames, any channel count and any sample rate, and gives
//!   one [`ChannelReading`] per channel. [`Ballistics`] turns readings into what a meter shows.
//! * Every processing stage implements [`Stage`]: it works in place on a block of `f32` samples
//!   (mono, except [`Limiter`], which takes interleaved frames), reports its latency in samples and
//!   reports a [`Fault`]. Every stage has `params()` and `set_params()`.
//! * [`Chain`] runs the strip in the fixed order of research 05, 5.1: trim, high-pass, Pop guard,
//!   noise reduction, gate, compressor, de-esser, Voice EQ, Body, Shine. [`GainPan`] (fader and
//!   pan) takes the processed mono channel to a stereo mix bus, and one [`Limiter`] with two
//!   channels is the mix limiter ([`MixSettings`]).
//! * [`AbChain`] holds two [`ChainSettings`] slots and crossfades between them.
//! * [`Preset`] has the eight voice presets and `Off`, each with a [`LoudnessTarget`];
//!   [`VoicePreset`] is a preset as data, read and written as TOML.
//! * [`VoiceFx`] is the voice effect ("Voice effect", research 08 and D17.56): pitch and formant
//!   (PSOLA with a YIN [`PitchTracker`]), robot, radio, phone, megaphone, cave, echo and
//!   Disguise. It runs after the chain, outside the voice presets; [`VoiceEffect`] lists the
//!   ready-made effects and [`VoiceEffectPreset`] is a user effect as TOML. [`FX_PARAMS`]
//!   describes its values.
//! * [`params`](params()) and [`ParamInfo`] describe every tunable value (id, label, unit, range,
//!   step, default) for the UI and MCP; [`ChainSettings::set`] sets one by id and clamps.
//!
//! # Real-time safety
//!
//! Everything that needs memory gets it in the constructor (`new`). After that, `process`,
//! `set_params`, [`Chain::apply`], [`Chain::process_listen`], [`AbChain::select`],
//! [`ChainSettings::set`], [`Meter::process`] and [`Meter::read`] never allocate, never lock,
//! never do I/O and never panic on any block size, including an empty one. The test
//! `tests/realtime.rs` counts heap allocations to prove it. Reading and writing TOML allocates
//! and is not for the audio thread.
//!
//! One exception, outside this crate's code: `nnnoiseless` keeps its FFT plans and scratch
//! buffers in thread-local caches that are filled on the first frame a thread processes. Call
//! [`prepare_audio_thread`] once on the audio thread before real-time work starts; after that,
//! noise suppression allocates nothing either.
//!
//! # Faults
//!
//! A stage that sees NaN or infinity in its input (or would produce it) writes silence for that
//! block, resets its own state and raises a sticky [`Fault`]. The caller (the engine) reads it
//! with [`Stage::fault`] and feeds it to its RustGuard breaker, which turns the effect off. This
//! crate does not depend on RustGuard.

mod ab;
mod bandgain;
mod biquad;
mod chain;
mod compressor;
mod deesser;
mod denoise;
mod enhance;
mod eq;
mod gain;
mod gate;
mod highpass;
mod limiter;
mod meter;
mod params;
mod popguard;
mod preset;
mod voicefx;

pub use ab::{AB_FADE_MS, AB_WARMUP_MS, AbChain, Delay, Slot};
pub use chain::{
    Chain, ChainSettings, GainReduction, LISTEN_TIMEOUT_S, ListenStage, MixSettings,
    NoiseReductionParams, StageId, StageSetting,
};
pub use compressor::{Compressor, CompressorParams};
pub use deesser::{DeEsser, DeEsserParams};
pub use denoise::{NoiseMethod, NoiseSuppressor, UnsupportedRate, prepare_audio_thread};
pub use enhance::{Body, BodyParams, Shine, ShineParams};
pub use eq::{BandShape, EqBand, VoiceEq, VoiceEqParams};
pub use gain::{Gain, GainPan};
pub use gate::{Gate, GateParams};
pub use highpass::{HighPass, HighPassParams, HighPassSlope};
pub use limiter::{LOOKAHEAD_MS, Limiter, LimiterParams};
pub use meter::{
    Ballistics, BallisticsOutput, CLIP_LEVEL_DB, ChannelReading, Meter, MeterError, RMS_WINDOW_MS,
};
pub use params::{ParamError, ParamInfo, Scale, Unit, all_params, find_param, param_info, params};
pub use popguard::{POP_GUARD_LOOKAHEAD_MS, PopGuard, PopGuardParams};
pub use preset::{LoadedPreset, LoudnessTarget, PRESET_SCHEMA, Preset, PresetError, VoicePreset};
pub use voicefx::{
    FX_PARAMS, FxParamInfo, FxUnit, LoadedVoiceEffect, PITCH_MAX_HZ, PITCH_MIN_HZ, PitchTracker,
    VOICE_EFFECT_SCHEMA, VOICE_FX_FADE_MS, VOICE_FX_LATENCY_MS, VoiceEffect, VoiceEffectPreset,
    VoiceFx, VoiceFxParams, VoiceFxSettings, fx_param,
};

/// The lowest level any meter reports, in dB. Silence (minus infinity) is reported as this, so
/// readings are always finite and can be sent as JSON.
pub const SILENCE_DB: f32 = -120.0;

/// Why a stage stopped and wrote silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The input block held NaN or infinity.
    NonFiniteInput,
    /// The stage's own output went NaN or infinite (it should never happen; it is caught anyway).
    NonFiniteOutput,
}

/// One processing stage.
///
/// `process` works in place. A stage never allocates in `process` (see the crate docs).
pub trait Stage: Send {
    /// Processes one block in place. Any length is fine, including zero.
    fn process(&mut self, buf: &mut [f32]);
    /// How many samples (frames) the stage delays the signal.
    fn latency(&self) -> usize;
    /// Clears all internal state (filters, envelopes, delay lines). Keeps the parameters.
    fn reset(&mut self);
    /// The first fault since the last [`Stage::clear_fault`], if any.
    fn fault(&self) -> Option<Fault>;
    /// Forgets the fault, for example after the breaker has turned the stage back on.
    fn clear_fault(&mut self);
}

/// dB to linear amplitude.
#[inline]
pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Linear amplitude to dB, floored at [`SILENCE_DB`].
#[inline]
pub fn lin_to_db(lin: f32) -> f32 {
    if lin > 0.0 {
        (20.0 * lin.log10()).max(SILENCE_DB)
    } else {
        SILENCE_DB
    }
}

/// One-pole smoothing coefficient for a time constant in milliseconds.
#[inline]
pub(crate) fn time_coef(ms: f32, sample_rate: f32) -> f32 {
    let samples = ms * 0.001 * sample_rate;
    if samples <= 1.0e-3 {
        0.0
    } else {
        (-1.0 / samples).exp()
    }
}

#[inline]
pub(crate) fn all_finite(buf: &[f32]) -> bool {
    buf.iter().all(|x| x.is_finite())
}

/// Implements [`Stage`] for a type with `run(&mut self, &mut [f32])`, `reset_state(&mut self)`,
/// `latency_samples(&self) -> usize` and a field `fault: Option<Fault>`. Adds the NaN/Inf guard.
macro_rules! guarded_stage {
    ($t:ty) => {
        impl $crate::Stage for $t {
            fn process(&mut self, buf: &mut [f32]) {
                if !$crate::all_finite(buf) {
                    buf.fill(0.0);
                    self.reset_state();
                    self.fault.get_or_insert($crate::Fault::NonFiniteInput);
                    return;
                }
                self.run(buf);
                if !$crate::all_finite(buf) {
                    buf.fill(0.0);
                    self.reset_state();
                    self.fault.get_or_insert($crate::Fault::NonFiniteOutput);
                }
            }
            fn latency(&self) -> usize {
                self.latency_samples()
            }
            fn reset(&mut self) {
                self.reset_state();
            }
            fn fault(&self) -> Option<$crate::Fault> {
                self.fault
            }
            fn clear_fault(&mut self) {
                self.fault = None;
            }
        }
    };
}
pub(crate) use guarded_stage;
