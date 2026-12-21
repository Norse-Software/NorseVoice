//! The person's own settings for a device that forgets them (D13 case 2, D17.50): one TOML file per
//! model in `$XDG_CONFIG_HOME/norse-voice/device-settings/`, next to the profile folder.
//!
//! ```toml
//! device = "nt-usb-plus"
//!
//! # What the person set in Norse Voice; put back when the microphone connects.
//! [wanted]
//! "hpf.mode" = 1
//!
//! # What the microphone had by itself the last time it connected, before anything was put back.
//! # When it has something else next time, it was changed elsewhere (RØDE Central's "Save
//! # changes", or another computer), and the person is asked which settings to keep.
//! [seen]
//! "hpf.mode" = 2
//! ```
//!
//! Only a file here: nothing in this crate talks to a device, and nothing is ever stored on one.
//! The service decides what to write, through the safety layer.

use crate::{file_stem, write_atomic};
use nv_core::Value;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// The folder name next to `profiles/`.
pub const DIR_NAME: &str = "device-settings";

/// The settings Norse Voice keeps for one model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptSettings {
    /// The model key (`"nt-usb-plus"`).
    pub device: String,
    /// What the person set in Norse Voice, by parameter id.
    #[serde(default)]
    pub wanted: BTreeMap<String, Value>,
    /// What the device had by itself when it last connected, before anything was put back.
    #[serde(default)]
    pub seen: BTreeMap<String, Value>,
}

/// A file as read, before its values are checked one by one.
#[derive(Deserialize)]
struct Raw {
    device: String,
    #[serde(default)]
    wanted: BTreeMap<String, toml::Value>,
    #[serde(default)]
    seen: BTreeMap<String, toml::Value>,
}

/// Values that are a switch, number or choice; anything else is left out (never sent).
fn values(raw: BTreeMap<String, toml::Value>) -> BTreeMap<String, Value> {
    raw.into_iter()
        .filter_map(|(k, v)| v.try_into::<Value>().ok().map(|v| (k, v)))
        .collect()
}

impl KeptSettings {
    /// Nothing kept yet for `device`.
    pub fn new(device: &str) -> Self {
        KeptSettings {
            device: device.to_owned(),
            ..Self::default()
        }
    }

    /// Parses a file. Entries that are not a switch, number or choice are dropped.
    pub fn parse(text: &str) -> Result<KeptSettings, String> {
        let raw: Raw = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        Ok(KeptSettings {
            device: raw.device,
            wanted: values(raw.wanted),
            seen: values(raw.seen),
        })
    }
}

/// The folder of kept settings.
#[derive(Clone, Debug)]
pub struct KeptStore {
    dir: PathBuf,
}

impl KeptStore {
    /// A store in `dir` (created when the first file is saved).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        KeptStore { dir: dir.into() }
    }

    /// The store next to a profile folder (`.../norse-voice/profiles` gives
    /// `.../norse-voice/device-settings`).
    pub fn beside(profiles: &Path) -> Self {
        let base = profiles.parent().unwrap_or(profiles);
        KeptStore::new(base.join(DIR_NAME))
    }

    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, model: &str) -> PathBuf {
        self.dir.join(format!("{}.toml", file_stem(model)))
    }

    /// The kept settings of `model`, or `None` when there are none (or the file does not parse,
    /// or is about another model).
    pub fn load(&self, model: &str) -> Option<KeptSettings> {
        let path = self.path(model);
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        KeptSettings::parse(&text)
            .ok()
            .filter(|k| k.device == model)
    }

    /// Saves (or replaces) the kept settings of their model, atomically.
    pub fn save(&self, kept: &KeptSettings) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let text = toml::to_string_pretty(kept).map_err(io::Error::other)?;
        write_atomic(&self.path(&kept.device), text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(tag: &str) -> Dir {
        Dir(std::env::temp_dir().join(format!("nv-kept-{tag}-{}", std::process::id())))
    }

    #[test]
    fn kept_settings_go_round_and_live_next_to_the_profiles() {
        let d = dir("round");
        let store = KeptStore::beside(&d.0.join("profiles"));
        assert_eq!(store.dir(), d.0.join(DIR_NAME));
        assert_eq!(store.load("nt-usb-plus"), None);
        let mut k = KeptSettings::new("nt-usb-plus");
        k.wanted.insert("hpf.mode".into(), Value::Choice(1));
        k.wanted.insert("comp.enabled".into(), Value::Bool(false));
        k.seen.insert("hpf.mode".into(), Value::Choice(2));
        store.save(&k).unwrap();
        let back = store.load("nt-usb-plus").unwrap();
        assert_eq!(back.device, "nt-usb-plus");
        assert_eq!(back.seen, k.seen);
        assert_eq!(back.wanted["comp.enabled"], Value::Bool(false));
        // A choice comes back as a number from TOML; the service turns it into the choice.
        assert!(matches!(
            back.wanted["hpf.mode"],
            Value::Choice(1) | Value::Number(1.0)
        ));
        assert_eq!(store.load("podmic-usb"), None);
    }

    #[test]
    fn odd_entries_are_dropped_and_a_file_for_another_model_is_ignored() {
        let k = KeptSettings::parse(
            "device = \"nt-usb-plus\"\n[wanted]\n\"hpf.mode\" = \"loud\"\n\"gate.enabled\" = true\n",
        )
        .unwrap();
        assert_eq!(k.wanted.len(), 1);
        let d = dir("other");
        let store = KeptStore::new(&d.0);
        std::fs::create_dir_all(&d.0).unwrap();
        std::fs::write(d.0.join("nt-usb-plus.toml"), "device = \"podmic-usb\"\n").unwrap();
        assert_eq!(store.load("nt-usb-plus"), None);
        assert!(KeptSettings::parse("no").is_err());
    }
}
