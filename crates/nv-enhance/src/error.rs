use std::fmt;
use std::io;

/// Errors from this crate. None of them leaves a partial output file behind, except
/// [`Error::Suspended`], which keeps it on purpose so the job can be resumed.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The input audio cannot be enhanced: NaN or infinite samples, or a format we do not read.
    InvalidAudio(String),
    /// The model files are missing, damaged, have the wrong checksum, or tract failed.
    Model(String),
    /// A caller mistake (options out of range, mismatched files).
    Invalid(String),
    /// The progress callback returned [`Continue::Cancel`](crate::Continue::Cancel). The partial
    /// output was deleted.
    Cancelled,
    /// The progress callback returned [`Continue::Suspend`](crate::Continue::Suspend). The partial
    /// output was kept next to the output path; run again with `resume` to finish it.
    Suspended,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::InvalidAudio(m) => write!(f, "invalid audio: {m}"),
            Error::Model(m) => write!(f, "model error: {m}"),
            Error::Invalid(m) => write!(f, "{m}"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::Suspended => write!(f, "suspended, can be resumed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
