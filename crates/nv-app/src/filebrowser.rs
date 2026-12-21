// This file is a copy of, and adapted from, `crates/nvp-ui/src/filebrowser.rs` of Norse Vecpixel
// (Norse Software's own work, commit e31905b), copied here under the MIT licence (D17.14, D17.23,
// D35: copy, never a dependency on another Norse repository):
//
//   MIT License
//
//   Copyright (c) 2026 Norse Software
//
//   Permission is hereby granted, free of charge, to any person obtaining a copy of this software
//   and associated documentation files (the "Software"), to deal in the Software without
//   restriction, including without limitation the rights to use, copy, modify, merge, publish,
//   distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
//   Software is furnished to do so, subject to the following conditions:
//
//   The above copyright notice and this permission notice shall be included in all copies or
//   substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
//   INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
//   PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
//   FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//   OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
//   DEALINGS IN THE SOFTWARE.
//
// The rest of the app is GPL-3.0-or-later; MIT code may be used inside it.
//
// What changed from the original: the Aurora tile grid, picture thumbnails and the preview are
// gone (a list only, with duration and size for audio); the places come from the XDG user
// directories instead of English folder names; the modes are Open, SaveAs (a name and a fixed
// extension) and Folder (audio files are shown dimmed); "New folder"; a warning, with the names
// listed, before files are replaced (several files for a multi-file export), or names with
// " (2)" for the export dialog; a check that the folder can be written to; drawing inside another
// dialog (`show_in`); our `Palette` and Inter instead of Vecpixel's theme.

//! A file chooser drawn inside the program (D17.14, D17.23). It needs no extra libraries or desktop
//! portals, so it behaves the same everywhere.
//!
//! ```ignore
//! let mut browser = FileBrowser::new(Mode::Folder, start_dir, pal)
//!     .title("Export to folder")
//!     .planned_files(vec!["01 Intro.wav".into(), "02 Main.wav".into()]);
//! // every frame while it is open:
//! match browser.show(ctx) {
//!     Outcome::Open => {}
//!     Outcome::Chosen(path) => { /* the folder, or the file to write */ }
//!     Outcome::Cancelled => { /* drop it */ }
//! }
//! ```
//!
//! Only the rows on screen are drawn, so folders with many thousands of entries stay quick, and
//! nothing asks for a repaint while the dialog sits still.
#![allow(dead_code)]

use crate::look::{self, Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets::focus_ring;
use eframe::egui::{
    self, Align, Context, CornerRadius, Frame, Id, Key, Layout, Margin, Rect, Response, RichText,
    Role, ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, WidgetInfo, pos2, vec2,
};
use nv_look::ButtonRole;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// A row of the list and the gap between rows (both on the 4 px grid, the gap is half a step).
const ROW_H: f32 = 32.0;
const ROW_GAP: f32 = 2.0;
/// The places column.
const PLACES_W: f32 = 148.0;
const PLACE_ROW: f32 = 28.0;
/// A folder with more entries than this says "10000+ items" (counting stops there).
const MAX_COUNT: usize = 10_000;
/// How much of a file is read to find the length of a recording.
const HEAD_BYTES: u64 = 16 * 1024;
/// Audio files that are listed (dimmed) when choosing a folder.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "bwf", "w64", "rf64", "flac", "mp3", "ogg", "oga", "opus", "m4a", "aac", "aif", "aiff",
    "caf",
];

/// The sound files the soundboard takes (what the service reads: `is_supported_audio_ext` in
/// `nv-daemon`). A folder dropped on the soundboard is listed with this.
pub const SOUNDBOARD_EXTENSIONS: &[&str] = &[
    "wav", "bwf", "flac", "mp3", "ogg", "opus", "aiff", "aif", "caf", "m4a", "alac",
];

/// The sound files directly in `dir` (not in its folders; hidden files left out), by name. Read
/// locally, so a dropped folder never goes to the service as a "file".
pub fn sound_files_in(dir: &Path) -> Vec<PathBuf> {
    list_dir(dir, SOUNDBOARD_EXTENSIONS, false)
        .map(|entries| {
            entries
                .into_iter()
                .filter(|e| !e.is_dir)
                .map(|e| dir.join(e.name))
                .collect()
        })
        .unwrap_or_default()
}

/// What the dialog is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Pick an existing file.
    Open,
    /// Type a name for a new file; the extension is fixed by the export preset.
    SaveAs,
    /// Pick a folder. Files are not hidden: audio shows dimmed, so you see what is already there.
    Folder,
}

/// One entry of a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The file or folder name.
    pub name: String,
    /// A folder (or a link to one).
    pub is_dir: bool,
    /// The file's size in bytes (0 for folders).
    pub size: u64,
}

/// What the user did with the dialog this frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Still open.
    Open,
    /// The file to write or open, or the folder to export into.
    Chosen(PathBuf),
    /// Closed without a choice.
    Cancelled,
}

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

/// Lists a directory: folders first, then files whose extension is in `extensions`
/// (case-insensitive; an empty list shows all files). Hidden entries are skipped unless asked for.
pub fn list_dir(dir: &Path, extensions: &[&str], show_hidden: bool) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let name = item.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // `metadata` follows symlinks, so a link to a folder counts as a folder.
        let Ok(meta) = std::fs::metadata(item.path()) else {
            continue;
        };
        let is_dir = meta.is_dir();
        if !is_dir && !extensions.is_empty() && !has_extension(&name, extensions) {
            continue;
        }
        let size = if is_dir { 0 } else { meta.len() };
        entries.push(Entry { name, is_dir, size });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// The full path for what the user typed. Absolute input is used as it is, anything else is
/// relative to `dir`. With `default_ext`, a name without extension gets one.
pub fn resolve(dir: &Path, typed: &str, default_ext: Option<&str>) -> Option<PathBuf> {
    let typed = typed.trim();
    if typed.is_empty() || typed.ends_with('/') || typed.contains('\0') {
        return None;
    }
    let mut path = if Path::new(typed).is_absolute() {
        PathBuf::from(typed)
    } else {
        dir.join(typed)
    };
    if path.extension().is_none()
        && let Some(ext) = default_ext
    {
        path.set_extension(ext);
    }
    Some(path)
}

/// The file a "save as" name means. The extension belongs to the export preset: a name that
/// already ends in it (any case) is kept, anything else gets it appended, so `Take 1.5` becomes
/// `Take 1.5.wav`. Absolute input is used as it is, anything else is relative to `dir`. `None`
/// for an empty name, a folder name (`sub/`), `.` and `..`.
pub fn resolve_save(dir: &Path, typed: &str, ext: Option<&str>) -> Option<PathBuf> {
    let typed = typed.trim();
    if typed.is_empty() || typed.ends_with('/') || typed.contains('\0') {
        return None;
    }
    let base = Path::new(typed).file_name()?.to_str()?;
    if base == "." || base == ".." {
        return None;
    }
    let mut name = typed.to_owned();
    if let Some(ext) = ext
        .map(|e| e.trim_start_matches('.'))
        .filter(|e| !e.is_empty())
    {
        let has = base.len() > ext.len() + 1
            && base
                .to_lowercase()
                .ends_with(&format!(".{}", ext.to_lowercase()));
        if !has {
            name.push('.');
            name.push_str(ext);
        }
    }
    Some(if Path::new(&name).is_absolute() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    })
}

/// The files of `names` that already exist in `dir`.
pub fn existing_in(dir: &Path, names: &[String]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| dir.join(n))
        .filter(|p| p.symlink_metadata().is_ok())
        .collect()
}

/// Whether `name` can be the name of a new folder, and if not why not.
pub fn check_folder_name(name: &str) -> Result<&str, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        Err("Type a folder name")
    } else if name == "." || name == ".." {
        Err("That is not a folder name")
    } else if name.contains('/') || name.contains('\0') {
        Err("A folder name cannot contain /")
    } else {
        Ok(name)
    }
}

