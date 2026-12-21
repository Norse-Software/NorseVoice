//! Starting programs outside the unit this one runs in.
//!
//! The tray's systemd unit sets `NoNewPrivileges`, and a window opened from the tray inherits it.
//! No setuid program works there: not `pkexec`, and not the one a password helper (polkit agent)
//! checks the password with. Such a window asks the person's own systemd to start them instead
//! (`systemd-run --user`), which is not restricted. Everything that needs the password dialog goes
//! through here: installing an update and setting up access to the microphones.

use std::path::Path;
use std::process::Command;

/// What a program with a window needs to find its session; the person's systemd may not know it.
const SESSION: [&str; 12] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_ID",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "LANG",
];

/// Whether this process may never gain rights again.
pub fn no_new_privileges() -> bool {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|s| restricted(&s))
}

fn restricted(status: &str) -> bool {
    status.lines().any(|l| l == "NoNewPrivs:\t1")
}

/// `pkexec`, started so that it can work. Add the program to run as root and its arguments.
/// Standard input, output and the exit code are `pkexec`'s own either way.
pub fn pkexec() -> Command {
    pkexec_from(no_new_privileges())
}

fn pkexec_from(restricted: bool) -> Command {
    if !restricted {
        return Command::new("pkexec");
    }
    let mut c = Command::new("systemd-run");
    c.args([
        "--user",
        "--pipe",
        "--wait",
        "--collect",
        "--quiet",
        "pkexec",
    ]);
    c
}

/// `program` as a unit of its own in the person's systemd, with the variables of this session.
/// `systemd-run` ends as soon as it has started; the program goes on when this one ends.
pub fn unit(program: &Path, args: &[&str]) -> Command {
    unit_with(program, args, |name| std::env::var(name).ok())
}

fn unit_with(program: &Path, args: &[&str], var: impl Fn(&str) -> Option<String>) -> Command {
    let mut c = Command::new("systemd-run");
    c.args(["--user", "--collect", "--quiet"]);
    for name in SESSION {
        if let Some(v) = var(name) {
            c.arg(format!("--setenv={name}={v}"));
        }
    }
    c.arg(program).args(args);
    c
}

/// A password helper, started so that it can check a password.
pub fn agent(program: &Path) -> Command {
    agent_from(no_new_privileges(), program)
}

fn agent_from(restricted: bool, program: &Path) -> Command {
    if restricted {
        unit(program, &[])
    } else {
        Command::new(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(c: &Command) -> String {
        let mut l = c.get_program().to_string_lossy().into_owned();
        for a in c.get_args() {
            l.push(' ');
            l.push_str(&a.to_string_lossy());
        }
        l
    }

    #[test]
    fn the_kernel_says_whether_rights_can_be_gained() {
        assert!(restricted("Name:\tx\nNoNewPrivs:\t1\nSeccomp:\t0\n"));
        assert!(!restricted("Name:\tx\nNoNewPrivs:\t0\nSeccomp:\t1\n"));
        assert!(!restricted(""));
        // The real thing, in a process that has given them up.
        if let Ok(o) = Command::new("setpriv")
            .args(["--no-new-privs", "cat", "/proc/self/status"])
            .output()
            && o.status.success()
        {
            assert!(restricted(&String::from_utf8_lossy(&o.stdout)));
        }
    }

    #[test]
    fn a_restricted_program_asks_systemd_for_the_dialog_and_the_helper() {
        assert_eq!(line(&pkexec_from(false)), "pkexec");
        assert_eq!(
            line(&pkexec_from(true)),
            "systemd-run --user --pipe --wait --collect --quiet pkexec"
        );
        let helper = Path::new("/usr/bin/lxpolkit");
        assert_eq!(line(&agent_from(false, helper)), "/usr/bin/lxpolkit");
        let l = line(&agent_from(true, helper));
        assert!(
            l.starts_with("systemd-run --user --collect --quiet "),
            "{l}"
        );
        assert!(l.ends_with(" /usr/bin/lxpolkit"), "{l}");
    }

    #[test]
    fn a_unit_gets_the_session_it_needs() {
        let c = unit_with(
            Path::new("/usr/bin/norse-voice"),
            &["--after-update"],
            |n| (n == "WAYLAND_DISPLAY").then(|| "wayland-1".to_owned()),
        );
        assert_eq!(
            line(&c),
            "systemd-run --user --collect --quiet --setenv=WAYLAND_DISPLAY=wayland-1 \
             /usr/bin/norse-voice --after-update"
        );
    }
}
