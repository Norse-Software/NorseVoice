//! Soundboard clip import, content-addressed storage, path resolution, and default board setup.

use crate::decode::{
    CHANNELS, DecodeLimits, DecodedAudio, SAMPLE_RATE, decode_bytes, decode_file_with_limits,
    encode_wav_pcm16,
};
use crate::error::{Result, SoundboardError};
use crate::loudness::{NormalizationConfig, analyze_and_plan};
use crate::model::{
    Bank, ClipRef, ClipStorage, LoudnessMetadata, Pad, PadTint, PlayMode, validate_safe_filename,
};
use crate::store::{BankStore, write_atomic};
use crate::waveform::{DEFAULT_THUMB_POINTS, WaveformThumb};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// File extensions (lowercase, no dot) the soundboard can import. The one list every part of the
/// product uses: the service checks it, and the file browser offers exactly these.
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "bwf", "flac", "mp3", "ogg", "opus", "aiff", "aif", "caf", "m4a", "alac",
];

/// True when `ext` (with or without a leading dot, any case) is one of
/// [`SUPPORTED_AUDIO_EXTENSIONS`].
pub fn is_supported_audio_extension(ext: &str) -> bool {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    SUPPORTED_AUDIO_EXTENSIONS.contains(&ext.as_str())
}

/// True when `path` has a supported soundboard audio extension.
pub fn is_supported_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_supported_audio_extension)
}

/// Id of the one pad on the default board: the local test tone.
pub const TEST_TONE_PAD_ID: &str = "test-tone";

/// Duration of the synthesized local test tone in milliseconds (D17.33).
pub const TEST_TONE_DURATION_MS: u64 = 250;

/// Options controlling clip import, storage mode, loudness analysis, and thumbnailing.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipImportOptions {
    /// Whether to copy the clip into `clips_dir` (default) or link to the source path.
    pub storage: ClipStorage,
    /// File size and decoded duration bounds.
    pub limits: DecodeLimits,
    /// EBU R128 normalization configuration (`-18.0 LUFS` / `-1.0 dBTP` by default).
    pub normalization: NormalizationConfig,
    /// Number of min/max bins in the generated [`WaveformThumb`] (default `128`).
    pub thumbnail_points: usize,
}

impl Default for ClipImportOptions {
    fn default() -> Self {
        Self {
            storage: ClipStorage::Copied,
            limits: DecodeLimits::default(),
            normalization: NormalizationConfig::default(),
            thumbnail_points: DEFAULT_THUMB_POINTS,
        }
    }
}

/// Result of importing, validating, decoding, and analyzing a soundboard audio clip.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedClip {
    /// Validated clip reference (`Copied` relative filename in `clips_dir`, or `Linked` path).
    pub clip: ClipRef,
    /// Loudness analysis and normalization plan (`-18.0 LUFS` / `-1.0 dBTP` default).
    pub loudness: LoudnessMetadata,
    /// Compact min/max peak thumbnail for the pad trim inspector.
    pub thumbnail: WaveformThumb,
    /// Decoded, 48 kHz stereo `f32` audio buffer.
    pub audio: DecodedAudio,
}

impl ImportedClip {
    /// Builds a validated [`Pad`] from this imported clip with default settings (`OneShot`,
    /// `normalize = true`, `send_to_virtual_source = true`).
    pub fn to_pad(&self, id: impl Into<String>, label: impl Into<String>) -> Result<Pad> {
        let mut pad = Pad::new(id, label, self.clip.clone());
        pad.loudness = Some(self.loudness.clone());
        pad.validate()?;
        Ok(pad)
    }
}

/// Computes the 64-character lowercase SHA-256 hex digest of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    bytes_to_lower_hex(&digest)
}