/// Makes the folder `name` in `dir`.
pub fn create_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let name = check_folder_name(name).map_err(str::to_owned)?;
    let path = dir.join(name);
    if path.symlink_metadata().is_ok() {
        return Err(format!("{name} already exists"));
    }
    std::fs::create_dir(&path).map_err(|e| format!("Cannot make {name}: {e}"))?;
    Ok(path)
}

/// What the dialog says when a folder cannot be written to (research 05, 3.8).
pub const NOT_WRITABLE: &str = "You can't save in this folder. Pick another one.";

/// Whether files can be made in `dir`: it exists, is a folder, and a hidden probe file can be
/// created there (and is removed again at once). Mode bits alone are not enough: a read-only
/// mount or another owner's folder says no only when tried. The error is [`NOT_WRITABLE`].
pub fn check_writable(dir: &Path) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if !dir.is_dir() {
        return Err(NOT_WRITABLE.to_owned());
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".nv-write-test-{}-{n}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(_) => Err(NOT_WRITABLE.to_owned()),
    }
}

/// `name` with ` (n)` before its extension: `Take.wav` and 2 give `Take (2).wav`.
pub fn numbered(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

/// The names `planned` get when nothing is replaced: a name that is `taken` (already in the
/// folder) or used earlier in the batch gets ` (2)`, ` (3)`, ... the way the export itself picks
/// them (`nv_export::resolve_batch_paths` with `ConflictPolicy::Unique`).
pub fn keep_both_names(planned: &[String], taken: impl Fn(&str) -> bool) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    planned
        .iter()
        .map(|name| {
            let mut pick = name.clone();
            let mut n = 2;
            while used.contains(&pick) || taken(&pick) {
                pick = numbered(name, n);
                n += 1;
            }
            used.insert(pick.clone());
            pick
        })
        .collect()
}

/// The folder as the path field shows it: the home folder written as `~`.
pub fn shown_path(dir: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && home.as_os_str().len() > 1
        && let Ok(rest) = dir.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.display())
        };
    }
    dir.display().to_string()
}

