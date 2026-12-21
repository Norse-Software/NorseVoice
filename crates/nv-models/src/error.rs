//! Errors, each with a message a person can act on.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// What went wrong.
#[derive(Debug)]
pub enum Error {
    /// The id is not on the fixed list of models.
    UnknownModel(String),
    /// An imported file matches no model on the list.
    UnknownFile {
        /// The file that was offered.
        path: PathBuf,
        /// Why it was refused.
        reason: String,
    },
    /// The file has the wrong SHA-256. A downloaded part file has been deleted.
    ChecksumMismatch {
        /// The model.
        id: String,
        /// The pinned sum.
        expected: String,
        /// The sum of the file.
        actual: String,
    },
    /// The file has the wrong size.
    SizeMismatch {
        /// The model.
        id: String,
        /// The pinned size in bytes.
        expected: u64,
        /// The size of the file.
        actual: u64,
    },
    /// A download, import or delete of this model is already running.
    Busy(String),
    /// The download was cancelled. The part file is kept, so the next download resumes.
    Cancelled,
    /// The server sent nothing for too long. The part file is kept.
    Stalled,
    /// Not enough free space in the models folder.
    NotEnoughSpace {
        /// Bytes needed, including a small reserve.
        needed: u64,
        /// Bytes free.
        available: u64,
    },
    /// The address is not one the list allows (https on the fixed hosts only).
    ForbiddenUrl(String),
    /// The server answered with an unexpected HTTP status.
    Http(u16),
    /// The network failed (DNS, connection, TLS, timeout).
    Network(String),
    /// Neither `$XDG_DATA_HOME` nor `$HOME` is set.
    NoDataDir,
    /// A file operation failed.
    Io {
        /// What we were doing.
        what: String,
        /// The error.
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(what: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            what: what.into(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownModel(id) => write!(f, "\"{id}\" is not on the list of models"),
            Error::UnknownFile { path, reason } => {
                write!(f, "{} cannot be imported: {reason}", path.display())
            }
            Error::ChecksumMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "{id}: the SHA-256 is {actual}, but the list says {expected}; the file was not \
                 kept"
            ),
            Error::SizeMismatch {
                id,
                expected,
                actual,
            } => write!(f, "{id}: the file has {actual} bytes, expected {expected}"),
            Error::Busy(id) => write!(f, "{id} is already being downloaded or changed"),
            Error::Cancelled => write!(f, "the download was cancelled"),
            Error::Stalled => write!(f, "the server stopped sending data"),
            Error::NotEnoughSpace { needed, available } => write!(
                f,
                "not enough free disk space: {} MB needed, {} MB free",
                needed.div_ceil(1_000_000),
                available / 1_000_000
            ),
            Error::ForbiddenUrl(url) => {
                write!(f, "{url} is not an allowed download address")
            }
            Error::Http(status) => write!(f, "the server answered HTTP {status}"),
            Error::Network(e) => write!(f, "network error: {e}"),
            Error::NoDataDir => write!(f, "neither XDG_DATA_HOME nor HOME is set"),
            Error::Io { what, source } => write!(f, "{what}: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Result with [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
