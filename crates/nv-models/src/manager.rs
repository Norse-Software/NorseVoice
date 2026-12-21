//! The models folder: listing, verifying, deleting and importing. None of this touches the
//! network.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "download")]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::catalog::{ModelInfo, catalog};
use crate::download::{ActiveDownload, CancelToken};
use crate::error::{Error, Result};
#[cfg(feature = "download")]
use crate::transport::Transport;

/// Free space kept on top of a model's size, so a download never fills the disk to the brim.
pub const DISK_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// How long a download waits for data before it gives up with [`Error::Stalled`].
pub const STALL_TIMEOUT: Duration = Duration::from_secs(90);

/// Suffix of a download in progress (`ggml-small.bin.part`).
pub const PART_SUFFIX: &str = ".part";

/// Suffix of the note that a file was checked (`ggml-small.bin.verified`): the sum, the size and
/// the modification time it had. Listing trusts the note while the file is unchanged.
pub const VERIFIED_SUFFIX: &str = ".verified";

const BUF: usize = 1024 * 1024;

/// State of one model in the folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ModelState {
    /// Nothing on disk.
    Missing,
    /// A download stopped part-way (cancelled, failed or running); it resumes from here.
    Partial {
        /// Bytes so far.
        bytes: u64,
    },
    /// The file is there with the right size. `verified` says its SHA-256 has been checked
    /// against the list since it last changed.
    Installed {
        /// The SHA-256 is known to match.
        verified: bool,
    },
    /// The file is there but has the wrong size or sum. Delete it, or download it again.
    Corrupt {
        /// Why.
        reason: String,
    },
}

/// One model on the list and how it stands on this machine.
#[derive(Clone, Debug, Serialize)]
pub struct ModelStatus {
    /// The model.
    pub model: ModelInfo,
    /// Its state.
    #[serde(flatten)]
    pub state: ModelState,
    /// Where the file is (or will be).
    pub path: PathBuf,
    /// Bytes it takes on disk now (the file, or the part file).
    pub disk_bytes: u64,
    /// The download running now, if any.
    pub download: Option<ActiveDownload>,
}

/// The outcome of "Import model file…".
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    /// The model the file turned out to be.
    pub id: &'static str,
    /// Where it was copied to.
    pub path: PathBuf,
    /// Its size.
    pub bytes: u64,
    /// An earlier file (wrong or unverified) was replaced.
    pub replaced: bool,
}

/// The model manager: one models folder and the fixed list.
///
/// Listing, verifying, deleting and importing never touch the network. Only
/// [`ModelManager::download`] does, and only for a [`DownloadRequest`](crate::DownloadRequest),
/// which can only name a model on the list.
pub struct ModelManager {
    pub(crate) dir: PathBuf,
    pub(crate) entries: Vec<ModelInfo>,
    /// The HTTP client; `None` until the first download makes one (so a program that only lists
    /// models never builds or links an HTTP client into its code path).
    #[cfg(feature = "download")]
    pub(crate) transport: Mutex<Option<Arc<dyn Transport>>>,
    /// Accept plain HTTP on 127.0.0.1 (only managers made by `for_tests`).
    #[cfg_attr(not(feature = "download"), allow(dead_code))]
    pub(crate) allow_loopback: bool,
    pub(crate) busy: Mutex<HashSet<&'static str>>,
    pub(crate) active: Mutex<HashMap<&'static str, ActiveDownload>>,
    pub(crate) cancels: Mutex<HashMap<&'static str, CancelToken>>,
    pub(crate) reserve: u64,
    #[cfg_attr(not(feature = "download"), allow(dead_code))]
    pub(crate) stall: Duration,
}

/// Marks a model as busy (download, import or delete) until dropped.
pub(crate) struct BusyGuard<'a> {
    set: &'a Mutex<HashSet<&'static str>>,
    id: &'static str,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        lock(self.set).remove(self.id);
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lower-case hex of a digest.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Feeds the first `limit` bytes (or all) of `reader` into `hasher`, 1 MiB at a time.
pub(crate) fn hash_into(
    reader: &mut impl Read,
    hasher: &mut Sha256,
    limit: Option<u64>,
    cancel: Option<&CancelToken>,
) -> Result<u64> {
    let mut buf = vec![0u8; BUF];
    let mut done = 0u64;
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let want = match limit {
            Some(l) => (l - done).min(BUF as u64) as usize,
            None => BUF,
        };
        if want == 0 {
            break;
        }
        let n = match reader.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::io("reading the model file", e)),
        };
        hasher.update(&buf[..n]);
        done += n as u64;
    }
    Ok(done)
}

