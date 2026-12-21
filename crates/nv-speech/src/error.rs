//! Error type for `nv-speech`.

use std::fmt;
use std::io;

/// Result alias for `nv-speech`.
pub type Result<T> = std::result::Result<T, SpeechError>;

/// What can go wrong while transcribing, reading a transcript or planning cuts.
#[derive(Debug)]
pub enum SpeechError {
    /// Filesystem I/O failure.
    Io(io::Error),
    /// Bad audio, bad parameters or a transcript that does not hold together.
    InvalidInput(String),
    /// The model could not be loaded or the recogniser failed.
    Model(String),
    /// `transcript.json` could not be parsed or has another schema.
    Transcript(String),
    /// A word or gap id that is not in the transcript.
    UnknownId(u32),
    /// More word ranges in one call than [`crate::MAX_RANGES_PER_CALL`].
    TooManyRanges {
        /// Ranges asked for (after joining neighbours).
        got: usize,
        /// The limit.
        max: usize,
    },
    /// The job was cancelled through [`crate::CancelToken`].
    Cancelled,
}

impl fmt::Display for SpeechError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::InvalidInput(m) => write!(f, "invalid input: {m}"),
            Self::Model(m) => write!(f, "speech model: {m}"),
            Self::Transcript(m) => write!(f, "transcript: {m}"),
            Self::UnknownId(id) => write!(f, "no word or gap with id {id}"),
            Self::TooManyRanges { got, max } => {
                write!(
                    f,
                    "{got} word ranges in one call, at most {max} are allowed"
                )
            }
            Self::Cancelled => write!(f, "transcription was cancelled"),
        }
    }
}

impl std::error::Error for SpeechError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for SpeechError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
