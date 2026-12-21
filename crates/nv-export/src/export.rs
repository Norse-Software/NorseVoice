//! The export pipeline: mix, resample, normalise, encode, write.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::audio::Audio;
use crate::chapters::ChapterMark;
use crate::control::{Control, Stage};
use crate::error::ExportError;
use crate::ffmpeg;
use crate::lossless;
use crate::lossy;
use crate::loudness::{self, LoudnessReport, Measurement};
use crate::presets::{Capabilities, ChannelMode, ExportSettings, Format};
use crate::report::ExportFileReport;

/// What to do when a target output path already exists on disk or collides within a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Never overwrite: append `" (2)"`, `" (3)"`, ... via [`resolve_unique_path`].
    #[default]
    Unique,
    /// Fail with [`ExportError::AlreadyExists`].
    Fail,
    /// Replace an existing file on disk (while still disambiguating duplicate names
    /// produced within the same batch).
    Overwrite,
}

/// What an export produced.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportOutcome {
    /// The finished file.
    pub path: PathBuf,
    /// Its size in bytes.
    pub bytes: u64,
    /// Sample rate of the exported audio.
    pub sample_rate: u32,
    /// Channels of the exported audio.
    pub channels: u16,
    /// Frames in the exported audio (before any codec delay).
    pub frames: usize,
    /// Output format used for this export.
    pub format: Format,
    /// Measured loudness before normalisation (or of the exported audio when
    /// normalisation is disabled), when measurable.
    pub measured: Option<Measurement>,
    /// The "measured / target / change" report, if the preset normalises.
    pub loudness: Option<LoudnessReport>,
}

impl ExportOutcome {
    /// Exported audio duration in seconds (before any codec delay).
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.sample_rate as f64
        }
    }

    /// Build a rich [`ExportFileReport`] for this single-file export outcome.
    pub fn to_report(&self, label: &str) -> ExportFileReport {
        ExportFileReport::from_single_outcome(label, self)
    }
}

/// The audio after channel mixing and resampling, as the encoder will get it.
pub(crate) fn prepare(
    audio: &Audio,
    settings: &ExportSettings,
    ctl: &mut Control,
) -> Result<Audio, ExportError> {
    let channels = match settings.channels {
        ChannelMode::AsSource => audio.channels,
        ChannelMode::Mono => 1,
        ChannelMode::Stereo => 2,
    };
    let mut rate = settings.sample_rate.unwrap_or(audio.sample_rate);
    match settings.format {
        Format::Opus { .. } if !lossy::OPUS_RATES.contains(&rate) => rate = 48_000,
        Format::Mp3 { .. } if !lossy::MP3_RATES.contains(&rate) => rate = 48_000,
        _ => {}
    }
    let mixed = audio.with_channels(channels)?;
    if mixed.sample_rate == rate {
        return Ok(mixed);
    }
    mixed.resampled(rate, &mut |f| ctl.step(f))
}

/// What the loudness step would report for these settings, without writing anything.
/// Use it for the live line in the export window. Returns `None` if the preset does
/// not normalise.
pub fn loudness_preview(
    audio: &Audio,
    settings: &ExportSettings,
    ctl: &mut Control,
) -> Result<Option<LoudnessReport>, ExportError> {
    let Some(target) = settings.loudness else {
        return Ok(None);
    };
    // Measuring needs the mix-down but not the resampling; R128 is rate-independent
    // to within a few hundredths of a LU.
    let channels = match settings.channels {
        ChannelMode::AsSource => audio.channels,
        ChannelMode::Mono => 1,
        ChannelMode::Stereo => 2,
    };
    let mixed = audio.with_channels(channels)?;
    ctl.stage(Stage::Normalising, 0.0, 1.0)?;
    loudness::plan(&mixed, &target, &mut |f| ctl.step(f)).map(Some)
}

fn numbered_path_candidate(path: &Path, n: usize) -> Option<PathBuf> {
    let stem = path.file_stem()?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let ext = path.extension();
    let mut name = OsString::from(stem);
    name.push(format!(" ({n})"));
    if let Some(ext) = ext {
        name.push(".");
        name.push(ext);
    }
    Some(match parent {
        Some(dir) => dir.join(&name),
        None => PathBuf::from(&name),
    })
}

