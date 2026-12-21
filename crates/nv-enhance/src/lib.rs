//! Norse Voice: offline voice enhancement ("Enhance") with DeepFilterNet3 through tract.
//!
//! Plan: our design notes, phase E2 (D17.28, D17.32). A pure
//! library on the CPU: no service, no UI, no GPU and no network. A later wave puts it in the
//! worker process `norse-voice-enhance` (phase E1).
//!
//! * [`Enhancer::enhance_file`] enhances a take into a new 32-bit float WAV with the same rate,
//!   channel count and length, lined up sample for sample with the original. It works in chunks
//!   of 30 s with 2 s of warm-up and a short crossfade, on several threads; the result does not
//!   depend on the thread count. Progress is reported through a callback that can cancel (the
//!   partial file is deleted) or suspend (it is kept, and a run with `resume` continues it).
//! * [`Enhancer::enhance_range`] enhances a short range into a small file ("Preview 10 s").
//! * [`mix`] and [`mix_files`] blend original and enhanced audio: the "Strength" slider works
//!   without running the model again, and 0 % is the original bit for bit.
//! * [`DeepFilterNet3`] is the real model (48 kHz). Other rates are resampled in and out.
//! * [`FakeModel`] is a small spectral gate behind the same [`Denoiser`] trait, so everything but
//!   the model's quality is testable without weights.
//! * [`DEEPFILTERNET3`] pins the official model archive by name, size and SHA-256 for the model
//!   manager. The weights are not in this repository.
//!
//! The DeepFilterNet signal processing and inference code is copied from libDF (MIT OR
//! Apache-2.0, see `LICENSE-libDF` and the headers of `src/df/`).

mod df;
mod engine;
mod error;
mod fake;
mod mix;
mod model;
mod preview;
mod resample;
mod wav;

pub use engine::{Continue, EnhanceOptions, Enhancer, MODEL_RATE, PART_SUFFIX, Report};
pub use error::{Error, Result};
pub use fake::FakeModel;
pub use mix::{mix, mix_files, mix_in_place};
pub use model::{
    DEEPFILTERNET3, DeepFilterNet3, DenoiseSession, Denoiser, MODELS, ModelFiles, ModelPin,
    PinnedFile, sha256_hex, verify_bytes,
};
pub use preview::MAX_RANGE_SECONDS;
