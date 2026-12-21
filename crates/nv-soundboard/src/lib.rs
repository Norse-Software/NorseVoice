//! Norse Voice soundboard data model, persistence, validation, decoding, library, and LUFS normalization (D17.33).
//!
//! Covers SB0 (license audit of `symphonia` 0.6.1), SB1 (pure soundboard data model,
//! `bank.toml` `schema = 1`/`2` persistence, validation, and EBU R128 normalization planning), and
//! SB2 (`symphonia` + `opus`/`ogg` decoding, 48 kHz Kaiser resampling, clip library import,
//! waveform thumbnails, and default board setup with one local test tone), and the sound
//! generator (`synth`, D17.44: sounds made by code from fixed recipes, no sound files).
//!
//! # SB0: `symphonia` 0.6 License Audit
//!
//! Verified against `Cargo.lock` and the Cargo registry sources: `symphonia` `0.6.1` and all
//! 15 subcrates (`symphonia-core`, `symphonia-bundle-flac`, `symphonia-bundle-mp3`,
//! `symphonia-codec-*`, `symphonia-format-*`, `symphonia-metadata`, `symphonia-common`) declare
//! `MPL-2.0` in `Cargo.toml` and use MPL-2.0 Exhibit A headers without Exhibit B
//! (`"Incompatible With Secondary Licenses"`). Under MPL-2.0 §3.3, they are compatible with
//! `GPL-3.0-or-later`. See `LICENSES.md` for full details.

#![deny(missing_docs)]

pub mod bus;
pub mod catalog;
pub mod decode;
pub mod error;
pub mod library;
pub mod loudness;
pub mod model;
pub mod paths;
pub mod store;
pub mod synth;
pub mod transfer;
pub mod waveform;

pub use bus::{BUS_FILE_NAME, BusSettings};
pub use catalog::{
    CleanPatch, ClipInfoPatch, Credits, LibraryClip, LibraryUse, build_library, credits_text,
    license_requires_credit, set_clip_info,
};
pub use decode::{
    CHANNELS, DEFAULT_MAX_DURATION_MS, DEFAULT_MAX_FILE_BYTES, DecodeLimits, DecodedAudio,
    MAX_CHANNELS, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, SAMPLE_RATE, decode_bytes, decode_file,
    decode_file_with_limits, downmix_to_stereo, resample, resample_to_48k,
};
pub use error::{Result, SoundboardError};
pub use library::{
    ClipImportOptions, ImportedClip, SUPPORTED_AUDIO_EXTENSIONS, TEST_TONE_DURATION_MS,
    TEST_TONE_PAD_ID, create_default_board_with_test_tone, import_clip,
    is_supported_audio_extension, is_supported_audio_path, resolve_clip_path, sha256_bytes,
    sha256_file, synthesize_test_tone_48k_stereo,
};
pub use loudness::{
    ClipMeasurement, DEFAULT_CEILING_DBTP, DEFAULT_TARGET_LUFS, INTEGRATED_MIN_DURATION_MS,
    MAX_AUTO_GAIN_DB, MAX_TARGET_LUFS, MIN_TARGET_LUFS, NormalizationConfig, analyze_and_plan,
    measure_clip_loudness, plan_normalization,
};
pub use model::{
    BANK_SCHEMA, BANK_SCHEMA_V1, BANK_SCHEMA_V2, Bank, ClipRef, ClipStorage, DEFAULT_FADE_IN_MS,
    DEFAULT_FADE_OUT_MS, LoudnessBasis, LoudnessMetadata, MAX_AUTHOR_LEN, MAX_BANKS,
    MAX_CLIP_PATH_LEN, MAX_CLIP_TAGS, MAX_FADE_MS, MAX_ID_LEN, MAX_LICENSE_LEN, MAX_MANUAL_GAIN_DB,
    MAX_NAME_LEN, MAX_PADS_PER_BANK, MAX_SOURCE_URL_LEN, MAX_TAG_LEN, MAX_VOICE_FX_CHANNEL_LEN,
    MAX_VOICE_FX_ID_LEN, MIN_MANUAL_GAIN_DB, Pad, PadTint, PlayMode, VoiceFxPad, clean_info_text,
    clean_source_url, clean_tags, sanitize_id, validate_bank_set, validate_id, validate_name,
    validate_safe_filename,
};
pub use paths::{
    banks_dir_from_env, cache_dir_from_env, clips_dir_from_env, default_banks_dir,
    default_cache_dir, default_clips_dir,
};
pub use store::{BANK_FILE_NAME, BankStore};
pub use synth::{
    BRIGHTNESS_RANGE, DEFAULT_BRIGHTNESS, GENERATED_AUTHOR, GENERATED_LICENSE, GENERATED_TAG,
    GeneratedClip, GeneratedSound, InfoChunk, MAX_TRUE_PEAK_DBTP, PITCH_RANGE, RECIPES, Recipe,
    RecipeInfo, ResolvedParams, SynthParams, generate_clip, plan_generated, read_generated_info,
    store_generated, synthesize,
};
pub use transfer::{
    EXPORT_CLIPS_DIR, ExportReport, FolderScan, MAX_BANK_FILE_BYTES, MAX_SCAN_DEPTH,
    MAX_SCAN_ENTRIES, bank_folder_clip_path, check_export_destination, export_bank,
    file_matches_sha, read_bank_folder, scan_audio_folder, scan_audio_folder_with_entry_limit,
};
pub use waveform::{DEFAULT_THUMB_POINTS, MAX_THUMB_POINTS, WaveformBin, WaveformThumb};
