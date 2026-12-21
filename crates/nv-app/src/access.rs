//! Access to the microphones without a terminal (D14).
//!
//! A user may only open a device's control node (`/dev/hidrawN`) when the udev rule
//! `70-norse-voice.rules` gives the logged-in user access (`uaccess`). The packages install it.
//! When it is missing (a build from source, a tarball), the app offers one button: the system's
//! own password dialog (polkit, through `pkexec`) asks once, and a fixed script installs the rule
//! that is built into this program, reloads udev and applies it to the hidraw nodes. Then the app
//! asks the service to look at the devices again.
//!
//! What runs as root is only [`SCRIPT`], a constant. The rule goes in on standard input, straight
//! from this process (never through a file another program could swap), is capped at
//! [`MAX_RULE`] bytes, and is read back afterwards. Nothing is sent to any device here.
//!
//! A window opened from the tray cannot use `pkexec` itself; [`outside`] says why and how both the
//! dialog and a password helper are started then.

use nv_update::outside;
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;

/// The rule the packages install, built into the program.
pub const RULE: &str = include_str!("../../../packaging/files/70-norse-voice.rules");

/// Where the button installs it (the place for rules an administrator adds).
pub const RULE_PATH: &str = "/etc/udev/rules.d/70-norse-voice.rules";

/// Where the packages install it.
pub const PACKAGE_RULE_PATH: &str = "/usr/lib/udev/rules.d/70-norse-voice.rules";

/// More than the rule ever needs; the script stops reading there.
pub const MAX_RULE: usize = 8192;

/// The only thing that runs as root. It writes standard input to a temporary file next to the
/// rule, moves it into place in one step, reloads udev, applies the rules to hidraw nodes again
/// (a `change` event, which also applies `uaccess`), and waits for udev to finish.
pub const SCRIPT: &str = "set -eu
umask 022
d=/etc/udev/rules.d
mkdir -p \"$d\"
t=$(mktemp \"$d/.norse-voice.XXXXXX\")
trap 'rm -f \"$t\"' EXIT
head -c 8192 > \"$t\"
chmod 0644 \"$t\"
mv -f \"$t\" \"$d/70-norse-voice.rules\"
trap - EXIT
udevadm control --reload
udevadm trigger --action=change --subsystem-match=hidraw
udevadm settle --timeout=10
";

/// The commands for doing the same by hand (shown when the dialog cannot be used).
pub const BY_HAND: &str =
    "norse-voice --udev-rule | sudo tee /etc/udev/rules.d/70-norse-voice.rules
sudo udevadm control --reload
sudo udevadm trigger --action=change --subsystem-match=hidraw";

/// Starts `agent` in the background (it keeps running for the session, as it would have if the
/// desktop had started it), gives it a moment to register, then [`install`]s.
pub fn start_agent_and_install(agent: &Path) -> Result<(), SetupError> {
    start_agent(agent).map_err(|e| SetupError::Failed(format!("{}: {e}", agent.display())))?;
    install()
}

fn start_agent(agent: &Path) -> std::io::Result<()> {
    outside::agent(agent)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::sleep(std::time::Duration::from_millis(1500));
    Ok(())
}

/// Starts an installed polkit agent when none runs, so `pkexec` can show its dialog. Blocks.
pub fn start_agent_if_none() {
    if let Some((_, agent)) = crate::polkit::probe().to_start {
        let _ = start_agent(&agent);
    }
}

/// Is the rule in place (from a package, or from this button)?
pub fn rule_installed() -> bool {
    rule_installed_in(&[Path::new(RULE_PATH), Path::new(PACKAGE_RULE_PATH)])
}

fn rule_installed_in(paths: &[&Path]) -> bool {
    paths
        .iter()
        .any(|p| std::fs::read_to_string(p).is_ok_and(|text| text == RULE))
}

/// Why setting up access did not work. The text is for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// The person closed the password dialog.
    Cancelled,
    /// There is no `pkexec` on this system.
    NoPkexec,
    /// `pkexec` could not ask (no polkit authentication agent runs in this session).
    NoAgent,
    /// The script failed; the text is what it said.
    Failed(String),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetupError::Cancelled => {
                f.write_str("the password dialog was closed, so nothing was changed")
            }
            SetupError::NoPkexec => f.write_str(
                "this system has no pkexec (polkit), so Voice cannot ask for your password itself",
            ),
            SetupError::NoAgent => f.write_str(
                "the system could not show its password dialog, because no password helper \
                 (polkit agent) is running in this session",
            ),
            SetupError::Failed(e) => write!(f, "installing the rule failed: {e}"),
        }
    }
}

/// What came back from running the script as root.
pub struct Outcome {
    /// The exit code, `None` when killed by a signal.
    pub code: Option<i32>,
    /// What it wrote to standard error.
    pub stderr: String,
}

