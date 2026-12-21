//! What can go wrong. Every error leaves the installed program as it was: nothing is changed until
//! the package manager runs, and that happens only after every check has passed.

use std::fmt;

/// The kind of an [`Error`], stable for the JSON answers (`code`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// No connection, DNS, TLS or timeout.
    Network,
    /// The server answered with an HTTP error status.
    Http,
    /// GitHub refused because this address asked too often (HTTP 403 or 429).
    RateLimited,
    /// The repository has no published release.
    NoRelease,
    /// The answer could not be read (not JSON, a field missing, too large).
    BadResponse,
    /// The release lacks the package for this distribution, or its checksum files.
    NoAsset,
    /// This build trusts no release key, so it installs nothing.
    NoTrustedKeys,
    /// `SHA256SUMS.sig` has no valid signature by a trusted key.
    BadSignature,
    /// `SHA256SUMS` has no line for the file, or the file does not match it.
    Checksum,
    /// The release is not newer than what is installed.
    NotNewer,
    /// This copy cannot be updated by the app (built from source, a tarball, a read-only system).
    NotPackaged,
    /// A recording is open.
    Recording,
    /// The person closed the password dialog.
    Cancelled,
    /// Another check or install runs.
    Busy,
    /// There is no `pkexec`, or the system could not show its password dialog.
    NoPassword,
    /// The package manager refused or failed.
    PackageManager,
    /// The caller of the root helper did something it does not accept.
    Refused,
    /// Reading or writing a local file failed.
    Io,
}

impl ErrorKind {
    /// Every kind.
    pub const ALL: [ErrorKind; 18] = [
        ErrorKind::Network,
        ErrorKind::Http,
        ErrorKind::RateLimited,
        ErrorKind::NoRelease,
        ErrorKind::BadResponse,
        ErrorKind::NoAsset,
        ErrorKind::NoTrustedKeys,
        ErrorKind::BadSignature,
        ErrorKind::Checksum,
        ErrorKind::NotNewer,
        ErrorKind::NotPackaged,
        ErrorKind::Recording,
        ErrorKind::Cancelled,
        ErrorKind::Busy,
        ErrorKind::NoPassword,
        ErrorKind::PackageManager,
        ErrorKind::Refused,
        ErrorKind::Io,
    ];

    /// Short, stable id (`network`, `bad_signature` ...).
    pub fn code(self) -> &'static str {
        match self {
            ErrorKind::Network => "network",
            ErrorKind::Http => "http",
            ErrorKind::RateLimited => "rate_limited",
            ErrorKind::NoRelease => "no_release",
            ErrorKind::BadResponse => "bad_response",
            ErrorKind::NoAsset => "no_asset",
            ErrorKind::NoTrustedKeys => "no_trusted_keys",
            ErrorKind::BadSignature => "bad_signature",
            ErrorKind::Checksum => "checksum",
            ErrorKind::NotNewer => "not_newer",
            ErrorKind::NotPackaged => "not_packaged",
            ErrorKind::Recording => "recording",
            ErrorKind::Cancelled => "cancelled",
            ErrorKind::Busy => "busy",
            ErrorKind::NoPassword => "no_password_dialog",
            ErrorKind::PackageManager => "package_manager",
            ErrorKind::Refused => "refused",
            ErrorKind::Io => "io",
        }
    }

    /// The kind with this [`code`](Self::code).
    pub fn from_code(code: &str) -> Option<ErrorKind> {
        ErrorKind::ALL.into_iter().find(|k| k.code() == code)
    }

    /// One sentence for people: what happened. What to do is in it when there is something to do.
    pub fn plain(self) -> &'static str {
        match self {
            ErrorKind::Network => {
                "Couldn't reach GitHub. Check the internet connection and try again."
            }
            ErrorKind::Http | ErrorKind::BadResponse => {
                "GitHub gave an answer Norse Voice could not use. Try again later."
            }
            ErrorKind::RateLimited => {
                "GitHub has had too many requests from this network. Try again in an hour."
            }
            ErrorKind::NoRelease => "No release has been published yet.",
            ErrorKind::NoAsset => "The new version has no package for this system.",
            ErrorKind::NoTrustedKeys => {
                "This build trusts no release key, so it installs nothing by itself."
            }
            ErrorKind::BadSignature => {
                "The new version is not signed by Norse Software, so it was not installed."
            }
            ErrorKind::Checksum => {
                "The downloaded file is not the one that was published, so it was not installed. \
                 Try again."
            }
            ErrorKind::NotNewer => "The release is not newer than the version you have.",
            ErrorKind::NotPackaged => "This copy of Norse Voice cannot update itself.",
            ErrorKind::Recording => {
                "A recording is open. Stop it first; nothing was installed or restarted."
            }
            ErrorKind::Cancelled => "Cancelled. Nothing was changed.",
            ErrorKind::Busy => "Another update is already running.",
            ErrorKind::NoPassword => {
                "The system could not show its password dialog. It needs pkexec and a password \
                 helper (polkit agent) in the session."
            }
            ErrorKind::PackageManager => "The package manager could not install the new version.",
            ErrorKind::Refused => "The installer refused the files it was given.",
            ErrorKind::Io => "A file could not be read or written.",
        }
    }
}

/// An error with its kind and an English detail for logs, the CLI and the assistant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// The kind.
    pub kind: ErrorKind,
    /// The technical detail.
    pub detail: String,
}

impl Error {
    /// An error of `kind`.
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Error {
        Error {
            kind,
            detail: detail.into(),
        }
    }

    pub(crate) fn io(what: &str, e: &std::io::Error) -> Error {
        Error::new(ErrorKind::Io, format!("{what}: {e}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.kind.plain(), self.detail)
    }
}

impl std::error::Error for Error {}

/// A result with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_read_back() {
        for k in ErrorKind::ALL {
            assert_eq!(ErrorKind::from_code(k.code()), Some(k));
            assert!(k.plain().ends_with('.'));
        }
        assert_eq!(ErrorKind::from_code("nonsense"), None);
    }
}
