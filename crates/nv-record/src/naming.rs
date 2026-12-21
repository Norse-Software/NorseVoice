//! Folder and file names for takes, and the default recording folder.
//!
//! Names never contain characters that are unsafe on common filesystems (exFAT, NTFS, FAT):
//! no `/ \ : * ? " < > |`, no control characters, no trailing dot or space, no reserved
//! Windows device names, whatever the take name holds.

use crate::time::CivilTime;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_FOLDER_TEMPLATE: &str = "{date} {time} {name}";
pub const DEFAULT_FILE_TEMPLATE: &str = "{n} {track}";

/// Longest name part in bytes (leaves room for `.wav` and ` (99)` under the 255-byte limit).
const MAX_PART_BYTES: usize = 120;

const UNSAFE: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateError {
    /// `{foo}` is not a field of this template.
    UnknownField(String),
    /// A `{` or `}` without its partner.
    Unbalanced,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateError::UnknownField(n) => write!(f, "unknown field {{{n}}}"),
            TemplateError::Unbalanced => f.write_str("a brace is not closed"),
        }
    }
}

impl std::error::Error for TemplateError {}

/// Makes any text safe as one path component (not a whole path).
///
/// Unsafe characters become `-`, control and invisible direction characters are dropped, white
/// space collapses, leading dots and dashes and trailing dots and spaces are trimmed, reserved
/// Windows names get a `_` prefix, and the result is cut to a sane length. Never empty.
pub fn sanitize_component(text: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for c in text.chars() {
        let c = if UNSAFE.contains(&c) { '-' } else { c };
        if c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        {
            if matches!(c, '\t' | '\n' | '\r') && !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(c);
            last_space = false;
        }
    }
    let mut s = out.trim_matches([' ', '.', '-']).to_owned();
    // `trim_matches` took leading dashes too, which would look like options; trailing ones
    // are harmless but keep names tidy.
    if s.len() > MAX_PART_BYTES {
        let mut cut = MAX_PART_BYTES;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s = s.trim_end_matches([' ', '.', '-']).to_owned();
    }
    if s.is_empty() {
        return "Untitled".to_owned();
    }
    if is_reserved(&s) {
        s.insert(0, '_');
    }
    s
}

fn is_reserved(s: &str) -> bool {
    let stem = s
        .split('.')
        .next()
        .unwrap_or(s)
        .trim_end()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

enum Piece<'a> {
    Text(&'a str),
    Field(&'a str),
}

fn parse<'a>(template: &'a str, allowed: &[&str]) -> Result<Vec<Piece<'a>>, TemplateError> {
    let mut pieces = Vec::new();
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(open) = rest.find(['{', '}']) {
            if open > 0 {
                pieces.push(Piece::Text(&rest[..open]));
            }
            if rest.as_bytes()[open] == b'}' {
                return Err(TemplateError::Unbalanced);
            }
            let after = &rest[open + 1..];
            let close = after.find(['{', '}']).ok_or(TemplateError::Unbalanced)?;
            if after.as_bytes()[close] == b'{' {
                return Err(TemplateError::Unbalanced);
            }
            let name = &after[..close];
            if !allowed.contains(&name) {
                return Err(TemplateError::UnknownField(name.to_owned()));
            }
            pieces.push(Piece::Field(name));
            rest = &after[close + 1..];
        } else {
            pieces.push(Piece::Text(rest));
            break;
        }
    }
    Ok(pieces)
}

/// Checks a folder template (`{date}`, `{time}`, `{name}`).
pub fn check_folder_template(template: &str) -> Result<(), TemplateError> {
    parse(template, &["date", "time", "name"]).map(drop)
}

/// Checks a file template (`{n}`, `{track}`).
pub fn check_file_template(template: &str) -> Result<(), TemplateError> {
    parse(template, &["n", "track"]).map(drop)
}

