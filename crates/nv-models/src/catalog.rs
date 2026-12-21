//! The fixed list of models that can be downloaded or imported (D17.32, research 06 §5.4).
//!
//! The list is built from the pins in this crate: DeepFilterNet3 from
//! [`crate::enhance::DEEPFILTERNET3`] and the Whisper and NB-Whisper files from
//! [`crate::speech::CATALOG`]. Every entry has a pinned size and SHA-256 and one fixed https address.
//! There is no way to add an entry or change an address at run time (D17.32 point 9).

use std::sync::LazyLock;

use serde::Serialize;

#[cfg(feature = "download")]
use crate::error::{Error, Result};

/// The hosts a download may start from: Hugging Face (speech models) and GitHub (DeepFilterNet3).
pub const ALLOWED_HOSTS: &[&str] = &["huggingface.co", "github.com"];

/// Domains a download may be redirected to: the same sites and their file servers
/// (`*.hf.co` for Hugging Face, `raw.githubusercontent.com` for GitHub).
pub const ALLOWED_REDIRECT_DOMAINS: &[&str] = &[
    "huggingface.co",
    "hf.co",
    "github.com",
    "githubusercontent.com",
];

/// What a model is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    /// Enhance (noise and room removal on a copy of a take).
    Enhance,
    /// Speech recognition.
    Speech,
}

/// One model on the list.
///
/// The fields are read-only outside this crate, and the address is private: a `ModelInfo` can
/// only come from the list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelInfo {
    id: &'static str,
    title: String,
    kind: ModelKind,
    file_name: &'static str,
    bytes: u64,
    sha256: &'static str,
    licence: &'static str,
    url: String,
    #[serde(skip)]
    host: String,
    page: String,
}

impl ModelInfo {
    /// Stable id, the same as in `nv-enhance` and `nv-speech`.
    pub fn id(&self) -> &'static str {
        self.id
    }
    /// Name for people ("NB-Whisper small").
    pub fn title(&self) -> &str {
        &self.title
    }
    /// What the model is for.
    pub fn kind(&self) -> ModelKind {
        self.kind
    }
    /// File name in the models folder.
    pub fn file_name(&self) -> &'static str {
        self.file_name
    }
    /// Pinned size in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    /// Size in MB (rounded up), for the consent text.
    pub fn size_mb(&self) -> u64 {
        self.bytes.div_ceil(1_000_000)
    }
    /// Pinned SHA-256, lower-case hex.
    pub fn sha256(&self) -> &'static str {
        self.sha256
    }
    /// Licence of the weights (SPDX).
    pub fn licence(&self) -> &'static str {
        self.licence
    }
    /// The fixed address the file is downloaded from (read-only; nothing takes an address).
    pub fn url(&self) -> &str {
        &self.url
    }
    /// The host the download starts from (`huggingface.co`, `github.com`).
    pub fn host(&self) -> &str {
        &self.host
    }
    /// The model's page (repository), for the licence link.
    pub fn page(&self) -> &str {
        &self.page
    }
    /// The question the app asks before a download:
    /// "Download NB-Whisper small (488 MB, Apache-2.0) from huggingface.co?"
    pub fn consent_text(&self) -> String {
        format!(
            "Download {} ({} MB, {}) from {}?",
            self.title,
            self.size_mb(),
            self.licence,
            self.host()
        )
    }
}

fn speech_title(m: &crate::speech::ModelEntry) -> String {
    use crate::speech::{Family, Quant, Size};
    let family = match m.family {
        Family::NbWhisper => "NB-Whisper",
        Family::Whisper => "Whisper",
    };
    let size = match m.size {
        Size::Tiny => "tiny",
        Size::Base => "base",
        Size::Small => "small",
        Size::Medium => "medium",
        Size::LargeV3Turbo => "large-v3-turbo",
        Size::Large => "large",
    };
    let quant = match m.quant {
        Quant::F16 => "",
        Quant::Q5_0 => " (q5_0)",
        Quant::Q8_0 => " (q8_0)",
    };
    format!("{family} {size}{quant}")
}