fn resolve_unique_with<F>(path: &Path, mut is_taken: F) -> PathBuf
where
    F: FnMut(&Path) -> bool,
{
    if !is_taken(path) {
        return path.to_path_buf();
    }
    if path.file_stem().is_none() {
        return path.to_path_buf();
    }
    for n in 2usize.. {
        let candidate = numbered_path_candidate(path, n)
            .expect("file_stem checked above so numbered candidate always succeeds");
        if !is_taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded range always finds a free suffix")
}

/// Pick a path that does not already exist by appending `" (2)"`, `" (3)"`, ...
/// before the file extension when `path` is already taken.
pub fn resolve_unique_path(path: &Path) -> PathBuf {
    resolve_unique_with(path, |p| p.symlink_metadata().is_ok())
}

/// Pure variant of [`resolve_unique_path`] checked against an in-memory set of
/// occupied paths (`existing`), without touching the filesystem.
pub fn resolve_unique_path_against(path: &Path, existing: &BTreeSet<PathBuf>) -> PathBuf {
    resolve_unique_with(path, |p| existing.contains(p))
}

/// Resolve a batch of `planned` output paths against an in-memory `existing` set and
/// against duplicates within `planned` itself.
///
/// Guarantees zero intra-batch collisions in deterministic input order:
/// - [`ConflictPolicy::Unique`]: appends `" (2)"`, `" (3)"`, ... whenever a path is in
///   `existing` or was already assigned to an earlier item in the batch.
/// - [`ConflictPolicy::Fail`]: returns [`ExportError::AlreadyExists`] on the first path
///   present in `existing` or duplicated within `planned`.
/// - [`ConflictPolicy::Overwrite`]: allows the first occurrence of a path to overwrite an
///   entry in `existing`, while still disambiguating any subsequent intra-batch duplicate
///   to a suffix that collides with neither `existing` nor the batch.
pub fn resolve_batch_paths<P: AsRef<Path>>(
    planned: &[P],
    existing: &BTreeSet<PathBuf>,
    conflict: ConflictPolicy,
) -> Result<Vec<PathBuf>, ExportError> {
    let resolved = resolve_batch_paths_with(planned, |p| existing.contains(p), conflict)?;
    Ok(resolved.into_iter().map(|(p, _)| p).collect())
}

pub(crate) fn resolve_batch_paths_with<P, F>(
    planned: &[P],
    mut exists_on_disk: F,
    conflict: ConflictPolicy,
) -> Result<Vec<(PathBuf, bool)>, ExportError>
where
    P: AsRef<Path>,
    F: FnMut(&Path) -> bool,
{
    let mut batch_used: BTreeSet<PathBuf> = BTreeSet::new();
    let mut resolved = Vec::with_capacity(planned.len());

    for raw_path in planned {
        let path = raw_path.as_ref();
        if path.as_os_str().is_empty() || path.file_name().is_none() {
            return Err(ExportError::InvalidInput(
                "output path has no file name".into(),
            ));
        }

        match conflict {
            ConflictPolicy::Unique => {
                let chosen =
                    resolve_unique_with(path, |c| batch_used.contains(c) || exists_on_disk(c));
                batch_used.insert(chosen.clone());
                resolved.push((chosen, false));
            }
            ConflictPolicy::Fail => {
                if batch_used.contains(path) || exists_on_disk(path) {
                    return Err(ExportError::AlreadyExists(path.to_path_buf()));
                }
                let owned = path.to_path_buf();
                batch_used.insert(owned.clone());
                resolved.push((owned, false));
            }
            ConflictPolicy::Overwrite => {
                if batch_used.contains(path) {
                    let chosen =
                        resolve_unique_with(path, |c| batch_used.contains(c) || exists_on_disk(c));
                    batch_used.insert(chosen.clone());
                    resolved.push((chosen, false));
                } else {
                    let existed = exists_on_disk(path);
                    let owned = path.to_path_buf();
                    batch_used.insert(owned.clone());
                    resolved.push((owned, existed));
                }
            }
        }
    }

    Ok(resolved)
}

/// Check that `dir` exists, is a folder, and can be written to.
///
/// Creates and immediately removes a hidden probe file to verify real filesystem
/// writability rather than relying on mode bits alone.
pub fn check_dir_writable(dir: &Path) -> Result<(), ExportError> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

    let probe_dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let meta = match std::fs::metadata(probe_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(ExportError::NotWritable {
                path: dir.to_path_buf(),
                reason: "folder does not exist".into(),
            });
        }
        Err(e) => {
            return Err(ExportError::NotWritable {
                path: dir.to_path_buf(),
                reason: e.to_string(),
            });
        }
    };
    if !meta.is_dir() {
        return Err(ExportError::NotWritable {
            path: dir.to_path_buf(),
            reason: "not a folder".into(),
        });
    }

    let pid = std::process::id();
    for _ in 0..16 {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = probe_dir.join(format!(".nv-write-check-{pid}-{seq}"));
        match OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(f) => {
                drop(f);
                let _ = std::fs::remove_file(&probe);
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(ExportError::NotWritable {
                    path: dir.to_path_buf(),
                    reason: e.to_string(),
                });
            }
        }
    }
    Err(ExportError::NotWritable {
        path: dir.to_path_buf(),
        reason: "could not create probe file".into(),
    })
}

