//! Trusted release keys and the signature file.
//!
//! * Key list (`release-keys.txt`, built in): `release <id> <base64 Ed25519 public key>` per line. Several keys may be trusted at once
//!   (rotation). `#` starts a comment.
//! * `SHA256SUMS.sig`: `sig <id> <base64 Ed25519 signature>` per line, each an Ed25519 signature over the exact bytes of `SHA256SUMS`
//!   (no prefix, so other Ed25519 tools can check it too). A release may carry signatures by several keys; one valid signature by a
//!   trusted key is enough. Lines by unknown keys are skipped.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};

use crate::error::{Error, ErrorKind, Result};

const EMBEDDED_KEYS: &str = include_str!("../release-keys.txt");

/// Longest accepted key id.
pub const MAX_ID: usize = 40;

fn content(line: &str) -> &str {
    line.split_once('#').map_or(line, |(a, _)| a).trim()
}

/// A key id: letters, digits, `-`, `_`, `.`; 1 to [`MAX_ID`] characters.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn b64_decode(s: &str) -> Option<Vec<u8>> {
    STANDARD.decode(s.trim()).ok()
}

pub(crate) fn b64_encode(b: &[u8]) -> String {
    STANDARD.encode(b)
}

/// Parses a base64 Ed25519 public key (weak keys are refused).
pub fn parse_public_key(b64: &str) -> Option<VerifyingKey> {
    let bytes = b64_decode(b64)?;
    let arr: [u8; 32] = bytes.as_slice().try_into().ok()?;
    let key = VerifyingKey::from_bytes(&arr).ok()?;
    (!key.is_weak()).then_some(key)
}

/// The public keys a build trusts, by id.
#[derive(Clone, Debug, Default)]
pub struct TrustedKeys {
    keys: BTreeMap<String, VerifyingKey>,
}

impl TrustedKeys {
    /// Trusts nothing (every install is refused with [`ErrorKind::NoTrustedKeys`]).
    pub fn new() -> TrustedKeys {
        TrustedKeys::default()
    }

    /// The keys built into this version (`release-keys.txt`). Lines that do not parse are skipped.
    pub fn embedded() -> &'static TrustedKeys {
        static K: OnceLock<TrustedKeys> = OnceLock::new();
        K.get_or_init(|| TrustedKeys::parse_lenient(EMBEDDED_KEYS).0)
    }

    /// Parses a key list; `Err` lists every line that does not parse.
    pub fn parse(text: &str) -> std::result::Result<TrustedKeys, Vec<String>> {
        let (k, bad) = TrustedKeys::parse_lenient(text);
        if bad.is_empty() { Ok(k) } else { Err(bad) }
    }

    fn parse_lenient(text: &str) -> (TrustedKeys, Vec<String>) {
        let mut k = TrustedKeys::new();
        let mut bad = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let c = content(line);
            if c.is_empty() {
                continue;
            }
            let parts: Vec<&str> = c.split_whitespace().collect();
            match parts.as_slice() {
                ["release", id, key] if valid_id(id) => match parse_public_key(key) {
                    Some(key) => k.add(id, key),
                    None => bad.push(format!("line {}: bad public key", n + 1)),
                },
                _ => bad.push(format!("line {}: want 'release <id> <base64 key>'", n + 1)),
            }
        }
        (k, bad)
    }

    pub fn add(&mut self, id: &str, key: VerifyingKey) {
        self.keys.insert(id.to_owned(), key);
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.keys.keys().map(String::as_str)
    }

    /// Checks `sig_file` (the text of `SHA256SUMS.sig`) against `data` (the bytes of `SHA256SUMS`). Returns the id of the key that
    /// signed it.
    pub fn verify(&self, data: &[u8], sig_file: &str) -> Result<String> {
        if self.is_empty() {
            return Err(Error::new(
                ErrorKind::NoTrustedKeys,
                "this build trusts no release key",
            ));
        }
        let mut seen = Vec::new();
        let mut failed: Option<String> = None;
        for line in sig_file.lines() {
            let c = content(line);
            let parts: Vec<&str> = c.split_whitespace().collect();
            let ["sig", id, sig] = parts.as_slice() else {
                continue;
            };
            seen.push((*id).to_owned());
            let Some(key) = self.keys.get(*id) else {
                continue;
            };
            let ok = b64_decode(sig)
                .and_then(|bytes| <[u8; 64]>::try_from(bytes.as_slice()).ok())
                .is_some_and(|arr| {
                    key.verify_strict(data, &Signature::from_bytes(&arr))
                        .is_ok()
                });
            if ok {
                return Ok((*id).to_owned());
            }
            failed.get_or_insert_with(|| (*id).to_owned());
        }
        if let Some(id) = failed {
            Err(Error::new(
                ErrorKind::BadSignature,
                format!("the signature by key `{id}` does not match SHA256SUMS"),
            ))
        } else if seen.is_empty() {
            Err(Error::new(
                ErrorKind::BadSignature,
                "SHA256SUMS.sig has no signature line",
            ))
        } else {
            Err(Error::new(
                ErrorKind::BadSignature,
                format!(
                    "SHA256SUMS is signed by {} but this build trusts {}",
                    seen.join(", "),
                    self.ids().collect::<Vec<_>>().join(", ")
                ),
            ))
        }
    }
}

