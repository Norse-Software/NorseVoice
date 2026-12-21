//! Freedesktop.org Trash specification (v1.0) support for take directories (D17.39).
//!
//! Moves stopped take directories into `$XDG_DATA_HOME/Trash` (or `$HOME/.local/share/Trash`,
//! or mount-point `.Trash/<uid>` / `.Trash-<uid>` when on another filesystem), writing
//! `<trash>/info/<entry>.trashinfo` first with `O_CREAT | O_EXCL` before moving the folder
//! into `<trash>/files/<entry>`. Supports exact restore (Undo) and reports
//! [`TrashError::Unavailable`] when no usable Trash exists on the target filesystem/environment.

use crate::time::CivilTime;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const EXDEV: i32 = 18;

/// Result of moving a take directory into the freedesktop.org Trash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashedTake {
    /// Original take folder id (`dir.file_name()`).
    pub take_id: String,
    /// Original absolute path of the take directory.
    pub original_path: PathBuf,
    /// Trash root used (`<trash>` containing `info/` and `files/`).
    pub trash_root: PathBuf,
    /// Entry name inside `<trash>/files/<entry>` and `<trash>/info/<entry>.trashinfo`.
    pub entry_name: String,
    /// Destination path inside `<trash>/files/<entry>`.
    pub files_path: PathBuf,
    /// Metadata file path `<trash>/info/<entry>.trashinfo`.
    pub info_path: PathBuf,
    /// Local timestamp (`YYYY-MM-DDTHH:MM:SS`) written to `DeletionDate=`.
    pub deletion_date: String,
}

/// Errors returned when moving a take to or restoring a take from Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrashError {
    /// No writable/supported Trash directory is available (UI may prompt for permanent delete).
    Unavailable(String),
    /// The take directory or restore target is invalid or an unexpected I/O error occurred.
    Failed(String),
}

impl std::fmt::Display for TrashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrashError::Unavailable(msg) | TrashError::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TrashError {}

/// Environment configuration for Trash directory resolution (injectable in tests without
/// mutating process environment variables).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashEnv {
    /// `$XDG_DATA_HOME`, if set and non-empty.
    pub xdg_data_home: Option<PathBuf>,
    /// `$HOME`, if set and non-empty.
    pub home_dir: Option<PathBuf>,
    /// Explicit Trash root override (used by tests).
    pub trash_root_override: Option<PathBuf>,
    /// Effective UID for mount-point `.Trash/<uid>` and `.Trash-<uid>` directories.
    pub uid: u32,
    /// Whether to probe mount-point `.Trash/<uid>` and `.Trash-<uid>` on cross-filesystem takes.
    pub check_mount_trash: bool,
}

impl TrashEnv {
    /// Reads `$XDG_DATA_HOME`, `$HOME`, and current UID from the running process.
    pub fn from_process() -> Self {
        let xdg_data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let uid = rustix::process::getuid().as_raw();
        Self {
            xdg_data_home,
            home_dir,
            trash_root_override: None,
            uid,
            check_mount_trash: true,
        }
    }

    fn home_trash_dir(&self) -> Option<PathBuf> {
        if let Some(ref ov) = self.trash_root_override {
            return Some(ov.clone());
        }
        self.xdg_data_home
            .as_ref()
            .map(|p| p.join("Trash"))
            .or_else(|| self.home_dir.as_ref().map(|p| p.join(".local/share/Trash")))
    }
}

