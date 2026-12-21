//! Which password helper (polkit authentication agent) this session has, known the moment the app
//! starts (D14).
//!
//! The system's password dialog (`pkexec`, used by "Set up access") is shown by an agent running in
//! the user's session. GNOME and Cinnamon have one built into the shell, KDE, MATE, Xfce, LXDE,
//! LXQt and Budgie start their own, and tiling setups such as Hyprland often have one installed but
//! not started. At start the app reads the desktop from the environment, looks for a running agent
//! among the user's own processes (`/proc/<pid>/exe`, nothing else), and picks the agent to start
//! if none runs: the one made for this desktop, else any installed one. The result goes to
//! RustGuard as facts (`desktop`, `polkit.agent.running`, `polkit.agent.use`), and the feature
//! `access.setup` is on only when a dialog can be shown. Nothing here asks for a password, and the
//! app never shows its own password dialog.

use norse_rustguard::{Fact, Feature, Guard, Require, Source};
use std::path::{Path, PathBuf};

/// One password helper.
#[derive(Debug, PartialEq, Eq)]
pub struct Agent {
    /// Its name, as a package manager or software centre knows it.
    pub name: &'static str,
    /// File names of its running program (`/proc/<pid>/exe`).
    pub exe_names: &'static [&'static str],
    /// Where it is installed, when the app may start it. Empty for agents built into a shell.
    pub paths: &'static [&'static str],
    /// Desktops (`XDG_CURRENT_DESKTOP`, lower case) it belongs to. Empty: fits any desktop.
    pub desktops: &'static [&'static str],
}

/// Every agent the app knows, made-for-a-desktop ones first, general ones last.
pub const AGENTS: &[Agent] = &[
    Agent {
        name: "hyprpolkitagent",
        exe_names: &["hyprpolkitagent"],
        paths: &[
            "/usr/lib/hyprpolkitagent/hyprpolkitagent",
            "/usr/libexec/hyprpolkitagent",
        ],
        desktops: &["hyprland"],
    },
    Agent {
        name: "GNOME Shell (built in)",
        exe_names: &["gnome-shell"],
        paths: &[],
        desktops: &["gnome", "ubuntu"],
    },
    Agent {
        name: "Cinnamon (built in)",
        exe_names: &["cinnamon"],
        paths: &[],
        desktops: &["x-cinnamon", "cinnamon"],
    },
    Agent {
        name: "polkit-kde-agent",
        exe_names: &["polkit-kde-authentication-agent-1"],
        paths: &[
            "/usr/lib/polkit-kde-authentication-agent-1",
            "/usr/libexec/polkit-kde-authentication-agent-1",
            "/usr/lib/x86_64-linux-gnu/libexec/polkit-kde-authentication-agent-1",
        ],
        desktops: &["kde"],
    },
    Agent {
        name: "mate-polkit",
        exe_names: &["polkit-mate-authentication-agent-1"],
        paths: &[
            "/usr/lib/mate-polkit/polkit-mate-authentication-agent-1",
            "/usr/libexec/polkit-mate-authentication-agent-1",
        ],
        desktops: &["mate"],
    },
    Agent {
        name: "xfce-polkit",
        exe_names: &["xfce-polkit"],
        paths: &[
            "/usr/lib/xfce-polkit/xfce-polkit",
            "/usr/libexec/xfce-polkit",
        ],
        desktops: &["xfce"],
    },
    Agent {
        name: "lxpolkit",
        exe_names: &["lxpolkit"],
        paths: &["/usr/bin/lxpolkit"],
        desktops: &["lxde"],
    },
    Agent {
        name: "lxqt-policykit",
        exe_names: &["lxqt-policykit-agent"],
        paths: &[
            "/usr/bin/lxqt-policykit-agent",
            "/usr/lib/lxqt-policykit/lxqt-policykit-agent",
        ],
        desktops: &["lxqt"],
    },
    Agent {
        name: "budgie-polkit",
        exe_names: &["budgie-polkit-dialog"],
        paths: &[],
        desktops: &["budgie"],
    },
    Agent {
        name: "polkit-gnome",
        exe_names: &["polkit-gnome-authentication-agent-1"],
        paths: &[
            "/usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1",
            "/usr/libexec/polkit-gnome-authentication-agent-1",
            "/usr/lib/x86_64-linux-gnu/polkit-gnome/polkit-gnome-authentication-agent-1",
        ],
        desktops: &[],
    },
];

