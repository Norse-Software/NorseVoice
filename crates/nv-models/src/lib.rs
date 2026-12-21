//! Norse Voice: the model manager for Enhance and speech (research 06 §5.4, phase T1 without
//! UI; D17.28, D17.32).
//!
//! A pure library: no UI, no service. The worker, the service, the app and MCP build on it.
//!
//! * [`enhance`] and [`speech`] are the pins as data: DeepFilterNet3's archive and the Whisper
//!   and NB-Whisper files, each with size and SHA-256. `nv-enhance` and `nv-speech` re-export
//!   them (`nv_speech::catalog` is [`speech`]), so this crate is the one place they live.
//! * [`catalog`] is the fixed list built from them, each entry with size, SHA-256, licence and
//!   one https address on Hugging Face or GitHub. Nothing can be added at run time.
//! * [`ModelManager`] owns `$XDG_DATA_HOME/norse-voice/models/` (default
//!   `~/.local/share/norse-voice/models/`, not the cache, so a clean-up never deletes gigabytes):
//!   [`list`](ModelManager::list) with a [`ModelState`] per model, streaming
//!   [`verify`](ModelManager::verify), [`delete`](ModelManager::delete) and "Import model file…"
//!   ([`import_file`](ModelManager::import_file)). None of these touch the network.
//! * `ModelManager::download` (the `download` feature) takes a [`DownloadRequest`], which can
//!   only be made from a model id on the list: there is no function that takes an address
//!   (D17.32 point 9: an agent may start a download, but only of a model on the list).
//!   Resumable `.part` file, progress, [`CancelToken`], SHA-256 before the atomic rename, who
//!   started it ([`Origin`]).
//!
//! # Features
//!
//! * Without default features this is the **lean catalogue**: the list, the pins and the models
//!   folder, with no HTTP, no TLS and no model runtime. The service (`norse-voiced`),
//!   `nv-enhance` and `nv-speech` use it that way, so the service never compiles tract or
//!   whisper.cpp and never links an HTTP client.
//! * `download` (default) adds the HTTP download. Only the worker (`norse-voice-enhance`) turns it
//!   on; the network is opened only inside `ModelManager::download`, and only when the model is
//!   not already installed with the right sum.
//! * `test-support` (dev-dependencies only) adds [`ModelManager::for_tests`] and
//!   [`test_entry`]: made-up entries that may point at a server on 127.0.0.1.

#![deny(missing_docs)]

pub mod catalog;
mod download;
pub mod enhance;
mod error;
#[cfg(feature = "download")]
mod fetch;
mod manager;
pub mod speech;
#[cfg(feature = "download")]
mod transport;

#[cfg(any(test, feature = "test-support"))]
pub use catalog::test_entry;
#[cfg(any(test, feature = "test-support"))]
pub mod test_server;
pub use catalog::{ALLOWED_HOSTS, ALLOWED_REDIRECT_DOMAINS, ModelInfo, ModelKind, catalog, find};
pub use download::{ActiveDownload, CancelToken, DownloadRequest, Origin, Progress};
pub use error::{Error, Result};
pub use manager::{
    DISK_RESERVE_BYTES, ImportReport, ModelManager, ModelState, ModelStatus, PART_SUFFIX,
    STALL_TIMEOUT, VERIFIED_SUFFIX, read_stamp_for, read_stamp_raw, sha256_file, stamp_path_for,
};

#[cfg(all(test, feature = "download"))]
mod tests;