/// Streaming SHA-256 of a file: (hex sum, bytes).
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut f =
        File::open(path).map_err(|e| Error::io(format!("opening {}", path.display()), e))?;
    let mut hasher = Sha256::new();
    let n = hash_into(&mut f, &mut hasher, None, None)?;
    Ok((hex(&hasher.finalize()), n))
}

fn mtime_ns(meta: &fs::Metadata) -> Option<u128> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

/// Path of the `.verified` stamp note for a model file at `path`.
pub fn stamp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(VERIFIED_SUFFIX);
    PathBuf::from(os)
}

/// Reads the `.verified` stamp note next to `path`: `(sha256_lowercase, bytes, mtime_ns)`.
/// Returns `None` if missing, malformed, or not 64 ASCII hex digits.
pub fn read_stamp_raw(path: &Path) -> Option<(String, u64, u128)> {
    let text = fs::read_to_string(stamp_path_for(path)).ok()?;
    let mut lines = text.lines();
    let sum = lines.next()?;
    let len: u64 = lines.next()?.parse().ok()?;
    let mtime: u128 = lines.next()?.parse().ok()?;
    if lines.next().is_some() {
        return None;
    }
    if sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((sum.to_ascii_lowercase(), len, mtime))
}

/// Returns the SHA-256 recorded in `path`'s `.verified` stamp only if its recorded size and
/// modification time match `meta`.
pub fn read_stamp_for(path: &Path, meta: &fs::Metadata) -> Option<String> {
    let (sum, len, mtime) = read_stamp_raw(path)?;
    let file_mtime = mtime_ns(meta)?;
    (len == meta.len() && mtime == file_mtime).then_some(sum)
}

/// fsync of a folder, so a rename survives a power cut.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temporary file in the models folder that is removed unless kept.
struct TempFile {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl ModelManager {
    /// The manager for `$XDG_DATA_HOME/norse-voice/models/` (default
    /// `~/.local/share/norse-voice/models/`). The folder is made on the first download or
    /// import, not here.
    pub fn open_default() -> Result<Self> {
        Ok(Self::new(
            crate::speech::models_dir().ok_or(Error::NoDataDir)?,
        ))
    }

    /// The manager for another models folder (tests, `NV_MODELS_DIR`). Same list, same rules.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::build(dir.into(), catalog().to_vec(), cfg!(test))
    }

    fn build(dir: PathBuf, entries: Vec<ModelInfo>, allow_loopback: bool) -> Self {
        ModelManager {
            dir,
            entries,
            #[cfg(feature = "download")]
            transport: Mutex::new(None),
            allow_loopback,
            busy: Mutex::new(HashSet::new()),
            active: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            reserve: DISK_RESERVE_BYTES,
            stall: STALL_TIMEOUT,
        }
    }