/// Percent-encodes a filesystem path per RFC 3986 / freedesktop.org Trash `.trashinfo` rules.
/// Keeps unreserved ASCII (`A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~`) and `/` literal.
pub fn percent_encode_path(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = path.as_os_str().as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

/// Decodes a percent-encoded `.trashinfo` `Path=` value back into a [`PathBuf`].
pub fn percent_decode_path(encoded: &str) -> Result<PathBuf, TrashError> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(TrashError::Failed(
                    "Invalid percent-encoding in .trashinfo Path.".into(),
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                TrashError::Failed("Invalid hex digit in .trashinfo Path.".into())
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                TrashError::Failed("Invalid hex digit in .trashinfo Path.".into())
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(PathBuf::from(OsString::from_vec(out)))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a `.trashinfo` file and returns `(original_path, deletion_date)`.
pub fn parse_trashinfo(contents: &str) -> Result<(PathBuf, String), TrashError> {
    let mut in_section = false;
    let mut path: Option<PathBuf> = None;
    let mut deletion_date: Option<String> = None;
    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_section = line == "[Trash Info]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("Path=") {
            path = Some(percent_decode_path(val)?);
        } else if let Some(val) = line.strip_prefix("DeletionDate=") {
            deletion_date = Some(val.to_owned());
        }
    }
    let path =
        path.ok_or_else(|| TrashError::Failed("Missing Path= entry in .trashinfo file.".into()))?;
    let deletion_date = deletion_date.ok_or_else(|| {
        TrashError::Failed("Missing DeletionDate= entry in .trashinfo file.".into())
    })?;
    Ok((path, deletion_date))
}

fn format_trashinfo(info_path_value: &Path, deletion_date: &str) -> String {
    format!(
        "[Trash Info]\nPath={}\nDeletionDate={deletion_date}\n",
        percent_encode_path(info_path_value)
    )
}

/// Moves `take_dir` to the freedesktop.org Trash using process environment (`$XDG_DATA_HOME` /
/// `$HOME`).
pub fn move_take_to_trash(take_dir: &Path) -> Result<TrashedTake, TrashError> {
    move_take_to_trash_with_env(take_dir, &TrashEnv::from_process())
}

/// Moves `take_dir` to the freedesktop.org Trash using an explicit [`TrashEnv`].
pub fn move_take_to_trash_with_env(
    take_dir: &Path,
    env: &TrashEnv,
) -> Result<TrashedTake, TrashError> {
    let take_meta = fs::symlink_metadata(take_dir).map_err(|e| {
        TrashError::Failed(format!(
            "Could not inspect take directory {}: {e}",
            take_dir.display()
        ))
    })?;
    if take_meta.file_type().is_symlink() {
        return Err(TrashError::Failed(
            "Refusing to trash a symlinked take directory.".into(),
        ));
    }
    if !take_meta.is_dir() {
        return Err(TrashError::Failed(format!(
            "Take path {} is not a directory.",
            take_dir.display()
        )));
    }
    let take_id = take_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && !n.starts_with('.'))
        .ok_or_else(|| {
            TrashError::Failed(format!(
                "Invalid take directory name: {}",
                take_dir.display()
            ))
        })?;
    let original_path = absolutize_take_path(take_dir)?;
    let take_dev = take_meta.dev();

    let mut errors: Vec<String> = Vec::new();

    // Candidate 1: Home trash if on the same filesystem (atomic rename).
    let home_trash = env.home_trash_dir();
    if let Some(ref home) = home_trash
        && nearest_existing_dev(home) == Some(take_dev)
    {
        match try_trash_into(&original_path, &take_id, home, &original_path, false) {
            Ok(trashed) => return Ok(trashed),
            Err(TrashError::Unavailable(why)) => errors.push(why),
            Err(e) => return Err(e),
        }
    }

    // Candidate 2: Mount-point Trash directories when take_dir is on another filesystem.
    if env.check_mount_trash
        && env.trash_root_override.is_none()
        && let Some(mount) = find_mount_root(&original_path, take_dev)
    {
        // 2a. Shared top-level $topdir/.Trash/$uid (only if .Trash is a real sticky directory).
        let shared_top = mount.join(".Trash");
        if is_valid_shared_trash_top(&shared_top) {
            let root = shared_top.join(env.uid.to_string());
            let rel = original_path.strip_prefix(&mount).unwrap_or(&original_path);
            match try_trash_into(&original_path, &take_id, &root, rel, false) {
                Ok(trashed) => return Ok(trashed),
                Err(TrashError::Unavailable(why)) => errors.push(why),
                Err(e) => return Err(e),
            }
        }
        // 2b. Per-user top-level $topdir/.Trash-$uid (skip world-writable sticky mounts like /tmp).
        let user_top = mount.join(format!(".Trash-{}", env.uid));
        let rel = original_path.strip_prefix(&mount).unwrap_or(&original_path);
        if user_top.exists() || (!is_world_writable_sticky(&mount) && can_create_dir(&mount)) {
            match try_trash_into(&original_path, &take_id, &user_top, rel, false) {
                Ok(trashed) => return Ok(trashed),
                Err(TrashError::Unavailable(why)) => errors.push(why),
                Err(e) => return Err(e),
            }
        }
    }

    // Candidate 3: Home trash cross-filesystem fallback (atomic copy+verify+remove).
    if let Some(ref home) = home_trash {
        match try_trash_into(&original_path, &take_id, home, &original_path, true) {
            Ok(trashed) => return Ok(trashed),
            Err(TrashError::Unavailable(why)) => errors.push(why),
            Err(e) => return Err(e),
        }
    } else {
        errors.push("Neither XDG_DATA_HOME nor HOME is set.".into());
    }

    Err(TrashError::Unavailable(if errors.is_empty() {
        "No writable Trash folder is available for this take's filesystem.".into()
    } else {
        errors.join("; ")
    }))
}

