//! The service's own settings: `$XDG_CONFIG_HOME/norse-voice/config.toml` (see the crate docs).

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The settings file.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    /// Device model key to the name of the profile applied when such a device appears.
    #[serde(default)]
    pub default_profile: BTreeMap<String, String>,
    /// "Make the mix available to other programs" (D17.54): the Norse Voice Mix source is turned
    /// on when the service starts.
    #[serde(default)]
    pub voice_mix: bool,
    /// "If a voice effect fails" (D17.56): `"mute"` (default) or `"plain-voice"`. Anything
    /// else reads as the default.
    #[serde(default, deserialize_with = "lenient_on_fault")]
    pub voice_fx_on_fault: nv_ipc::VoiceFxOnFault,
    /// "Allow the assistant to change voice effects live" (D17.56, off by default).
    #[serde(default)]
    pub voice_fx_assistant_live: bool,
    /// The voice effect chosen on each mixer channel (`[voice-fx."<channel>"]`), remembered
    /// across restarts. Never whether it was on: it starts off (D17.56).
    #[serde(default)]
    pub voice_fx: BTreeMap<String, VoiceFxChoice>,
    /// `[experimental]` (D17.58): what is hidden unless it is switched on here, such as
    /// `voice_fx = true`. Read once, when the service starts. Anything but `true` is off.
    #[serde(default, deserialize_with = "lenient_experimental")]
    pub experimental: nv_ipc::Experimental,
}

/// One channel's remembered voice effect (`[voice-fx."<channel>"]`). Read leniently: an
/// unknown effect or a bad value only drops that entry when it is used, never the file.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct VoiceFxChoice {
    /// A ready-made id, or `"custom"`.
    #[serde(default)]
    pub effect: String,
    /// The Simple view's slider, 0 to 100.
    #[serde(default = "default_amount")]
    pub amount: f32,
    /// The saved effect it came from, for `"custom"`.
    #[serde(default)]
    pub custom: Option<String>,
    /// The values of a `"custom"` effect, by parameter key.
    #[serde(default)]
    pub params: BTreeMap<String, f32>,
}

fn lenient_on_fault<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<nv_ipc::VoiceFxOnFault, D::Error> {
    let v = toml::Value::deserialize(d)?;
    Ok(match v.as_str() {
        Some("plain-voice") => nv_ipc::VoiceFxOnFault::PlainVoice,
        _ => nv_ipc::VoiceFxOnFault::Mute,
    })
}

fn lenient_experimental<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<nv_ipc::Experimental, D::Error> {
    let v = toml::Value::deserialize(d)?;
    let on = |key: &str| v.get(key).and_then(toml::Value::as_bool) == Some(true);
    Ok(nv_ipc::Experimental {
        voice_fx: on("voice_fx") || on("voice-fx"),
    })
}

fn default_amount() -> f32 {
    50.0
}

/// `$XDG_CONFIG_HOME/norse-voice/config.toml`, else `~/.config/norse-voice/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("norse-voice").join("config.toml"))
}

/// Reads the settings. A missing file is the default; a file that cannot be read or parsed is an
/// error with a plain English message (the caller logs it and goes on with the default).
pub fn load(path: &Path) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|e| format!("{} could not be read: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{} could not be read: {e}", path.display())),
    }
}

/// Parses the settings text.
pub fn parse(text: &str) -> Result<Config, String> {
    toml::from_str(text).map_err(|e| e.message().to_owned())
}

/// Sets (`Some`) or removes (`None`) the default profile of `model` in the settings file at
/// `path`. Everything else in the file (other keys, comments, order) is kept. The new text is
/// written to a new temporary file and renamed over the old one, so a crash never leaves half a
/// file. A file that does not parse is left alone and reported, never overwritten.
pub fn set_default_profile(path: &Path, model: &str, name: Option<&str>) -> Result<(), String> {
    update(path, |text| edit_default_profile(text, model, name))
}

/// Saves the "Norse Voice Mix" switch (`voice-mix = true`; off removes the key) in the settings
/// file at `path`, keeping everything else as written (see [`set_default_profile`]).
pub fn set_voice_mix(path: &Path, on: bool) -> Result<(), String> {
    update(path, |text| edit_voice_mix(text, on))
}