/// What the app knows about the password dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// The desktop, lower case (`hyprland`), when the environment says.
    pub desktop: Option<String>,
    /// The agent that runs now.
    pub running: Option<&'static Agent>,
    /// When none runs: the agent to start, and where it is installed.
    pub to_start: Option<(&'static Agent, PathBuf)>,
}

impl Status {
    /// True when the system's password dialog can be shown now, or after starting [`to_start`].
    ///
    /// [`to_start`]: Self::to_start
    pub fn can_ask(&self) -> bool {
        self.running.is_some() || self.to_start.is_some()
    }

    /// The agent someone on this desktop should install when there is none.
    pub fn suggested(&self) -> &'static Agent {
        self.desktop
            .as_deref()
            .and_then(|d| {
                AGENTS
                    .iter()
                    .find(|a| !a.paths.is_empty() && a.desktops.contains(&d))
            })
            .unwrap_or(&AGENTS[AGENTS.len() - 1])
    }

    /// One line for the log.
    pub fn describe(&self) -> String {
        let desktop = self.desktop.as_deref().unwrap_or("unknown");
        match (&self.running, &self.to_start) {
            (Some(a), _) => format!("desktop {desktop}: the password helper {} runs", a.name),
            (None, Some((a, p))) => format!(
                "desktop {desktop}: no password helper runs; {} ({}) will be started when needed",
                a.name,
                p.display()
            ),
            (None, None) => format!(
                "desktop {desktop}: no password helper runs or is installed; {} is the one to install",
                self.suggested().name
            ),
        }
    }
}

/// The desktop from the environment: the first name in `XDG_CURRENT_DESKTOP`, else
/// `XDG_SESSION_DESKTOP` or `DESKTOP_SESSION`, else Hyprland when its instance variable is set.
pub fn desktop_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let first = |v: String| {
        v.split(':')
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_lowercase)
    };
    var("XDG_CURRENT_DESKTOP")
        .and_then(first)
        .or_else(|| var("XDG_SESSION_DESKTOP").and_then(first))
        .or_else(|| var("DESKTOP_SESSION").and_then(first))
        .or_else(|| var("HYPRLAND_INSTANCE_SIGNATURE").map(|_| "hyprland".to_owned()))
}

/// The running agent among the processes under `proc_root` (`/proc`). Only processes whose `exe`
/// may be read count, which are the user's own.
fn running_in(proc_root: &Path) -> Option<&'static Agent> {
    let entries = std::fs::read_dir(proc_root).ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(exe) = std::fs::read_link(e.path().join("exe")) else {
            continue;
        };
        let Some(file) = exe.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        // A replaced program shows as "name (deleted)".
        let file = file.trim_end_matches(" (deleted)");
        if let Some(a) = AGENTS.iter().find(|a| a.exe_names.contains(&file)) {
            return Some(a);
        }
    }
    None
}

/// The agent to start: made for `desktop` first, else a general one, else any installed.
fn to_start(
    desktop: Option<&str>,
    exists: impl Fn(&Path) -> bool,
) -> Option<(&'static Agent, PathBuf)> {
    let installed = |a: &'static Agent| {
        a.paths
            .iter()
            .map(Path::new)
            .find(|p| exists(p))
            .map(|p| (a, p.to_path_buf()))
    };
    let mine = desktop.and_then(|d| {
        AGENTS
            .iter()
            .filter(|a| a.desktops.contains(&d))
            .find_map(installed)
    });
    mine.or_else(|| {
        AGENTS
            .iter()
            .filter(|a| a.desktops.is_empty())
            .find_map(installed)
    })
    .or_else(|| AGENTS.iter().find_map(installed))
}

