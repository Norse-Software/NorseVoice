//! Error types for soundboard model validation, persistence, and loudness analysis.

use std::fmt;
use std::io;

/// Errors returned by soundboard bank/pad validation, persistence, and normalization planning.
#[derive(Debug, Clone, PartialEq)]
pub enum SoundboardError {
    /// Filesystem I/O failure.
    Io {
        /// Underlying OS I/O error kind.
        kind: io::ErrorKind,
        /// Human-readable error message.
        message: String,
    },
    /// TOML parsing or serialization error.
    Parse(String),
    /// The `bank.toml` file uses a schema version this build does not support.
    UnsupportedSchema {
        /// Schema version found in the file.
        found: u32,
        /// Schema version expected by this build.
        expected: u32,
    },
    /// An identifier (bank ID or pad ID) violates format or length rules.
    InvalidId {
        /// Kind of entity (`"bank"` or `"pad"`).
        kind: &'static str,
        /// Rejected identifier value.
        id: String,
        /// Reason why the identifier was rejected.
        reason: &'static str,
    },
    /// A display name or pad label is empty, too long, or contains control characters.
    InvalidName {
        /// Kind of entity (`"bank"` or `"pad"`).
        kind: &'static str,
        /// Reason why the name was rejected.
        reason: &'static str,
    },
    /// A bank index or pad slot is out of bounds.
    InvalidIndex {
        /// Kind of index (`"bank"` or `"pad slot"`).
        kind: &'static str,
        /// Out-of-bounds index value.
        index: usize,
        /// Exclusive upper bound.
        max: usize,
    },
    /// More banks than allowed (`MAX_BANKS`) were supplied.
    TooManyBanks {
        /// Supplied bank count.
        count: usize,
        /// Maximum allowed bank count.
        max: usize,
    },
    /// A bank contains more pads than allowed (`MAX_PADS_PER_BANK`).
    TooManyPads {
        /// Identifier of the bank exceeding the pad limit.
        bank_id: String,
        /// Pad count in the bank.
        count: usize,
        /// Maximum allowed pads per bank.
        max: usize,
    },
    /// Two banks share the same ID.
    DuplicateBankId(String),
    /// Two banks share the same 0-based index.
    DuplicateBankIndex(u8),
    /// Two pads in the same bank share the same ID.
    DuplicatePadId {
        /// Identifier of the bank containing the duplicate pad ID.
        bank_id: String,
        /// Duplicate pad ID.
        pad_id: String,
    },
    /// Two pads in the same bank claim the same explicit slot.
    DuplicatePadSlot {
        /// Identifier of the bank containing the duplicate slot.
        bank_id: String,
        /// Duplicate 0-based slot index.
        slot: u8,
    },
    /// Invalid trim range (`start >= end` or outside clip duration).
    InvalidTrim {
        /// Identifier of the pad (or `"<clip>"` during standalone measurement).
        pad_id: String,
        /// Trim start offset in milliseconds.
        start_ms: u64,
        /// Optional trim end offset in milliseconds.
        end_ms: Option<u64>,
        /// Known clip duration in milliseconds, if available.
        duration_ms: Option<u64>,
        /// Reason why the trim range was rejected.
        reason: &'static str,
    },
    /// Fade duration is outside allowed bounds.
    InvalidFade {
        /// Identifier of the pad.
        pad_id: String,
        /// Field name (`"fade_in_ms"` or `"fade_out_ms"`).
        field: &'static str,
        /// Rejected fade duration in milliseconds.
        value_ms: u64,
        /// Maximum allowed fade duration in milliseconds.
        max_ms: u64,
    },
    /// Gain or loudness parameter is non-finite or outside allowed bounds.
    InvalidGain {
        /// Identifier of the pad.
        pad_id: String,
        /// Field name (`"gain_db"` or `"loudness.*"`).
        field: &'static str,
        /// Rejected value in dB or LUFS.
        value_db: f64,
        /// Reason why the value was rejected.
        reason: &'static str,
    },
    /// Clip path or metadata is unsafe or malformed.
    InvalidClipRef {
        /// Identifier of the pad.
        pad_id: String,
        /// Rejected path or filename.
        path: String,
        /// Reason why the clip reference was rejected.
        reason: &'static str,
    },
    /// A clip info field (license, author, source link, tags) is not acceptable.
    InvalidClipInfo {
        /// Which field.
        what: &'static str,
        /// Why it was refused.
        reason: &'static str,
    },
    /// A "Voice effect" pad is not acceptable.
    InvalidVoiceFx {
        /// The pad.
        pad_id: String,
        /// Why it was refused.
        reason: &'static str,
    },
    /// Exporting or importing a bank folder failed (plain-English reason).
    Transfer(String),
    /// Audio buffer or normalization configuration passed to loudness analysis is invalid.
    InvalidAudio(String),
    /// Audio decoding, probing, resampling, or format error.
    Decode(String),
    /// A sound recipe or its controls were not accepted (plain-English reason).
    Synth(String),
    /// Loudness measurement backend (`ebur128`) error.
    LoudnessBackend(String),
    /// Requested bank was not found in the store.
    BankNotFound(String),
    /// Attempted to create a bank with an ID or index that already exists.
    BankConflict(String),
}

