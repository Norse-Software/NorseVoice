use std::fmt;
use std::io;

/// Errors from this crate.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The journal could not be read or written.
    Journal(String),
    /// A caller mistake or a take that cannot be handled.
    Invalid(String),
    /// The caller is the agent and the action must be confirmed by the person in the app
    /// (resume, start, continue: D17.20, research 05 section 8).
    NeedsConfirmation(String),
    /// `expect_version` did not match: somebody changed the edit list in between.
    VersionMismatch {
        expected: u64,
        actual: u64,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Journal(m) => write!(f, "journal error: {m}"),
            Error::Invalid(m) => write!(f, "{m}"),
            Error::NeedsConfirmation(what) => {
                write!(f, "{what}: needs confirmation in the app")
            }
            Error::VersionMismatch { expected, actual } => write!(
                f,
                "the edit list changed (expected version {expected}, found {actual})"
            ),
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