/// One `sig <id> <base64>` line.
pub fn signature_line(id: &str, sig: &[u8; 64]) -> String {
    format!("sig {id} {}\n", b64_encode(sig))
}

/// One `release <id> <base64>` line.
pub fn public_line(id: &str, key: &VerifyingKey) -> String {
    format!("release {id} {}\n", b64_encode(key.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn pair(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    #[test]
    fn embedded_list_parses_cleanly() {
        if let Err(bad) = TrustedKeys::parse(EMBEDDED_KEYS) {
            panic!("release-keys.txt: {bad:?}");
        }
        assert!(
            TrustedKeys::embedded()
                .ids()
                .any(|id| id == "norse-2026-11")
        );
    }

    #[test]
    fn key_list_lines_are_checked() {
        let good = public_line("k1", &pair(7).verifying_key());
        let text = format!("# c\n\n{good}release bad! AAAA\nrelease k2 AAAA\nwhat\n");
        assert_eq!(TrustedKeys::parse(&text).unwrap_err().len(), 3);
        let (k, _) = TrustedKeys::parse_lenient(&text);
        assert_eq!(k.ids().collect::<Vec<_>>(), ["k1"]);
    }

    #[test]
    fn signatures_by_trusted_keys_only() {
        let (a, b) = (pair(1), pair(2));
        let data = b"abc  norse-voice-1.0.0-x86_64.deb\n";
        let mut keys = TrustedKeys::new();
        keys.add("new", a.verifying_key());
        let by_a = signature_line("new", &a.sign(data).to_bytes());
        let by_b = signature_line("old", &b.sign(data).to_bytes());
        assert_eq!(keys.verify(data, &by_a).unwrap(), "new");
        // Rotation: an unknown key's line is skipped, the trusted one counts.
        assert_eq!(keys.verify(data, &format!("{by_b}{by_a}")).unwrap(), "new");
        assert_eq!(
            keys.verify(data, &by_b).unwrap_err().kind,
            ErrorKind::BadSignature
        );
        assert_eq!(
            keys.verify(b"other", &by_a).unwrap_err().kind,
            ErrorKind::BadSignature
        );
        // The right id with another key's signature fails.
        let forged = signature_line("new", &b.sign(data).to_bytes());
        assert_eq!(
            keys.verify(data, &forged).unwrap_err().kind,
            ErrorKind::BadSignature
        );
        assert_eq!(
            keys.verify(data, "").unwrap_err().kind,
            ErrorKind::BadSignature
        );
        assert_eq!(
            TrustedKeys::new().verify(data, &by_a).unwrap_err().kind,
            ErrorKind::NoTrustedKeys
        );
    }
}