/// Permanently deletes `take_dir` (`remove_dir_all`) after verifying it is a real take directory
/// (never follows symlinks). Should ONLY be called when Trash is unavailable and the user
/// explicitly confirmed permanent deletion.
pub fn delete_take_permanently(take_dir: &Path) -> Result<(), TrashError> {
    let meta = fs::symlink_metadata(take_dir).map_err(|e| {
        TrashError::Failed(format!(
            "Could not inspect take directory {}: {e}",
            take_dir.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(TrashError::Failed(
            "Refusing to delete a symlinked take directory.".into(),
        ));
    }
    if !meta.is_dir() {
        return Err(TrashError::Failed(format!(
            "Take path {} is not a directory.",
            take_dir.display()
        )));
    }
    fs::remove_dir_all(take_dir).map_err(|e| {
        TrashError::Failed(format!(
            "Could not permanently delete take {}: {e}",
            take_dir.display()
        ))
    })
}

/// Restores a previously trashed take directory back from Trash to its original path and removes
/// its `.trashinfo` file.
pub fn restore_take_from_trash(trashed: &TrashedTake) -> Result<(), TrashError> {
    let src_meta = fs::symlink_metadata(&trashed.files_path).map_err(|e| {
        TrashError::Failed(format!(
            "Could not find trashed take at {}: {e}",
            trashed.files_path.display()
        ))
    })?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err(TrashError::Failed(format!(
            "Trashed path {} is not a valid take directory.",
            trashed.files_path.display()
        )));
    }
    if trashed.original_path.exists() {
        return Err(TrashError::Failed(format!(
            "Cannot restore take {:?}: {} already exists.",
            trashed.take_id,
            trashed.original_path.display()
        )));
    }
    let parent = trashed.original_path.parent().ok_or_else(|| {
        TrashError::Failed(format!(
            "Invalid restore destination {}.",
            trashed.original_path.display()
        ))
    })?;
    if !parent.is_dir() {
        fs::create_dir_all(parent).map_err(|e| {
            TrashError::Failed(format!(
                "Could not prepare recordings directory {}: {e}",
                parent.display()
            ))
        })?;
    }

    // Try atomic same-filesystem rename first; fall back to staged cross-filesystem copy+verify.
    match fs::rename(&trashed.files_path, &trashed.original_path) {
        Ok(()) => {}
        Err(e) if is_cross_device(&e) => {
            let staging = parent.join(format!(
                ".nv-restore-{}-{}",
                std::process::id(),
                trashed.entry_name
            ));
            if staging.exists() {
                let _ = fs::remove_dir_all(&staging);
            }
            if let Err(err) = copy_dir_verified(&trashed.files_path, &staging) {
                let _ = fs::remove_dir_all(&staging);
                return Err(TrashError::Failed(format!(
                    "Could not copy trashed take back to {}: {err}",
                    trashed.original_path.display()
                )));
            }
            if let Err(err) = fs::rename(&staging, &trashed.original_path) {
                let _ = fs::remove_dir_all(&staging);
                return Err(TrashError::Failed(format!(
                    "Could not finalize restored take at {}: {err}",
                    trashed.original_path.display()
                )));
            }
            if let Err(err) = fs::remove_dir_all(&trashed.files_path) {
                let _ = fs::remove_dir_all(&trashed.original_path);
                return Err(TrashError::Failed(format!(
                    "Could not clean up trashed copy {}: {err}",
                    trashed.files_path.display()
                )));
            }
        }
        Err(e) => {
            return Err(TrashError::Failed(format!(
                "Could not restore take from {}: {e}",
                trashed.files_path.display()
            )));
        }
    }

    // Remove .trashinfo only after the take folder is safely back in place.
    if trashed.info_path.exists() {
        let _ = fs::remove_file(&trashed.info_path);
    }
    Ok(())
}

fn try_trash_into(
    original_path: &Path,
    take_id: &str,
    trash_root: &Path,
    trashinfo_path_value: &Path,
    allow_cross_device: bool,
) -> Result<TrashedTake, TrashError> {
    let (info_dir, files_dir) = ensure_trash_layout(trash_root)?;
    let deletion_date = CivilTime::now_local().to_iso();
    let trashinfo_body = format_trashinfo(trashinfo_path_value, &deletion_date);

    // Atomically reserve `<entry>.trashinfo` with `O_CREAT | O_EXCL` before moving data.
    let (entry_name, info_path, files_path) =
        reserve_trashinfo(take_id, &info_dir, &files_dir, trashinfo_body.as_bytes())?;

    // Move take directory into `<trash>/files/<entry>`.
    let move_res = match fs::rename(original_path, &files_path) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device(&e) && allow_cross_device => {
            cross_device_move_to_trash(original_path, trash_root, &entry_name, &files_path)
        }
        Err(e) if is_cross_device(&e) => Err(TrashError::Unavailable(format!(
            "Trash {} is on a different filesystem.",
            trash_root.display()
        ))),
        Err(e) => Err(TrashError::Unavailable(format!(
            "Could not move take into Trash {}: {e}",
            trash_root.display()
        ))),
    };

    if let Err(err) = move_res {
        let _ = fs::remove_file(&info_path);
        return Err(err);
    }

    Ok(TrashedTake {
        take_id: take_id.to_owned(),
        original_path: original_path.to_path_buf(),
        trash_root: trash_root.to_path_buf(),
        entry_name,
        files_path,
        info_path,
        deletion_date,
    })
}

fn ensure_trash_layout(trash_root: &Path) -> Result<(PathBuf, PathBuf), TrashError> {
    if let Ok(meta) = fs::symlink_metadata(trash_root) {
        if meta.file_type().is_symlink() {
            return Err(TrashError::Unavailable(format!(
                "Trash directory {} is a symlink.",
                trash_root.display()
            )));
        }
        if !meta.is_dir() {
            return Err(TrashError::Unavailable(format!(
                "Trash path {} is not a directory.",
                trash_root.display()
            )));
        }
    }
    let newly_created = !trash_root.exists();
    fs::create_dir_all(trash_root).map_err(|e| {
        TrashError::Unavailable(format!(
            "Trash folder {} is not writable: {e}",
            trash_root.display()
        ))
    })?;
    if newly_created {
        let _ = fs::set_permissions(trash_root, fs::Permissions::from_mode(0o700));
    }
    let info_dir = trash_root.join("info");
    let files_dir = trash_root.join("files");
    for sub in [&info_dir, &files_dir] {
        if let Ok(meta) = fs::symlink_metadata(sub)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(TrashError::Unavailable(format!(
                "Trash subdirectory {} is invalid.",
                sub.display()
            )));
        }
        fs::create_dir_all(sub).map_err(|e| {
            TrashError::Unavailable(format!(
                "Trash subdirectory {} is not writable: {e}",
                sub.display()
            ))
        })?;
    }
    Ok((info_dir, files_dir))
}

