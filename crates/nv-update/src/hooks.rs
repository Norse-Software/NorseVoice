//! Test hooks: another feed, other keys, a made-up install and a stand-in for `pkexec` and the
//! package manager. This module does not exist in a release build (`debug_assertions` is off
//! there), so no environment variable can change where the app looks, whose signature it accepts
//! or what the root helper runs.

use crate::detect::{Install, Origin};
use crate::package::Format;
use std::path::PathBuf;

/// `http://127.0.0.1:<port>/repos/x/y` instead of GitHub.
pub const FEED: &str = "NORSE_VOICE_TEST_FEED";
/// Trusted keys in the format of `release-keys.txt`, instead of the built-in ones.
pub const KEYS: &str = "NORSE_VOICE_TEST_KEYS";
/// `deb`, `pacman+enhance`, `tarball` ... instead of asking the package managers.
pub const INSTALL: &str = "NORSE_VOICE_TEST_INSTALL";
/// A program to run instead of `pkexec` and the root helper.
pub const HELPER: &str = "NORSE_VOICE_TEST_HELPER";
/// The helper's own folder instead of the one under `/run`.
pub const WORK_DIR: &str = "NORSE_VOICE_TEST_WORK_DIR";
/// The program the helper runs instead of the package manager.
pub const MANAGER: &str = "NORSE_VOICE_TEST_MANAGER";
/// The file a finished install must have replaced, instead of the helper itself.
pub const MARKER: &str = "NORSE_VOICE_TEST_MARKER";

/// A hook's value.
pub fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A hook's value as a path.
pub fn path(name: &str) -> Option<PathBuf> {
    var(name).map(PathBuf::from)
}

/// The install named by [`INSTALL`].
pub fn install() -> Option<Install> {
    let v = var(INSTALL)?;
    let (name, enhance) = match v.strip_suffix("+enhance") {
        Some(n) => (n.to_owned(), true),
        None => (v, false),
    };
    let origin = match Format::ALL.into_iter().find(|f| f.code() == name) {
        Some(f) => Origin::Package(f),
        None if name == "tarball" => Origin::Tarball,
        None => Origin::Source,
    };
    Some(Install { origin, enhance })
}
