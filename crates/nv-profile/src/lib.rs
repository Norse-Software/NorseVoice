//! Profiles on disk (D9). One TOML file per profile in `$XDG_CONFIG_HOME/norse-voice/profiles/`:
//!
//! ```toml
//! name = "Podcast voice"
//! device = "podmic-usb"
//!
//! [values]
//! "input.gain" = 42.0
//! "comp.enabled" = true
//! "tone.mode" = 1
//! ```
//!
//! A profile is applied parameter by parameter through the safety layer; a value the device or the
//! sentinel refuses is skipped and reported, never forced. A value that is not a switch, number or
//! choice at all (text, a list, a date) does not hide the whole file: it is kept aside in
//! [`Profile::unreadable`] and reported as skipped too.
//!
//! File names come from profile names through [`file_stem`], which keeps only letters, digits, `-`
//! and `_`, so a name can never point outside the folder. Profiles are only ever files here; nothing
//! in this crate talks to a device.

pub mod kept;
pub mod voice_presets;

use nv_core::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub use voice_presets::{
    ImportedVoicePreset, MAX_PRESET_ID_LEN, MAX_PRESET_NAME_LEN, PresetOrigin, ScanReport,
    TrashedVoicePreset, VOICE_PRESET_SCHEMA, VOICE_PRESETS_DIR_NAME, VoicePresetEntry,
    VoicePresetError, VoicePresetStore, default_voice_presets_dir, is_built_in_id,
    is_built_in_name, sanitize_voice_preset_id, validate_user_voice_preset,
    validate_voice_preset_name, voice_presets_dir_from_env,
};

/// The longest file stem [`file_stem`] makes, in bytes (file names are at most 255 bytes).
const MAX_STEM: usize = 100;

/// One profile.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Name shown in the interface (also the file name, made safe).
    pub name: String,
    /// The device model key this profile is for (`"podmic-usb"`).
    pub device: String,
    /// Parameter id to value.
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
    /// Entries in the file whose value is not a switch, number or choice, with the reason in
    /// plain English. Never written back and never sent anywhere; listed as skipped when the
    /// profile is applied.
    #[serde(skip)]
    pub unreadable: BTreeMap<String, String>,
}

/// A profile file as read, before its values are checked one by one.
#[derive(Deserialize)]
struct RawProfile {
    name: String,
    device: String,
    #[serde(default)]
    values: BTreeMap<String, toml::Value>,
}

impl Profile {
    /// Parses a profile file. Values that are not a switch, number or choice go to
    /// [`Profile::unreadable`]; a file without a name or device is an error.
    pub fn parse(text: &str) -> Result<Profile, String> {
        let raw: RawProfile = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        let mut values = BTreeMap::new();
        let mut unreadable = BTreeMap::new();
        for (param, v) in raw.values {
            let kind = v.type_str();
            match v.try_into::<Value>() {
                Ok(value) => {
                    values.insert(param, value);
                }
                Err(_) => {
                    unreadable.insert(
                        param,
                        format!(
                            "the profile has {kind} here, and a setting takes on/off, a number or \
                             a choice number"
                        ),
                    );
                }
            }
        }
        Ok(Profile {
            name: raw.name,
            device: raw.device,
            values,
            unreadable,
        })
    }
}

/// Resolves `<config_home>/norse-voice/<sub>` from explicit `XDG_CONFIG_HOME` and `HOME`.
pub(crate) fn config_subdir_from_env(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    sub: &str,
) -> Option<PathBuf> {
    let base = xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("norse-voice").join(sub))
}

/// The profile folder: `$XDG_CONFIG_HOME/norse-voice/profiles`, else `~/.config/...`.
pub fn default_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    config_subdir_from_env(xdg.as_deref(), home.as_deref(), "profiles")
}