/// The folder typed into the path field: `~` and `~/...` mean the home folder.
pub fn typed_path(text: &str, home: Option<&Path>) -> PathBuf {
    let text = text.trim();
    match (text, home) {
        ("~", Some(home)) => home.to_path_buf(),
        (t, Some(home)) if t.starts_with("~/") => home.join(&t[2..]),
        (t, _) => PathBuf::from(t),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

/// What a folder row says beside its name.
pub fn count_text(count: Option<usize>) -> String {
    match count {
        None => "No access".to_string(),
        Some(0) => "Empty".to_string(),
        Some(1) => "1 item".to_string(),
        Some(n) if n >= MAX_COUNT => format!("{MAX_COUNT}+ items"),
        Some(n) => format!("{n} items"),
    }
}

/// A size as people read it: `812 B`, `14.2 MB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1000.0;
    let mut unit = 0;
    while v >= 1000.0 && unit + 1 < UNITS.len() {
        v /= 1000.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// A length as `3:07` or `1:02:03`.
pub fn duration_text(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The length in seconds of a WAV, BWF or RF64 file, or of a FLAC file, from its first bytes.
/// `None` for anything else, and for files it cannot make sense of. Cheap: one small read.
pub fn audio_duration(path: &Path) -> Option<f64> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let total = file.metadata().ok()?.len();
    let mut head = Vec::new();
    file.take(HEAD_BYTES).read_to_end(&mut head).ok()?;
    wav_duration(&head, total).or_else(|| flac_duration(&head))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// `head` is the start of a RIFF, RF64 or BW64 file of `total` bytes.
fn wav_duration(head: &[u8], total: u64) -> Option<f64> {
    if head.len() < 12
        || !matches!(&head[..4], b"RIFF" | b"RF64" | b"BW64")
        || &head[8..12] != b"WAVE"
    {
        return None;
    }
    let mut at = 12;
    let mut byte_rate = None;
    let mut ds64_data = None;
    while at + 8 <= head.len() {
        let id = &head[at..at + 4];
        let len = u64::from(le32(head, at + 4)?);
        let body = at + 8;
        match id {
            b"ds64" => ds64_data = le64(head, body + 8),
            b"fmt " => byte_rate = Some(f64::from(le32(head, body + 8)?)),
            b"data" => {
                let rate = byte_rate.filter(|r| *r > 0.0)?;
                let mut bytes = if len == 0xFFFF_FFFF {
                    ds64_data.unwrap_or(0)
                } else {
                    len
                };
                // A file that was cut short, or still being written: what is on disk.
                let on_disk = total.saturating_sub(body as u64);
                if bytes == 0 || bytes > on_disk {
                    bytes = on_disk;
                }
                return Some(bytes as f64 / rate);
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        at = body.checked_add(usize::try_from(len + (len & 1)).ok()?)?;
    }
    None
}

/// `head` is the start of a FLAC file: the first block is STREAMINFO.
fn flac_duration(head: &[u8]) -> Option<f64> {
    if head.get(..4)? != b"fLaC" || head.len() < 4 + 4 + 18 || head[4] & 0x7F != 0 {
        return None;
    }
    let s = &head[8..8 + 18];
    let rate = (u32::from(s[10]) << 12) | (u32::from(s[11]) << 4) | (u32::from(s[12]) >> 4);
    let samples = (u64::from(s[13] & 0x0F) << 32)
        | (u64::from(s[14]) << 24)
        | (u64::from(s[15]) << 16)
        | (u64::from(s[16]) << 8)
        | u64::from(s[17]);
    (rate > 0 && samples > 0).then(|| samples as f64 / f64::from(rate))
}

// ---------------------------------------------------------------------------------------------
// Places (from the XDG user directories)
// ---------------------------------------------------------------------------------------------

/// Reads `user-dirs.dirs`: `XDG_MUSIC_DIR="$HOME/Musikk"` gives `("MUSIC", home/Musikk)`.
/// Lines that are not of that form, or point outside `$HOME` with a relative path, are skipped.
pub fn parse_user_dirs(text: &str, home: &Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("XDG_") else {
            continue;
        };
        let Some((key, value)) = rest.split_once("_DIR=") else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let path = if let Some(sub) = value.strip_prefix("$HOME") {
            let sub = sub.trim_start_matches('/');
            if sub.is_empty() {
                home.to_path_buf()
            } else {
                home.join(sub)
            }
        } else if Path::new(value).is_absolute() {
            PathBuf::from(value)
        } else {
            continue;
        };
        out.insert(key.to_owned(), path);
    }
    out
}

/// Where `user-dirs.dirs` is: `$XDG_CONFIG_HOME` or `~/.config`.
fn user_dirs_file(home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("user-dirs.dirs")
}

/// The places, built from what the caller found: the home folder, the XDG directories (only
/// those that exist, and never the home folder twice), the recording folder
/// (`$XDG_MUSIC_DIR/Norse Voice/`, D17.4), the recent export folders, disks mounted under
/// `media` and the whole computer.
pub fn places_from(
    home: Option<&Path>,
    user_dirs: &HashMap<String, PathBuf>,
    media: &[PathBuf],
    recent: &[PathBuf],
) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut add = |out: &mut Vec<(String, PathBuf)>, label: String, p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push((label, p));
        }
    };
    if let Some(home) = home {
        add(&mut out, "Home".into(), home.to_path_buf());
    }
    // The XDG defaults when `user-dirs.dirs` says nothing: the English names under home.
    let dir_of = |key: &str, default: &str| -> Option<PathBuf> {
        user_dirs
            .get(key)
            .cloned()
            .or_else(|| home.map(|h| h.join(default)))
            .filter(|p| p.is_dir() && Some(p.as_path()) != home)
    };
    let music = dir_of("MUSIC", "Music");
    if let Some(m) = &music {
        add(&mut out, "Music".into(), m.clone());
        let rec = m.join("Norse Voice");
        if rec.is_dir() {
            add(&mut out, "Recordings".into(), rec);
        }
    }
    for (label, key, default) in [
        ("Videos", "VIDEOS", "Videos"),
        ("Documents", "DOCUMENTS", "Documents"),
        ("Desktop", "DESKTOP", "Desktop"),
        ("Downloads", "DOWNLOAD", "Downloads"),
    ] {
        if let Some(p) = dir_of(key, default) {
            add(&mut out, label.into(), p);
        }
    }
    for p in recent.iter().filter(|p| p.is_dir()).take(5) {
        let label = p.file_name().map_or_else(
            || p.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        add(&mut out, label, p.clone());
    }
    for p in media.iter().filter(|p| p.is_dir()) {
        let label = p.file_name().map_or_else(
            || p.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        add(&mut out, label, p.clone());
    }
    add(&mut out, "Computer".into(), PathBuf::from("/"));
    out
}

/// The places of this machine: `user-dirs.dirs`, and disks under `/run/media/$USER/`.
pub fn places(recent: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let home = home_dir();
    let file = home.as_deref().map(user_dirs_file);
    let mut media = Vec::new();
    if let Some(user) = std::env::var_os("USER").filter(|u| !u.is_empty())
        && let Ok(rd) = std::fs::read_dir(Path::new("/run/media").join(user))
    {
        media = rd.flatten().map(|e| e.path()).collect();
        media.sort();
    }
    places_in(home.as_deref(), file.as_deref(), &media, recent)
}

/// The places for the home folder `home`, with the XDG directories read from the
/// `user-dirs.dirs` file at `user_dirs` (a file that is missing or unreadable gives the
/// standard English names under home).
pub fn places_in(
    home: Option<&Path>,
    user_dirs: Option<&Path>,
    media: &[PathBuf],
    recent: &[PathBuf],
) -> Vec<(String, PathBuf)> {
    let dirs = match (home, user_dirs) {
        (Some(h), Some(f)) => std::fs::read_to_string(f)
            .map(|t| parse_user_dirs(&t, h))
            .unwrap_or_default(),
        _ => HashMap::new(),
    };
    places_from(home, &dirs, media, recent)
}

// ---------------------------------------------------------------------------------------------
// Folder item counts (off the UI thread)
// ---------------------------------------------------------------------------------------------

/// Counts the entries of a folder (hidden ones only when asked), up to `MAX_COUNT`; `None` when
/// it cannot be read.
fn count_entries(dir: &Path, show_hidden: bool) -> Option<usize> {
    let mut n = 0;
    for item in std::fs::read_dir(dir).ok()?.flatten() {
        if !show_hidden && item.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        n += 1;
        if n >= MAX_COUNT {
            break;
        }
    }
    Some(n)
}

/// The entry counts of folder rows, worked out on a thread for the rows on screen only (a folder
/// on a slow disk never stalls the window). The thread sleeps on a channel: no cost at rest.
struct ItemCounts {
    jobs: mpsc::Sender<(PathBuf, bool)>,
    done: mpsc::Receiver<(PathBuf, bool, Option<usize>)>,
    known: HashMap<(PathBuf, bool), Option<Option<usize>>>,
}

impl ItemCounts {
    fn new(ctx: &Context) -> Self {
        let (jobs, rx) = mpsc::channel::<(PathBuf, bool)>();
        let (tx, done) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // One repaint per batch of folders, not one per folder: a folder with many
            // sub-folders would otherwise ask for a frame for each count.
            while let Ok(first) = rx.recv() {
                let mut next = Some(first);
                while let Some((dir, hidden)) = next {
                    let n = count_entries(&dir, hidden);
                    if tx.send((dir, hidden, n)).is_err() {
                        return;
                    }
                    next = rx.try_recv().ok();
                }
                ctx.request_repaint();
            }
        });
        Self {
            jobs,
            done,
            known: HashMap::new(),
        }
    }

    /// The count of `dir` once it is known; the first call starts the work.
    fn get(&mut self, dir: &Path, hidden: bool) -> Option<Option<usize>> {
        while let Ok((d, h, n)) = self.done.try_recv() {
            self.known.insert((d, h), Some(n));
        }
        let key = (dir.to_path_buf(), hidden);
        if let Some(v) = self.known.get(&key) {
            return *v;
        }
        if self.known.len() > 20_000 {
            self.known.clear();
        }
        self.known.insert(key.clone(), None);
        let _ = self.jobs.send(key);
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Small drawn glyphs
// ---------------------------------------------------------------------------------------------

/// The pictures on rows and buttons. Drawn with shapes until `icons.rs` has the folder and file
/// glyphs of the Vecpixel set.
// TODO(icons.rs): replace with `Icon::Folder`, `Icon::File`, `Icon::Audio` and `Icon::Up`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    Folder,
    File,
    Audio,
    Up,
    NewFolder,
}

fn paint_glyph(ui: &Ui, glyph: Glyph, at: Rect, colour: egui::Color32) {
    let p = ui.painter();
    let u = at.width().min(at.height()) / 16.0;
    let c = at.center();
    let pt = |x: f32, y: f32| pos2(c.x + x * u, c.y + y * u);
    let line = Stroke::new((1.4 * u).max(1.0), colour);
    match glyph {
        Glyph::Folder | Glyph::NewFolder => {
            let tab = Rect::from_min_max(pt(-7.0, -5.5), pt(-1.5, -3.0));
            p.rect_filled(tab, CornerRadius::same(1), colour.gamma_multiply(0.7));
            let body = Rect::from_min_max(pt(-7.0, -4.0), pt(7.0, 5.5));
            p.rect_filled(body, CornerRadius::same(2), colour);
            if glyph == Glyph::NewFolder {
                let plus = Stroke::new(
                    (1.6 * u).max(1.0),
                    egui::Color32::BLACK.gamma_multiply(0.55),
                );
                p.line_segment([pt(0.0, -1.5), pt(0.0, 3.5)], plus);
                p.line_segment([pt(-2.5, 1.0), pt(2.5, 1.0)], plus);
            }
        }
        Glyph::File | Glyph::Audio => {
            let page = Rect::from_min_max(pt(-5.0, -7.0), pt(5.0, 7.0));
            p.rect_stroke(page, CornerRadius::same(2), line, StrokeKind::Inside);
            if glyph == Glyph::Audio {
                for (i, h) in [2.0, 4.5, 3.0, 5.5, 2.5].into_iter().enumerate() {
                    let x = -3.2 + i as f32 * 1.6;
                    p.line_segment([pt(x, 1.0 - h / 2.0), pt(x, 1.0 + h / 2.0)], line);
                }
            } else {
                p.line_segment([pt(-2.5, -1.5), pt(2.5, -1.5)], line);
                p.line_segment([pt(-2.5, 1.5), pt(2.5, 1.5)], line);
            }
        }
        Glyph::Up => {
            p.line_segment([pt(0.0, 5.5), pt(0.0, -5.5)], line);
            p.line_segment([pt(-4.5, -1.0), pt(0.0, -5.5)], line);
            p.line_segment([pt(4.5, -1.0), pt(0.0, -5.5)], line);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The dialog
// ---------------------------------------------------------------------------------------------

/// What one row asked for this frame.
#[derive(Default)]
struct Clicks {
    picked: Option<usize>,
    mods: egui::Modifiers,
    opened: Option<usize>,
}

/// What the dialog was asked for while it was drawn this frame.
#[derive(Default)]
struct Asked {
    navigate: Option<PathBuf>,
    choose: bool,
    clicks: Clicks,
    cancel: bool,
}

/// The file chooser. Create it with [`FileBrowser::new`], set it up with the builder methods, and
/// call [`FileBrowser::show`] every frame until the outcome is not [`Outcome::Open`].
pub struct FileBrowser {
    mode: Mode,
    pal: Palette,
    title: String,
    /// The extension of the file a "save as" makes (`wav`, without a dot).
    ext: Option<String>,
    /// Only files with these extensions are listed (empty: all; in `Folder` mode: audio).
    filter: Vec<String>,
    dir: PathBuf,
    dir_text: String,
    name: String,
    show_hidden: bool,
    entries: Vec<Entry>,
    error: Option<String>,
    places: Vec<(String, PathBuf)>,
    recent: Vec<PathBuf>,
    /// The names of the files an export will make in the chosen folder.
    planned: Vec<String>,
    /// The files that already exist where the choice would write, shown as a warning.
    collisions: Vec<PathBuf>,
    /// The first press on "Replace" only arms it; the second one chooses.
    armed: bool,
    /// Several files never replace anything here: names that are taken get ` (2)` (the export
    /// dialog offers "Replace" itself). For [`Mode::Folder`] with planned files.
    keep_both: bool,
    /// Entry counts of folder rows, started on first use because they need the egui context.
    counts: Option<ItemCounts>,
    /// Lengths of audio files, found once per file as its row is drawn.
    durations: HashMap<PathBuf, Option<f64>>,
    /// The folder picked with one click (a double click opens it).
    picked_dir: Option<String>,
    /// The name box holds the name of a file picked in the folder shown (a click or the arrows),
    /// not a name the person typed or the dialog started with: it is cleared when the folder
    /// changes, so another folder never shows the stale name of a file that is not there (a name
    /// typed in the box is kept, for saving it elsewhere).
    name_picked: bool,
    /// The "New folder" name field: `Some` while it is open.
    new_folder: Option<String>,
    /// The new folder field just opened: take the keyboard.
    new_folder_fresh: bool,
    /// The entry the keyboard moved to: scrolled into view on the next frame.
    scroll_to: Option<usize>,
    /// Several files can be chosen (Ctrl+click, Shift+click, Ctrl+A). For [`Mode::Open`].
    multi: bool,
    /// The files marked in the folder shown, by name (with `multi`).
    marked: Vec<String>,
    /// Where a Shift+click range starts.
    anchor: Option<usize>,
    /// Everything the last choice took (one path, or all the marked files).
    chosen: Vec<PathBuf>,
    /// A [`Mode::Folder`] dialog that only reads the folder: no write check.
    reading: bool,
}

impl FileBrowser {
    /// A dialog for `mode` that opens in `start_dir` (a folder that cannot be read leaves it in
    /// the folder it could not leave, with the reason shown). `pal` is the active palette.
    pub fn new(mode: Mode, start_dir: PathBuf, pal: Palette) -> Self {
        let mut b = Self {
            mode,
            pal,
            title: match mode {
                Mode::Open => "Open".into(),
                Mode::SaveAs => "Save as".into(),
                Mode::Folder => "Choose a folder".into(),
            },
            ext: None,
            filter: Vec::new(),
            dir: start_dir.clone(),
            dir_text: String::new(),
            name: String::new(),
            show_hidden: false,
            entries: Vec::new(),
            error: None,
            places: places(&[]),
            recent: Vec::new(),
            planned: Vec::new(),
            collisions: Vec::new(),
            armed: false,
            keep_both: false,
            counts: None,
            durations: HashMap::new(),
            picked_dir: None,
            name_picked: false,
            new_folder: None,
            new_folder_fresh: false,
            scroll_to: None,
            multi: false,
            marked: Vec::new(),
            anchor: None,
            chosen: Vec::new(),
            reading: false,
        };
        b.go_to(start_dir);
        b
    }

    /// The heading of the dialog.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// The extension of the file a [`Mode::SaveAs`] makes, from the export preset (`"wav"`).
    /// Only files with it are listed.
    #[must_use]
    pub fn extension(mut self, ext: &str) -> Self {
        let ext = ext.trim_start_matches('.').to_owned();
        self.filter = vec![ext.clone()];
        self.ext = Some(ext);
        self.reload();
        self
    }

    /// Lists only files with these extensions (for [`Mode::Open`], like `["txt", "md"]`).
    #[must_use]
    pub fn filter(mut self, extensions: &[&str]) -> Self {
        self.filter = extensions.iter().map(|e| (*e).to_owned()).collect();
        self.reload();
        self
    }

    /// The name the box starts with.
    #[must_use]
    pub fn file_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self.name_picked = false;
        self.touch();
        self
    }

    /// The names of the files an export will make, with their extensions. The dialog warns, with
    /// the names listed, when the chosen folder already has some of them. For [`Mode::Folder`].
    #[must_use]
    pub fn planned_files(mut self, names: Vec<String>) -> Self {
        self.planned = names;
        self.touch();
        self
    }

    /// Names that are taken get ` (2)` instead of being replaced: the plan lists the names the
    /// export will make, and Choose needs one press. For [`Mode::Folder`] with planned files.
    #[must_use]
    pub fn keep_both(mut self, on: bool) -> Self {
        self.keep_both = on;
        self.touch();
        self
    }

    /// Lets several files be chosen at once (Ctrl+click, Shift+click and Ctrl+A). For
    /// [`Mode::Open`]; the answer is [`FileBrowser::chosen_paths`].
    #[must_use]
    pub fn multiple(mut self, on: bool) -> Self {
        self.multi = on;
        self
    }

    /// A [`Mode::Folder`] dialog that only reads the folder, so a folder you cannot write to can
    /// be chosen.
    #[must_use]
    pub fn reading(mut self, on: bool) -> Self {
        self.reading = on;
        self
    }

    /// Every path the last choice took: the marked files with [`FileBrowser::multiple`], else the
    /// one chosen.
    pub fn chosen_paths(&self) -> &[PathBuf] {
        &self.chosen
    }

    /// The folders the last exports went to, newest first (up to five are shown as places).
    #[must_use]
    pub fn recent(mut self, dirs: Vec<PathBuf>) -> Self {
        self.places = places(&dirs);
        self.recent = dirs;
        self
    }

    /// A new palette, when the colour pack changes while the dialog is open.
    pub fn set_palette(&mut self, pal: Palette) {
        self.pal = pal;
    }

    /// What the dialog is for.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The folder being shown.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the extension filter of the listing is.
    fn list_filter(&self) -> Vec<&str> {
        if self.mode == Mode::Folder && self.filter.is_empty() {
            AUDIO_EXTENSIONS.to_vec()
        } else {
            self.filter.iter().map(String::as_str).collect()
        }
    }

    fn reload(&mut self) {
        self.go_to(self.dir.clone());
    }

    /// Changes folder. If it cannot be read, stays where it was and says why.
    pub fn go_to(&mut self, dir: PathBuf) {
        match list_dir(&dir, &self.list_filter(), self.show_hidden) {
            Ok(entries) => {
                self.dir = dir.canonicalize().unwrap_or(dir);
                self.dir_text = shown_path(&self.dir, home_dir().as_deref());
                self.entries = entries;
                self.picked_dir = None;
                self.marked.clear();
                self.anchor = None;
                self.error = None;
                self.scroll_to = None;
                if self.name_picked {
                    self.name.clear();
                    self.name_picked = false;
                }
                self.touch();
            }
            Err(e) => self.error = Some(format!("Cannot open {}: {e}", dir.display())),
        }
    }

    /// The choice changed: the question about replacing starts over.
    fn touch(&mut self) {
        self.armed = false;
        self.collisions = self.targets().into_iter().filter(|p| p.exists()).collect();
    }

    /// The files this choice would write.
    fn targets(&self) -> Vec<PathBuf> {
        match self.mode {
            Mode::Open => Vec::new(),
            Mode::SaveAs => resolve_save(&self.dir, &self.name, self.ext.as_deref())
                .filter(|p| p.is_file())
                .into_iter()
                .collect(),
            Mode::Folder => {
                let dir = self.chosen_folder();
                self.planned.iter().map(|n| dir.join(n)).collect()
            }
        }
    }

    /// The folder `Folder` mode would return: the picked one, else the one shown.
    fn chosen_folder(&self) -> PathBuf {
        self.picked_dir
            .as_ref()
            .map_or_else(|| self.dir.clone(), |d| self.dir.join(d))
    }

    fn up(&mut self) {
        if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
            self.go_to(parent);
        }
    }

    /// Whether a row can be chosen: in `Folder` mode the files are only there to be seen.
    fn selectable(&self, entry: &Entry) -> bool {
        entry.is_dir || self.mode != Mode::Folder
    }

    /// Whether `entry` is the chosen one: the picked folder, or (with no folder picked) the file
    /// whose name is in the name box.
    fn is_selected(&self, entry: &Entry) -> bool {
        if entry.is_dir {
            self.picked_dir.as_deref() == Some(entry.name.as_str())
        } else if self.multi && self.marked.len() > 1 {
            self.marked.contains(&entry.name)
        } else {
            self.mode != Mode::Folder && self.picked_dir.is_none() && self.name == entry.name
        }
    }

    /// A click with the keys held: Ctrl toggles a file, Shift marks the range from the last one.
    fn pick_with(&mut self, index: usize, mods: egui::Modifiers) {
        let Some(entry) = self.entries.get(index).cloned() else {
            return;
        };
        if !self.multi || entry.is_dir || !(mods.command || mods.ctrl || mods.shift) {
            self.pick(index);
            if self.multi && !entry.is_dir {
                self.marked = vec![entry.name];
                self.anchor = Some(index);
            }
            return;
        }
        if mods.shift {
            let from = self.anchor.unwrap_or(index);
            let (a, b) = (from.min(index), from.max(index));
            self.marked = self.entries[a..=b]
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.name.clone())
                .collect();
        } else {
            if self.marked.is_empty() && self.name_picked {
                self.marked.push(self.name.clone());
            }
            match self.marked.iter().position(|n| *n == entry.name) {
                Some(i) => {
                    self.marked.remove(i);
                }
                None => self.marked.push(entry.name.clone()),
            }
            self.anchor = Some(index);
        }
        self.name = entry.name;
        self.name_picked = true;
        self.picked_dir = None;
        self.touch();
    }

    /// "3 files selected" while several are marked.
    fn selection_line(&self) -> Option<String> {
        (self.multi && self.marked.len() > 1)
            .then(|| format!("{} files selected", self.marked.len()))
    }

    fn selected_index(&self) -> Option<usize> {
        self.entries.iter().position(|e| self.is_selected(e))
    }

    /// One click on an entry: a folder is picked, a file's name goes into the name box.
    fn pick(&mut self, index: usize) {
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        if !self.selectable(entry) {
            return;
        }
        if entry.is_dir {
            self.picked_dir = Some(entry.name.clone());
        } else {
            self.name = entry.name.clone();
            self.name_picked = true;
            self.picked_dir = None;
        }
        self.touch();
    }

    /// The next row at or after `from` (moving by `step`) that can be chosen.
    fn next_selectable(&self, from: isize, step: isize) -> Option<usize> {
        let n = self.entries.len() as isize;
        let mut i = from;
        while (0..n).contains(&i) {
            if self.selectable(&self.entries[i as usize]) {
                return Some(i as usize);
            }
            i += step;
        }
        None
    }

    /// The keyboard (when no text field has it): arrows move the choice, Enter opens the chosen
    /// folder or file, Backspace goes to the parent folder. Returns the entry to open.
    fn keys(&mut self, ctx: &Context) -> Option<usize> {
        if ctx.text_edit_focused() {
            return None;
        }
        let n = self.entries.len() as isize;
        let now = self.selected_index();
        let mut to = None;
        let mut open = false;
        let mut up = false;
        let mut select_all = false;
        ctx.input_mut(|i| {
            let m = egui::Modifiers::NONE;
            if i.consume_key(egui::Modifiers::ALT, Key::ArrowUp) || i.consume_key(m, Key::Backspace)
            {
                up = true;
            }
            if n == 0 {
                return;
            }
            if self.multi && i.consume_key(egui::Modifiers::COMMAND, Key::A) {
                select_all = true;
            }
            let cur = now.map_or(-1, |c| c as isize);
            if i.consume_key(m, Key::ArrowDown) {
                to = self.next_selectable(cur + 1, 1).or(now);
            }
            if i.consume_key(m, Key::ArrowUp) {
                to = if cur <= 0 {
                    self.next_selectable(0, 1)
                } else {
                    self.next_selectable(cur - 1, -1).or(now)
                };
            }
            if i.consume_key(m, Key::Home) {
                to = self.next_selectable(0, 1);
            }
            if i.consume_key(m, Key::End) {
                to = self.next_selectable(n - 1, -1);
            }
            if now.is_some() && i.consume_key(m, Key::Enter) {
                open = true;
            }
        });
        if up {
            self.up();
            return None;
        }
        if select_all {
            self.marked = self
                .entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.name.clone())
                .collect();
            if let Some(first) = self.marked.first().cloned() {
                self.name = first;
                self.name_picked = true;
                self.picked_dir = None;
                self.touch();
            }
        }
        if let Some(to) = to {
            self.pick_with(to, egui::Modifiers::NONE);
            self.scroll_to = Some(to);
        }
        if open { now } else { None }
    }

    /// Decides what the choice means: a path to return, or an error shown in the dialog.
    /// Returns `None` when the user must first confirm replacing files.
    fn try_choose(&mut self) -> Option<PathBuf> {
        match self.mode {
            Mode::Folder => {
                let dir = self.chosen_folder();
                if self.reading {
                    if !dir.is_dir() {
                        self.error = Some(format!("{} is not a folder", dir.display()));
                        return None;
                    }
                    self.chosen = vec![dir.clone()];
                    return Some(dir);
                }
                if let Err(e) = check_writable(&dir) {
                    self.error = Some(e);
                    return None;
                }
                self.touch_if_stale();
                if self.replaces() && !self.armed {
                    self.armed = true;
                    return None;
                }
                self.chosen = vec![dir.clone()];
                Some(dir)
            }
            Mode::Open => {
                // A name that is an existing folder means "go there".
                if let Some(raw) = resolve(&self.dir, &self.name, None)
                    && raw.is_dir()
                {
                    self.name.clear();
                    self.go_to(raw);
                    return None;
                }
                let Some(path) = resolve(&self.dir, &self.name, None) else {
                    self.error = Some("Type a file name".into());
                    return None;
                };
                if path.is_file() {
                    self.chosen = if self.multi && self.marked.len() > 1 {
                        self.marked.iter().map(|n| self.dir.join(n)).collect()
                    } else {
                        vec![path.clone()]
                    };
                    Some(path)
                } else {
                    self.error = Some(format!("{} is not a file", path.display()));
                    None
                }
            }
            Mode::SaveAs => {
                if let Some(raw) = resolve(&self.dir, &self.name, None)
                    && raw.is_dir()
                {
                    self.name.clear();
                    self.go_to(raw);
                    return None;
                }
                let Some(path) = resolve_save(&self.dir, &self.name, self.ext.as_deref()) else {
                    self.error = Some("Type a file name".into());
                    return None;
                };
                if path.is_dir() {
                    self.error = Some(format!("{} is a folder", path.display()));
                    return None;
                }
                if path.parent().is_some_and(|p| !p.is_dir()) {
                    self.error = Some("That folder does not exist".into());
                    return None;
                }
                if let Some(Err(e)) = path.parent().map(check_writable) {
                    self.error = Some(e);
                    return None;
                }
                self.touch_if_stale();
                if path.exists() && !self.armed {
                    self.armed = true;
                    return None;
                }
                self.chosen = vec![path.clone()];
                Some(path)
            }
        }
    }

    /// Refreshes the list of files that would be replaced without disturbing an armed question
    /// whose list did not change.
    fn touch_if_stale(&mut self) {
        let armed = self.armed;
        let before = self.collisions.clone();
        self.touch();
        self.armed = armed && before == self.collisions;
    }

    /// Whether choosing now would replace files (not when taken names get ` (2)`).
    fn replaces(&self) -> bool {
        !self.collisions.is_empty() && !(self.keep_both && self.mode == Mode::Folder)
    }

    /// The names the planned files get in the chosen folder: their own, or with ` (2)` when
    /// taken and [`FileBrowser::keep_both`] is on.
    pub fn planned_names(&self) -> Vec<String> {
        if !(self.keep_both && self.mode == Mode::Folder) {
            return self.planned.clone();
        }
        let dir = self.chosen_folder();
        keep_both_names(&self.planned, |n| dir.join(n).symlink_metadata().is_ok())
    }

    /// The text of the main button.
    fn primary_label(&self) -> String {
        if self.replaces() {
            return match self.collisions.len() {
                1 => "Replace".into(),
                n => format!("Replace {n} files"),
            };
        }
        match self.mode {
            Mode::Open if self.multi && self.marked.len() > 1 => {
                format!("Open {} files", self.marked.len())
            }
            Mode::Open => "Open".into(),
            Mode::SaveAs => "Save".into(),
            Mode::Folder => "Choose".into(),
        }
    }

    /// The warning about files that would be replaced, with their names.
    fn warning(&self) -> Option<(String, String)> {
        if !self.replaces() {
            return None;
        }
        let names: Vec<String> = self
            .collisions
            .iter()
            .map(|p| {
                p.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            })
            .collect();
        let head = match names.len() {
            1 => "A file with this name exists and would be replaced.".to_owned(),
            n => format!("{n} files with these names exist and would be replaced."),
        };
        let head = if self.armed {
            format!("{head} Press Replace again to do it.")
        } else {
            head
        };
        let shown = names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
        let list = if names.len() > 4 {
            format!("{shown} and {} more", names.len() - 4)
        } else {
            shown
        };
        Some((head, list))
    }

    /// The names that will be made, when an export brought a list and nothing is replaced.
    fn plan_line(&self) -> Option<String> {
        if self.mode != Mode::Folder || self.planned.is_empty() || self.replaces() {
            return None;
        }
        let names = self.planned_names();
        let taken = self.collisions.len();
        if taken > 0 {
            let first = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            let more = names.len().saturating_sub(3);
            let what = match taken {
                1 => "1 name is taken, so it gets (2)".to_owned(),
                n => format!("{n} names are taken, so they get (2)"),
            };
            return Some(if more > 0 {
                format!("{what}: {first} and {more} more")
            } else {
                format!("{what}: {first}")
            });
        }
        let shown = names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
        Some(if names.len() > 4 {
            format!("Will make {shown} and {} more", names.len() - 4)
        } else {
            format!("Will make {shown}")
        })
    }

    fn make_folder(&mut self) {
        let Some(name) = self.new_folder.clone() else {
            return;
        };
        match create_folder(&self.dir, &name) {
            Ok(path) => {
                let made = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.new_folder = None;
                self.reload();
                if let Some(i) = self.entries.iter().position(|e| e.name == made) {
                    self.pick(i);
                    self.scroll_to = Some(i);
                }
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Draws the dialog in a window of its own and says what the user did with it this frame.
    pub fn show(&mut self, ctx: &Context) -> Outcome {
        look_pro::install_fonts(ctx);
        let pal = self.pal;
        let naming = self.new_folder.is_some();
        let screen = ctx.content_rect();
        let size = vec2(
            720.0_f32.min(screen.width() - 24.0),
            520.0_f32.min(screen.height() - 24.0),
        );
        let id = Id::unique(("nv-filebrowser", &self.title));
        let mut asked = Asked::default();
        egui::Window::new("")
            .id(id)
            .title_bar(false)
            .collapsible(false)
            .resizable(true)
            .default_size(size)
            .default_pos(screen.center() - size / 2.0)
            .max_size(screen.size() - vec2(12.0, 12.0))
            .constrain(true)
            .frame(
                Frame::window(&ctx.global_style())
                    .inner_margin(Margin::same(space::LG as i8))
                    .fill(pal.card),
            )
            .show(ctx, |ui| asked = self.body(ui));
        self.settle(ctx, asked, naming)
    }

    /// Draws the dialog into `ui` (for example inside another dialog), filling its height, and
    /// says what the user did with it this frame. Esc is taken here, so the dialog around it does
    /// not close as well.
    pub fn show_in(&mut self, ui: &mut Ui) -> Outcome {
        look_pro::install_fonts(ui.ctx());
        let naming = self.new_folder.is_some();
        let asked = self.body(ui);
        let ctx = ui.ctx().clone();
        self.settle(&ctx, asked, naming)
    }

    /// The title, the toolbar, the places and the list, the messages and the footer.
    fn body(&mut self, ui: &mut Ui) -> Asked {
        let pal = self.pal;
        let mut asked = Asked::default();
        ui.spacing_mut().item_spacing = vec2(space::SM, space::SM);
        ui.label(
            RichText::new(&self.title)
                .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::TITLE))
                .color(pal.text),
        );
        if let Some(to) = self.toolbar(ui) {
            asked.navigate = Some(to);
        }
        if self.new_folder.is_some() {
            self.new_folder_row(ui);
        }
        hairline(ui, &pal);
        // What the messages and the footer below the body take.
        let warning = self.warning();
        let plan = self.plan_line().or_else(|| self.selection_line());
        let lines = if warning.is_some() { 2 } else { 0 }
            + usize::from(plan.is_some())
            + usize::from(self.error.is_some());
        let below = space::LG * 2.0 + 32.0 + 20.0 * lines as f32 + 2.0 * space::SM;
        let body_h = (ui.available_height() - below).max(120.0);
        let body_w = ui.available_width();
        ui.allocate_ui(vec2(body_w, body_h), |ui| {
            ui.set_min_size(vec2(body_w, body_h));
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = space::MD;
                if let Some(to) = self.places_column(ui, body_h) {
                    asked.navigate = Some(to);
                }
                let (rule, _) = ui.allocate_exact_size(vec2(1.0, body_h), Sense::hover());
                ui.painter().rect_filled(rule, 0.0, pal.hairline);
                let list_w = ui.available_width();
                asked.clicks = ui
                    .allocate_ui_with_layout(
                        vec2(list_w, body_h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(list_w);
                            self.list(ui, body_h)
                        },
                    )
                    .inner;
            });
        });
        if let Some((head, list)) = &warning {
            ui.colored_label(pal.warning, head);
            ui.add(egui::Label::new(RichText::new(list).color(pal.text_dim)).truncate());
        }
        if let Some(plan) = &plan {
            ui.add(egui::Label::new(RichText::new(plan).color(pal.text_dim)).truncate());
        }
        if let Some(e) = &self.error {
            ui.colored_label(pal.danger, e);
        }
        let (entered, ok, cancel) = self.footer(ui);
        asked.choose = entered || ok;
        asked.cancel = cancel;
        asked
    }

    /// Acts on what was asked for this frame, the keys and Esc. `naming`: the new folder field
    /// was open as the frame began (its keys are not for the list).
    fn settle(&mut self, ctx: &Context, asked: Asked, naming: bool) -> Outcome {
        let Asked {
            mut navigate,
            mut choose,
            mut clicks,
            cancel,
        } = asked;
        let mut outcome = if cancel {
            Outcome::Cancelled
        } else {
            Outcome::Open
        };
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            if self.new_folder.is_some() {
                self.new_folder = None;
                self.error = None;
            } else {
                outcome = Outcome::Cancelled;
            }
        }
        if !naming && let Some(i) = self.keys(ctx) {
            clicks.opened = Some(i);
        }
        if let Some(i) = clicks.picked {
            self.pick_with(i, clicks.mods);
        }
        if let Some(i) = clicks.opened
            && let Some(entry) = self.entries.get(i).cloned()
            && self.selectable(&entry)
        {
            if entry.is_dir {
                navigate = Some(self.dir.join(&entry.name));
            } else {
                self.name = entry.name;
                self.name_picked = true;
                self.picked_dir = None;
                self.marked.clear();
                self.touch();
                choose = true;
            }
        }
        if let Some(dir) = navigate {
            self.go_to(dir);
        }
        if choose
            && outcome == Outcome::Open
            && let Some(path) = self.try_choose()
        {
            outcome = Outcome::Chosen(path);
        }
        outcome
    }

    /// Up, the path, "New folder" and the Hidden switch. Returns a folder to go to.
    fn toolbar(&mut self, ui: &mut Ui) -> Option<PathBuf> {
        let pal = self.pal;
        let mut go = None;
        ui.horizontal(|ui| {
            if glyph_button(
                ui,
                &pal,
                Glyph::Up,
                "Parent folder",
                &format!(
                    "Parent folder{}",
                    crate::studio::keymap::fixed_paren(nv_keys::KeyCombo::plain(
                        nv_keys::Key::Backspace
                    ))
                ),
            )
            .clicked()
            {
                self.up();
            }
            // Room for the two buttons at the right.
            let right = 120.0 + 76.0 + 2.0 * space::SM;
            let edit = ui.add(
                TextEdit::singleline(&mut self.dir_text)
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                    .desired_width((ui.available_width() - right).max(120.0)),
            );
            let edit = edit.accessible_name("Folder path");
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                go = Some(typed_path(&self.dir_text, home_dir().as_deref()));
            }
            let new = look::tool_icon_button(
                ui,
                &pal,
                None,
                Some("New folder"),
                "New folder",
                None,
                true,
            )
            .on_hover_text("Make a folder here");
            if new.clicked() {
                self.new_folder = Some(String::new());
                self.new_folder_fresh = true;
                self.error = None;
            }
            let hidden = look::tool_icon_button(
                ui,
                &pal,
                None,
                Some("Hidden"),
                "Hidden",
                Some(self.show_hidden),
                true,
            )
            .on_hover_text("Show hidden files");
            if hidden.clicked() {
                self.show_hidden = !self.show_hidden;
                go = Some(self.dir.clone());
            }
        });
        go
    }

    /// The small row where a new folder is named.
    fn new_folder_row(&mut self, ui: &mut Ui) {
        let pal = self.pal;
        let mut make = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("New folder").color(pal.text_dim));
            let Some(text) = self.new_folder.as_mut() else {
                return;
            };
            let edit = ui
                .add(
                    TextEdit::singleline(text)
                        .hint_text("Folder name")
                        .desired_width((ui.available_width() - 200.0).max(100.0)),
                )
                .accessible_name("New folder name");
            if self.new_folder_fresh {
                self.new_folder_fresh = false;
                edit.request_focus();
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                make = true;
            }
            if primary_button(ui, &pal, "Create").clicked() {
                make = true;
            }
            if look::action_button(ui, &pal, "Cancel").clicked() {
                cancel = true;
            }
        });
        if make {
            self.make_folder();
        }
        if cancel {
            self.new_folder = None;
            self.error = None;
        }
    }

    /// The name box (or the chosen folder) and the buttons. Returns (Enter in the name box, the
    /// main button, Cancel).
    fn footer(&mut self, ui: &mut Ui) -> (bool, bool, bool) {
        let pal = self.pal;
        let label = self.primary_label();
        let mut entered = false;
        let mut ok = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            let folder_mode = self.mode == Mode::Folder;
            let caption = if folder_mode { "Folder" } else { "Name" };
            ui.label(RichText::new(caption).color(pal.text_dim));
            let ext_w = self
                .ext
                .as_ref()
                .map_or(0.0, |e| 8.0 * (e.len() as f32 + 1.0) + 8.0);
            let width = (ui.available_width() - 250.0 - ext_w).max(80.0);
            let font = look_pro::font(ui.ctx(), Weight::Regular, size::LABEL);
            if folder_mode {
                let mut shown = self.chosen_folder().display().to_string();
                ui.add_enabled(
                    false,
                    TextEdit::singleline(&mut shown)
                        .font(font)
                        .desired_width(width),
                )
                .accessible_name(caption);
            } else {
                let edit = ui
                    .add(
                        TextEdit::singleline(&mut self.name)
                            .font(font)
                            .desired_width(width),
                    )
                    .accessible_name(caption);
                if edit.changed() {
                    self.marked.clear();
                    self.picked_dir = None;
                    self.name_picked = false;
                    self.touch();
                }
                entered = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if let Some(ext) = &self.ext {
                    ui.label(RichText::new(format!(".{ext}")).color(pal.text_dim));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if look::action_button(ui, &pal, "Cancel").clicked() {
                    cancel = true;
                }
                let tone = if self.replaces() {
                    pal.warning
                } else {
                    pal.accent
                };
                ok = primary_button_in(ui, &pal, &label, tone).clicked();
            });
        });
        (entered, ok, cancel)
    }

    /// The places at the left: a caption, then one row per place (the folder in use is the
    /// chosen row). Returns a place to go to.
    fn places_column(&mut self, ui: &mut Ui, height: f32) -> Option<PathBuf> {
        let pal = self.pal;
        let mut go = None;
        ui.allocate_ui_with_layout(vec2(PLACES_W, height), Layout::top_down(Align::Min), |ui| {
            ui.set_width(PLACES_W);
            ScrollArea::vertical()
                .id_salt("filebrowser-places")
                .max_height(height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = ROW_GAP;
                    look_pro::region_heading(ui, &pal, "Places");
                    ui.add_space(space::XS);
                    for (label, path) in &self.places {
                        let chosen = &self.dir == path;
                        let (rect, r) = ui.allocate_exact_size(
                            vec2(PLACES_W - space::SM, PLACE_ROW),
                            Sense::click(),
                        );
                        row_back(ui, &pal, rect, chosen, r.hovered());
                        paint_glyph(
                            ui,
                            Glyph::Folder,
                            Rect::from_center_size(
                                pos2(rect.left() + 18.0, rect.center().y),
                                vec2(16.0, 16.0),
                            ),
                            if chosen { pal.accent } else { pal.text_dim },
                        );
                        let font = look_pro::font(
                            ui.ctx(),
                            if chosen {
                                Weight::Medium
                            } else {
                                Weight::Regular
                            },
                            size::LABEL,
                        );
                        let galley = fitted(
                            ui,
                            label,
                            font,
                            if chosen { pal.text } else { pal.text_dim },
                            rect.width() - 36.0 - space::SM,
                        );
                        ui.painter().galley(
                            pos2(rect.left() + 34.0, rect.center().y - galley.size().y / 2.0),
                            galley,
                            pal.text,
                        );
                        focus_ring(ui, &pal, rect, RADIUS_SM, &r);
                        r.widget_info(|| {
                            WidgetInfo::selected(Role::ListBoxOption, true, chosen, label)
                        });
                        if r.on_hover_text(path.display().to_string()).clicked() {
                            go = Some(path.clone());
                        }
                    }
                });
        });
        go
    }

    /// The rows of the folder: only the rows in view are made.
    fn list(&mut self, ui: &mut Ui, height: f32) -> Clicks {
        let pal = self.pal;
        let mut clicks = Clicks::default();
        let view_id = ui.scope_id().with("filebrowser-view");
        let pitch = ROW_H + ROW_GAP;
        let count = self.entries.len();
        let mut area = ScrollArea::vertical()
            .id_salt(("filebrowser-list", &self.dir))
            .max_height(height)
            .auto_shrink([false, false]);
        if let Some(i) = self.scroll_to.take() {
            area = area.vertical_scroll_offset(offset_for(ui, view_id, i, pitch, height));
        }
        ui.spacing_mut().item_spacing.y = ROW_GAP;
        let ctx = ui.ctx().clone();
        let out = area.show_rows(ui, ROW_H, count, |ui, range| {
            if count == 0 {
                ui.label(RichText::new("Nothing to show here").color(pal.text_faint));
                return;
            }
            let chosen: Vec<bool> = range
                .clone()
                .map(|i| {
                    let e = &self.entries[i];
                    (self.mode != Mode::Folder || e.is_dir) && self.is_selected(e)
                })
                .collect();
            let first = range.start;
            let counts = self.counts.get_or_insert_with(|| ItemCounts::new(&ctx));
            for i in range {
                let entry = &self.entries[i];
                let selected = chosen[i - first];
                let dimmed = self.mode == Mode::Folder && !entry.is_dir;
                let path = self.dir.join(&entry.name);
                let meta = if entry.is_dir {
                    counts
                        .get(&path, self.show_hidden)
                        .map_or_else(String::new, count_text)
                } else {
                    let secs = *self
                        .durations
                        .entry(path.clone())
                        .or_insert_with(|| audio_duration(&path));
                    match secs {
                        Some(s) => format!("{}   {}", duration_text(s), human_size(entry.size)),
                        None => human_size(entry.size),
                    }
                };
                let w = ui.available_width().max(0.0);
                let (rect, r) = ui.allocate_exact_size(
                    vec2(w, ROW_H),
                    if dimmed {
                        Sense::hover()
                    } else {
                        Sense::click()
                    },
                );
                if ui.is_rect_visible(rect) {
                    paint_row(ui, &pal, rect, entry, selected, dimmed, r.hovered(), &meta);
                }
                focus_ring(ui, &pal, rect, RADIUS_SM, &r);
                let label = if entry.is_dir {
                    format!("Folder {}", entry.name)
                } else {
                    entry.name.clone()
                };
                r.widget_info(|| {
                    WidgetInfo::selected(Role::ListBoxOption, !dimmed, selected, &label)
                });
                if r.clicked() {
                    clicks.picked = Some(i);
                    clicks.mods = ui.input(|i| i.modifiers);
                }
                if r.double_clicked() {
                    clicks.opened = Some(i);
                }
            }
        });
        ui.ctx().data_mut(|d| {
            d.insert_temp(
                view_id,
                (out.state.clamped_offset().y, out.inner_rect.height()),
            );
        });
        clicks
    }
}