/// Computes the 64-character lowercase SHA-256 hex digest of a regular file up to `max_bytes`.
pub fn sha256_file(path: &Path, max_bytes: u64) -> Result<String> {
    let meta = fs::metadata(path).map_err(SoundboardError::io)?;
    if !meta.is_file() {
        return Err(SoundboardError::Decode(format!(
            "path {} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(SoundboardError::Decode(format!(
            "file size ({} bytes) exceeds limit ({max_bytes} bytes)",
            meta.len()
        )));
    }

    let mut file = File::open(path).map_err(SoundboardError::io)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(SoundboardError::io)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(SoundboardError::Decode(format!(
                "file read exceeded size limit ({max_bytes} bytes)"
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(bytes_to_lower_hex(&hasher.finalize()))
}

/// Imports an audio file from `source_path`, validating, decoding to 48 kHz stereo `f32`,
/// analyzing EBU R128 loudness (`-18 LUFS` / `-1.0 dBTP`), generating a waveform thumbnail,
/// and either copying it safely into `clips_dir` ([`ClipStorage::Copied`]) or storing a
/// validated external link ([`ClipStorage::Linked`]).
pub fn import_clip(
    source_path: &Path,
    clips_dir: &Path,
    options: &ClipImportOptions,
) -> Result<ImportedClip> {
    options.limits.validate()?;
    options.normalization.validate()?;

    let meta = fs::metadata(source_path).map_err(SoundboardError::io)?;
    if !meta.is_file() {
        return Err(SoundboardError::Decode(format!(
            "clip path {} is not a regular file",
            source_path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(SoundboardError::Decode("audio file is empty".to_owned()));
    }
    if meta.len() > options.limits.max_file_bytes {
        return Err(SoundboardError::Decode(format!(
            "audio file size ({} bytes) exceeds limit ({} bytes)",
            meta.len(),
            options.limits.max_file_bytes
        )));
    }

    let sha256 = sha256_file(source_path, options.limits.max_file_bytes)?;
    let audio = decode_file_with_limits(source_path, options.limits)?;
    let duration_ms = audio.duration_ms();
    let loudness = analyze_and_plan(
        &audio.samples,
        audio.channels,
        audio.sample_rate,
        0,
        None,
        &options.normalization,
    )?;
    let thumbnail = audio.waveform_thumb(options.thumbnail_points)?;

    let original_name = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| validate_safe_filename("<import>", n).is_ok())
        .map(str::to_owned);

    let clip = match options.storage {
        ClipStorage::Copied => {
            let ext = sanitize_extension(source_path.extension().and_then(|e| e.to_str()));
            let bytes = fs::read(source_path).map_err(SoundboardError::io)?;
            let rel_name = store_unique_clip_bytes(
                clips_dir,
                &sha256,
                &ext,
                &bytes,
                options.limits.max_file_bytes,
            )?;
            ClipRef {
                path: rel_name,
                storage: ClipStorage::Copied,
                original_name,
                sha256: Some(sha256),
                duration_ms: Some(duration_ms),
                license: None,
                author: None,
                source_url: None,
                tags: Vec::new(),
            }
        }
        ClipStorage::Linked => {
            let canonical = fs::canonicalize(source_path).map_err(SoundboardError::io)?;
            let path_str = canonical
                .to_str()
                .ok_or_else(|| SoundboardError::InvalidClipRef {
                    pad_id: "<import>".to_owned(),
                    path: canonical.display().to_string(),
                    reason: "linked clip path must be valid UTF-8",
                })?;
            ClipRef {
                path: path_str.to_owned(),
                storage: ClipStorage::Linked,
                original_name,
                sha256: Some(sha256),
                duration_ms: Some(duration_ms),
                license: None,
                author: None,
                source_url: None,
                tags: Vec::new(),
            }
        }
    };

    clip.validate("<import>")?;

    Ok(ImportedClip {
        clip,
        loudness,
        thumbnail,
        audio,
    })
}

/// Resolves a validated [`ClipRef`] to its filesystem path (`clips_dir.join(&clip.path)` for
/// [`ClipStorage::Copied`], or `PathBuf::from(&clip.path)` for [`ClipStorage::Linked`]).
pub fn resolve_clip_path(clips_dir: &Path, clip: &ClipRef) -> Result<PathBuf> {
    clip.validate("<resolve>")?;
    match clip.storage {
        ClipStorage::Copied => Ok(clips_dir.join(&clip.path)),
        ClipStorage::Linked => Ok(PathBuf::from(&clip.path)),
    }
}

/// Ensures a default board exists on first launch (`D17.33`): an empty `"Bank 1"` containing
/// **only one locally synthesized 48 kHz WAV test tone** in `clips_dir`, with zero bundled
/// third-party sound packs.
///
/// If `banks_dir` already contains at least one valid bank, returns the lowest-index existing
/// bank without modifying anything on disk.
pub fn create_default_board_with_test_tone(banks_dir: &Path, clips_dir: &Path) -> Result<Bank> {
    let store = BankStore::new(banks_dir);
    let existing = store.list()?;
    if let Some(first) = existing.into_iter().next() {
        return Ok(first);
    }

    let raw_samples = synthesize_test_tone_48k_stereo();
    let wav_bytes = encode_wav_pcm16(&raw_samples, CHANNELS, SAMPLE_RATE)?;
    let sha256 = sha256_bytes(&wav_bytes);
    let decoded = decode_bytes(&wav_bytes, Some("wav"), DecodeLimits::default())?;
    let duration_ms = decoded.duration_ms();
    let loudness = analyze_and_plan(
        &decoded.samples,
        decoded.channels,
        decoded.sample_rate,
        0,
        None,
        &NormalizationConfig::default(),
    )?;

    let rel_path = store_unique_clip_bytes(
        clips_dir,
        &sha256,
        "wav",
        &wav_bytes,
        DecodeLimits::default().max_file_bytes,
    )?;

    let clip = ClipRef {
        path: rel_path,
        storage: ClipStorage::Copied,
        original_name: Some("test-tone.wav".to_owned()),
        sha256: Some(sha256),
        duration_ms: Some(duration_ms),
        license: None,
        author: None,
        source_url: None,
        tags: Vec::new(),
    };

    let mut pad = Pad::new(TEST_TONE_PAD_ID, "Test Tone", clip);
    pad.slot = Some(0);
    pad.tint = Some(PadTint::Accent);
    pad.mode = PlayMode::OneShot;
    pad.loudness = Some(loudness);

    let mut bank = Bank::new("bank-1", "Bank 1", 0)?;
    bank.pads.push(pad);
    store.save(&bank)?;
    Ok(bank)
}

/// Synthesizes a gentle 250 ms, 48 kHz stereo chime (440 Hz fundamental + subtle 880 Hz
/// harmonic with raised-cosine attack and smooth decay envelope, zero DC offset or clicks).
pub fn synthesize_test_tone_48k_stereo() -> Vec<f32> {
    let total_frames = ((u64::from(SAMPLE_RATE) * TEST_TONE_DURATION_MS) / 1_000) as usize;
    let attack_frames = ((u64::from(SAMPLE_RATE) * 10) / 1_000) as usize; // 10 ms soft attack
    let mut out = Vec::with_capacity(total_frames * usize::from(CHANNELS));

    for i in 0..total_frames {
        let t = i as f64 / f64::from(SAMPLE_RATE);
        let env = if i < attack_frames {
            let u = i as f64 / attack_frames as f64;
            0.5 * (1.0 - (std::f64::consts::PI * u).cos())
        } else {
            let decay_t = (i - attack_frames) as f64 / (total_frames - attack_frames).max(1) as f64;
            // Smooth raised-cosine tail so the chime ends cleanly at zero.
            0.5 * (1.0 + (std::f64::consts::PI * decay_t).cos()) * (-2.2 * decay_t).exp()
        };
        let carrier = 0.78 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()
            + 0.22 * (2.0 * std::f64::consts::PI * 880.0 * t).sin();
        let sample = (carrier * env * 0.25) as f32;
        out.push(sample);
        out.push(sample);
    }

    out
}

pub(crate) fn store_unique_clip_bytes(
    clips_dir: &Path,
    sha256: &str,
    ext: &str,
    bytes: &[u8],
    max_bytes: u64,
) -> Result<String> {
    fs::create_dir_all(clips_dir).map_err(SoundboardError::io)?;
    if fs::symlink_metadata(clips_dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(SoundboardError::io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to store clips in a symlinked clips directory",
        )));
    }

    for suffix in 0u32..=1000 {
        let filename = if suffix == 0 {
            format!("{sha256}.{ext}")
        } else {
            format!("{sha256}-{suffix}.{ext}")
        };
        let dest = clips_dir.join(&filename);
        match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SoundboardError::io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to overwrite symlinked clip path",
                    )));
                }
                if meta.is_file()
                    && let Ok(existing_hash) = sha256_file(&dest, max_bytes)
                    && existing_hash == sha256
                {
                    return Ok(filename);
                }
                // Collision with different bytes (or non-regular entry): try next suffix, never overwrite.
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_atomic(&dest, bytes).map_err(SoundboardError::io)?;
                return Ok(filename);
            }
            Err(e) => return Err(SoundboardError::io(e)),
        }
    }

    Err(SoundboardError::io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted unique filename suffixes while storing clip",
    )))
}

fn sanitize_extension(ext: Option<&str>) -> String {
    let cleaned: String = ext
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        "audio".to_owned()
    } else {
        cleaned
    }
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