/// Two profile names mean the same profile when they match without case and surrounding spaces.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Profiles in one folder.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// A store in `dir` (created when the first profile is saved).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Store { dir: dir.into() }
    }

    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every readable profile file with its path. Only regular `.toml` files directly in the
    /// folder count; files that do not parse are skipped.
    fn entries(&self) -> Vec<(PathBuf, Profile)> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                let text = std::fs::read_to_string(e.path()).ok()?;
                Profile::parse(&text).ok().map(|p| (e.path(), p))
            })
            .collect()
    }

    /// Every readable profile, sorted by name. Files that do not parse are skipped.
    pub fn list(&self) -> Vec<Profile> {
        let mut out: Vec<Profile> = self.entries().into_iter().map(|(_, p)| p).collect();
        out.sort_by_key(|p| p.name.to_lowercase());
        out
    }

    /// The profile with exactly this name.
    pub fn get(&self, name: &str) -> Option<Profile> {
        self.list().into_iter().find(|p| p.name == name)
    }

    /// The profile with this name: an exact match, else the one profile whose name matches
    /// without case and surrounding spaces ([`same_name`]). `None` when there is none, or more
    /// than one loose match.
    pub fn find(&self, name: &str) -> Option<Profile> {
        let all = self.list();
        if let Some(p) = all.iter().find(|p| p.name == name) {
            return Some(p.clone());
        }
        let mut loose = all.into_iter().filter(|p| same_name(&p.name, name));
        match (loose.next(), loose.next()) {
            (Some(p), None) => Some(p),
            _ => None,
        }
    }

    /// True when a profile with this name exists ([`same_name`]).
    pub fn exists(&self, name: &str) -> bool {
        self.list().iter().any(|p| same_name(&p.name, name))
    }

    /// Saves (or replaces) a profile. Written to a new temporary file first (never through a link
    /// that is already there), then renamed, so a crash never leaves half a profile.
    pub fn save(&self, profile: &Profile) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)?;
        let text = toml::to_string_pretty(profile).map_err(io::Error::other)?;
        let path = self.free_path(&profile.name);
        write_atomic(&path, text.as_bytes())?;
        Ok(path)
    }

    /// Deletes the profile with exactly this name. Returns false when there is none. Only the
    /// file in this folder is removed (a link is removed, never what it points to).
    pub fn delete(&self, name: &str) -> io::Result<bool> {
        let mut found = false;
        for (path, p) in self.entries() {
            if p.name == name {
                std::fs::remove_file(&path)?;
                found = true;
            }
        }
        Ok(found)
    }

    /// The file for `name`: its own file when it exists, else a file name no other profile uses
    /// ("A b" and "a-b" share a stem, so the second gets `a-b-2.toml`).
    fn free_path(&self, name: &str) -> PathBuf {
        let stem = file_stem(name);
        let owner = |path: &Path| -> Option<String> {
            let text = std::fs::read_to_string(path).ok()?;
            Profile::parse(&text).ok().map(|p| p.name)
        };
        (1..)
            .map(|n| {
                if n == 1 {
                    self.dir.join(format!("{stem}.toml"))
                } else {
                    self.dir.join(format!("{stem}-{n}.toml"))
                }
            })
            .find(|path| {
                let free = std::fs::symlink_metadata(path).is_err();
                let ours = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
                    && owner(path).as_deref() == Some(name);
                free || ours
            })
            .expect("a free file name exists")
    }
}

