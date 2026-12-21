//! Error type.

use std::fmt;

/// Everything that can go wrong during an export.
#[derive(Debug)]
pub enum ExportError {
    /// The caller cancelled the export. No output file is left behind.
    Cancelled,
    /// Bad input audio or settings.
    InvalidInput(String),
    /// The settings are not valid for the chosen format.
    Unsupported(String),
    /// The output file exists and `overwrite` is off.
    AlreadyExists(std::path::PathBuf),
    /// The destination folder is missing, not a folder, or cannot be written to.
    NotWritable {
        /// The destination folder.
        path: std::path::PathBuf,
        /// Why it cannot be used.
        reason: String,
    },
    /// AAC was asked for but no usable `ffmpeg` was found.
    FfmpegMissing,
    /// `ffmpeg` ran and failed.
    Ffmpeg(String),
    /// An encoder library reported a failure.
    Codec(String),
    /// File system error.
    Io(std::io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "export cancelled"),
            Self::InvalidInput(m) => write!(f, "invalid input: {m}"),
            Self::Unsupported(m) => write!(f, "unsupported setting: {m}"),
            Self::AlreadyExists(p) => write!(f, "{} already exists", p.display()),
            Self::NotWritable { path, reason } => {
                write!(f, "cannot write to {}: {reason}", path.display())
            }
            Self::FfmpegMissing => write!(f, "AAC needs FFmpeg, which is not installed."),
            Self::Ffmpeg(m) => write!(f, "ffmpeg failed: {m}"),
            Self::Codec(m) => write!(f, "encoder error: {m}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ExportError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
