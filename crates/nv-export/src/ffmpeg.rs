//! AAC through the user's own `ffmpeg`, run as a separate process.
//!
//! Nothing here links to FFmpeg or any AAC library; the program is only started.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::audio::Audio;
use crate::chapters::{ChapterMark, format_ffmetadata};
use crate::control::Control;
use crate::error::ExportError;

/// A usable `ffmpeg` whose encoder list contains `aac`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ffmpeg {
    /// Full path to the executable.
    pub path: PathBuf,
}

/// Look for `ffmpeg` in the given `PATH`-style list and check `-encoders`.
/// Returns `None` if it is missing, fails, or has no `aac` encoder.
pub fn detect_in(path_var: &OsStr) -> Option<Ffmpeg> {
    for dir in std::env::split_paths(path_var) {
        let cand = dir.join("ffmpeg");
        if !is_executable(&cand) {
            continue;
        }
        if lists_aac(&cand) {
            return Some(Ffmpeg { path: cand });
        }
        // The first ffmpeg on PATH is the one the user would run; stop there.
        return None;
    }
    None
}

/// [`detect_in`] with the process `PATH`. Run it once when the export window opens.
pub fn detect() -> Option<Ffmpeg> {
    detect_in(&std::env::var_os("PATH")?)
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn lists_aac(exe: &Path) -> bool {
    let out = Command::new(exe)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return false };
    if !out.status.success() {
        return false;
    }
    // Lines look like " A....D aac                  AAC (Advanced Audio Coding)".
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let mut it = l.split_whitespace();
        match (it.next(), it.next()) {
            (Some(flags), Some(name)) => {
                flags.len() == 6 && flags.starts_with('A') && name == "aac"
            }
            _ => false,
        }
    })
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Build the `ffmpeg` command-line arguments for encoding f32le PCM on `pipe:0` to AAC in M4A,
/// optionally attaching chapters from an `FFMETADATA1` file.
pub fn build_aac_args(
    sample_rate: u32,
    channels: u16,
    kbps: u16,
    out: &Path,
    ffmetadata_path: Option<&Path>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-f".into(),
        "f32le".into(),
        "-ar".into(),
        sample_rate.to_string().into(),
        "-ac".into(),
        channels.to_string().into(),
        "-i".into(),
        "pipe:0".into(),
    ];
    if let Some(meta) = ffmetadata_path {
        args.push("-f".into());
        args.push("ffmetadata".into());
        args.push("-i".into());
        args.push(meta.as_os_str().to_owned());
        args.push("-map".into());
        args.push("0:a".into());
        args.push("-map_chapters".into());
        args.push("1".into());
    }
    args.extend([
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{kbps}k").into(),
        "-f".into(),
        "ipod".into(),
        out.as_os_str().to_owned(),
    ]);
    args
}

/// Encode `audio` to AAC-LC in an M4A file at `out`, embedding `chapters` via `FFMETADATA1` when
/// non-empty.
pub fn encode_aac_with_chapters(
    ff: &Ffmpeg,
    audio: &Audio,
    kbps: u16,
    out: &Path,
    chapters: &[ChapterMark],
    ctl: &mut Control,
) -> Result<(), ExportError> {
    static META_SEQ: AtomicU64 = AtomicU64::new(0);
    let _meta_guard = if chapters.is_empty() {
        None
    } else {
        let dir = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let seq = META_SEQ.fetch_add(1, Ordering::Relaxed);
        let meta_path = dir.join(format!(".nv-ffmeta-{}-{seq}.txt", std::process::id()));
        std::fs::write(&meta_path, format_ffmetadata(chapters))?;
        Some(TempFileGuard(meta_path))
    };
    let args = build_aac_args(
        audio.sample_rate,
        audio.channels,
        kbps,
        out,
        _meta_guard.as_ref().map(|g| g.0.as_path()),
    );
    let mut child = Command::new(&ff.path)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ExportError::FfmpegMissing
            } else {
                ExportError::Io(e)
            }
        })?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let total = audio.samples.len().max(1);
    let mut done = 0usize;
    let mut bytes: Vec<u8> = Vec::with_capacity(1 << 16);
    let mut result: Result<(), ExportError> = Ok(());
    for chunk in audio.samples.chunks(1 << 14) {
        bytes.clear();
        for s in chunk {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        if let Err(e) = ctl.step(done as f32 / total as f32) {
            result = Err(e);
            break;
        }
        if let Err(e) = stdin.write_all(&bytes) {
            // ffmpeg quit early; its message explains why.
            result = Err(ExportError::Io(e));
            break;
        }
        done += chunk.len();
    }
    drop(stdin);
    if matches!(result, Err(ExportError::Cancelled)) {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let msg = err_thread.join().unwrap_or_default();
    match result {
        Err(ExportError::Cancelled) => Err(ExportError::Cancelled),
        _ if !status.success() => Err(ExportError::Ffmpeg(msg.trim().to_string())),
        Err(e) => Err(e),
        Ok(()) => Ok(()),
    }
}
