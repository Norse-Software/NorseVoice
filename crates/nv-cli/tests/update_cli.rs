//! `norse-voice-ctl update` from end to end: the real program, a made-up GitHub on 127.0.0.1, the
//! real root helper started directly (never `pkexec`), and a stand-in package manager. The helper
//! is the debug build beside this one (`cargo build --workspace --bins`).
#![cfg(debug_assertions)]

#[path = "../../nv-update/tests/common/mod.rs"]
mod common;

use common::{Key, Manager, NEW, Release, Server, package};
use nv_update::hooks;
use nv_update::package::Format;
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};

const CTL: &str = env!("CARGO_BIN_EXE_norse-voice-ctl");

fn ctl(m: &Manager, args: &[&str], env: &[(&str, String)]) -> Output {
    let home = m.dir.path().join("home");
    Command::new(CTL)
        .args(["--socket", home.join("none.sock").to_str().unwrap()])
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The environment that points a debug build at the made-up GitHub and the stand-ins.
fn env(s: &Server, m: &Manager, key: &Key) -> Vec<(&'static str, String)> {
    let mut env = m.hooks(key, package(Format::Deb, true));
    env.push((hooks::FEED, s.feed()));
    let helper = Path::new(CTL).with_file_name("norse-voice-update-helper");
    assert!(helper.exists(), "run cargo build --workspace --bins first");
    env.push((hooks::HELPER, helper.display().to_string()));
    env
}

/// The version this program has cannot be set from outside, so the release is newer than any.
const LATEST: &str = NEW;

#[test]
fn check_says_what_is_new_and_changes_nothing() {
    let (s, m, key) = (Server::start(), Manager::new(), Key::new(5));
    s.publish(&Release::new(LATEST, &key));
    let env = env(&s, &m, &key);
    let o = ctl(&m, &["update", "check"], &env);
    let said = text(&o.stdout);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(
        said.contains(&format!("Norse Voice {LATEST} is available.")),
        "{said}"
    );
    assert!(said.contains("Better sound") && said.contains("/releases/tag/v99.1.2-alpha"));
    assert!(said.contains("update install"), "{said}");
    let o = ctl(&m, &["update", "check", "--json"], &env);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["latest"], LATEST);
    assert_eq!(
        (&v["update_available"], &v["can_install"]),
        (&true.into(), &true.into())
    );
    assert!(!m.ran());
    // The result is remembered for the window and the tray.
    let state = m.read("home/state/norse-voice/updates.toml");
    assert!(state.contains(LATEST), "{state}");
}

#[test]
fn install_goes_the_whole_way_with_both_packages() {
    let (s, m, key) = (Server::start(), Manager::new(), Key::new(5));
    s.publish(&Release::new(LATEST, &key));
    let o = ctl(&m, &["update", "install"], &env(&s, &m, &key));
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("is installed"));
    let log = m.read("log");
    assert!(
        log.contains("/job/norse-voice-99.1.2-alpha-x86_64.deb"),
        "{log}"
    );
    assert!(log.contains("/job/norse-voice-enhance-99.1.2-alpha-x86_64.deb"));
    assert!(m.is_clean());
}

#[test]
fn install_is_refused_for_a_bad_release_and_when_offline() {
    let (s, m, key) = (Server::start(), Manager::new(), Key::new(5));
    s.publish(&Release::new(LATEST, &Key::new(6)));
    let mut env = env(&s, &m, &key);
    let o = ctl(&m, &["update", "install"], &env);
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("not signed by Norse Software"));
    s.publish(&Release::new("0.0.0", &key));
    let o = ctl(&m, &["update", "install"], &env);
    assert!(text(&o.stdout).contains("is the newest version"));
    for e in &mut env {
        if e.0 == hooks::FEED {
            e.1 = "http://127.0.0.1:1/repos/x/y".into();
        }
    }
    let o = ctl(&m, &["update", "check"], &env);
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("Couldn't reach GitHub"));
    assert!(!m.ran());
}

#[test]
fn install_is_refused_while_a_recording_is_open() {
    let (s, m, key) = (Server::start(), Manager::new(), Key::new(5));
    s.publish(&Release::new(LATEST, &key));
    // A service that says a take is paused.
    std::fs::create_dir_all(m.dir.path().join("home")).unwrap();
    let l = UnixListener::bind(m.dir.path().join("home/none.sock")).unwrap();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut w = BufWriter::new(c);
            while let Ok(Some(req)) = nv_ipc::recv::<nv_ipc::Request>(&mut r) {
                let answer = match req {
                    nv_ipc::Request::Hello { .. } => nv_ipc::Response::Hello {
                        version: nv_ipc::VERSION,
                        experimental: Default::default(),
                    },
                    _ => nv_ipc::Response::StudioStatus {
                        status: nv_ipc::StudioStatus {
                            state: nv_ipc::StudioTransportState::Paused,
                            ..Default::default()
                        },
                    },
                };
                nv_ipc::send(&mut w, &answer).unwrap();
            }
        }
    });
    let before = s.requests();
    let o = ctl(&m, &["update", "install"], &env(&s, &m, &key));
    assert!(!o.status.success());
    let said = text(&o.stderr);
    assert!(said.contains("A recording is open"), "{said}");
    assert_eq!(s.requests(), before + 1, "nothing was downloaded");
    assert!(!m.ran());
}

#[test]
fn wrong_words_are_explained() {
    let m = Manager::new();
    for args in [
        &["update"][..],
        &["update", "now"],
        &["update", "check", "x"],
    ] {
        let o = ctl(&m, args, &[]);
        assert!(!o.status.success());
        assert!(text(&o.stderr).contains("<check|install>"), "{args:?}");
    }
}