fn build() -> Vec<ModelInfo> {
    let df = &crate::enhance::DEEPFILTERNET3;
    let df_url = df.source_url.to_string();
    let mut list = vec![ModelInfo {
        id: df.id,
        title: df.title.to_string(),
        kind: ModelKind::Enhance,
        file_name: df.archive.name,
        bytes: df.archive.bytes,
        sha256: df.archive.sha256,
        licence: df.licence,
        host: host_of(&df_url).unwrap_or_default(),
        url: df_url,
        page: "https://github.com/Rikorose/DeepFilterNet".to_string(),
    }];
    // An entry without a pinned sum cannot be checked, so it cannot be offered.
    list.extend(crate::speech::CATALOG.iter().filter_map(|m| {
        let url = m.url();
        Some(ModelInfo {
            id: m.id,
            title: speech_title(m),
            kind: ModelKind::Speech,
            file_name: m.file_name,
            bytes: m.bytes,
            sha256: m.sha256?,
            licence: m.license,
            host: host_of(&url).unwrap_or_default(),
            url,
            page: format!("https://huggingface.co/{}", m.repo),
        })
    }));
    list
}

static CATALOG: LazyLock<Vec<ModelInfo>> = LazyLock::new(build);

/// Every model that can be downloaded or imported.
pub fn catalog() -> &'static [ModelInfo] {
    &CATALOG
}

/// The model with `id`.
pub fn find(id: &str) -> Option<&'static ModelInfo> {
    catalog().iter().find(|m| m.id == id)
}

/// The host of an `https://` address without user info or port, ASCII lower-case. `None` for
/// anything else.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..end];
    let ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b.is_ascii_digit() || b == b'.' || b == b'-');
    ok.then(|| host.to_ascii_lowercase())
}

#[cfg(feature = "download")]
fn in_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// A plain-HTTP address on the loopback address. Only a test manager (`allow_loopback`) accepts
/// one; the managers a program makes never do, whatever features are compiled in.
#[cfg(feature = "download")]
fn is_test_loopback(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:")
}

/// The first address of a download must be https on one of [`ALLOWED_HOSTS`].
#[cfg(feature = "download")]
pub(crate) fn check_start_url(url: &str, allow_loopback: bool) -> Result<()> {
    if allow_loopback && is_test_loopback(url) {
        return Ok(());
    }
    match host_of(url).as_deref() {
        Some(host) if ALLOWED_HOSTS.contains(&host) => Ok(()),
        _ => Err(Error::ForbiddenUrl(url.to_string())),
    }
}

/// A redirect must be https inside one of [`ALLOWED_REDIRECT_DOMAINS`].
#[cfg(feature = "download")]
pub(crate) fn check_redirect_url(url: &str, allow_loopback: bool) -> Result<()> {
    if allow_loopback && is_test_loopback(url) {
        return Ok(());
    }
    match host_of(url).as_deref() {
        Some(host) if ALLOWED_REDIRECT_DOMAINS.iter().any(|d| in_domain(host, d)) => Ok(()),
        _ => Err(Error::ForbiddenUrl(url.to_string())),
    }
}

/// A made-up list entry for tests, pointing at a server on 127.0.0.1. Only test builds and the
/// `test-support` feature (for dev-dependencies) have it, and only
/// [`ModelManager::for_tests`](crate::ModelManager::for_tests) takes it.
#[cfg(any(test, feature = "test-support"))]
pub fn test_entry(
    id: &'static str,
    file_name: &'static str,
    url: String,
    sha256: &'static str,
    bytes: u64,
) -> ModelInfo {
    ModelInfo {
        id,
        title: format!("Test model {id}"),
        kind: ModelKind::Speech,
        file_name,
        bytes,
        sha256,
        licence: "CC0-1.0",
        host: host_of(&url).unwrap_or_default(),
        url,
        page: String::new(),
    }
}
