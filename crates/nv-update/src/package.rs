//! The packages of a release: their file names (D17.60) and the one command that installs them.
//!
//! The file name is what binds a file to this app and to a version: the signature covers
//! `SHA256SUMS`, and `SHA256SUMS` names the files. GitHub's tag, title and asset list are not
//! signed, so a name is always built here from the version, never taken from an answer.

use crate::version::Version;

/// A package format, with the package manager that owns the installed program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Debian, Ubuntu and their relatives (apt).
    Deb,
    /// Fedora, RHEL and their relatives (dnf).
    RpmDnf,
    /// openSUSE (zypper).
    RpmZypper,
    /// Arch and its relatives.
    Pacman,
    /// Slackware.
    Slackware,
}

/// A package of a release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// `norse-voice`.
    Main,
    /// `norse-voice-enhance`, the optional processing worker.
    Enhance,
}

impl Part {
    /// The package's name, the same for every distribution.
    pub fn package(self) -> &'static str {
        match self {
            Part::Main => "norse-voice",
            Part::Enhance => "norse-voice-enhance",
        }
    }
}

/// The tag Norse Software's own Slackware packages carry. One built with the SlackBuild has
/// another (`_SBo`), and is left alone.
pub(crate) const SLACKWARE_TAG: &str = "_nv";

impl Format {
    /// Every format.
    pub const ALL: [Format; 5] = [
        Format::Deb,
        Format::RpmDnf,
        Format::RpmZypper,
        Format::Pacman,
        Format::Slackware,
    ];