/// Writes `bytes` to `path` through a temporary file next to it that is created new (so an
/// existing file or link with that name is never written through), then renamed over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static N: AtomicU32 = AtomicU32::new(0);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// A file name from a profile name: letters, digits, `-` and `_` kept, the rest becomes `-`, at
/// most [`MAX_STEM`] bytes. Never empty, never `.` or `..`, never a path.
pub fn file_stem(name: &str) -> String {
    let mut s = String::new();
    for c in name.trim().chars() {
        let c = if c.is_alphanumeric() || c == '-' || c == '_' {
            c.to_ascii_lowercase()
        } else {
            '-'
        };
        if s.len() + c.len_utf8() > MAX_STEM {
            break;
        }
        s.push(c);
    }
    if s.is_empty() { "profile".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder, removed on drop.
    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("nv-profile-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Dir(d)
    }

    fn p(name: &str) -> Profile {
        Profile {
            name: name.into(),
            device: "podmic-usb".into(),
            ..Profile::default()
        }
    }

    #[test]
    fn saves_and_reads_back() {
        let d = dir("save");
        let store = Store::new(&d.0);
        let mut values = BTreeMap::new();
        values.insert("input.gain".into(), Value::Number(42.0));
        values.insert("comp.enabled".into(), Value::Bool(true));
        values.insert("tone.mode".into(), Value::Choice(1));
        let profile = Profile {
            values,
            ..p("Podcast voice")
        };
        let path = store.save(&profile).unwrap();
        assert!(path.ends_with("podcast-voice.toml"));
        let back = store.get("Podcast voice").unwrap();
        assert_eq!(back.values["input.gain"], Value::Number(42.0));
        assert_eq!(back.values["comp.enabled"], Value::Bool(true));
        // No temporary file is left behind.
        let files: Vec<_> = std::fs::read_dir(&d.0).unwrap().collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn profiles_with_the_same_file_name_do_not_overwrite_each_other() {
        let d = dir("clash");
        let store = Store::new(&d.0);
        store.save(&p("A b")).unwrap();
        store.save(&p("a-b")).unwrap();
        store.save(&p("A b")).unwrap();
        let names: Vec<_> = store.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn names_cannot_escape_the_folder() {
        assert_eq!(file_stem("../../etc/passwd"), "------etc-passwd");
        assert_eq!(file_stem("  "), "profile");
        assert_eq!(file_stem(".."), "--");
        assert_eq!(file_stem("a/b\\c\0d"), "a-b-c-d");
        let long = "ø".repeat(200);
        assert!(file_stem(&long).len() <= MAX_STEM);
        let d = dir("escape");
        let store = Store::new(&d.0);
        let path = store.save(&p("../../outside")).unwrap();
        assert_eq!(path.parent(), Some(d.0.as_path()));
        assert!(store.delete("../../outside").unwrap());
        assert!(store.list().is_empty());
    }

    #[test]
    fn a_link_in_the_folder_is_never_written_through() {
        let d = dir("link");
        let store = Store::new(&d.0);
        std::fs::create_dir_all(&d.0).unwrap();
        let target = d.0.join("elsewhere.txt");
        std::fs::write(&target, "keep me").unwrap();
        std::os::unix::fs::symlink(&target, d.0.join("mine.toml")).unwrap();
        let path = store.save(&p("Mine")).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        assert!(path.ends_with("mine-2.toml"), "{path:?}");
    }

    #[test]
    fn delete_removes_only_that_profile() {
        let d = dir("delete");
        let store = Store::new(&d.0);
        store.save(&p("One")).unwrap();
        store.save(&p("Two")).unwrap();
        assert!(store.delete("One").unwrap());
        assert!(!store.delete("One").unwrap());
        let names: Vec<_> = store.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["Two"]);
    }

    #[test]
    fn names_match_without_case_and_spaces() {
        let d = dir("find");
        let store = Store::new(&d.0);
        store.save(&p("Podcast")).unwrap();
        assert!(store.exists(" podcast "));
        assert_eq!(store.find("PODCAST").unwrap().name, "Podcast");
        assert!(store.get("podcast").is_none());
        // Two loose matches: no guess.
        store.save(&p("podcast ")).unwrap();
        assert!(store.find("PODCAST").is_none());
        assert_eq!(store.find("Podcast").unwrap().name, "Podcast");
    }

    #[test]
    fn values_of_the_wrong_kind_are_kept_aside_not_hiding_the_file() {
        let text = "name = \"Odd\"\ndevice = \"podmic-usb\"\n[values]\n\"input.gain\" = \"loud\"\n\
                    \"comp.enabled\" = true\n\"eq\" = [1, 2]\n\"tone.mode\" = 1\n";
        let p = Profile::parse(text).unwrap();
        assert_eq!(p.values.len(), 2);
        assert_eq!(p.values["tone.mode"], Value::Choice(1));
        assert_eq!(
            p.unreadable.keys().collect::<Vec<_>>(),
            ["eq", "input.gain"]
        );
        assert!(p.unreadable["input.gain"].contains("string"));
        assert!(Profile::parse("device = \"x\"").is_err());
        // Saving writes only the readable values.
        let back = Profile::parse(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert!(back.unreadable.is_empty());
    }
}
