//! Downloading a model from the list (D17.32 point 9).
//!
//! * A [`DownloadRequest`] names a model on the list by id. Nothing in this crate takes an
//!   address: the address comes from the list, https on [`ALLOWED_HOSTS`](crate::ALLOWED_HOSTS).
//! * The file is written to `<name>.part` and resumes with a `Range` request.
//! * The SHA-256 is computed while the bytes arrive (a resumed download first reads the part
//!   file). A wrong sum deletes the part file; a right one is renamed into place atomically.
//! * **Cancel keeps the part file**, so the next download of the same model resumes where this
//!   one stopped. [`ModelManager::delete`] removes it.
//! * Who started it is recorded ([`Origin`]), so the app can say "The assistant is downloading
//!   NB-Whisper small" and offer Cancel ([`ModelManager::cancel_download`]).
//! * One download at a time per model: in this process (a busy set) and across processes (a lock
//!   on the part file).

//!
//! The types here are lean (no HTTP); the network half is in `fetch.rs`, behind the `download`
//! feature, so the service can show and cancel downloads without an HTTP client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::catalog::find;
use crate::error::{Error, Result};
use crate::manager::{ModelManager, lock};

/// Who started a download.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// The person, in the app or the CLI.
    You,
    /// An agent over MCP (any AI assistant).
    Assistant,
}

/// A download of one model on the list. It can only be made from a model id; there is no way to
/// give it an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadRequest {
    pub(crate) id: &'static str,
    pub(crate) by: Origin,
}

impl DownloadRequest {
    /// A download of model `id` from the list. Fails for an id that is not on the list.
    pub fn new(id: &str, by: Origin) -> Result<Self> {
        let m = find(id).ok_or_else(|| Error::UnknownModel(id.to_string()))?;
        Ok(DownloadRequest { id: m.id(), by })
    }

    /// The model.
    pub fn id(&self) -> &'static str {
        self.id
    }

    /// Who asked for it.
    pub fn by(&self) -> Origin {
        self.by
    }
}

/// Cancels a download from another thread. Clones share the flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// A token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asks the download to stop. It stops within about 0.1 s and keeps the part file.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`CancelToken::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Where a download stands. Sent at most 5 times a second, and once at the end.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Progress {
    /// The model.
    pub id: &'static str,
    /// Who started it.
    pub by: Origin,
    /// Bytes on disk so far (including a resumed part).
    pub bytes: u64,
    /// The model's size.
    pub total: u64,
    /// Average speed of this download, bytes per second.
    pub bytes_per_s: f64,
    /// Seconds left at that speed; `None` before the first bytes.
    pub eta_s: Option<f64>,
}

/// A running download, for the app's list and Cancel button.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ActiveDownload {
    /// Name for people.
    pub title: String,
    /// Where it stands.
    pub progress: Progress,
}

impl ActiveDownload {
    /// "The assistant is downloading NB-Whisper small" or "Downloading NB-Whisper small".
    pub fn text(&self) -> String {
        match self.progress.by {
            Origin::Assistant => format!("The assistant is downloading {}", self.title),
            Origin::You => format!("Downloading {}", self.title),
        }
    }
}

impl ModelManager {
    /// A download of model `id` on this manager's list.
    pub fn request(&self, id: &str, by: Origin) -> Result<DownloadRequest> {
        let m = self.model(id)?;
        Ok(DownloadRequest { id: m.id(), by })
    }

    /// The downloads running now.
    pub fn active_downloads(&self) -> Vec<ActiveDownload> {
        lock(&self.active).values().cloned().collect()
    }

    /// Cancels the running download of `id` (the app's Cancel button). Returns whether one was
    /// running.
    pub fn cancel_download(&self, id: &str) -> bool {
        match lock(&self.cancels).get(id) {
            Some(c) => {
                c.cancel();
                true
            }
            None => false,
        }
    }
}