impl SoundboardError {
    pub(crate) fn io(err: io::Error) -> Self {
        Self::Io {
            kind: err.kind(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for SoundboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { message, .. } => write!(f, "soundboard I/O error: {message}"),
            Self::Parse(msg) => write!(f, "soundboard TOML error: {msg}"),
            Self::UnsupportedSchema { found, expected } => write!(
                f,
                "unsupported soundboard bank schema {found} (expected {expected})"
            ),
            Self::InvalidClipInfo { what, reason } => {
                write!(f, "invalid clip {what}: {reason}")
            }
            Self::InvalidVoiceFx { pad_id, reason } => {
                write!(f, "invalid voice effect pad {pad_id:?}: {reason}")
            }
            Self::Transfer(msg) => write!(f, "{msg}"),
            Self::InvalidId { kind, id, reason } => {
                write!(f, "invalid {kind} id {id:?}: {reason}")
            }
            Self::InvalidName { kind, reason } => write!(f, "invalid {kind} name: {reason}"),
            Self::InvalidIndex { kind, index, max } => {
                write!(f, "{kind} index {index} out of range (must be < {max})")
            }
            Self::TooManyBanks { count, max } => {
                write!(f, "too many banks ({count}; maximum is {max})")
            }
            Self::TooManyPads {
                bank_id,
                count,
                max,
            } => write!(
                f,
                "bank {bank_id:?} has too many pads ({count}; maximum is {max})"
            ),
            Self::DuplicateBankId(id) => write!(f, "duplicate bank id {id:?}"),
            Self::DuplicateBankIndex(idx) => write!(f, "duplicate bank index {idx}"),
            Self::DuplicatePadId { bank_id, pad_id } => {
                write!(f, "duplicate pad id {pad_id:?} in bank {bank_id:?}")
            }
            Self::DuplicatePadSlot { bank_id, slot } => {
                write!(f, "duplicate pad slot {slot} in bank {bank_id:?}")
            }
            Self::InvalidTrim {
                pad_id,
                start_ms,
                end_ms,
                duration_ms,
                reason,
            } => write!(
                f,
                "invalid trim for pad {pad_id:?} (start={start_ms}ms, end={end_ms:?}, duration={duration_ms:?}): {reason}"
            ),
            Self::InvalidFade {
                pad_id,
                field,
                value_ms,
                max_ms,
            } => write!(
                f,
                "invalid {field} for pad {pad_id:?}: {value_ms} ms exceeds maximum {max_ms} ms"
            ),
            Self::InvalidGain {
                pad_id,
                field,
                value_db,
                reason,
            } => write!(
                f,
                "invalid {field} ({value_db} dB) for pad {pad_id:?}: {reason}"
            ),
            Self::InvalidClipRef {
                pad_id,
                path,
                reason,
            } => write!(f, "invalid clip path {path:?} for pad {pad_id:?}: {reason}"),
            Self::InvalidAudio(msg) => write!(f, "invalid audio for loudness analysis: {msg}"),
            Self::Decode(msg) => write!(f, "soundboard decode error: {msg}"),
            Self::Synth(msg) => f.write_str(msg),
            Self::LoudnessBackend(msg) => write!(f, "ebur128 loudness error: {msg}"),
            Self::BankNotFound(id) => write!(f, "soundboard bank {id:?} not found"),
            Self::BankConflict(msg) => write!(f, "soundboard bank conflict: {msg}"),
        }
    }
}

impl std::error::Error for SoundboardError {}

/// Convenience result alias for `nv-soundboard`.
pub type Result<T> = std::result::Result<T, SoundboardError>;