    /// A manager with made-up list entries ([`test_entry`](crate::test_entry)) that may point at a
    /// server on 127.0.0.1 over plain HTTP. For tests in other crates (the `test-support`
    /// feature, a dev-dependency); no program can reach it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests(dir: impl Into<PathBuf>, entries: Vec<ModelInfo>) -> Self {
        Self::build(dir.into(), entries, true)
    }

    #[cfg(all(test, feature = "download"))]
    pub(crate) fn with_parts(
        dir: PathBuf,
        entries: Vec<ModelInfo>,
        transport: Arc<dyn Transport>,
    ) -> Self {
        let m = Self::build(dir, entries, true);
        *lock(&m.transport) = Some(transport);
        m
    }

    /// The models folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The list this manager works from.
    pub fn catalog(&self) -> &[ModelInfo] {
        &self.entries
    }

    /// The model with `id`.
    pub fn find(&self, id: &str) -> Option<&ModelInfo> {
        self.entries.iter().find(|m| m.id() == id)
    }

    pub(crate) fn model(&self, id: &str) -> Result<&ModelInfo> {
        self.find(id)
            .ok_or_else(|| Error::UnknownModel(id.to_string()))
    }

    /// Where the model's file is (or will be).
    pub fn path_of(&self, id: &str) -> Result<PathBuf> {
        Ok(self.file_path(self.model(id)?))
    }

    /// The installed and verified file of a model, for the worker. `None` if it is missing,
    /// partial, corrupt or not yet checked (call [`ModelManager::verify`] first).
    pub fn verified_path(&self, id: &str) -> Result<Option<PathBuf>> {
        let st = self.status(id)?;
        Ok((st.state == ModelState::Installed { verified: true }).then_some(st.path))
    }

    pub(crate) fn file_path(&self, m: &ModelInfo) -> PathBuf {
        self.dir.join(m.file_name())
    }

    pub(crate) fn part_path(&self, m: &ModelInfo) -> PathBuf {
        self.dir.join(format!("{}{PART_SUFFIX}", m.file_name()))
    }

    fn stamp_path(&self, m: &ModelInfo) -> PathBuf {
        stamp_path_for(&self.file_path(m))
    }

    pub(crate) fn claim(&self, id: &'static str) -> Result<BusyGuard<'_>> {
        if !lock(&self.busy).insert(id) {
            return Err(Error::Busy(id.to_string()));
        }
        Ok(BusyGuard {
            set: &self.busy,
            id,
        })
    }

    /// Writes the note that the file was checked, with the sum it had.
    pub(crate) fn write_stamp(&self, m: &ModelInfo, sha256: &str) {
        let path = self.file_path(m);
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        let Some(mtime) = mtime_ns(&meta) else {
            return;
        };
        let text = format!("{sha256}\n{}\n{mtime}\n", meta.len());
        let _ = fs::write(stamp_path_for(&path), text);
    }

    /// The sum in the note, if the note is for the file as it is now.
    fn read_stamp(&self, m: &ModelInfo, meta: &fs::Metadata) -> Option<String> {
        read_stamp_for(&self.file_path(m), meta)
    }

    fn state_of(&self, m: &ModelInfo) -> (ModelState, u64) {
        if let Ok(meta) = fs::metadata(self.file_path(m)) {
            let len = meta.len();
            if !meta.is_file() {
                let reason = "not a regular file".to_string();
                return (ModelState::Corrupt { reason }, 0);
            }
            if len != m.bytes() {
                let reason = format!("{len} bytes, expected {}", m.bytes());
                return (ModelState::Corrupt { reason }, len);
            }
            let state = match self.read_stamp(m, &meta) {
                Some(sum) if sum == m.sha256() => ModelState::Installed { verified: true },
                Some(sum) => ModelState::Corrupt {
                    reason: format!("SHA-256 {sum} does not match the list"),
                },
                None => ModelState::Installed { verified: false },
            };
            return (state, len);
        }
        match fs::metadata(self.part_path(m)) {
            Ok(meta) => (ModelState::Partial { bytes: meta.len() }, meta.len()),
            Err(_) => (ModelState::Missing, 0),
        }
    }

    fn status_of(&self, m: &ModelInfo) -> ModelStatus {
        let (state, disk_bytes) = self.state_of(m);
        ModelStatus {
            model: m.clone(),
            state,
            path: self.file_path(m),
            disk_bytes,
            download: lock(&self.active).get(m.id()).cloned(),
        }
    }

    /// Every model on the list with its state. Cheap: it reads sizes and the "verified" notes,
    /// never the whole files, and never the network.
    pub fn list(&self) -> Vec<ModelStatus> {
        self.entries.iter().map(|m| self.status_of(m)).collect()
    }

    /// One model's state (cheap, like [`ModelManager::list`]).
    pub fn status(&self, id: &str) -> Result<ModelStatus> {
        Ok(self.status_of(self.model(id)?))
    }

    /// Reads the whole file and checks its SHA-256 against the list (streaming). The result is
    /// noted, so [`ModelManager::list`] shows it until the file changes. A bad file is not
    /// deleted; that takes [`ModelManager::delete`].
    pub fn verify(&self, id: &str) -> Result<ModelStatus> {
        let m = self.model(id)?;
        let path = self.file_path(m);
        if path.is_file() {
            let len = fs::metadata(&path)
                .map_err(|e| Error::io("reading the model file", e))?
                .len();
            if len == m.bytes() {
                let (sum, _) = sha256_file(&path)?;
                self.write_stamp(m, &sum);
            }
        }
        Ok(self.status_of(m))
    }

    /// Deletes a model's file, part file and note. Returns the bytes freed. Models can be
    /// downloaded again, but this only ever happens when asked.
    pub fn delete(&self, id: &str) -> Result<u64> {
        let m = self.model(id)?;
        let _busy = self.claim(m.id())?;
        let part = self.part_path(m);
        // Another process downloading this model holds a lock on the part file.
        if let Ok(f) = fs::OpenOptions::new().write(true).open(&part)
            && f.try_lock().is_err()
        {
            return Err(Error::Busy(m.id().to_string()));
        }
        let mut freed = 0;
        for path in [self.file_path(m), part, self.stamp_path(m)] {
            if let Ok(meta) = fs::metadata(&path) {
                fs::remove_file(&path)
                    .map_err(|e| Error::io(format!("deleting {}", path.display()), e))?;
                freed += meta.len();
            }
        }
        Ok(freed)
    }

    /// Free bytes where the models folder is (or would be).
    pub fn free_space(&self) -> Result<u64> {
        let mut at = self.dir.as_path();
        while !at.exists() {
            at = at.parent().unwrap_or(Path::new("/"));
        }
        let st = rustix::fs::statvfs(at)
            .map_err(|e| Error::io("reading free disk space", io::Error::from(e)))?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }

    pub(crate) fn check_space(&self, need: u64) -> Result<()> {
        let available = self.free_space()?;
        let needed = need.saturating_add(self.reserve);
        if available < needed {
            return Err(Error::NotEnoughSpace { needed, available });
        }
        Ok(())
    }

    fn make_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)
            .map_err(|e| Error::io(format!("creating {}", self.dir.display()), e))
    }

    /// "Import model file…": copies a local file into the models folder if its size and
    /// SHA-256 match a model on the list. Anything else is refused with the reason. No network.
    pub fn import_file(&self, src: &Path) -> Result<ImportReport> {
        self.import(src, None)
    }

    /// Like [`ModelManager::import_file`], for a file that should be model `id`.
    pub fn import_file_as(&self, id: &str, src: &Path) -> Result<ImportReport> {
        let m = self.model(id)?.clone();
        self.import(src, Some(&m))
    }

    fn import(&self, src: &Path, expected: Option<&ModelInfo>) -> Result<ImportReport> {
        let refuse = |reason: String| Error::UnknownFile {
            path: src.to_path_buf(),
            reason,
        };
        let meta = fs::metadata(src).map_err(|e| refuse(e.to_string()))?;
        if !meta.is_file() {
            return Err(refuse("it is not a regular file".into()));
        }
        let size = meta.len();
        let candidates: Vec<&ModelInfo> = match expected {
            Some(m) if m.bytes() != size => {
                return Err(Error::SizeMismatch {
                    id: m.id().to_string(),
                    expected: m.bytes(),
                    actual: size,
                });
            }
            Some(m) => vec![m],
            None => self.entries.iter().filter(|m| m.bytes() == size).collect(),
        };
        if candidates.is_empty() {
            return Err(refuse(format!(
                "it has {size} bytes, and no model on the list has that size"
            )));
        }
        self.make_dir()?;
        self.check_space(size)?;

        // Copy and hash in one pass, into a temporary file next to the models.
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut tmp = TempFile {
            path: self
                .dir
                .join(format!(".import-{}-{n}{PART_SUFFIX}", std::process::id())),
            keep: false,
        };
        let mut input =
            File::open(src).map_err(|e| Error::io(format!("opening {}", src.display()), e))?;
        let mut out = File::create(&tmp.path)
            .map_err(|e| Error::io(format!("creating {}", tmp.path.display()), e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; BUF];
        loop {
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::io(format!("reading {}", src.display()), e)),
            };
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])
                .map_err(|e| Error::io("copying the model file", e))?;
        }
        out.sync_all()
            .map_err(|e| Error::io("copying the model file", e))?;
        drop(out);
        let sum = hex(&hasher.finalize());

        let Some(m) = candidates.iter().find(|m| m.sha256() == sum) else {
            return Err(match expected {
                Some(m) => Error::ChecksumMismatch {
                    id: m.id().to_string(),
                    expected: m.sha256().to_string(),
                    actual: sum,
                },
                None => refuse(format!("its SHA-256 {sum} matches no model on the list")),
            });
        };
        let _busy = self.claim(m.id())?;
        let dest = self.file_path(m);
        let replaced = dest.exists();
        fs::rename(&tmp.path, &dest)
            .map_err(|e| Error::io(format!("moving the file to {}", dest.display()), e))?;
        tmp.keep = true;
        sync_dir(&self.dir);
        self.write_stamp(m, &sum);
        // A stale part file of the same model is no longer needed unless an active download
        // holds its file lock.
        let part = self.part_path(m);
        if let Ok(f) = fs::OpenOptions::new().write(true).open(&part)
            && f.try_lock().is_ok()
        {
            let _ = fs::remove_file(&part);
        }
        Ok(ImportReport {
            id: m.id(),
            path: dest,
            bytes: size,
            replaced,
        })
    }
}
