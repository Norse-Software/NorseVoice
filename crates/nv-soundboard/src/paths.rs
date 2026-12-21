//! XDG directory resolution for soundboard banks, imported clips, and cache data.
//!
//! Never uses hardcoded machine paths (CONTRIBUTING.md).

use std::ffi::OsStr;
use std::path::PathBuf;

const APP_DIR: &str = "norse-voice";
const SOUNDBOARD_DIR: &str = "soundboard";

fn resolve_xdg_subdir(
    xdg_var: Option<&OsStr>,
    home: Option<&OsStr>,
    home_fallback: &[&str],
    tail: &[&str],
) -> Option<PathBuf> {
    let base = xdg_var
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let mut p = PathBuf::from(home.filter(|v| !v.is_empty())?);
            for part in home_fallback {
                p.push(part);
            }
            Some(p)
        })?;
    let mut out = base;
    for part in tail {
        out.push(part);
    }
    Some(out)
}

/// Resolves the banks config directory from explicit environment values:
/// `<XDG_CONFIG_HOME>/norse-voice/soundboard/banks` or `<HOME>/.config/norse-voice/soundboard/banks`.
pub fn banks_dir_from_env(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    resolve_xdg_subdir(
        xdg_config_home,
        home,
        &[".config"],
        &[APP_DIR, SOUNDBOARD_DIR, "banks"],
    )
}

/// Default soundboard banks folder (`$XDG_CONFIG_HOME/norse-voice/soundboard/banks`).
pub fn default_banks_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    banks_dir_from_env(xdg.as_deref(), home.as_deref())
}

/// Resolves the copied clips directory from explicit environment values:
/// `<XDG_DATA_HOME>/norse-voice/soundboard/clips` or `<HOME>/.local/share/norse-voice/soundboard/clips`.
pub fn clips_dir_from_env(xdg_data_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_xdg_subdir(
        xdg_data_home,
        home,
        &[".local", "share"],
        &[APP_DIR, SOUNDBOARD_DIR, "clips"],
    )
}

/// Default soundboard clips folder (`$XDG_DATA_HOME/norse-voice/soundboard/clips`).
pub fn default_clips_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_DATA_HOME");
    let home = std::env::var_os("HOME");
    clips_dir_from_env(xdg.as_deref(), home.as_deref())
}

/// Resolves the soundboard cache directory from explicit environment values:
/// `<XDG_CACHE_HOME>/norse-voice/soundboard` or `<HOME>/.cache/norse-voice/soundboard`.
pub fn cache_dir_from_env(xdg_cache_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    resolve_xdg_subdir(
        xdg_cache_home,
        home,
        &[".cache"],
        &[APP_DIR, SOUNDBOARD_DIR],
    )
}

/// Default soundboard cache folder (`$XDG_CACHE_HOME/norse-voice/soundboard`).
pub fn default_cache_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CACHE_HOME");
    let home = std::env::var_os("HOME");
    cache_dir_from_env(xdg.as_deref(), home.as_deref())
}