    /// Short id for the JSON answers.
    pub fn code(self) -> &'static str {
        match self {
            Format::Deb => "deb",
            Format::RpmDnf => "rpm-dnf",
            Format::RpmZypper => "rpm-zypper",
            Format::Pacman => "pacman",
            Format::Slackware => "slackware",
        }
    }

    /// What it is, for people.
    pub fn plain(self) -> &'static str {
        match self {
            Format::Deb => "a .deb package (apt)",
            Format::RpmDnf => "an .rpm package (dnf)",
            Format::RpmZypper => "an .rpm package (zypper)",
            Format::Pacman => "an Arch package (pacman)",
            Format::Slackware => "a Slackware package",
        }
    }

    /// The file name of `part` in release `version`.
    pub fn file_name(self, part: Part, version: &Version) -> String {
        let p = part.package();
        match self {
            Format::Deb => format!("{p}-{version}-x86_64.deb"),
            Format::RpmDnf | Format::RpmZypper => format!("{p}-{version}-x86_64.rpm"),
            Format::Pacman => format!("{p}-{version}-x86_64.pkg.tar.zst"),
            Format::Slackware => {
                let v = version.to_string().replace('-', "_");
                format!("{p}-{v}-x86_64-1{SLACKWARE_TAG}.txz")
            }
        }
    }

    /// The version a file name of `part` names. `None` unless the name is exactly the one
    /// [`file_name`](Self::file_name) gives for that version.
    pub fn version_of(self, part: Part, name: &str) -> Option<Version> {
        let end = match self {
            Format::Deb => "-x86_64.deb",
            Format::RpmDnf | Format::RpmZypper => "-x86_64.rpm",
            Format::Pacman => "-x86_64.pkg.tar.zst",
            Format::Slackware => "-x86_64-1_nv.txz",
        };
        let v = name
            .strip_prefix(part.package())?
            .strip_prefix('-')?
            .strip_suffix(end)?;
        let v = match self {
            Format::Slackware => Version::parse(&v.replace('_', "-"))?,
            _ => Version::parse(v)?,
        };
        (self.file_name(part, &v) == name).then_some(v)
    }

    /// The fixed command that installs package files, which are added after the arguments. The
    /// root helper runs exactly this; nothing in it comes from a caller.
    ///
    /// Dependencies a new version needs come from the distribution's own, already trusted
    /// repositories. None of the commands may remove other packages or ask questions.
    pub fn command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Format::Deb => (
                "/usr/bin/apt-get",
                &[
                    "--yes",
                    "--no-remove",
                    "--no-install-recommends",
                    "--option=Dpkg::Options::=--force-confdef",
                    "--option=Dpkg::Options::=--force-confold",
                    "install",
                ],
            ),
            Format::RpmDnf => (
                "/usr/bin/dnf",
                &["--assumeyes", "--setopt=install_weak_deps=False", "install"],
            ),
            Format::RpmZypper => (
                "/usr/bin/zypper",
                &[
                    "--non-interactive",
                    "install",
                    "--no-recommends",
                    // Only for the files on the command line, which the helper has checked.
                    "--allow-unsigned-rpm",
                ],
            ),
            Format::Pacman => ("/usr/bin/pacman", &["--upgrade", "--noconfirm"]),
            Format::Slackware => ("/sbin/upgradepkg", &[]),
        }
    }

    /// Whether the package manager's exit code means the packages are installed.
    pub(crate) fn succeeded(self, code: i32) -> bool {
        match self {
            // 102 and 103: installed, and a reboot or a restart of zypper is advised. 106: some
            // repository could not be refreshed.
            Format::RpmZypper => matches!(code, 0 | 102 | 103 | 106),
            _ => code == 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn names_follow_the_decision() {
        let alpha = v("26.12.1-alpha");
        let all: Vec<String> = Format::ALL
            .iter()
            .flat_map(|f| [Part::Main, Part::Enhance].map(|p| f.file_name(p, &alpha)))
            .collect();
        assert_eq!(
            all,
            [
                "norse-voice-26.12.1-alpha-x86_64.deb",
                "norse-voice-enhance-26.12.1-alpha-x86_64.deb",
                "norse-voice-26.12.1-alpha-x86_64.rpm",
                "norse-voice-enhance-26.12.1-alpha-x86_64.rpm",
                "norse-voice-26.12.1-alpha-x86_64.rpm",
                "norse-voice-enhance-26.12.1-alpha-x86_64.rpm",
                "norse-voice-26.12.1-alpha-x86_64.pkg.tar.zst",
                "norse-voice-enhance-26.12.1-alpha-x86_64.pkg.tar.zst",
                "norse-voice-26.12.1_alpha-x86_64-1_nv.txz",
                "norse-voice-enhance-26.12.1_alpha-x86_64-1_nv.txz",
            ]
        );
    }

    #[test]
    fn a_name_gives_its_version_only_when_it_is_exactly_ours() {
        for f in Format::ALL {
            for p in [Part::Main, Part::Enhance] {
                for ver in ["26.12.1-alpha", "26.12.1", "27.1.0-rc.2"] {
                    let name = f.file_name(p, &v(ver));
                    assert_eq!(f.version_of(p, &name), Some(v(ver)), "{name}");
                }
            }
        }
        let d = Format::Deb;
        for bad in [
            "norse-voice-enhance-26.12.1-x86_64.deb",
            "NorseVecpixel-26.12.1-x86_64.deb",
            "norse-voice-026.12.1-x86_64.deb",
            "norse-voice-v26.12.1-x86_64.deb",
            "norse-voice-26.12.1+x-x86_64.deb",
            "norse-voice- 26.12.1-x86_64.deb",
            "norse-voice-../26.12.1-x86_64.deb",
            "norse-voice-26.12.1-x86_64.deb\n",
            "norse-voice-26.12.1-x86_64.rpm",
            "norse-voice--x86_64.deb",
        ] {
            assert_eq!(d.version_of(Part::Main, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_command_is_an_absolute_program_that_asks_nothing() {
        for f in Format::ALL {
            let (program, args) = f.command();
            assert!(program.starts_with('/'), "{program}");
            assert!(!program.ends_with("sh"));
            for a in args {
                assert!(!a.contains("downgrade") && !a.contains("nogpgcheck"), "{a}");
            }
        }
    }
}
