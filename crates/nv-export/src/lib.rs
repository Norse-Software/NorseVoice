//! Norse Voice: export to WAV, AIFF, CAF, FLAC, ALAC, MP3, Opus, Vorbis (AAC via ffmpeg) with loudness normalisation
//!
//! Plan: our design notes (D17).
//!
//! The crate takes recorded audio ([`Audio`], or a WAV file) and writes an export. It
//! never touches an audio device and never starts a thread of its own: call
//! [`export`] from a worker thread, give it a [`Control`] to receive progress and to
//! cancel, and keep the UI thread free.
//!
//! ```no_run
//! use nv_export::*;
//! let audio = Audio::read_wav("take.wav".as_ref())?;
//! let caps = Capabilities::detect(); // once, when the export window opens
//! let presets = available_presets(&caps); // AAC is absent without ffmpeg
//! let preset = preset_by_id("podcast-mp3-128-mono").unwrap();
//! let cancel = CancelToken::new();
//! let mut ctl = Control::new(cancel.clone(), Some(Box::new(|p| eprintln!("{:?}", p))));
//! let done = export(&audio, &preset.settings, "episode.mp3".as_ref(), &caps, false, &mut ctl)?;
//! println!("{:?}", done.loudness);
//! # let _ = presets;
//! # Ok::<(), ExportError>(())
//! ```
//!
//! # Formats and licences
//!
//! Codecs are built into the binary (D17 point 8). AAC is not: it only runs through
//! the user's own `ffmpeg` as a separate process (D17 point 11), and the preset is
//! hidden when `ffmpeg -encoders` does not list `aac`. fdk-aac is never used.
//!
//! | Format | Crate | Crate licence | Underlying code | Its licence | C? |
//! |---|---|---|---|---|---|
//! | WAV, BWF | own writer (`lossless`) | GPL-3.0-or-later | – | – | no |
//! | AIFF, CAF (PCM) | own writer | GPL-3.0-or-later | – | – | no |
//! | FLAC | `libflac-rs` | BSD-3-Clause | port of libFLAC 1.4.3 | BSD-3-Clause | no |
//! | ALAC (in CAF) | `alac-encoder` | Apache-2.0 OR MIT | port of Apple's ALAC | Apache-2.0 | no |
//! | MP3 | `mp3lame-encoder` + `mp3lame-sys` | LGPL-3.0 | LAME (built in, `decoder` off) | LGPL-2.0-or-later | yes |
//! | Opus | `opus` + `opusic-sys` | MIT OR Apache-2.0 / BSD-3-Clause | libopus (bundled, built with cmake) | BSD-3-Clause | yes |
//! | Ogg container | `ogg` | BSD-3-Clause | – | – | no |
//! | Vorbis | `vorbis_rs` + `aotuv_lancer_vorbis_sys` + `ogg_next_sys` | BSD-3-Clause | libvorbis with aoTuV and Lancer patches, libogg | BSD-3-Clause | yes |
//! | AAC / M4A | none; runs the user's `ffmpeg` | – | FFmpeg (their copy) | LGPL-2.1+ or GPL, their build | external |
//! | Loudness | `ebur128` | MIT | port of libebur128 | MIT | no |
//! | Tests only | `symphonia` | MPL-2.0 | – | – | no |
//!
//! LGPL and GPL-3.0 are compatible. The LGPL code (LAME) is linked statically, so a
//! release must ship the LAME licence text and the means to relink, which a source
//! release under GPL-3.0-or-later already provides. MP3 patents expired in 2017.
//!
//! # Build needs
//!
//! `libopus` is built from the bundled source with `cmake`, and LAME and libvorbis with
//! the C compiler (`cc`). Nothing needs a system library at build or run time. See the
//! packaging notes for the build tools.

#![deny(missing_docs)]

mod audio;
mod chapters;
mod control;
mod crossfade;
mod error;
mod export;
mod ffmpeg;
mod lossless;
mod lossy;
pub mod loudness;
mod presets;
mod report;
mod take;

pub use audio::{Audio, WavReader};
pub use chapters::{
    ChapterMark, ParsedId3Chapters, build_id3v2_chapters_tag, chapters_from_edits,
    format_ffmetadata, format_youtube_timestamp, format_youtube_timestamps, parse_id3v2_chapters,
};
pub use control::{CancelToken, Control, Progress, ProgressFn, Stage};
pub use crossfade::{DEFAULT_CUT_FADE_MS, crossfade_frames, crossfade_join, fade_cut_boundaries};
pub use error::ExportError;
pub use export::{
    ConflictPolicy, ExportOutcome, check_dir_writable, export, export_wav_file,
    export_with_chapters, loudness_preview, resolve_batch_paths, resolve_unique_path,
    resolve_unique_path_against,
};
pub use ffmpeg::{Ffmpeg, build_aac_args, encode_aac_with_chapters};
pub use lossless::PcmDepth;
pub use lossy::encode_mp3_with_chapters;
pub use loudness::{LoudnessReport, LoudnessTarget, Measurement};
pub use presets::{
    Capabilities, ChannelMode, ExportSettings, Format, Preset, SMALL_FILE_ID, SMALL_FILE_KBPS,
    Setting, all_presets, available_presets, preset_by_id,
};
pub use report::{ExportBatchReport, ExportFileReport};
pub use take::{
    AssemblyOptions, DEFAULT_ROOM_TONE_FADE_MS, ExportScope, ExportedItem, NamedRange,
    PlannedExportPath, ROOM_TONE_FILE, RoomToneFill, TakeExportOptions, TakeExportOutcome,
    TrackSelection, assemble_part_plan, assemble_track_plan, assemble_track_plan_from_audio,
    export_part_plan, export_take_to_dir, export_take_to_file, format_chapter_stem,
    plan_take_export_paths, plan_take_timestamps_path,
};
