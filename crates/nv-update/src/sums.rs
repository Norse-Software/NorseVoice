//! `SHA256SUMS` as `sha256sum` writes it: `<64 hex>  <name>` (or `<64 hex> *<name>` in binary mode), one file per line.

use sha2::{Digest, Sha256};

use crate::error::{Error, ErrorKind, Result};

/// The expected SHA-256 of `name` (lower-case hex). The name must match exactly, so a path never does.
pub fn expected(sums: &str, name: &str) -> Result<String> {
    let mut found: Option<String> = None;
    for line in sums.lines() {
        let line = line.trim_end_matches('\r');
        let Some((hash, rest)) = line.split_once(' ') else {
            continue;
        };
        let file = rest
            .strip_prefix(' ')
            .or_else(|| rest.strip_prefix('*'))
            .unwrap_or(rest);
        if file != name {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::new(
                ErrorKind::Checksum,
                format!("SHA256SUMS: bad hash for {name}"),
            ));
        }
        let h = hash.to_ascii_lowercase();
        if found.as_ref().is_some_and(|f| *f != h) {
            return Err(Error::new(
                ErrorKind::Checksum,
                format!("SHA256SUMS lists {name} twice with different hashes"),
            ));
        }
        found = Some(h);
    }
    found.ok_or_else(|| {
        Error::new(
            ErrorKind::Checksum,
            format!("SHA256SUMS has no line for {name}"),
        )
    })
}

/// Lower-case hex of a finished hash.
pub fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 (hex) of everything `r` gives.
pub fn sha256(r: &mut impl std::io::Read) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(hex(&h.finalize())),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// One line in `sha256sum` text format.
pub fn line(hash: &str, name: &str) -> String {
    format!("{hash}  {name}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0";

    #[test]
    fn finds_the_line_in_both_modes() {
        let sums = format!(
            "{}  norse-voice-1-x86_64.deb\n{} *other.deb\r\n",
            H,
            H.to_uppercase()
        );
        assert_eq!(expected(&sums, "norse-voice-1-x86_64.deb").unwrap(), H);
        assert_eq!(expected(&sums, "other.deb").unwrap(), H);
        assert_eq!(
            expected(&sums, "missing").unwrap_err().kind,
            ErrorKind::Checksum
        );
        assert_eq!(
            expected("abc  x\n", "x").unwrap_err().kind,
            ErrorKind::Checksum
        );
        let twice = format!("{H}  x\n{}  x\n", "0".repeat(64));
        assert!(expected(&twice, "x").is_err());
    }
}