/// Looks at this session: `proc_root` (`/proc`), the environment through `var`, and the file
/// system through `exists`.
pub fn probe_with(
    proc_root: &Path,
    var: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
) -> Status {
    let desktop = desktop_from(var);
    let running = running_in(proc_root);
    let to_start = if running.is_some() {
        None
    } else {
        to_start(desktop.as_deref(), exists)
    };
    Status {
        desktop,
        running,
        to_start,
    }
}

/// [`probe_with`] on this system.
pub fn probe() -> Status {
    probe_with(Path::new("/proc"), |k| std::env::var(k).ok(), Path::is_file)
}

/// Tells RustGuard: the facts, the feature `access.setup` (on only when a dialog can be shown) and
/// a line in the log. Returns the feature.
pub fn report(guard: &Guard, status: &Status) -> Feature {
    let feature = guard
        .feature(
            "access.setup",
            "Sets up access to the microphones with the system's password dialog",
        )
        .requires(
            Require::fact("polkit.agent.use")
                .because("no password helper (polkit agent) runs or is installed in this session"),
        )
        .register();
    let mut facts = Vec::new();
    if let Some(d) = &status.desktop {
        facts.push(Fact {
            key: "desktop",
            value: d.clone().into(),
            source: Source::Env,
        });
    }
    if let Some(a) = status.running {
        facts.push(Fact {
            key: "polkit.agent.running",
            value: a.name.into(),
            source: Source::Probe,
        });
    }
    // `polkit.agent.use` is the requirement of `access.setup`: set only when a dialog can be shown.
    let using = match (&status.running, &status.to_start) {
        (Some(a), _) => Some(a.name.to_owned()),
        (None, Some((_, p))) => Some(p.display().to_string()),
        (None, None) => None,
    };
    debug_assert_eq!(using.is_some(), status.can_ask());
    if let Some(u) = using {
        facts.push(Fact {
            key: "polkit.agent.use",
            value: u.into(),
            source: Source::Probe,
        });
    }
    guard.add_facts(facts);
    guard.note("polkit.probe", status.describe());
    feature
}

