//! The update check and the update button (D17.59).
//!
//! Nothing here happens by itself. A check is one request to GitHub's Releases API; an install
//! needs a click of its own and then the system's password.
//!
//! * [`check`]: the newest release and whether it is newer than the running version.
//! * [`detect`]: which package manager owns this copy.
//! * [`download()`]: the package for this copy, after the signature of `SHA256SUMS` was checked.
//! * [`pkexec`]: hands the files to the root helper through the system's password dialog.
//! * [`helper`]: what runs as root (`norse-voice-update-helper`). It trusts nothing the app says
//!   and checks everything again on its own copy.
//! * [`prefs`]: the answer to "check automatically?" and what the last check found.
//! * [`Job`]: the whole thing on a thread, for a window.
//!
//! See `docs/UPDATES.md`, and `ORIGIN.md` for where the first half comes from.

pub mod detect;
pub mod download;
pub mod error;
pub mod helper;
#[cfg(debug_assertions)]
pub mod hooks;
pub mod job;
pub mod keys;
pub mod net;
pub mod outside;
pub mod package;
pub mod pkexec;
pub mod prefs;
pub mod recording;
pub mod release;
pub mod sums;
pub mod version;

pub use detect::Install;
pub use download::{Downloaded, download};
pub use error::{Error, ErrorKind, Result};
pub use job::{Job, Phase};
pub use keys::TrustedKeys;
pub use release::{Asset, Release, plain_notes};
pub use version::Version;

/// The GitHub organisation that publishes Norse Voice.
pub const OWNER: &str = "Norse-Software";
/// The repository of the releases.
pub const REPO: &str = "NorseVoice";
/// Largest answer accepted from the API.
const MAX_API: u64 = 4 << 20;
/// Largest `SHA256SUMS`.
pub(crate) const MAX_SUMS: u64 = 256 << 10;
/// Largest `SHA256SUMS.sig`.
pub(crate) const MAX_SIG: u64 = 16 << 10;
/// The `PATH` of every program this crate starts as root, or asks who owns a file.
pub(crate) const CLEAN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// Where releases are listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Feed {
    /// The repository on GitHub.
    GitHub,
    /// A test server with the same API, `http://127.0.0.1:<port>/...`. Not in release builds.
    #[cfg(debug_assertions)]
    Test(String),
}

/// What the updater works with.
#[derive(Clone, Debug)]
pub struct Config {
    /// The running version.
    pub current: String,
    /// Where releases are listed.
    pub feed: Feed,
    /// Keys whose signature on `SHA256SUMS` is accepted.
    pub keys: TrustedKeys,
}

impl Config {
    /// The program's own settings: its repository and the keys built into it.
    pub fn standard() -> Config {
        #[allow(unused_mut)]
        let mut c = Config {
            current: env!("CARGO_PKG_VERSION").to_owned(),
            feed: Feed::GitHub,
            keys: TrustedKeys::embedded().clone(),
        };
        #[cfg(debug_assertions)]
        {
            if let Some(url) = hooks::var(hooks::FEED) {
                c.feed = Feed::Test(url);
            }
            if let Some(keys) = hooks::var(hooks::KEYS) {
                c.keys = TrustedKeys::parse(&keys).unwrap_or_default();
            }
        }
        c
    }

    fn api(&self) -> String {
        match &self.feed {
            Feed::GitHub => format!("https://api.github.com/repos/{OWNER}/{REPO}"),
            #[cfg(debug_assertions)]
            Feed::Test(u) => u.clone(),
        }
    }

    pub(crate) fn plain(&self) -> net::Plain {
        match self.feed {
            Feed::GitHub => net::Plain::Refused,
            #[cfg(debug_assertions)]
            Feed::Test(_) => net::Plain::Loopback,
        }
    }
}

/// The web page of all releases.
pub fn releases_page() -> String {
    format!("https://github.com/{OWNER}/{REPO}/releases")
}

/// The web page of `version`'s release. Built here, not taken from GitHub's answer, so an answer
/// can never send the person somewhere else.
pub fn release_page(version: &Version) -> String {
    format!("{}/tag/v{version}", releases_page())
}

/// The answer of [`check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// The running version.
    pub current: Version,
    /// The newest release.
    pub release: Release,
}

impl Check {
    /// The release is newer than the running version.
    pub fn update_available(&self) -> bool {
        self.release.version > self.current
    }
}

/// The version this build is.
pub(crate) fn parse_current(current: &str) -> Result<Version> {
    Version::parse(current).ok_or_else(|| {
        Error::new(
            ErrorKind::BadResponse,
            format!("the running version `{current}` is not a version"),
        )
    })
}

/// Asks for the newest release: one request, which says nothing about the person, the computer or
/// the version. A pre-release also looks at pre-releases, which GitHub's `/releases/latest` leaves
/// out; a final version only at final ones.
pub fn check(cfg: &Config) -> Result<Check> {
    let current = parse_current(&cfg.current)?;
    let get = |path: &str| {
        net::get_bytes(
            &format!("{}/{path}", cfg.api()),
            cfg.plain(),
            "application/vnd.github+json",
            MAX_API,
        )
    };
    let release = if current.is_prerelease() {
        Release::parse_list(&get("releases?per_page=30")?)?
    } else {
        Release::parse_latest(&get("releases/latest")?)?
    };
    Ok(Check { current, release })
}

/// A check as JSON, for the command line and the assistant.
pub fn answer(c: &Check, install: Install) -> serde_json::Value {
    let new = c.update_available();
    let mut v = serde_json::json!({
        "current": c.current.to_string(),
        "latest": c.release.version.to_string(),
        "update_available": new,
        "release_page": release_page(&c.release.version),
        "installed_as": install.code(),
        "can_install": new && install.format().is_some(),
    });
    if new {
        v["notes"] = plain_notes(&c.release.notes, 1200).into();
        if let Some(why) = install.why_not() {
            v["why_not"] = why.into();
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_program_asks_its_own_repository_and_trusts_the_release_key() {
        let c = Config {
            current: "26.12.1-alpha".into(),
            feed: Feed::GitHub,
            keys: TrustedKeys::embedded().clone(),
        };
        assert_eq!(
            c.api(),
            "https://api.github.com/repos/Norse-Software/NorseVoice"
        );
        assert_eq!(c.plain(), net::Plain::Refused);
        assert!(c.keys.ids().any(|id| id == "norse-2026-11"));
        assert_eq!(
            release_page(&Version::parse("26.12.2-alpha").unwrap()),
            "https://github.com/Norse-Software/NorseVoice/releases/tag/v26.12.2-alpha"
        );
    }

    #[test]
    fn this_build_has_a_version() {
        assert!(Version::parse(env!("CARGO_PKG_VERSION")).is_some());
    }
}
