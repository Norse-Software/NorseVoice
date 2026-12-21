//! The tray at login, set up by the app itself (D15).
//!
//! Every time the window or the mini window opens, the app makes sure the tray starts at login and
//! runs now, unless the user turned that off in Settings. Nobody has to know about autostart or
//! systemd. The tray itself stays hidden until a microphone is connected (see [`crate::tray`]).
//!
//! How the tray starts at login depends on the session, and RustGuard knows which from the start:
//!
//! * **systemd**: the session runs `graphical-session.target` (GNOME, KDE Plasma, Hyprland with
//!   uwsm, and most others today). The app enables the user units `norse-voiced.service` and
//!   `norse-voice-tray.service` from the package. The packaged autostart file says
//!   `X-systemd-skip=true`, so such a session does not start the tray twice.
//! * **xdg**: no systemd session, but a desktop that runs `/etc/xdg/autostart` (Xfce, MATE, LXDE
//!   and others). The packaged file does the job; turning it off writes the usual user override
//!   with `Hidden=true` to `~/.config/autostart`.
//! * **none**: a session that does neither (a tiling setup without uwsm). The app starts the tray
//!   whenever it opens, and Settings says how to add it to the desktop's own startup.
//!
//! Only one tray runs at a time (a lock in `$XDG_RUNTIME_DIR`), so two ways of starting it never
//! give two icons. Whether the panel can show tray icons at all (a StatusNotifierWatcher on the
//! session bus) is asked once at start too.

use crate::instance::{self, Window};
use norse_rustguard::{Fact, Feature, Guard, Require, Source};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The service's user unit (from the package).
pub const SERVICE_UNIT: &str = "norse-voiced.service";
/// The tray's user unit (from the package).
pub const TRAY_UNIT: &str = "norse-voice-tray.service";
/// The packaged autostart file's name.
pub const DESKTOP_FILE: &str = "norse-voice-tray.desktop";
/// Written to `~/.config/norse-voice/` when the user turns the tray at login off.
const OFF_MARKER: &str = "tray-at-login-off";
/// The first line of the user override this app writes, so it only ever removes its own.
const OVERRIDE_HEAD: &str = "# Written by Norse Voice: the tray is not started at login.";

/// Desktops that run `/etc/xdg/autostart` without systemd (lower case, as in
/// `XDG_CURRENT_DESKTOP`).
const XDG_DESKTOPS: &[&str] = &[
    "gnome",
    "kde",
    "xfce",
    "mate",
    "x-cinnamon",
    "cinnamon",
    "lxde",
    "lxqt",
    "budgie",
    "pantheon",
    "unity",
    "deepin",
    "enlightenment",
];

/// How the tray starts at login in this session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Route {
    /// User units under `graphical-session.target`.
    Systemd,
    /// The packaged `/etc/xdg/autostart` file.
    Xdg,
    /// The session starts nothing by itself.
    #[default]
    None,
}

impl Route {
    /// The value of the RustGuard fact `autostart.route`.
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Systemd => "systemd",
            Route::Xdg => "xdg",
            Route::None => "",
        }
    }
}

/// What the app knows about the tray at login, from the start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// How the tray starts at login here.
    pub route: Route,
    /// It does now.
    pub at_login: bool,
    /// The user turned it off in Settings.
    pub opted_out: bool,
    /// A tray runs now.
    pub tray_running: bool,
    /// The panel can show tray icons. `None`: the session bus could not be asked.
    pub tray_host: Option<bool>,
    /// The desktop, lower case.
    pub desktop: Option<String>,
}

impl Status {
    /// One line for the RustGuard log.
    pub fn describe(&self) -> String {
        format!(
            "route {}, at login {}, turned off {}, tray running {}, panel tray {}",
            match self.route {
                Route::None => "none",
                r => r.as_str(),
            },
            self.at_login,
            self.opted_out,
            self.tray_running,
            match self.tray_host {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            }
        )
    }
}

/// Picks the route from what the session offers.
pub fn route_for(
    systemd_session: bool,
    tray_unit: bool,
    desktop: Option<&str>,
    xdg_file: bool,
) -> Route {
    if systemd_session && tray_unit {
        Route::Systemd
    } else if xdg_file && desktop.is_some_and(|d| XDG_DESKTOPS.contains(&d)) {
        Route::Xdg
    } else {
        Route::None
    }
}

/// `~/.config` (or `$XDG_CONFIG_HOME`).
fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// The packaged autostart file, found in `$XDG_CONFIG_DIRS` (default `/etc/xdg`).
fn packaged_desktop_file() -> Option<PathBuf> {
    let dirs = std::env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    dirs.split(':')
        .map(|d| Path::new(d).join("autostart").join(DESKTOP_FILE))
        .find(|p| p.is_file())
}

/// Runs `systemctl --user` with `args`; its trimmed output, or `None` when it could not run.
fn systemctl(args: &[&str]) -> Option<(bool, String)> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    ))
}