/// Where the scroll area must stand so that row `row` (of `pitch`) is in view, given where it
/// stood in the last frame.
fn offset_for(ui: &Ui, view_id: Id, row: usize, pitch: f32, height: f32) -> f32 {
    let (now, seen) = ui
        .ctx()
        .data(|d| d.get_temp::<(f32, f32)>(view_id))
        .unwrap_or((0.0, height));
    let top = row as f32 * pitch;
    if top < now {
        top
    } else if top + pitch > now + seen {
        top + pitch - seen
    } else {
        now
    }
}

fn hairline(ui: &mut Ui, pal: &Palette) {
    let (rule, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rule, 0.0, pal.hairline);
}

/// The accent button: the main action of the dialog.
fn primary_button(ui: &mut Ui, pal: &Palette, label: &str) -> Response {
    primary_button_in(ui, pal, label, pal.accent)
}

fn primary_button_in(ui: &mut Ui, pal: &Palette, label: &str, fill: egui::Color32) -> Response {
    ui.add(look::primary_button_with_fill(pal, label, fill).min_size(vec2(96.0, space::CONTROL)))
}

/// A square borderless toolbar button with a drawn picture (`ButtonRole::Tool`, D17.35).
fn glyph_button(ui: &mut Ui, pal: &Palette, glyph: Glyph, name: &str, tip: &str) -> Response {
    let (rect, r) = ui.allocate_exact_size(vec2(space::CONTROL, space::CONTROL), Sense::click());
    let bs = pal.button_style(ButtonRole::Tool);
    let fill = if r.hovered() {
        Some(look::color(bs.hover_fill))
    } else {
        bs.rest_fill.map(look::color)
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(rect, RADIUS_SM, fill);
    }
    let colour = if r.hovered() {
        look::color(bs.text_hover)
    } else {
        look::color(bs.text)
    };
    paint_glyph(ui, glyph, rect.shrink(6.0), colour);
    focus_ring(ui, pal, rect, RADIUS_SM, &r);
    r.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    r.on_hover_text(tip)
}