/// Changes the settings file at `path` with `edit` (on its text), keeping everything else as
/// written; see [`set_default_profile`] for how the file is written and when it is refused.
pub fn update(
    path: &Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    // Read, change and write as one: requests come on several threads, and a change made in
    // between would be lost.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|p| p.into_inner());
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
    };
    let new = edit(&text).map_err(|e| {
        format!(
            "{} could not be read ({e}), so it was left unchanged; fix or remove it",
            path.display()
        )
    })?;
    if new == text {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }
    nv_profile::write_atomic(path, new.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// The settings text with the voice effect settings set (`None` leaves one as it is). The
/// defaults (mute, not live) remove their key.
pub fn edit_voice_fx_settings(
    text: &str,
    on_fault: Option<nv_ipc::VoiceFxOnFault>,
    assistant_live: Option<bool>,
) -> Result<String, String> {
    parse(text)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_owned())?;
    match on_fault {
        Some(nv_ipc::VoiceFxOnFault::PlainVoice) => {
            doc.insert("voice-fx-on-fault", toml_edit::value("plain-voice"));
        }
        Some(nv_ipc::VoiceFxOnFault::Mute) => {
            doc.remove("voice-fx-on-fault");
        }
        None => {}
    }
    match assistant_live {
        Some(true) => {
            doc.insert("voice-fx-assistant-live", toml_edit::value(true));
        }
        Some(false) => {
            doc.remove("voice-fx-assistant-live");
        }
        None => {}
    }
    Ok(doc.to_string())
}

/// The settings text with the remembered voice effect of each channel in `choices` set
/// (`None` removes it). Other channels and keys are kept as written.
pub fn edit_voice_fx_choices(
    text: &str,
    choices: &[(String, Option<VoiceFxChoice>)],
) -> Result<String, String> {
    parse(text)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_owned())?;
    let table = doc
        .entry("voice-fx")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    let Some(table) = table.as_table_like_mut() else {
        return Err("[voice-fx] is not a table".into());
    };
    for (channel, choice) in choices {
        match choice {
            None => {
                table.remove(channel);
            }
            Some(c) => {
                let mut t = toml_edit::Table::new();
                t.insert("effect", toml_edit::value(c.effect.as_str()));
                t.insert("amount", toml_edit::value(f64::from(c.amount)));
                if let Some(custom) = &c.custom {
                    t.insert("custom", toml_edit::value(custom.as_str()));
                }
                if !c.params.is_empty() {
                    let mut p = toml_edit::InlineTable::new();
                    for (k, v) in &c.params {
                        p.insert(k, toml_edit::Value::from(f64::from(*v)));
                    }
                    t.insert("params", toml_edit::value(p));
                }
                table.insert(channel, toml_edit::Item::Table(t));
            }
        }
    }
    if table.is_empty() {
        doc.remove("voice-fx");
    }
    Ok(doc.to_string())
}

/// The settings text with the voice-mix switch set; the rest is kept as written.
pub fn edit_voice_mix(text: &str, on: bool) -> Result<String, String> {
    parse(text)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_owned())?;
    if on {
        match doc.get_mut("voice-mix") {
            Some(item) => *item = toml_edit::value(true),
            None => {
                doc.insert("voice-mix", toml_edit::value(true));
            }
        }
    } else {
        doc.remove("voice-mix");
    }
    Ok(doc.to_string())
}

/// The settings text with the default profile of `model` set or removed; the rest is kept as
/// written.
pub fn edit_default_profile(text: &str, model: &str, name: Option<&str>) -> Result<String, String> {
    // Check the meaning first, so a file the service could not read is never rewritten.
    parse(text)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.message().to_owned())?;
    match name {
        Some(name) => {
            let table = doc
                .entry("default-profile")
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
            let Some(table) = table.as_table_like_mut() else {
                return Err("[default-profile] is not a table".into());
            };
            // Change the value in place when the key exists, so a comment above it stays.
            match table.get_mut(model) {
                Some(item) => *item = toml_edit::value(name),
                None => {
                    table.insert(model, toml_edit::value(name));
                }
            }
        }
        None => {
            if let Some(table) = doc
                .get_mut("default-profile")
                .and_then(toml_edit::Item::as_table_like_mut)
            {
                table.remove(model);
            }
        }
    }
    Ok(doc.to_string())
}

