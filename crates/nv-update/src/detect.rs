//! Which package manager owns the running program (D17.59).
//!
//! The package managers themselves are asked who owns the program's file. The distribution's name
//! is only a help for choosing between dnf and zypper, which share one database, and is never the
//! only proof: a copy built from source on Debian is not a Debian package.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::package::{Format, Part, SLACKWARE_TAG};

/// How this copy of Norse Voice came to be here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A package that `Format`'s manager owns.
    Package(Format),
    /// A package on a system whose `/usr` cannot be changed while it runs (rpm-ostree and others).
    ReadOnlySystem,
    /// A Slackware package made with the SlackBuild, not by Norse Software.
    SlackBuild,
    /// Unpacked from the release's `tar.xz`: no package manager knows it.
    Tarball,
    /// Built from source, or something else nobody can vouch for.
    Source,
}

/// What [`detect`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Install {
    /// Where the program came from.
    pub origin: Origin,
    /// `norse-voice-enhance` is installed too, and is updated in the same transaction.
    pub enhance: bool,
}

impl Install {
    /// A copy that is only told about new versions.
    pub const SOURCE: Install = Install {
        origin: Origin::Source,
        enhance: false,
    };

    /// The package format to install, when this copy can be updated by the app.
    pub fn format(self) -> Option<Format> {
        match self.origin {
            Origin::Package(f) => Some(f),
            _ => None,
        }
    }

    /// The packages an update installs.
    pub fn parts(self) -> &'static [Part] {
        if self.enhance {
            &[Part::Main, Part::Enhance]
        } else {
            &[Part::Main]
        }
    }

    /// Short id for the JSON answers.
    pub fn code(self) -> &'static str {
        match self.origin {
            Origin::Package(f) => f.code(),
            Origin::ReadOnlySystem => "read-only-system",
            Origin::SlackBuild => "slackbuild",
            Origin::Tarball => "tarball",
            Origin::Source => "source",
        }
    }

    /// Why the app cannot install by itself, and what to do instead. `None` when it can.
    pub fn why_not(self) -> Option<&'static str> {
        match self.origin {
            Origin::Package(_) => None,
            Origin::ReadOnlySystem => Some(
                "This system's program folder is read-only (as on Fedora Silverblue), so the app \
                 leaves the installing to you. Download the package from the release page and add \
                 it the way your system does it.",
            ),
            Origin::SlackBuild => Some(
                "This package was built with the SlackBuild. Build the new version the same way, \
                 or install the finished package from the release page.",
            ),
            Origin::Tarball => Some(
                "This copy was unpacked from the tar.xz, so no package manager can update it. \
                 Download the new one from the release page.",
            ),
            Origin::Source => Some(
                "This copy was built from source, or was installed in a way Norse Voice does not \
                 know. Get the new version from the release page.",
            ),
        }
    }
}

/// The system as the detection sees it: its files under `root` and the commands it may ask.
/// Tests give a made-up one.
pub struct View<'a> {
    /// `/` on a real system.
    pub root: PathBuf,
    /// Runs a query and gives its standard output when it exits with 0.
    pub ask: &'a dyn Fn(&str, &[&str]) -> Option<String>,
}

/// Runs a read-only query with an environment of its own, so the caller's cannot change the answer.
fn ask_system(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", crate::CLEAN_PATH)
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The system this runs on.
pub fn system() -> View<'static> {
    View {
        root: PathBuf::from("/"),
        ask: &ask_system,
    }
}

/// Where the packages put the polkit policy; a tarball install has it too, a source build does not.
const POLICY: &str = "usr/share/polkit-1/actions/no.norsesoftware.norse-voice.policy";

