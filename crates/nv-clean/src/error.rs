//! Error types for `nv-clean`.

use std::fmt;
use std::io;

/// Result alias for `nv-clean` operations.
pub type Result<T> = std::result::Result<T, CleanError>;

/// Errors produced by offline clean-up analysis and processing.
#[derive(Debug)]
pub enum CleanError {
    /// Invalid audio layout, parameters, or non-finite samples.
    InvalidInput(String),
    /// No clean room tone segment could be captured or loaded.
    NoRoomTone(String),
    /// Loudness measurement error from `ebur128`.
    Loudness(String),
    /// Filesystem I/O failure.
    Io(io::Error),
    /// Job was cancelled via [`crate::CancelToken`].
    Cancelled,
}

impl fmt::Display for CleanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NoRoomTone(msg) => write!(f, "no room tone available: {msg}"),
            Self::Loudness(msg) => write!(f, "loudness measurement failed: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Cancelled => write!(f, "clean-up job was cancelled"),
        }
    }
}

impl std::error::Error for CleanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for CleanError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
