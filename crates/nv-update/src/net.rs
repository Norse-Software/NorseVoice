//! All network access of the crate: plain GET requests with a generic User-Agent ([`USER_AGENT`]),
//! no cookies, no tokens, no other headers than `Accept`. HTTPS only. Plain HTTP to 127.0.0.1 is
//! accepted only by debug and test builds with a test feed (`crate::hooks`), never for GitHub.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::error::{Error, ErrorKind, Result};

/// The User-Agent of every request: the same for every version and every computer.
pub const USER_AGENT: &str = "norse-voice-update";

/// The largest package accepted.
pub const MAX_PACKAGE: u64 = 256 << 20;

/// Whether plain HTTP to the loopback address may be used for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plain {
    /// HTTPS only.
    Refused,
    /// Plain HTTP to `127.0.0.1` too (a local test server).
    Loopback,
}

/// Whether `url` is plain HTTP to exactly `127.0.0.1` with a numeric port. Read strictly, so
/// `http://127.0.0.1:80@host/` is not a loopback address.
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let port = rest.split(['/', '?', '#']).next().unwrap_or("");
    port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn plain_ok(url: &str, plain: Plain) -> bool {
    plain == Plain::Loopback && is_loopback_http(url)
}

fn check_scheme(url: &str, plain: Plain) -> Result<()> {
    if url.starts_with("https://") || plain_ok(url, plain) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("refusing an address that is not HTTPS: {url}"),
        ))
    }
}

/// A fresh agent per request (nothing is kept between requests). Redirects stay on HTTPS.
fn agent(url: &str, plain: Plain) -> ureq::Agent {
    let loopback = plain_ok(url, plain);
    // The ring provider, as in nv-models: the alternative carries the OpenSSL licence, which
    // GPL-3.0 cannot take. What is installed rests on our own signature, not on TLS.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(provider))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(!loopback)
        .user_agent(USER_AGENT)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .max_redirects(if loopback { 0 } else { 5 })
        .build()
        .new_agent()
}

fn map_err(url: &str, e: ureq::Error) -> Error {
    match e {
        ureq::Error::StatusCode(404) => {
            Error::new(ErrorKind::NoRelease, format!("{url}: not found (404)"))
        }
        ureq::Error::StatusCode(c @ (403 | 429)) => {
            Error::new(ErrorKind::RateLimited, format!("{url}: HTTP {c}"))
        }
        ureq::Error::StatusCode(c) => Error::new(ErrorKind::Http, format!("{url}: HTTP {c}")),
        ureq::Error::BodyExceedsLimit(n) => Error::new(
            ErrorKind::BadResponse,
            format!("{url}: the answer is larger than {n} bytes"),
        ),
        ureq::Error::BadUri(s) => Error::new(ErrorKind::BadResponse, format!("bad address {s}")),
        other => Error::new(ErrorKind::Network, format!("{url}: {other}")),
    }
}

/// GET `url` and read at most `limit` bytes. `accept` is the `Accept` header.
pub fn get_bytes(url: &str, plain: Plain, accept: &str, limit: u64) -> Result<Vec<u8>> {
    check_scheme(url, plain)?;
    let mut resp = agent(url, plain)
        .get(url)
        .header("Accept", accept)
        .call()
        .map_err(|e| map_err(url, e))?;
    resp.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| map_err(url, e))
}

/// Downloads `url` into the new file `dest` (mode 0600, never through a link or over a file that
/// is there), at most `size` bytes, and returns its SHA-256 (hex). `more(bytes)` is told how much
/// has come and answers whether to go on. The file is removed again on any error.
pub fn download(
    url: &str,
    plain: Plain,
    dest: &Path,
    size: u64,
    more: &dyn Fn(u64) -> bool,
) -> Result<String> {
    check_scheme(url, plain)?;
    if size == 0 || size > MAX_PACKAGE {
        return Err(Error::new(
            ErrorKind::BadResponse,
            format!("{url}: the release names a file of {size} bytes"),
        ));
    }
    let result = download_inner(url, plain, dest, size, more);
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

fn download_inner(
    url: &str,
    plain: Plain,
    dest: &Path,
    size: u64,
    more: &dyn Fn(u64) -> bool,
) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let io = |e: std::io::Error| Error::io(&dest.display().to_string(), &e);
    let resp = agent(url, plain)
        .get(url)
        .header("Accept", "application/octet-stream")
        .call()
        .map_err(|e| map_err(url, e))?;
    // One byte more than expected, so a longer body is noticed.
    let mut reader = resp.into_body().into_with_config().limit(size + 1).reader();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(io)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        if !more(done) {
            return Err(Error::new(ErrorKind::Cancelled, "the download was stopped"));
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::new(ErrorKind::Network, format!("{url}: {e}"))),
        };
        done += n as u64;
        if done > size {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(io)?;
    }
    if done != size {
        return Err(Error::new(
            ErrorKind::Network,
            format!("{url}: got {done} bytes instead of {size}"),
        ));
    }
    out.sync_all().map_err(io)?;
    Ok(crate::sums::hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_only_to_the_loopback_address_and_only_when_allowed() {
        for good in ["http://127.0.0.1:8080/x", "http://127.0.0.1:9"] {
            assert!(check_scheme(good, Plain::Loopback).is_ok());
            assert!(check_scheme(good, Plain::Refused).is_err());
        }
        for bad in [
            "http://example.org/x",
            "http://127.0.0.1.example.org/x",
            "http://127.0.0.1:80@evil/app",
            "http://127.0.0.1:80\\@evil.example/app",
            "http://127.0.0.1:/x",
            "http://127.0.0.1:80x/x",
            "http://127.0.0.1:99999/x",
            "http://127.0.0.2:1/x",
            "ftp://127.0.0.1:1/",
            "file:///etc/passwd",
        ] {
            assert!(check_scheme(bad, Plain::Loopback).is_err(), "{bad}");
        }
        assert!(check_scheme("https://api.github.com/x", Plain::Refused).is_ok());
    }

    #[test]
    fn a_size_that_is_zero_or_too_large_is_refused_before_any_request() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("x");
        for size in [0, MAX_PACKAGE + 1, u64::MAX] {
            let e = download("https://x.invalid/x", Plain::Refused, &dest, size, &|_| {
                true
            });
            assert_eq!(e.unwrap_err().kind, ErrorKind::BadResponse);
            assert!(!dest.exists());
        }
    }
}