fn reserve_trashinfo(
    base_name: &str,
    info_dir: &Path,
    files_dir: &Path,
    body: &[u8],
) -> Result<(String, PathBuf, PathBuf), TrashError> {
    let mut seq = 1u32;
    loop {
        let candidate = if seq == 1 {
            base_name.to_owned()
        } else {
            format!("{base_name}.{seq}")
        };
        let info_path = info_dir.join(format!("{candidate}.trashinfo"));
        let files_path = files_dir.join(&candidate);
        if files_path.exists() || fs::symlink_metadata(&files_path).is_ok() {
            seq += 1;
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&info_path)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(body).and_then(|()| file.sync_data()) {
                    let _ = fs::remove_file(&info_path);
                    return Err(TrashError::Unavailable(format!(
                        "Could not write {}: {e}",
                        info_path.display()
                    )));
                }
                return Ok((candidate, info_path, files_path));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                seq += 1;
            }
            Err(e) => {
                return Err(TrashError::Unavailable(format!(
                    "Could not create {}: {e}",
                    info_path.display()
                )));
            }
        }
    }
}

fn cross_device_move_to_trash(
    original_path: &Path,
    trash_root: &Path,
    entry_name: &str,
    files_path: &Path,
) -> Result<(), TrashError> {
    let staging_root = trash_root.join(".nv-staging");
    fs::create_dir_all(&staging_root).map_err(|e| {
        TrashError::Unavailable(format!(
            "Could not create Trash staging directory {}: {e}",
            staging_root.display()
        ))
    })?;
    let staging_dir = staging_root.join(format!("{}-{entry_name}", std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    if let Err(e) = copy_dir_verified(original_path, &staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(TrashError::Unavailable(format!(
            "Could not copy take into Trash {}: {e}",
            trash_root.display()
        )));
    }
    if let Err(e) = fs::rename(&staging_dir, files_path) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(TrashError::Unavailable(format!(
            "Could not finalize Trash entry {}: {e}",
            files_path.display()
        )));
    }
    if let Err(e) = fs::remove_dir_all(original_path) {
        // Roll back Trash copy so we never leave duplicated partial state.
        let _ = fs::remove_dir_all(files_path);
        return Err(TrashError::Failed(format!(
            "Could not remove original take directory {} after copying to Trash: {e}",
            original_path.display()
        )));
    }
    Ok(())
}

/// Recursively copies regular files and subdirectories from `src` to `dst`, refusing symlinks
/// and verifying every copied file's byte count matches the source.
pub fn copy_dir_verified(src: &Path, dst: &Path) -> io::Result<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("source {} is not a regular directory", src.display()),
        ));
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_child = entry.path();
        let dst_child = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_child)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink inside take: {}", src_child.display()),
            ));
        }
        if meta.is_dir() {
            copy_dir_verified(&src_child, &dst_child)?;
        } else if meta.is_file() {
            let expected_len = meta.len();
            let copied = fs::copy(&src_child, &dst_child)?;
            let dst_meta = fs::symlink_metadata(&dst_child)?;
            if copied != expected_len || dst_meta.len() != expected_len {
                return Err(io::Error::other(format!(
                    "copied file size mismatch for {} (expected {expected_len}, got {copied}/{})",
                    dst_child.display(),
                    dst_meta.len()
                )));
            }
            let f = OpenOptions::new().read(true).open(&dst_child)?;
            f.sync_all()?;
        }
    }
    Ok(())
}