#[cfg(test)]
mod tests {
    use super::*;
    use norse_rustguard::GuardBuilder;
    use norse_rustguard::testkit::FakeSystem;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn agent(name: &str) -> &'static Agent {
        AGENTS.iter().find(|a| a.name == name).unwrap()
    }

    /// A fake `/proc` with processes running `exes` (symlinks, never real processes).
    fn fake_proc(exes: &[&str]) -> tempfile_dir::Dir {
        let d = tempfile_dir::Dir::new();
        for (i, exe) in exes.iter().enumerate() {
            let p = d.0.join(format!("{}", 100 + i));
            std::fs::create_dir_all(&p).unwrap();
            std::os::unix::fs::symlink(exe, p.join("exe")).unwrap();
        }
        // Not a process.
        std::fs::create_dir_all(d.0.join("self-not-a-pid")).unwrap();
        d
    }

    mod tempfile_dir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                use std::sync::atomic::{AtomicU32, Ordering};
                static N: AtomicU32 = AtomicU32::new(0);
                let d = std::env::temp_dir().join(format!(
                    "nv-app-polkit-test-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = std::fs::remove_dir_all(&d);
                std::fs::create_dir_all(&d).unwrap();
                Dir(d)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn the_desktop_comes_from_the_environment() {
        assert_eq!(
            desktop_from(env(&[("XDG_CURRENT_DESKTOP", "Hyprland")])).as_deref(),
            Some("hyprland")
        );
        assert_eq!(
            desktop_from(env(&[("XDG_CURRENT_DESKTOP", "Budgie:GNOME")])).as_deref(),
            Some("budgie")
        );
        assert_eq!(
            desktop_from(env(&[("DESKTOP_SESSION", "xfce")])).as_deref(),
            Some("xfce")
        );
        assert_eq!(
            desktop_from(env(&[("HYPRLAND_INSTANCE_SIGNATURE", "abc")])).as_deref(),
            Some("hyprland")
        );
        assert_eq!(desktop_from(env(&[])), None);
    }

    #[test]
    fn a_running_agent_is_found_by_its_program() {
        let p = fake_proc(&["/usr/bin/zsh", "/usr/lib/hyprpolkitagent/hyprpolkitagent"]);
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), |_| true);
        assert_eq!(s.running, Some(agent("hyprpolkitagent")));
        assert_eq!(s.to_start, None, "nothing to start when one runs");
        assert!(s.can_ask());
        // GNOME's is built into the shell.
        let p = fake_proc(&["/usr/bin/gnome-shell"]);
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "GNOME")]), |_| false);
        assert_eq!(s.running, Some(agent("GNOME Shell (built in)")));
    }

    #[test]
    fn with_none_running_the_one_for_this_desktop_is_picked_first() {
        let p = fake_proc(&["/usr/bin/zsh"]);
        let all = |_: &Path| true;
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), all);
        assert_eq!(s.running, None);
        let (a, path) = s.to_start.clone().unwrap();
        assert_eq!(a.name, "hyprpolkitagent");
        assert_eq!(path, Path::new("/usr/lib/hyprpolkitagent/hyprpolkitagent"));
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "KDE")]), all);
        assert_eq!(s.to_start.unwrap().0.name, "polkit-kde-agent");
        // Only polkit-gnome installed, on Hyprland: that one, a general agent.
        let only_gnome = |p: &Path| p.to_string_lossy().contains("polkit-gnome");
        let s = probe_with(
            &p.0,
            env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]),
            only_gnome,
        );
        assert_eq!(s.to_start.unwrap().0.name, "polkit-gnome");
        // An unknown desktop with only lxpolkit: any installed one will do.
        let only_lx = |p: &Path| p.ends_with("lxpolkit");
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "niri")]), only_lx);
        assert_eq!(s.to_start.unwrap().0.name, "lxpolkit");
    }

    #[test]
    fn with_none_installed_it_says_which_to_install() {
        let p = fake_proc(&[]);
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), |_| false);
        assert!(!s.can_ask());
        assert_eq!(s.suggested().name, "hyprpolkitagent");
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "sway")]), |_| false);
        assert_eq!(s.suggested().name, "polkit-gnome");
        assert!(s.describe().contains("polkit-gnome is the one to install"));
    }

    #[test]
    fn rustguard_knows_the_desktop_the_agent_and_whether_setup_can_ask() {
        let fake = FakeSystem::new();
        let guard = GuardBuilder::new("nv-app-polkit-test")
            .testkit(&fake)
            .start_detached();
        let p = fake_proc(&["/usr/lib/hyprpolkitagent/hyprpolkitagent"]);
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), |_| true);
        let feature = report(&guard, &s);
        assert!(feature.is_enabled());
        assert_eq!(&*guard.get_fact("desktop").unwrap().value, "hyprland");
        assert_eq!(
            &*guard.get_fact("polkit.agent.running").unwrap().value,
            "hyprpolkitagent"
        );
        assert!(fake.records().iter().any(|r| r.ev == "polkit.probe"));

        let fake = FakeSystem::new();
        let guard = GuardBuilder::new("nv-app-polkit-test-none")
            .testkit(&fake)
            .start_detached();
        let p = fake_proc(&[]);
        let s = probe_with(&p.0, env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]), |_| false);
        let feature = report(&guard, &s);
        assert!(!feature.is_enabled());
        assert!(feature.reason().unwrap().contains("password helper"));
    }
}
