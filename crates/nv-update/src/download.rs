//! Fetching the packages for this copy, as the person, before the root helper gets them.
//!
//! The order matters: the signature of `SHA256SUMS` first, then the checksum line for the exact
//! file names of the new version, and only then the download. The root helper repeats every check;
//! doing them here too means a wrong release is refused before the password is asked for.

use std::fs::{DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorKind, Result};
use crate::release::{Release, SIG_NAME, SUMS_NAME};
use crate::{Config, Install, MAX_SIG, MAX_SUMS, net, parse_current, sums};

/// The checked files, ready for the root helper. They are removed when this is dropped.
pub struct Downloaded {
    dir: PathBuf,
    /// Held so another check or install does not use the folder at the same time.
    _lock: File,
    /// `SHA256SUMS`.
    pub sums: Vec<u8>,
    /// `SHA256SUMS.sig`.
    pub sig: Vec<u8>,
    /// The packages: name, file and size.
    pub packages: Vec<(String, PathBuf, u64)>,
}

impl Drop for Downloaded {
    fn drop(&mut self) {
        clear(&self.dir);
    }
}

/// `$XDG_CACHE_HOME/norse-voice/update`, else `~/.cache/norse-voice/update`.
pub fn cache_dir() -> Option<PathBuf> {
    crate::prefs::xdg("XDG_CACHE_HOME", ".cache").map(|d| d.join("norse-voice").join("update"))
}

/// Removes what an earlier try left behind. Only files directly in the folder, which is ours.
fn clear(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name() != "lock" {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Downloads and checks the packages of `release` for `install` into `dir`. `more(done, total)`
/// is told how many bytes have come and answers whether to go on.
pub fn download(
    cfg: &Config,
    release: &Release,
    install: Install,
    dir: &Path,
    more: &dyn Fn(u64, u64) -> bool,
) -> Result<Downloaded> {
    let format = install.format().ok_or_else(|| {
        Error::new(
            ErrorKind::NotPackaged,
            install.why_not().unwrap_or_default(),
        )
    })?;
    if cfg.keys.is_empty() {
        return Err(Error::new(ErrorKind::NoTrustedKeys, "no trusted key"));
    }
    let current = parse_current(&cfg.current)?;
    if release.version <= current {
        return Err(Error::new(
            ErrorKind::NotNewer,
            format!("{} is not newer than {current}", release.version),
        ));
    }
    let asset = |name: &str| {
        release.asset(name).ok_or_else(|| {
            Error::new(
                ErrorKind::NoAsset,
                format!("release {} has no file named {name}", release.version),
            )
        })
    };
    // The names are built from the version, so an old signed package under a newer tag, or a
    // renamed one, is never even asked for.
    let names: Vec<String> = install
        .parts()
        .iter()
        .map(|p| format.file_name(*p, &release.version))
        .collect();
    let assets = names.iter().map(|n| asset(n)).collect::<Result<Vec<_>>>()?;

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::io(&dir.display().to_string(), &e))?;
    let lock = File::create(dir.join("lock")).map_err(|e| Error::io("the update folder", &e))?;
    if lock.try_lock().is_err() {
        return Err(Error::new(ErrorKind::Busy, "the update folder is in use"));
    }
    clear(dir);

    let any = "application/octet-stream";
    let sums_file = net::get_bytes(&asset(SUMS_NAME)?.url, cfg.plain(), any, MAX_SUMS)?;
    let sig = net::get_bytes(&asset(SIG_NAME)?.url, cfg.plain(), any, MAX_SIG)?;
    cfg.keys
        .verify(&sums_file, &String::from_utf8_lossy(&sig))?;
    let sums_text = String::from_utf8_lossy(&sums_file).into_owned();
    let expected = names
        .iter()
        .map(|n| sums::expected(&sums_text, n))
        .collect::<Result<Vec<_>>>()?;

    let mut out = Downloaded {
        dir: dir.to_path_buf(),
        _lock: lock,
        sums: sums_file,
        sig,
        packages: Vec::new(),
    };
    let total = assets.iter().map(|a| a.size).fold(0, u64::saturating_add);
    let mut before = 0;
    for ((name, asset), hash) in names.iter().zip(assets).zip(expected) {
        let dest = dir.join(name);
        let got = net::download(&asset.url, cfg.plain(), &dest, asset.size, &|n| {
            more(before + n, total)
        })?;
        if got != hash {
            return Err(Error::new(
                ErrorKind::Checksum,
                format!("{name} does not match SHA256SUMS"),
            ));
        }
        before += asset.size;
        out.packages.push((name.clone(), dest, asset.size));
    }
    Ok(out)
}