/// The take folder name, e.g. `2026-12-12 1930 Episode 12`. `{date}` is `YYYY-MM-DD`, `{time}`
/// is `HHMM` (no colon).
pub fn render_folder(
    template: &str,
    name: &str,
    start: &CivilTime,
) -> Result<String, TemplateError> {
    let mut out = String::new();
    for p in parse(template, &["date", "time", "name"])? {
        match p {
            Piece::Text(t) => out.push_str(t),
            Piece::Field("date") => out.push_str(&start.date()),
            Piece::Field("time") => out.push_str(&start.time_hm()),
            Piece::Field(_) => out.push_str(&sanitize_component(name)),
        }
    }
    Ok(sanitize_component(&out))
}

/// A track file name with `.wav`, e.g. `02 TX1.wav`. `{n}` is two digits. With `n = None`
/// (the mix) the `{n}` field is dropped: `Mix.wav`.
pub fn render_file(template: &str, n: Option<u32>, track: &str) -> Result<String, TemplateError> {
    let mut out = String::new();
    for p in parse(template, &["n", "track"])? {
        match p {
            Piece::Text(t) => out.push_str(t),
            Piece::Field("n") => {
                if let Some(n) = n {
                    out.push_str(&format!("{n:02}"));
                }
            }
            Piece::Field(_) => out.push_str(&sanitize_component(track)),
        }
    }
    Ok(format!("{}.wav", sanitize_component(&out)))
}

/// File names for a track list, numbered from 1. `mix_last` leaves the last one unnumbered.
/// Duplicates get ` (2)`, ` (3)` so no file overwrites another.
pub fn render_files(
    template: &str,
    tracks: &[&str],
    mix_last: bool,
) -> Result<Vec<String>, TemplateError> {
    let mut names: Vec<String> = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        let n = if mix_last && i + 1 == tracks.len() {
            None
        } else {
            Some(i as u32 + 1)
        };
        let mut name = render_file(template, n, t)?;
        let mut k = 2;
        while names.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
            let stem = render_file(template, n, t)?;
            name = format!("{} ({k}).wav", stem.trim_end_matches(".wav"));
            k += 1;
        }
        names.push(name);
    }
    Ok(names)
}

/// Creates a new, empty take folder `root/<name>` (making `root` if needed). If the name is
/// taken, ` (2)`, ` (3)` ... is added. Returns the folder.
pub fn create_take_dir(root: &Path, folder_name: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let base = sanitize_component(folder_name);
    for k in 1..1000 {
        let name = if k == 1 {
            base.clone()
        } else {
            format!("{base} ({k})")
        };
        let path = root.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many takes with this name",
    ))
}

/// Reads `XDG_MUSIC_DIR` from the text of a `user-dirs.dirs` file. `$HOME` is expanded. Only
/// absolute results are returned.
pub fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        let Some(value) = line.strip_prefix("XDG_MUSIC_DIR=") else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let expanded = if let Some(rest) = value.strip_prefix("$HOME") {
            format!("{}{rest}", home.display())
        } else {
            value.to_owned()
        };
        let path = PathBuf::from(expanded);
        if path.is_absolute() {
            found = Some(path);
        }
    }
    found
}

/// The default recording folder from explicit inputs (testable).
///
/// Order: `XDG_MUSIC_DIR` from the environment, then `user-dirs.dirs` text, then `$HOME/Music`.
/// `None` only when there is no home folder and nothing else.
pub fn default_record_dir_from(
    env_music_dir: Option<&str>,
    user_dirs_text: Option<&str>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let music = env_music_dir
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| user_dirs_text.and_then(|t| parse_user_dirs(t, home?)))
        .or_else(|| home.map(|h| h.join("Music")))?;
    Some(music.join("Norse Voice"))
}

/// `$XDG_MUSIC_DIR/Norse Voice/`, read from the environment and
/// `$XDG_CONFIG_HOME/user-dirs.dirs` (or `~/.config/user-dirs.dirs`), falling back to
/// `~/Music/Norse Voice`.
pub fn default_record_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let text = config.and_then(|c| fs::read_to_string(c.join("user-dirs.dirs")).ok());
    let env_music = std::env::var("XDG_MUSIC_DIR").ok();
    default_record_dir_from(env_music.as_deref(), text.as_deref(), home.as_deref())
}