/// The unit's enablement (`enabled`, `disabled`, ...), `None` when it is not installed.
fn unit_state(unit: &str) -> Option<String> {
    let (_, out) = systemctl(&["is-enabled", unit])?;
    (!out.is_empty() && out != "not-found").then_some(out)
}

/// True when the user override written by this app hides the tray at `path`.
fn override_hides(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| {
        t.lines()
            .any(|l| l.trim().eq_ignore_ascii_case("Hidden=true"))
    })
}

/// The text of the override that hides the tray at login.
pub fn override_text() -> String {
    format!(
        "{OVERRIDE_HEAD}\n[Desktop Entry]\nType=Application\nName=Norse Voice (tray)\nHidden=true\n"
    )
}

/// Asks the session bus whether a panel shows tray icons.
fn tray_host() -> Option<bool> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).ok()?;
    let name = zbus::names::BusName::try_from("org.kde.StatusNotifierWatcher").ok()?;
    dbus.name_has_owner(name).ok()
}

/// Looks at the session as it is now. Changes nothing.
pub fn probe(desktop: Option<String>) -> Status {
    let opted_out = config_home().is_some_and(|c| c.join("norse-voice").join(OFF_MARKER).exists());
    let systemd_session = systemctl(&["is-active", "graphical-session.target"])
        .is_some_and(|(_, out)| out == "active");
    let tray_unit = unit_state(TRAY_UNIT);
    let route = route_for(
        systemd_session,
        tray_unit.is_some(),
        desktop.as_deref(),
        packaged_desktop_file().is_some(),
    );
    let at_login = match route {
        Route::Systemd => tray_unit.as_deref() == Some("enabled"),
        Route::Xdg => {
            !config_home().is_some_and(|c| override_hides(&c.join("autostart").join(DESKTOP_FILE)))
        }
        Route::None => false,
    };
    Status {
        route,
        at_login,
        opted_out,
        tray_running: instance::lock_path(Window::Tray).is_some_and(|p| instance::running_at(&p)),
        tray_host: tray_host(),
        desktop,
    }
}

/// Makes the tray start at login and run now, unless the user turned it off. Returns what was
/// done, for the log. Runs on a thread of its own: it may wait for systemd.
pub fn ensure(status: &Status) -> Vec<String> {
    let mut done = Vec::new();
    if status.opted_out {
        return done;
    }
    match status.route {
        Route::Systemd if !status.at_login => {
            if systemctl(&["enable", "--now", SERVICE_UNIT, TRAY_UNIT]).is_some_and(|(ok, _)| ok) {
                done.push(format!("enabled {SERVICE_UNIT} and {TRAY_UNIT}"));
            }
        }
        Route::Systemd if !status.tray_running => {
            if systemctl(&["start", TRAY_UNIT]).is_some_and(|(ok, _)| ok) {
                done.push(format!("started {TRAY_UNIT}"));
            }
        }
        Route::Systemd => {}
        Route::Xdg | Route::None if !status.tray_running => {
            if instance::open(Window::Tray).is_ok() {
                done.push("started the tray".into());
            }
        }
        Route::Xdg | Route::None => {}
    }
    done
}