/// Runs [`SCRIPT`] through `pkexec` with `rule` on standard input. Blocks until the person has
/// answered the dialog and udev is done: call it from a thread, never from the window's.
pub fn run_pkexec(rule: &str) -> std::io::Result<Outcome> {
    let mut child = outside::pkexec()
        .args(["/bin/sh", "-c", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // A closed pipe (the dialog was closed before reading) is answered by the exit code.
        let _ = stdin.write_all(rule.as_bytes());
    }
    let out = child.wait_with_output()?;
    Ok(Outcome {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    })
}

/// Installs [`RULE`] with `run` (in the app: [`run_pkexec`]) and checks the result with
/// `installed` (in the app: [`rule_installed`]).
pub fn install_with(
    run: impl FnOnce(&str) -> std::io::Result<Outcome>,
    installed: impl FnOnce() -> bool,
) -> Result<(), SetupError> {
    debug_assert!(RULE.len() <= MAX_RULE);
    let outcome = match run(RULE) {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(SetupError::NoPkexec),
        Err(e) => return Err(SetupError::Failed(e.to_string())),
    };
    match outcome.code {
        Some(0) => {}
        // pkexec: 126 the dialog was dismissed or the person is not allowed, 127 it could not ask.
        Some(126) => return Err(SetupError::Cancelled),
        Some(127) => return Err(SetupError::NoAgent),
        Some(code) => {
            return Err(SetupError::Failed(if outcome.stderr.is_empty() {
                format!("exit code {code}")
            } else {
                outcome.stderr
            }));
        }
        None => return Err(SetupError::Failed("stopped by a signal".into())),
    }
    if installed() {
        Ok(())
    } else {
        Err(SetupError::Failed(format!(
            "{RULE_PATH} does not have the expected content afterwards"
        )))
    }
}

/// [`install_with`] the real way.
pub fn install() -> Result<(), SetupError> {
    install_with(run_pkexec, rule_installed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(code: Option<i32>, stderr: &str) -> impl FnOnce(&str) -> std::io::Result<Outcome> {
        let stderr = stderr.to_owned();
        move |rule| {
            assert_eq!(rule, RULE, "only the built-in rule is ever sent");
            Ok(Outcome { code, stderr })
        }
    }

    #[test]
    fn the_rule_is_the_packaged_one_and_covers_exactly_our_devices() {
        assert!(RULE.len() < MAX_RULE);
        let lines: Vec<_> = RULE
            .lines()
            .filter(|l| !l.trim_start().starts_with('#') && !l.trim().is_empty())
            .collect();
        let access: Vec<_> = lines.iter().filter(|l| l.contains("uaccess")).collect();
        assert_eq!(access.len(), 3, "{access:?}");
        for l in &access {
            assert!(
                l.starts_with("SUBSYSTEM==\"hidraw\""),
                "only hidraw nodes: {l}"
            );
            assert!(l.contains("ATTRS{idVendor}==\"19f7\""));
        }
        assert!(access.iter().any(|l| l.contains("\"004a\"")));
        assert!(access.iter().any(|l| l.contains("\"006a\"")));
        assert!(access.iter().any(|l| l.contains("\"0035\"")));
        assert!(
            lines.iter().all(|l| !l.contains("004b")),
            "never the bootloader"
        );
        assert!(
            lines.iter().all(|l| !l.contains("RUN")),
            "the rule runs nothing"
        );
    }

    #[test]
    fn the_root_script_is_fixed_and_reads_the_rule_from_standard_input_only() {
        assert!(SCRIPT.contains("head -c 8192"));
        assert_eq!(MAX_RULE, 8192);
        assert!(SCRIPT.contains("70-norse-voice.rules"));
        // Nothing of the caller's ends up in the command line: no format arguments, no `$1`.
        assert!(!SCRIPT.contains("$1") && !SCRIPT.contains("$@"));
        // `systemd-run` would put its own values in these (see `outside`).
        assert!(!SCRIPT.contains("${") && !SCRIPT.contains("$$") && !SCRIPT.contains('%'));
    }

    #[test]
    fn exit_codes_become_plain_answers() {
        assert_eq!(install_with(ran(Some(0), ""), || true), Ok(()));
        assert_eq!(
            install_with(ran(Some(126), ""), || true),
            Err(SetupError::Cancelled)
        );
        assert_eq!(
            install_with(ran(Some(127), ""), || true),
            Err(SetupError::NoAgent)
        );
        assert_eq!(
            install_with(ran(Some(1), "udevadm: not found"), || true),
            Err(SetupError::Failed("udevadm: not found".into()))
        );
        assert!(matches!(
            install_with(ran(Some(0), ""), || false),
            Err(SetupError::Failed(_))
        ));
        assert_eq!(
            install_with(
                |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                || true
            ),
            Err(SetupError::NoPkexec)
        );
        assert!(SetupError::NoAgent.to_string().contains("password helper"));
    }

    #[test]
    fn an_installed_rule_is_recognised_only_with_the_same_content() {
        let dir = tempfile_dir();
        let good = dir.join("good.rules");
        let old = dir.join("old.rules");
        std::fs::write(&good, RULE).unwrap();
        std::fs::write(&old, "# an older rule\n").unwrap();
        assert!(rule_installed_in(&[&old, &good]));
        assert!(!rule_installed_in(&[&old]));
        assert!(!rule_installed_in(&[&dir.join("missing")]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fresh folder under the system's temp folder (no extra dependency for one test).
    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nv-app-access-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