impl View<'_> {
    fn has(&self, path: &str) -> bool {
        self.root.join(path.trim_start_matches('/')).exists()
    }

    fn ask(&self, program: &str, args: &[&str]) -> Option<String> {
        self.has(program).then(|| (self.ask)(program, args))?
    }

    /// The Slackware package database, new place first.
    fn slackware_db(&self) -> Option<PathBuf> {
        ["var/lib/pkgtools/packages", "var/log/packages"]
            .into_iter()
            .map(|d| self.root.join(d))
            .find(|d| d.is_dir())
    }

    /// The installed Slackware package called `name`: its build field (`1_nv`) and file list.
    fn slackware(&self, name: &str) -> Option<(String, String)> {
        for entry in std::fs::read_dir(self.slackware_db()?).ok()?.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            // name-version-arch-build; only the name may hold dashes.
            let mut fields = file.rsplitn(4, '-');
            let (build, _arch, _version) = (fields.next(), fields.next(), fields.next());
            if fields.next() == Some(name) {
                let list = std::fs::read_to_string(entry.path()).ok()?;
                return Some((build?.to_owned(), list));
            }
        }
        None
    }

    /// dnf or zypper: they share the rpm database, so the distribution's name decides when both
    /// are there.
    fn rpm_tool(&self) -> Option<Format> {
        let dnf = self.has(Format::RpmDnf.command().0);
        let zypper = self.has(Format::RpmZypper.command().0);
        match (dnf, zypper) {
            (true, false) => Some(Format::RpmDnf),
            (false, true) => Some(Format::RpmZypper),
            (false, false) => None,
            (true, true) => {
                let text = std::fs::read_to_string(self.root.join("etc/os-release"))
                    .or_else(|_| std::fs::read_to_string(self.root.join("usr/lib/os-release")))
                    .unwrap_or_default();
                let suse = text
                    .lines()
                    .filter(|l| l.starts_with("ID=") || l.starts_with("ID_LIKE="))
                    .any(|l| l.contains("suse"));
                Some(if suse {
                    Format::RpmZypper
                } else {
                    Format::RpmDnf
                })
            }
        }
    }

    fn origin(&self, program: &str) -> Origin {
        let main = Part::Main.package();
        // "norse-voice: /usr/bin/norse-voice", perhaps with ":amd64" after the name, or several
        // packages with commas between them.
        let deb = self
            .ask("/usr/bin/dpkg-query", &["--search", program])
            .is_some_and(|out| {
                out.lines()
                    .filter_map(|l| l.split_once(": "))
                    .any(|(names, path)| {
                        path == program
                            && names.split(", ").any(|n| n.split(':').next() == Some(main))
                    })
            });
        if deb && self.has(Format::Deb.command().0) {
            return Origin::Package(Format::Deb);
        }
        let named = |out: Option<String>| out.is_some_and(|o| o.lines().any(|l| l.trim() == main));
        if named(self.ask(
            "/usr/bin/rpm",
            &["-q", "--file", "--queryformat", "%{NAME}\\n", program],
        )) && let Some(f) = self.rpm_tool()
        {
            return Origin::Package(f);
        }
        if named(self.ask("/usr/bin/pacman", &["-Qqo", program])) {
            return Origin::Package(Format::Pacman);
        }
        if let Some((build, list)) = self.slackware(main)
            && list
                .lines()
                .any(|l| l.trim() == program.trim_start_matches('/'))
        {
            return if build.ends_with(SLACKWARE_TAG) && self.has(Format::Slackware.command().0) {
                Origin::Package(Format::Slackware)
            } else {
                Origin::SlackBuild
            };
        }
        if program.starts_with("/usr/bin/") && self.has(POLICY) {
            Origin::Tarball
        } else {
            Origin::Source
        }
    }

    fn enhance(&self, format: Format) -> bool {
        let name = Part::Enhance.package();
        match format {
            Format::Deb => self
                .ask(
                    "/usr/bin/dpkg-query",
                    &["--show", "--showformat=${db:Status-Status}", name],
                )
                .is_some_and(|s| s.trim() == "installed"),
            Format::RpmDnf | Format::RpmZypper => self.ask("/usr/bin/rpm", &["-q", name]).is_some(),
            Format::Pacman => self
                .ask("/usr/bin/pacman", &["-Qq", name])
                .is_some_and(|s| s.trim() == name),
            Format::Slackware => self.slackware(name).is_some(),
        }
    }
}

