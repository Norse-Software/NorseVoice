//! What is remembered between checks.
//!
//! * The answer to "check automatically?" is `update_check` in `$XDG_CONFIG_HOME/norse-voice/app.toml`
//!   (the window's and the tray's shared settings file). No key means the person has not answered,
//!   and then nothing is ever checked by itself.
//! * When the last check was and what it found is in `$XDG_STATE_HOME/norse-voice/updates.toml`, so
//!   the window, the tray, the command line and the assistant share one check a day.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::Result;
use crate::version::Version;
use crate::{Check, Config, check};

/// At most one automatic check in this time.
pub const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

const AUTO: &str = "update_check";
const AT: &str = "last_check";
const LATEST: &str = "latest";

/// `$<var>`, else `~/<fallback>`.
pub(crate) fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(fallback))
        })
}

/// The two files. The default is none at all: nothing read, nothing written, never a check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prefs {
    /// `app.toml`.
    pub settings: Option<PathBuf>,
    /// `updates.toml`.
    pub state: Option<PathBuf>,
}

fn read(path: Option<&PathBuf>) -> toml::Table {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| t.parse().ok())
        .unwrap_or_default()
}

/// Changes keys and keeps the others. Written to a temporary file and renamed, so a reader never
/// sees half a file.
fn write(path: &Path, keys: &[(&str, toml::Value)]) -> std::result::Result<(), String> {
    let mut table = read(Some(&path.to_path_buf()));
    for (k, v) in keys {
        table.insert((*k).to_owned(), v.clone());
    }
    let text = toml::to_string(&table).map_err(|e| e.to_string())?;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.update.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })
}

fn seconds(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl Prefs {
    /// The person's own files.
    pub fn standard() -> Prefs {
        let file = |var, fallback, name: &str| {
            xdg(var, fallback).map(|d| d.join("norse-voice").join(name))
        };
        Prefs {
            settings: file("XDG_CONFIG_HOME", ".config", "app.toml"),
            state: file("XDG_STATE_HOME", ".local/state", "updates.toml"),
        }
    }

    /// The answer to "check automatically?". `None`: not answered.
    pub fn auto(&self) -> Option<bool> {
        read(self.settings.as_ref()).get(AUTO)?.as_bool()
    }

    /// Writes the answer. Only ever from a choice the person made in the window.
    pub fn set_auto(&self, on: bool) -> std::result::Result<(), String> {
        let path = self.settings.as_deref().ok_or("no settings folder")?;
        write(path, &[(AUTO, toml::Value::Boolean(on))])
    }

    /// When the last check was.
    pub fn last_check(&self) -> Option<SystemTime> {
        let at = read(self.state.as_ref()).get(AT)?.as_integer()?;
        Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(at).ok()?))
    }

    /// The newest version a check has seen.
    pub fn latest(&self) -> Option<Version> {
        Version::parse(read(self.state.as_ref()).get(LATEST)?.as_str()?)
    }

    /// The newest version seen, when it is newer than the running one.
    pub fn found(&self, current: &str) -> Option<Version> {
        let current = Version::parse(current)?;
        self.latest().filter(|v| *v > current)
    }

    /// Remembers what a check gave.
    pub fn record(&self, c: &Check, now: SystemTime) {
        if let Some(path) = &self.state {
            let _ = write(
                path,
                &[
                    (AT, toml::Value::Integer(seconds(now))),
                    (LATEST, toml::Value::String(c.release.version.to_string())),
                ],
            );
        }
    }

    /// How long until the next automatic check. `None` when the person has not said yes.
    pub fn due_in(&self, now: SystemTime) -> Option<Duration> {
        if self.auto() != Some(true) {
            return None;
        }
        Some(match self.last_check().map(|at| now.duration_since(at)) {
            Some(Ok(since)) => EVERY.saturating_sub(since),
            // Never checked, or the clock was wrong then.
            None | Some(Err(_)) => Duration::ZERO,
        })
    }

    /// The daily check: `None` when the person has not said yes or one was made less than a day
    /// ago, by this program or another. The time is written before the request, so a check that
    /// fails is not repeated until tomorrow either.
    pub fn daily_check(&self, cfg: &Config, now: SystemTime) -> Option<Result<Check>> {
        if !self.due_in(now)?.is_zero() {
            return None;
        }
        let state = self.state.as_ref()?;
        std::fs::create_dir_all(state.parent()?).ok()?;
        let lock = File::create(state.with_extension("lock")).ok()?;
        lock.lock().ok()?;
        // Another program may have checked while this one waited for the lock.
        if !self.due_in(now)?.is_zero() {
            return None;
        }
        write(state, &[(AT, toml::Value::Integer(seconds(now)))]).ok()?;
        let result = check(cfg);
        if let Ok(c) = &result {
            self.record(c, now);
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(d: &tempfile::TempDir) -> Prefs {
        Prefs {
            settings: Some(d.path().join("config/app.toml")),
            state: Some(d.path().join("state/updates.toml")),
        }
    }

    fn at(days: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_800_000_000) + EVERY * u32::try_from(days).unwrap()
    }

    #[test]
    fn nothing_is_due_until_the_person_says_yes() {
        let d = tempfile::tempdir().unwrap();
        let p = prefs(&d);
        assert_eq!((p.auto(), p.due_in(at(0))), (None, None));
        p.set_auto(false).unwrap();
        assert_eq!((p.auto(), p.due_in(at(0))), (Some(false), None));
        p.set_auto(true).unwrap();
        assert_eq!(p.due_in(at(0)), Some(Duration::ZERO));
        assert_eq!(Prefs::default().due_in(at(0)), None, "no files: never");
    }

    #[test]
    fn the_answer_keeps_the_other_settings() {
        let d = tempfile::tempdir().unwrap();
        let p = prefs(&d);
        let file = p.settings.clone().unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "transmitter_messages = false\n").unwrap();
        p.set_auto(true).unwrap();
        let t: toml::Table = std::fs::read_to_string(&file).unwrap().parse().unwrap();
        assert_eq!(t["transmitter_messages"].as_bool(), Some(false));
        assert_eq!(t["update_check"].as_bool(), Some(true));
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn one_check_a_day_and_a_wrong_clock_does_no_harm() {
        let d = tempfile::tempdir().unwrap();
        let p = prefs(&d);
        p.set_auto(true).unwrap();
        let c = Check {
            current: Version::parse("26.12.1-alpha").unwrap(),
            release: crate::Release::parse_latest(br#"{"tag_name": "v26.12.2-alpha"}"#).unwrap(),
        };
        p.record(&c, at(5));
        let hour = Duration::from_secs(3600);
        assert_eq!(p.due_in(at(5) + hour), Some(EVERY - hour));
        assert_eq!(p.due_in(at(6)), Some(Duration::ZERO));
        assert_eq!(
            p.due_in(at(4)),
            Some(Duration::ZERO),
            "a check in the future"
        );
        assert_eq!(p.found("26.12.1-alpha"), Version::parse("26.12.2-alpha"));
        assert_eq!(p.found("26.12.2-alpha"), None, "installed since");
        assert_eq!(p.found("26.12.2"), None);
    }
}
