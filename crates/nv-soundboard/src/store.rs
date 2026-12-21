//! Atomic TOML persistence for soundboard banks (`bank.toml`).
//!
//! Writes through a sibling temporary file created with `create_new(true)`, calls `sync_all`,
//! refuses to write through symlinks, and renames over the destination path.

use crate::error::{Result, SoundboardError};
use crate::model::{Bank, MAX_BANKS, validate_bank_set, validate_id};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static TMP_SEQ: AtomicU32 = AtomicU32::new(0);

/// File name used for persisted bank manifests.
pub const BANK_FILE_NAME: &str = "bank.toml";

impl Bank {
    /// Atomically saves this bank as TOML at `path` (e.g. `.../podcast/bank.toml`).
    ///
    /// Creates parent directories if missing, refuses to write through an existing symlink,
    /// writes to a fresh sibling temp file with `sync_all`, and renames atomically.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let text = self.to_toml()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(SoundboardError::io)?;
        }
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(SoundboardError::io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to write bank.toml through symlink",
            )));
        }
        write_atomic(path, text.as_bytes()).map_err(SoundboardError::io)
    }

    /// Loads and validates a `bank.toml` file from `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(SoundboardError::io)?;
        Self::from_toml(&text)
    }
}

/// Directory-backed store for up to `MAX_BANKS` (8) soundboard banks (`<dir>/<bank-id>/bank.toml`).
#[derive(Clone, Debug)]
pub struct BankStore {
    dir: PathBuf,
}

impl BankStore {
    /// Creates a store rooted at `dir` (created lazily when saving).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Root banks directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path to `<dir>/<id>/bank.toml` after validating `id`.
    pub fn bank_path(&self, id: &str) -> Result<PathBuf> {
        validate_id("bank", id)?;
        Ok(self.dir.join(id).join(BANK_FILE_NAME))
    }

    /// Lists all valid banks sorted by `index`, then `id`.
    ///
    /// Missing root directory returns an empty `Vec`.
    pub fn list(&self) -> Result<Vec<Bank>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(SoundboardError::io(e)),
        };

        let mut banks = Vec::new();
        for entry in entries {
            let entry = entry.map_err(SoundboardError::io)?;
            let ft = entry.file_type().map_err(SoundboardError::io)?;
            if !ft.is_dir() {
                continue;
            }
            let manifest = entry.path().join(BANK_FILE_NAME);
            if !fs::symlink_metadata(&manifest).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let bank = Bank::load(&manifest)?;
            banks.push(bank);
        }
        banks.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.id.cmp(&b.id)));
        validate_bank_set(&banks)?;
        Ok(banks)
    }

    /// Loads a single bank by `id` from `<dir>/<id>/bank.toml`.
    pub fn load(&self, id: &str) -> Result<Bank> {
        let path = self.bank_path(id)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Bank::load(&path),
            Ok(_) => Err(SoundboardError::io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bank.toml is not a regular file",
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(SoundboardError::BankNotFound(id.to_owned()))
            }
            Err(e) => Err(SoundboardError::io(e)),
        }
    }

    /// Validates and atomically saves `bank` to `<dir>/<bank.id>/bank.toml`.
    ///
    /// Enforces the `MAX_BANKS` (`8`) limit and prevents two different bank IDs from sharing the
    /// same `index`. Updating an existing bank with the same `id` is permitted.
    pub fn save(&self, bank: &Bank) -> Result<PathBuf> {
        bank.validate()?;
        let existing = self.list()?;
        let is_update = existing.iter().any(|b| b.id == bank.id);
        if !is_update && existing.len() >= MAX_BANKS {
            return Err(SoundboardError::TooManyBanks {
                count: existing.len() + 1,
                max: MAX_BANKS,
            });
        }
        if let Some(conflict) = existing
            .iter()
            .find(|b| b.id != bank.id && b.index == bank.index)
        {
            return Err(SoundboardError::BankConflict(format!(
                "bank index {} is already used by {:?}",
                bank.index, conflict.id
            )));
        }

        let path = self.bank_path(&bank.id)?;
        bank.save_atomic(&path)?;
        Ok(path)
    }

    /// Deletes `<dir>/<id>/bank.toml` (and removes its empty directory). Returns `false` if absent.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let path = self.bank_path(id)?;
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::remove_dir(parent);
                }
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(SoundboardError::io(e)),
        }
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
