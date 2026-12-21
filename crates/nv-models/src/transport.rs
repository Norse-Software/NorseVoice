//! The HTTP transport, private to this crate.
//!
//! Only [`ModelManager::download`](crate::ModelManager::download) reaches it, with the address of
//! a model on the list. It is a trait so the tests can count calls (listing, verifying and
//! importing must never open a socket) and serve a file from `127.0.0.1`.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use crate::catalog::{check_redirect_url, check_start_url};
use crate::error::{Error, Result};

/// The most redirects one download follows (Hugging Face and GitHub use one).
const MAX_REDIRECTS: usize = 5;

/// The answer to a GET: status, the byte range the body covers and the body.
pub(crate) struct Response {
    pub status: u16,
    /// `Content-Range: bytes <start>-<end>/<total>`: (start, total).
    pub range: Option<(u64, Option<u64>)>,
    pub body: Box<dyn Read + Send>,
}

/// One GET of `url` from byte `from` on, following allowed redirects.
pub(crate) trait Transport: Send + Sync {
    fn get(&self, url: &str, from: u64) -> Result<Response>;
}

/// ureq with rustls (the `ring` provider) and the system's CA store.
pub(crate) struct Ureq {
    agent: ureq::Agent,
    /// Accept plain HTTP on 127.0.0.1 (test managers only).
    allow_loopback: bool,
}

impl Ureq {
    /// Builds the client for this crate's own tests (which accept 127.0.0.1). Opens no socket.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_loopback(cfg!(test))
    }

    /// [`Ureq::new`], saying whether plain HTTP on 127.0.0.1 is accepted (test managers only).
    pub fn with_loopback(allow_loopback: bool) -> Self {
        // rustls marks the ring provider deprecated because it lacks post-quantum key exchange.
        // The alternative, aws-lc-rs, carries the OpenSSL licence, which GPL-3.0 cannot take.
        // The downloads are public files whose SHA-256 is pinned, so integrity does not rest on
        // TLS alone.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            // Redirects are followed by hand, so every hop is checked against the list.
            .max_redirects(0)
            .user_agent(concat!("norse-voice/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Ureq {
            agent,
            allow_loopback,
        }
    }
}

/// `Content-Range: bytes 100-199/1000` → (100, Some(1000)).
fn parse_content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (start, _end) = span.split_once('-')?;
    let start = start.trim().parse().ok()?;
    let total = total.trim().parse().ok();
    Some((start, total))
}

/// Resolves a `Location` against the address it came from (absolute or `/path`).
fn resolve(base: &str, location: &str) -> String {
    if location.starts_with('/') && !location.starts_with("//") {
        let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
        let host_end = base[scheme_end..]
            .find('/')
            .map(|i| scheme_end + i)
            .unwrap_or(base.len());
        format!("{}{location}", &base[..host_end])
    } else {
        location.to_string()
    }
}

impl Transport for Ureq {
    fn get(&self, url: &str, from: u64) -> Result<Response> {
        check_start_url(url, self.allow_loopback)?;
        let mut url = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let mut req = self.agent.get(&url);
            if from > 0 {
                req = req.header("Range", format!("bytes={from}-"));
            }
            let resp = req.call().map_err(|e| Error::Network(e.to_string()))?;
            let status = resp.status().as_u16();
            if (300..400).contains(&status) {
                let location = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or(Error::Http(status))?;
                let next = resolve(&url, location);
                check_redirect_url(&next, self.allow_loopback)?;
                url = next;
                continue;
            }
            let range = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range);
            let body = Box::new(resp.into_body().into_reader());
            return Ok(Response {
                status,
                range,
                body,
            });
        }
        Err(Error::Network("too many redirects".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_is_parsed() {
        assert_eq!(
            parse_content_range("bytes 100-199/1000"),
            Some((100, Some(1000)))
        );
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, None)));
        assert_eq!(parse_content_range("items 1-2/3"), None);
    }

    #[test]
    fn relative_redirects_keep_the_host() {
        assert_eq!(
            resolve("https://github.com/a/b", "/c/d"),
            "https://github.com/c/d"
        );
        assert_eq!(
            resolve(
                "https://github.com/a",
                "https://raw.githubusercontent.com/x"
            ),
            "https://raw.githubusercontent.com/x"
        );
        // A protocol-relative address is not resolved, so the https check refuses it.
        assert!(
            check_redirect_url(&resolve("https://github.com/a", "//evil.example/x"), false)
                .is_err()
        );
    }
}
