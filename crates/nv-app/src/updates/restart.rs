//! "Restart Norse Voice" after an update.
//!
//! The old window starts the new program as `norse-voice --after-update` and closes. That program
//! restarts the service and the tray, waits for the old window to be gone and becomes the new
//! window. With a systemd session it is started through `systemd-run --user`: a window opened from
//! the tray lives inside the tray's unit, and restarting that unit would end it.

use crate::instance::{self, Window};
use nv_update::{detect, outside, recording};
use rustix::process::{Pid, Signal, kill_process};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The hidden option of the program that takes over.
pub const OPTION: &str = "--after-update";

/// The user services of the packages.
const UNITS: [&str; 2] = ["norse-voiced.service", "norse-voice-tray.service"];

/// A systemd session of this person runs.
fn has_systemd() -> bool {
    std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(&d).join("systemd").is_dir())
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// Starts the new program. The caller has made sure no recording is open, and closes its window
/// when this is `Ok`.
pub fn start() -> Result<(), String> {
    let program = detect::running_program().ok_or("this program's own path is not known")?;
    if has_systemd()
        && quiet(&mut outside::unit(&program, &[OPTION]))
            .status()
            .is_ok_and(|s| s.success())
    {
        return Ok(());
    }
    use std::os::unix::process::CommandExt;
    quiet(Command::new(&program).arg(OPTION).process_group(0))
        .spawn()
        .map(drop)
        .map_err(|e| {
            format!(
                "The new version could not be started ({e}). Close Norse Voice and open it again."
            )
        })
}

/// An own program that still runs from a file the update replaced.
#[derive(Debug, PartialEq, Eq)]
struct Old {
    pid: i32,
    program: PathBuf,
    tray: bool,
}

/// The service and the tray that still run the old version, found by their replaced program file
/// in `proc_root`. Only processes of user `uid`.
fn old_programs(proc_root: &Path, uid: u32) -> Vec<Old> {
    use std::os::unix::fs::MetadataExt;
    let mut out: Vec<Old> = std::fs::read_dir(proc_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            if e.metadata().ok()?.uid() != uid {
                return None;
            }
            let exe = std::fs::read_link(e.path().join("exe")).ok()?;
            let program = PathBuf::from(exe.to_str()?.strip_suffix(" (deleted)")?);
            let tray = match program.file_name()?.to_str()? {
                "norse-voiced" => false,
                "norse-voice" => {
                    let args = std::fs::read(e.path().join("cmdline")).ok()?;
                    // A window is left to close by itself.
                    args.split(|b| *b == 0)
                        .any(|a| a == b"--tray")
                        .then_some(true)?
                }
                _ => return None,
            };
            Some(Old { pid, program, tray })
        })
        .collect();
    // The service first, so the new tray finds it.
    out.sort_by_key(|o| (o.tray, o.pid));
    out
}

fn wait_until(limit: Duration, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() && start.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// In the new program: restarts the service and the tray, then waits for the old window to close.
/// Leaves everything alone when a recording was started in the meantime.
pub fn take_over() {
    // A service that does not understand this version is one to restart.
    if !matches!(recording::is_open(None), Ok(true)) {
        if has_systemd() {
            let systemctl = |args: &[&str]| {
                let _ = quiet(Command::new("systemctl").arg("--user").args(args)).status();
            };
            systemctl(&["daemon-reload"]);
            for unit in UNITS {
                systemctl(&["try-restart", unit]);
            }
        }
        // Those that no unit runs (another session starter, or started by hand).
        let proc = Path::new("/proc");
        for old in old_programs(proc, rustix::process::getuid().as_raw()) {
            let Some(pid) = Pid::from_raw(old.pid) else {
                continue;
            };
            if kill_process(pid, Signal::TERM).is_err() {
                continue;
            }
            let gone = proc.join(old.pid.to_string());
            wait_until(Duration::from_secs(5), || !gone.exists());
            use std::os::unix::process::CommandExt;
            let mut new = Command::new(&old.program);
            if old.tray {
                new.arg("--tray");
            }
            let _ = quiet(new.process_group(0)).spawn();
        }
    }
    if let Some(lock) = instance::lock_path(Window::Main) {
        wait_until(Duration::from_secs(3), || !instance::running_at(&lock));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::testdir::TempDir;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn only_the_replaced_service_and_tray_are_restarted() {
        let tmp = TempDir::new("proc");
        let add = |pid: &str, exe: &str, args: &str| {
            let d = tmp.path().join(pid);
            std::fs::create_dir(&d).unwrap();
            symlink(exe, d.join("exe")).unwrap();
            std::fs::write(d.join("cmdline"), args).unwrap();
        };
        add(
            "20",
            "/usr/bin/norse-voice (deleted)",
            "norse-voice\0--tray\0",
        );
        add("30", "/usr/bin/norse-voiced (deleted)", "norse-voiced\0");
        add("40", "/usr/bin/norse-voice (deleted)", "norse-voice\0");
        add("50", "/usr/bin/norse-voiced", "norse-voiced\0");
        add("60", "/usr/bin/other (deleted)", "other\0--tray\0");
        add("self", "/usr/bin/norse-voiced (deleted)", "x\0");
        let uid = std::fs::metadata(tmp.path()).unwrap().uid();
        let old = |pid, program: &str, tray| Old {
            pid,
            program: program.into(),
            tray,
        };
        assert_eq!(
            old_programs(tmp.path(), uid),
            [
                old(30, "/usr/bin/norse-voiced", false),
                old(20, "/usr/bin/norse-voice", true)
            ]
        );
        assert_eq!(old_programs(tmp.path(), uid + 1), []);
    }
}