/// Finds out who owns `program`, an absolute path. `read_only` says whether `/usr` cannot be
/// changed now (see [`usr_is_read_only`]).
pub fn detect(view: &View<'_>, program: &Path, read_only: bool) -> Install {
    // Only x86_64 packages are published.
    let (true, Some(program)) = (cfg!(target_arch = "x86_64"), program.to_str()) else {
        return Install::SOURCE;
    };
    let origin = view.origin(program);
    match origin {
        Origin::Package(_) | Origin::Tarball if read_only || view.has("run/ostree-booted") => {
            Install {
                origin: Origin::ReadOnlySystem,
                enhance: false,
            }
        }
        Origin::Package(f) => Install {
            origin,
            enhance: view.enhance(f),
        },
        _ => Install {
            origin,
            enhance: false,
        },
    }
}

/// `/usr` is mounted read-only (an image-based system).
pub fn usr_is_read_only() -> bool {
    rustix::fs::statvfs("/usr")
        .is_ok_and(|s| s.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY))
}

/// The running program's path. After an update the kernel says the old file is "(deleted)"; the
/// path is what counts.
pub fn running_program() -> Option<PathBuf> {
    let p = std::env::current_exe().ok()?;
    match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => Some(PathBuf::from(s)),
        None => Some(p),
    }
}