/// Switches voice effects on in the settings file at `path` (D17.58), for tests of them.
#[cfg(test)]
pub(crate) fn voice_fx_on(path: &Path) {
    update(path, |text| {
        let on = "[experimental]\nvoice_fx = true\n";
        Ok(if text.contains(on) {
            text.to_owned()
        } else {
            format!("{text}\n{on}")
        })
    })
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_a_default_keeps_the_rest_of_the_file() {
        let text = "# my settings\nsomething-new = 1\n\n[default-profile]\n# the mic\n\
                    \"podmic-usb\" = \"Old\"\n\"wireless-micro\" = \"Interview\"\n";
        let out = edit_default_profile(text, "podmic-usb", Some("New one")).unwrap();
        assert!(
            out.contains("# my settings") && out.contains("# the mic"),
            "{out}"
        );
        assert!(out.contains("something-new = 1"), "{out}");
        let c = parse(&out).unwrap();
        assert_eq!(c.default_profile["podmic-usb"], "New one");
        assert_eq!(c.default_profile["wireless-micro"], "Interview");

        let out = edit_default_profile(&out, "podmic-usb", None).unwrap();
        let c = parse(&out).unwrap();
        assert!(!c.default_profile.contains_key("podmic-usb"));
        assert_eq!(c.default_profile["wireless-micro"], "Interview");

        // From nothing, and a name that needs quoting.
        let out = edit_default_profile("", "podmic-usb", Some("Say \"hi\"")).unwrap();
        assert_eq!(
            parse(&out).unwrap().default_profile["podmic-usb"],
            "Say \"hi\""
        );
        // Removing from a file without the table changes nothing.
        assert_eq!(
            edit_default_profile("a = 1\n", "x", None).unwrap(),
            "a = 1\n"
        );
        // A broken file is never rewritten.
        assert!(edit_default_profile("[default-profile\n", "x", Some("y")).is_err());
        assert!(edit_default_profile("[default-profile]\nx = 3\n", "x", Some("y")).is_err());
    }

    #[test]
    fn the_file_is_written_whole() {
        let dir = std::env::temp_dir().join(format!("nv-daemon-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("norse-voice/config.toml");
        set_default_profile(&path, "podmic-usb", Some("A")).unwrap();
        assert_eq!(load(&path).unwrap().default_profile["podmic-usb"], "A");
        set_default_profile(&path, "podmic-usb", None).unwrap();
        assert!(load(&path).unwrap().default_profile.is_empty());
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        std::fs::write(&path, "[default-profile\n").unwrap();
        let err = set_default_profile(&path, "podmic-usb", Some("A")).unwrap_err();
        let kept = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(files, 1, "no temporary file is left behind");
        assert!(err.contains("left unchanged"), "{err}");
        assert_eq!(kept, "[default-profile\n");
    }

    #[test]
    fn the_voice_mix_switch_is_saved_and_the_rest_is_kept() {
        let text = "# mine\n[default-profile]\n\"podmic-usb\" = \"A\"\n";
        let on = edit_voice_mix(text, true).unwrap();
        let c = parse(&on).unwrap();
        assert!(c.voice_mix);
        assert_eq!(c.default_profile["podmic-usb"], "A");
        assert!(on.contains("# mine"), "{on}");
        assert_eq!(edit_voice_mix(&on, true).unwrap(), on);
        let off = edit_voice_mix(&on, false).unwrap();
        assert!(!parse(&off).unwrap().voice_mix);
        assert!(!off.contains("voice-mix"), "{off}");
        assert!(!parse("").unwrap().voice_mix);
        assert!(edit_voice_mix("[default-profile\n", true).is_err());
    }

    #[test]
    fn reads_default_profiles_and_ignores_unknown_keys() {
        let c = parse("something-new = 1\n[default-profile]\n\"podmic-usb\" = \"Podcast voice\"\n")
            .unwrap();
        assert_eq!(c.default_profile["podmic-usb"], "Podcast voice");
        assert_eq!(parse("").unwrap(), Config::default());
        assert!(parse("[default-profile]\npodmic-usb = 3\n").is_err());
    }

    #[test]
    fn the_experimental_switch_is_off_unless_it_says_true() {
        for off in [
            "",
            "voice-mix = true\n",
            "[experimental]\n",
            "[experimental]\nvoice_fx = false\n",
            "[experimental]\nvoice_fx = \"yes\"\n",
            "experimental = 3\n",
        ] {
            assert!(parse(off).unwrap().experimental.is_none(), "{off:?}");
        }
        for on in [
            "[experimental]\nvoice_fx = true\n",
            "[experimental]\nvoice-fx = true\n",
            "voice-mix = true\nexperimental = { voice_fx = true }\n",
        ] {
            assert!(parse(on).unwrap().experimental.voice_fx, "{on:?}");
        }
        // Saving other settings leaves the switch, and its comment, alone.
        let text = "# try it\n[experimental]\nvoice_fx = true # mine\n";
        let t = edit_voice_mix(text, true).unwrap();
        let t = edit_voice_fx_settings(&t, None, Some(true)).unwrap();
        assert!(t.contains("voice_fx = true # mine"), "{t}");
        let c = parse(&t).unwrap();
        assert!(c.experimental.voice_fx && c.voice_mix && c.voice_fx_assistant_live);
    }

    #[test]
    fn voice_fx_settings_and_choices_are_saved_and_the_rest_is_kept() {
        let text = "# mine\nvoice-mix = true\n";
        let t = edit_voice_fx_settings(text, Some(nv_ipc::VoiceFxOnFault::PlainVoice), Some(true))
            .unwrap();
        let c = parse(&t).unwrap();
        assert_eq!(c.voice_fx_on_fault, nv_ipc::VoiceFxOnFault::PlainVoice);
        assert!(c.voice_fx_assistant_live && c.voice_mix);
        assert!(t.starts_with("# mine"), "{t}");
        let back =
            edit_voice_fx_settings(&t, Some(nv_ipc::VoiceFxOnFault::Mute), Some(false)).unwrap();
        assert_eq!(back, text, "the defaults remove their keys");

        let robot = VoiceFxChoice {
            effect: "robot".into(),
            amount: 70.0,
            custom: None,
            params: BTreeMap::new(),
        };
        let mine = VoiceFxChoice {
            effect: "custom".into(),
            amount: 50.0,
            custom: Some("my-bot".into()),
            params: BTreeMap::from([("pitch".into(), -3.0)]),
        };
        let t = edit_voice_fx_choices(
            text,
            &[
                ("usb-3-2/tx1".into(), Some(robot.clone())),
                ("pw:alsa_input.x".into(), Some(mine.clone())),
            ],
        )
        .unwrap();
        let c = parse(&t).unwrap();
        assert_eq!(c.voice_fx["usb-3-2/tx1"], robot);
        assert_eq!(c.voice_fx["pw:alsa_input.x"], mine);
        let t = edit_voice_fx_choices(&t, &[("usb-3-2/tx1".into(), None)]).unwrap();
        let t = edit_voice_fx_choices(&t, &[("pw:alsa_input.x".into(), None)]).unwrap();
        assert!(parse(&t).unwrap().voice_fx.is_empty());
        assert!(!t.contains("voice-fx"), "{t}");
        // A file that does not parse is never rewritten.
        assert!(edit_voice_fx_choices("[voice-fx\n", &[]).is_err());
        // An entry the service does not know is read without dropping the file.
        let c = parse("[voice-fx.a]\neffect = \"warp\"\n").unwrap();
        assert_eq!(c.voice_fx["a"].effect, "warp");
        assert_eq!(c.voice_fx["a"].amount, 50.0);
        let c = parse("voice-fx-on-fault = \"explode\"\n").unwrap();
        assert_eq!(c.voice_fx_on_fault, nv_ipc::VoiceFxOnFault::Mute);
    }
}