/// Turns the tray at login on or off (Settings). On also starts it now; off stops it at once when
/// systemd runs it, otherwise from the next login.
pub fn set_at_login(on: bool, status: &Status) -> Result<(), String> {
    let config = config_home().ok_or("no home folder")?;
    let marker = config.join("norse-voice").join(OFF_MARKER);
    let user_file = config.join("autostart").join(DESKTOP_FILE);
    if on {
        let _ = std::fs::remove_file(&marker);
        // Only our own override is removed; one the user wrote is theirs.
        if std::fs::read_to_string(&user_file).is_ok_and(|t| t.starts_with(OVERRIDE_HEAD)) {
            std::fs::remove_file(&user_file).map_err(|e| e.to_string())?;
        }
        let mut s = status.clone();
        s.opted_out = false;
        s.at_login = status.route == Route::Xdg;
        let done = ensure(&s);
        // Say yes only to what is true: a session that starts nothing by itself, or a systemd
        // that refused to enable the unit, does not start the tray at login.
        return match status.route {
            Route::None => Err(
                "This session cannot start the tray at login by itself. The tray \
                                is started now; start it from your session's autostart to have \
                                it at login"
                    .into(),
            ),
            Route::Systemd
                if !status.at_login && !done.iter().any(|d| d.starts_with("enabled")) =>
            {
                Err(format!(
                    "systemd did not turn on {TRAY_UNIT}, so the tray does not start at login"
                ))
            }
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(marker.parent().unwrap_or(&config)).map_err(|e| e.to_string())?;
    std::fs::write(
        &marker,
        "The tray is not started at login. Turn it on in Settings.\n",
    )
    .map_err(|e| e.to_string())?;
    match status.route {
        Route::Systemd => match systemctl(&["disable", "--now", TRAY_UNIT]) {
            Some((true, _)) => Ok(()),
            _ => Err(format!("systemd did not turn off {TRAY_UNIT}")),
        },
        Route::Xdg => {
            std::fs::create_dir_all(user_file.parent().unwrap_or(&config))
                .map_err(|e| e.to_string())?;
            std::fs::write(&user_file, override_text()).map_err(|e| e.to_string())
        }
        Route::None => Ok(()),
    }
}

/// Tells RustGuard what the app found, and registers the features that depend on it.
pub fn report(guard: &Guard, status: &Status) -> [Feature; 2] {
    let at_login = guard
        .feature(
            "tray.at-login",
            "Starts the tray at login, hidden until a microphone is connected",
        )
        .requires(
            Require::fact("autostart.route")
                .because("this session starts no programs at login by itself"),
        )
        .register();
    let icon = guard
        .feature(
            "tray.icon",
            "Shows the tray icon while a microphone is connected",
        )
        .requires(
            Require::fact("tray.host").because("the panel has no tray area (StatusNotifierItem)"),
        )
        .register();
    let mut facts = vec![Fact {
        key: "autostart.route",
        value: status.route.as_str().into(),
        source: Source::Probe,
    }];
    if let Some(h) = status.tray_host {
        facts.push(Fact {
            key: "tray.host",
            value: if h { "yes" } else { "no" }.into(),
            source: Source::Probe,
        });
    }
    guard.add_facts(facts);
    guard.note("tray.probe", status.describe());
    [at_login, icon]
}

/// Probes, reports to RustGuard, and sets things right on a thread of its own. Returns at once
/// with what was found.
pub fn startup(guard: &Guard, desktop: Option<String>) -> (Status, [Feature; 2]) {
    let status = probe(desktop);
    let features = report(guard, &status);
    let s = status.clone();
    let g = guard.clone();
    let _ = std::thread::Builder::new()
        .name("nv-autostart".into())
        .spawn(move || {
            for d in ensure(&s) {
                g.note("tray.autostart", d);
            }
        });
    (status, features)
}

#[cfg(test)]
mod tests {
    use super::*;
    use norse_rustguard::GuardBuilder;

    #[test]
    fn the_route_follows_the_session() {
        assert_eq!(
            route_for(true, true, Some("hyprland"), true),
            Route::Systemd
        );
        assert_eq!(route_for(true, true, None, false), Route::Systemd);
        // A systemd session without our unit: the autostart file, where the desktop reads it.
        assert_eq!(route_for(true, false, Some("xfce"), true), Route::Xdg);
        assert_eq!(route_for(false, false, Some("mate"), true), Route::Xdg);
        // Hyprland without uwsm reads no autostart files.
        assert_eq!(route_for(false, false, Some("hyprland"), true), Route::None);
        assert_eq!(route_for(false, false, Some("xfce"), false), Route::None);
        assert_eq!(route_for(false, true, None, true), Route::None);
    }

    #[test]
    fn the_override_hides_the_tray_and_is_recognised_as_ours() {
        let dir = crate::watch::testdir::TempDir::new("autostart");
        let p = dir.path().join(DESKTOP_FILE);
        assert!(!override_hides(&p));
        std::fs::write(&p, override_text()).unwrap();
        assert!(override_hides(&p));
        assert!(override_text().starts_with(OVERRIDE_HEAD));
        assert!(override_text().contains("[Desktop Entry]"));
    }

    #[test]
    fn rustguard_knows_the_route_and_the_panel() {
        let fake = norse_rustguard::testkit::FakeSystem::new();
        let guard = GuardBuilder::new("nv-autostart-test")
            .testkit(&fake)
            .start_detached();
        let good = Status {
            route: Route::Systemd,
            tray_host: Some(true),
            ..Status::default()
        };
        let [login, icon] = report(&guard, &good);
        assert!(login.is_enabled() && icon.is_enabled());
        assert_eq!(
            &*guard.get_fact("autostart.route").unwrap().value,
            "systemd"
        );

        let fake = norse_rustguard::testkit::FakeSystem::new();
        let guard = GuardBuilder::new("nv-autostart-test-2")
            .testkit(&fake)
            .start_detached();
        let bare = Status {
            route: Route::None,
            tray_host: Some(false),
            ..Status::default()
        };
        let [login, icon] = report(&guard, &bare);
        assert!(!login.is_enabled());
        assert!(!icon.is_enabled());
        assert!(
            icon.reason().unwrap().contains("no tray area"),
            "{:?}",
            icon.reason()
        );
    }

    #[test]
    fn nothing_is_done_when_turned_off() {
        let s = Status {
            route: Route::Systemd,
            opted_out: true,
            ..Status::default()
        };
        assert!(ensure(&s).is_empty());
        let s = Status {
            route: Route::None,
            opted_out: false,
            tray_running: true,
            ..Status::default()
        };
        assert!(ensure(&s).is_empty(), "a running tray is left alone");
    }
}