/// A row's background: the hover fill, or 20 % accent with the 3 x 18 mark when chosen.
fn row_back(ui: &Ui, pal: &Palette, rect: Rect, selected: bool, hovered: bool) {
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, RADIUS_SM, pal.accent.gamma_multiply(0.2));
        let mark = Rect::from_min_size(pos2(rect.left(), rect.center().y - 9.0), vec2(3.0, 18.0));
        p.rect_filled(mark, 1.5, pal.accent);
    } else if hovered {
        p.rect_filled(rect, RADIUS_SM, pal.hover);
    }
}

/// The name of an entry fitted into `width`: one line, cut with an ellipsis when too long.
fn fitted(
    ui: &Ui,
    name: &str,
    font: egui::FontId,
    colour: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(name.to_string(), font, colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(20.0));
    ui.ctx().fonts_mut(|f| f.layout_job(job))
}

/// One row: picture, name and the size, length or item count at the right.
#[allow(clippy::too_many_arguments)]
fn paint_row(
    ui: &Ui,
    pal: &Palette,
    rect: Rect,
    entry: &Entry,
    selected: bool,
    dimmed: bool,
    hovered: bool,
    meta: &str,
) {
    row_back(ui, pal, rect, selected, hovered && !dimmed);
    let name_colour = if dimmed { pal.text_faint } else { pal.text };
    let icon = Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), vec2(20.0, 20.0));
    if entry.is_dir {
        paint_glyph(ui, Glyph::Folder, icon, pal.accent);
    } else if has_extension(&entry.name, AUDIO_EXTENSIONS) {
        paint_glyph(
            ui,
            Glyph::Audio,
            icon,
            if dimmed { pal.text_faint } else { pal.text_dim },
        );
    } else {
        paint_glyph(
            ui,
            Glyph::File,
            icon,
            if dimmed { pal.text_faint } else { pal.text_dim },
        );
    }
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let meta_w = look_pro::tabular_width(ui.ctx(), &small, meta);
    look_pro::paint_tabular(
        ui.painter(),
        pos2(rect.right() - space::SM - 4.0, rect.center().y),
        Align::Max,
        meta,
        &small,
        pal.text_faint,
    );
    let font = look_pro::font(
        ui.ctx(),
        if selected {
            Weight::Medium
        } else {
            Weight::Regular
        },
        size::LABEL,
    );
    let left = rect.left() + 40.0;
    let galley = fitted(
        ui,
        &entry.name,
        font,
        name_colour,
        rect.right() - space::LG - meta_w - left,
    );
    ui.painter().galley(
        pos2(left, rect.center().y - galley.size().y / 2.0),
        galley,
        name_colour,
    );
}

#[cfg(test)]
mod tests;