/// Export `audio` to `out`.
///
/// This blocks until the file is done, so call it from a worker thread. Progress goes
/// to the callback in `ctl` (at most four times a second) and cancelling the token in
/// `ctl` stops the export with [`ExportError::Cancelled`]. The file is written to
/// `out` plus `.part` and moved into place at the end, so a cancelled or failed export
/// leaves nothing behind. An existing `out` is only replaced when `overwrite` is true.
pub fn export(
    audio: &Audio,
    settings: &ExportSettings,
    out: &Path,
    caps: &Capabilities,
    overwrite: bool,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    export_inner_with_chapters(
        audio,
        settings,
        out,
        caps,
        overwrite,
        true,
        true,
        &[],
        None,
        ctl,
    )
}

/// Export `audio` to `out`, embedding `chapters` in formats that support chapter metadata
/// (MP3 ID3v2 `CTOC`/`CHAP`, M4A/AAC `FFMETADATA1`). Formats without chapter support ignore
/// `chapters` cleanly.
#[allow(clippy::too_many_arguments)]
pub fn export_with_chapters(
    audio: &Audio,
    settings: &ExportSettings,
    out: &Path,
    caps: &Capabilities,
    overwrite: bool,
    chapters: &[ChapterMark],
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    export_inner_with_chapters(
        audio, settings, out, caps, overwrite, true, true, chapters, None, ctl,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn export_inner(
    audio: &Audio,
    settings: &ExportSettings,
    out: &Path,
    caps: &Capabilities,
    overwrite: bool,
    verify_dir: bool,
    emit_done: bool,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    export_inner_with_chapters(
        audio,
        settings,
        out,
        caps,
        overwrite,
        verify_dir,
        emit_done,
        &[],
        None,
        ctl,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn export_inner_with_chapters(
    audio: &Audio,
    settings: &ExportSettings,
    out: &Path,
    caps: &Capabilities,
    overwrite: bool,
    verify_dir: bool,
    emit_done: bool,
    chapters: &[ChapterMark],
    shared_gain_db: Option<f64>,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    if out.as_os_str().is_empty() || out.file_name().is_none() {
        return Err(ExportError::InvalidInput(
            "output path has no file name".into(),
        ));
    }
    if out.symlink_metadata().is_ok() && !overwrite {
        return Err(ExportError::AlreadyExists(out.to_path_buf()));
    }
    let ffmpeg = if settings.format.needs_ffmpeg() {
        Some(caps.ffmpeg.clone().ok_or(ExportError::FfmpegMissing)?)
    } else {
        None
    };
    if verify_dir {
        let dir = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        check_dir_writable(dir)?;
    }

    ctl.stage(Stage::Preparing, 0.0, 0.15)?;
    let mut prepared = prepare(audio, settings, ctl)?;

    ctl.stage(Stage::Normalising, 0.15, 0.2)?;
    let (measured, report) = match settings.loudness {
        Some(t) => {
            let r = match shared_gain_db {
                Some(gain) => {
                    loudness::apply_shared(&mut prepared, &t, gain, &mut |f| ctl.step(f))?
                }
                None => loudness::normalise(&mut prepared, &t, &mut |f| ctl.step(f))?,
            };
            (
                Some(Measurement {
                    lufs: r.measured_lufs,
                    true_peak_dbtp: r.measured_true_peak_dbtp,
                }),
                Some(r),
            )
        }
        None => {
            let m = if prepared.frames() > 0 {
                loudness::measure(&prepared).ok()
            } else {
                None
            };
            (m, None)
        }
    };

    ctl.stage(Stage::Encoding, 0.35, 0.63)?;
    let mut part: OsString = out.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = encode_to(
        &prepared,
        settings,
        audio.sample_rate,
        &part,
        ffmpeg,
        chapters,
        ctl,
    );
    if let Err(e) = result {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }

    ctl.stage(Stage::Finishing, 0.98, 0.02)?;
    let moved = if overwrite {
        std::fs::rename(&part, out)
    } else {
        // Do not clobber a file that appeared while we worked.
        std::fs::hard_link(&part, out).and_then(|_| std::fs::remove_file(&part))
    };
    if let Err(e) = moved {
        let _ = std::fs::remove_file(&part);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            ExportError::AlreadyExists(out.to_path_buf())
        } else {
            ExportError::Io(e)
        });
    }
    let bytes = std::fs::metadata(out)?.len();
    if emit_done {
        ctl.done();
    }
    Ok(ExportOutcome {
        path: out.to_path_buf(),
        bytes,
        sample_rate: prepared.sample_rate,
        channels: prepared.channels,
        frames: prepared.frames(),
        format: settings.format,
        measured,
        loudness: report,
    })
}

/// Read a WAV file and export it.
pub fn export_wav_file(
    input: &Path,
    settings: &ExportSettings,
    out: &Path,
    caps: &Capabilities,
    overwrite: bool,
    ctl: &mut Control,
) -> Result<ExportOutcome, ExportError> {
    let audio = Audio::read_wav(input)?;
    export(&audio, settings, out, caps, overwrite, ctl)
}

fn write_file(
    path: &Path,
    f: impl FnOnce(&mut BufWriter<File>) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    let mut w = BufWriter::new(File::create(path)?);
    f(&mut w)?;
    w.flush()?;
    Ok(())
}

fn encode_to(
    a: &Audio,
    settings: &ExportSettings,
    source_rate: u32,
    path: &Path,
    ffmpeg: Option<ffmpeg::Ffmpeg>,
    chapters: &[ChapterMark],
    ctl: &mut Control,
) -> Result<(), ExportError> {
    match settings.format {
        Format::Wav(d) => write_file(path, |w| lossless::write_wav(w, a, d, false, ctl)),
        Format::Bwf(d) => write_file(path, |w| lossless::write_wav(w, a, d, true, ctl)),
        Format::Aiff(d) => write_file(path, |w| lossless::write_aiff(w, a, d, ctl)),
        Format::Caf(d) => write_file(path, |w| lossless::write_caf(w, a, d, ctl)),
        Format::Alac => write_file(path, |w| lossless::write_alac_caf(w, a, 16, ctl)),
        Format::Flac { bits } => {
            if bits != 16 && bits != 24 {
                return Err(ExportError::Unsupported(
                    "FLAC export is 16 or 24-bit".into(),
                ));
            }
            let bytes = lossless::flac_bytes(a, bits as u32, ctl)?;
            write_file(path, |w| Ok(w.write_all(&bytes)?))
        }
        Format::Mp3 { kbps } => {
            let bytes = lossy::encode_mp3_with_chapters(a, kbps, chapters, ctl)?;
            write_file(path, |w| Ok(w.write_all(&bytes)?))
        }
        Format::Opus { kbps } => {
            // Opus only runs at 48 kHz internally; resample here if `prepare` left a
            // lower supported rate.
            let a48;
            let src = if a.sample_rate == 48_000 {
                a
            } else {
                a48 = a.resampled(48_000, &mut |f| ctl.step(f))?;
                &a48
            };
            let bytes = lossy::encode_opus(src, kbps, source_rate, ctl)?;
            write_file(path, |w| Ok(w.write_all(&bytes)?))
        }
        Format::Vorbis { kbps } => {
            let bytes = lossy::encode_vorbis(a, kbps, ctl)?;
            write_file(path, |w| Ok(w.write_all(&bytes)?))
        }
        Format::Aac { kbps } => {
            let ff = ffmpeg.ok_or(ExportError::FfmpegMissing)?;
            ffmpeg::encode_aac_with_chapters(&ff, a, kbps, path, chapters, ctl)
        }
    }
}