fn absolutize_take_path(take_dir: &Path) -> Result<PathBuf, TrashError> {
    let abs = if take_dir.is_absolute() {
        take_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| TrashError::Failed(format!("Could not read working directory: {e}")))?
            .join(take_dir)
    };
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return Ok(canon_parent.join(name));
    }
    Ok(abs)
}

fn nearest_existing_dev(path: &Path) -> Option<u64> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Ok(m) = fs::symlink_metadata(p) {
            return Some(m.dev());
        }
        cur = p.parent();
    }
    None
}

fn find_mount_root(path: &Path, dev: u64) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        let Some(parent) = cur.parent() else {
            return Some(cur);
        };
        if parent == cur {
            return Some(cur);
        }
        match fs::symlink_metadata(parent) {
            Ok(m) if m.dev() == dev => cur = parent.to_path_buf(),
            Ok(_) => return Some(cur),
            Err(_) => return None,
        }
    }
}

fn is_valid_shared_trash_top(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_dir() && (meta.mode() & 0o1000 != 0)
}

fn is_world_writable_sticky(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    (meta.mode() & 0o1002) == 0o1002
}

fn can_create_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.permissions().readonly() && meta.is_dir()
}

fn is_cross_device(err: &io::Error) -> bool {
    err.raw_os_error() == Some(EXDEV) || err.kind() == io::ErrorKind::CrossesDevices
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("nv-trash-test-{}-{n}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_take(dir: &Path, payload: &[u8]) {
        fs::create_dir_all(dir.join("peaks")).unwrap();
        fs::write(dir.join("take.toml"), b"name = \"Test\"\n").unwrap();
        fs::write(dir.join("Mix.wav"), payload).unwrap();
        fs::write(dir.join("peaks/Mix.peaks"), b"pk").unwrap();
    }

    #[test]
    fn percent_encoding_round_trips_spaces_unicode_and_reserved_chars() {
        let p = Path::new("/home/user/Norse Voice/2026-12-14 1000 Episode #13 (100% øå)?");
        let enc = percent_encode_path(p);
        assert!(enc.starts_with("/home/user/Norse%20Voice/"));
        assert!(enc.contains("%2313"));
        assert!(enc.contains("100%25"));
        assert!(enc.contains("%3F"));
        let dec = percent_decode_path(&enc).unwrap();
        assert_eq!(dec, p);
    }

    #[test]
    fn move_to_trash_writes_trashinfo_handles_collisions_and_restores_intact() {
        let tmp = TempRoot::new("move-restore");
        let rec = tmp.0.join("recordings");
        let data = tmp.0.join("xdg-data");
        fs::create_dir_all(&rec).unwrap();
        fs::create_dir_all(&data).unwrap();

        let take_id = "2026-12-14 1200 Episode 13";
        let take_dir = rec.join(take_id);
        let audio = b"RIFF....WAVEDATA1234567890";
        make_take(&take_dir, audio);

        let env = TrashEnv {
            xdg_data_home: Some(data.clone()),
            home_dir: Some(tmp.0.clone()),
            trash_root_override: None,
            uid: 1000,
            check_mount_trash: true,
        };
        let t1 = move_take_to_trash_with_env(&take_dir, &env).unwrap();
        assert!(!take_dir.exists());
        assert_eq!(t1.entry_name, take_id);
        assert!(t1.files_path.join("Mix.wav").is_file());
        assert!(t1.files_path.join("peaks/Mix.peaks").is_file());
        assert!(t1.info_path.is_file());

        let info_text = fs::read_to_string(&t1.info_path).unwrap();
        assert!(info_text.starts_with("[Trash Info]\n"));
        let (parsed_path, parsed_date) = parse_trashinfo(&info_text).unwrap();
        assert_eq!(parsed_path, t1.original_path);
        assert_eq!(parsed_date.len(), 19);
        assert_eq!(parsed_date.as_bytes()[10], b'T');

        // Re-create a take with the same folder name and trash again -> `.2` collision suffix.
        make_take(&take_dir, b"second-take");
        let t2 = move_take_to_trash_with_env(&take_dir, &env).unwrap();
        assert_eq!(t2.entry_name, format!("{take_id}.2"));
        assert!(t2.info_path.is_file());
        assert_eq!(
            fs::read(t2.files_path.join("Mix.wav")).unwrap(),
            b"second-take"
        );

        // Restore the first trashed take back to original_path cleanly.
        restore_take_from_trash(&t1).unwrap();
        assert!(take_dir.is_dir());
        assert!(!t1.files_path.exists());
        assert!(!t1.info_path.exists());
        assert_eq!(fs::read(take_dir.join("Mix.wav")).unwrap(), audio);
        assert_eq!(fs::read(take_dir.join("peaks/Mix.peaks")).unwrap(), b"pk");

        // Restoring t2 while original_path exists refuses instead of overwriting.
        let err = restore_take_from_trash(&t2).unwrap_err();
        assert!(matches!(err, TrashError::Failed(_)));
        assert!(t2.files_path.exists());
        assert!(t2.info_path.exists());
    }

    #[test]
    fn unavailable_trash_returns_typed_unavailable_and_preserves_take() {
        let tmp = TempRoot::new("unavailable");
        let rec = tmp.0.join("recordings");
        fs::create_dir_all(&rec).unwrap();
        let take_dir = rec.join("2026-12-14 1205 No Trash");
        make_take(&take_dir, b"precious-audio");

        // Point XDG_DATA_HOME at a regular file so Trash cannot be created anywhere.
        let blocker = tmp.0.join("not-a-dir");
        fs::write(&blocker, b"blocker").unwrap();
        let env = TrashEnv {
            xdg_data_home: Some(blocker),
            home_dir: None,
            trash_root_override: None,
            uid: 1000,
            check_mount_trash: false,
        };
        let err = move_take_to_trash_with_env(&take_dir, &env).unwrap_err();
        assert!(matches!(err, TrashError::Unavailable(_)), "got {err:?}");
        assert!(
            take_dir.join("Mix.wav").is_file(),
            "take must remain untouched"
        );

        // Explicit permanent delete removes it when confirmed.
        delete_take_permanently(&take_dir).unwrap();
        assert!(!take_dir.exists());
    }

    #[test]
    fn cross_device_copy_verify_preserves_tree_and_files() {
        let tmp = TempRoot::new("copy-verify");
        let src = tmp.0.join("src");
        let dst = tmp.0.join("dst");
        make_take(&src, b"verify-payload-bytes");
        copy_dir_verified(&src, &dst).unwrap();
        assert_eq!(
            fs::read(dst.join("Mix.wav")).unwrap(),
            b"verify-payload-bytes"
        );
        assert_eq!(fs::read(dst.join("peaks/Mix.peaks")).unwrap(), b"pk");
    }
}
