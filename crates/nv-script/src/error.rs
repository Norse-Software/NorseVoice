use std::fmt;
use std::io;

/// Errors returned by `nv-script`.
#[derive(Debug)]
pub enum ScriptError {
    /// Failed to read a script file.
    Io(io::Error),
    /// Invalid parser configuration or malformed input.
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, ScriptError>;

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScriptError::Io(e) => write!(f, "script I/O error: {e}"),
            ScriptError::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ScriptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ScriptError::Io(e) => Some(e),
            ScriptError::Invalid(_) => None,
        }
    }
}

impl From<io::Error> for ScriptError {
    fn from(e: io::Error) -> Self {
        ScriptError::Io(e)
    }
}

impl From<nv_record::Error> for ScriptError {
    fn from(e: nv_record::Error) -> Self {
        match e {
            nv_record::Error::Io(io) => ScriptError::Io(io),
            other => ScriptError::Invalid(other.to_string()),
        }
    }
}