/// [`detect`] for the running program on this system. Runs the package managers' queries: call it
/// from a thread, not from a window's.
pub fn this_copy() -> Install {
    #[cfg(debug_assertions)]
    if let Some(i) = crate::hooks::install() {
        return i;
    }
    running_program().map_or(Install::SOURCE, |p| {
        detect(&system(), &p, usr_is_read_only())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = "/usr/bin/norse-voice";

    /// A made-up system: the files that exist, and what each query answers.
    fn found(files: &[(&str, &str)], answers: &[(&str, &str)], read_only: bool) -> Install {
        let d = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let p = d.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let ask = |program: &str, args: &[&str]| {
            let line = format!("{program} {}", args.join(" "));
            answers
                .iter()
                .find(|(q, _)| line.contains(q))
                .map(|(_, a)| (*a).to_owned())
        };
        let view = View {
            root: d.path().to_path_buf(),
            ask: &ask,
        };
        detect(&view, Path::new(PROGRAM), read_only)
    }

    const DPKG: (&str, &str) = ("usr/bin/dpkg-query", "");
    const APT: (&str, &str) = ("usr/bin/apt-get", "");
    const RPM: (&str, &str) = ("usr/bin/rpm", "");
    const DNF: (&str, &str) = ("usr/bin/dnf", "");
    const ZYPPER: (&str, &str) = ("usr/bin/zypper", "");
    const PACMAN: (&str, &str) = ("usr/bin/pacman", "");
    const UPGRADEPKG: (&str, &str) = ("sbin/upgradepkg", "");
    const RPM_OWNS: (&str, &str) = ("rpm -q --file", "norse-voice\n");

    #[test]
    fn debian_with_and_without_enhance() {
        let owns = ("--search", "norse-voice: /usr/bin/norse-voice\n");
        let i = found(&[DPKG, APT], &[owns], false);
        assert_eq!(i.format(), Some(Format::Deb));
        assert!(!i.enhance);
        let i = found(&[DPKG, APT], &[owns, ("--show", "installed")], false);
        assert_eq!(i.parts(), [Part::Main, Part::Enhance]);
        // Removed, with its settings left: not installed.
        assert!(!found(&[DPKG, APT], &[owns, ("--show", "config-files")], false).enhance);
        let arch = (
            "--search",
            "other:amd64, norse-voice:amd64: /usr/bin/norse-voice\n",
        );
        assert_eq!(
            found(&[DPKG, APT], &[arch], false).format(),
            Some(Format::Deb)
        );
        // Another package's file, or another path, is no proof.
        for no in [
            "norse-voice-enhance: /usr/bin/norse-voice\n",
            "norse-voice: /usr/share/norse-voice\n",
            "diversion by norse-voice from: /usr/bin/norse-voice\n",
        ] {
            let i = found(&[DPKG, APT], &[("--search", no)], false);
            assert_eq!(i, Install::SOURCE, "{no}");
        }
    }

    #[test]
    fn the_distribution_only_decides_between_dnf_and_zypper() {
        let fedora = ("etc/os-release", "ID=fedora\n");
        let suse = (
            "etc/os-release",
            "NAME=\"openSUSE\"\nID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n",
        );
        let f = |files: &[_]| found(files, &[RPM_OWNS], false).format();
        assert_eq!(f(&[RPM, DNF, fedora]), Some(Format::RpmDnf));
        assert_eq!(f(&[RPM, ZYPPER, suse]), Some(Format::RpmZypper));
        assert_eq!(f(&[RPM, DNF, ZYPPER, suse]), Some(Format::RpmZypper));
        assert_eq!(f(&[RPM, DNF, ZYPPER, fedora]), Some(Format::RpmDnf));
        assert_eq!(f(&[RPM, DNF, ZYPPER]), Some(Format::RpmDnf));
        assert_eq!(f(&[RPM, fedora]), None, "no tool to install with");
        // The name alone proves nothing.
        assert_eq!(found(&[RPM, DNF, fedora], &[], false), Install::SOURCE);
    }

    #[test]
    fn arch_and_slackware() {
        let owns = ("-Qqo", "norse-voice\n");
        let i = found(
            &[PACMAN],
            &[owns, ("-Qq norse", "norse-voice-enhance\n")],
            false,
        );
        assert_eq!((i.format(), i.enhance), (Some(Format::Pacman), true));

        let list = "PACKAGE NAME: x\nFILE LIST:\n./\nusr/bin/\nusr/bin/norse-voice\n";
        for db in ["var/lib/pkgtools/packages", "var/log/packages"] {
            let ours = format!("{db}/norse-voice-26.12.1_alpha-x86_64-1_nv");
            let extra = format!("{db}/norse-voice-enhance-26.12.1_alpha-x86_64-1_nv");
            let i = found(&[(&ours, list), UPGRADEPKG], &[], false);
            assert_eq!((i.format(), i.enhance), (Some(Format::Slackware), false));
            let i = found(&[(&ours, list), (&extra, ""), UPGRADEPKG], &[], false);
            assert!(i.enhance);
            // Only the enhance package: it does not own the program.
            let i = found(&[(&extra, list), UPGRADEPKG], &[], false);
            assert_eq!(i, Install::SOURCE);
            let sbo = format!("{db}/norse-voice-26.12.1_alpha-x86_64-1_SBo");
            let i = found(&[(&sbo, list), UPGRADEPKG], &[], false);
            assert_eq!(i.origin, Origin::SlackBuild);
            assert!(i.why_not().is_some());
        }
    }

    #[test]
    fn a_read_only_system_a_tarball_and_a_source_build_only_get_the_address() {
        let ostree = ("run/ostree-booted", "");
        let i = found(&[RPM, DNF, ostree], &[RPM_OWNS], false);
        assert_eq!((i.origin, i.format()), (Origin::ReadOnlySystem, None));
        let i = found(&[PACMAN], &[("-Qqo", "norse-voice\n")], true);
        assert_eq!(i.origin, Origin::ReadOnlySystem);
        assert_eq!(found(&[(POLICY, "")], &[], false).origin, Origin::Tarball);
        assert_eq!(found(&[], &[], false), Install::SOURCE);
        for o in [Origin::ReadOnlySystem, Origin::Tarball, Origin::Source] {
            let i = Install {
                origin: o,
                enhance: false,
            };
            assert!(i.why_not().unwrap().contains("release page"));
        }
    }
}
