//! Norse Voice: on-device speech recognition (research 06, chapter 4, phase T2; D17.28, D17.32).
//!
//! A pure library: no service, no UI, no network. Nothing leaves the machine. The worker process
//! (wave E1) wraps it in jobs.
//!
//! * [`gpu`] (phase T4): the GPU backend this build has (Vulkan with the `vulkan` feature, none
//!   without) and the device list for the worker's probe.
//! * [`Transcriber`] runs whisper.cpp (through whisper-rs) on the CPU or a GPU and turns a take's
//!   WAV file into a [`Transcript`]. The audio is read in blocks and resampled to 16 kHz mono on the fly
//!   ([`audio`], [`resample`]).
//! * [`Transcript`] is `transcript.json` next to the take (schema 1): words with times in seconds
//!   of the raw take, probability, segment, filler flag, plus segments and voiced gaps.
//! * Word boundaries are snapped to the lowest energy within ±80 ms ([`snap`]), because the
//!   recogniser's own times are off by 20–100 ms. Neighbouring words share one boundary, so a cut
//!   never lands inside a word.
//! * [`filler`] flags hesitation words ("eh", "øh", "um", ...) and voiced gaps, a stretch of at
//!   least 150 ms of voice between two words that the recogniser dropped.
//! * [`edit`] joins the transcript with the cut list (`edits.toml`, D17.16): which words are struck
//!   through, and [`cut_words`] that turns word ids into [`nv_record::Op::Cut`]s on the snapped
//!   boundaries, at most [`MAX_RANGES_PER_CALL`] ranges per call (D17.17).
//! * [`catalog`] is the model list as data (NB-Whisper for Norwegian, Whisper large-v3-turbo for
//!   English) and [`pick_model`] chooses a size from the machine (D17.32). The list, the SHA-256
//!   pins and downloading belong to the model manager `nv-models`; this is its lean catalogue
//!   module under the old name.

#![deny(missing_docs)]

pub mod audio;
/// The speech models as data. The list lives in the lean catalogue of `nv-models` (so the service
/// can list models without compiling whisper.cpp); this is the same module under its old name.
pub use nv_models::speech as catalog;
pub mod edit;
pub mod energy;
mod error;
pub mod filler;
pub mod gpu;
pub mod resample;
pub mod snap;
pub mod transcriber;
pub mod transcript;
pub mod words;

pub use audio::{WHISPER_RATE, WavInfo, read_mono_16k, wav_info};
pub use catalog::{
    CATALOG, Family, Language, Machine, ModelChoice, ModelEntry, Quant, Size, catalog,
    model_by_file, model_by_id, models_dir, pick_follow_model, pick_model,
};
pub use edit::{
    MAX_RANGES_PER_CALL, WordCut, cut_gaps, cut_word_ranges, cut_words, group_ids, restore_words,
    word_cuts,
};
pub use energy::Envelope;
pub use error::{Result, SpeechError};
pub use filler::{FILLERS_EN, FILLERS_NB, MIN_GAP_S, find_voiced_gaps, is_filler, mark_fillers};
pub use resample::Resampler;
pub use snap::{SNAP_WINDOW_S, snap_words};
pub use transcriber::{
    CancelToken, Progress, ProgressFn, Source, Stage, Stats, TranscribeOptions, Transcriber,
    assemble, sha256_file,
};
pub use transcript::{
    Gap, GapKind, LOW_P, ModelRef, Segment, TRANSCRIPT_FILE, TRANSCRIPT_SCHEMA, Transcript, Word,
};
pub use words::{RawSegment, RawToken, words_from_segments};
