//! End-to-end checks for the soundboard honesty pass (night of 19 Dec 2026), with the real
//! `norse-voiced` and `norse-voice-ctl` binaries and the fake audio engine. No audio hardware.
//!
//! * F40: when the app's connection ends, the soundboard surface and playback lease it held are
//!   released, so the engine is back to zero at rest.
//! * F39 and F47: `norse-voice-ctl soundboard retry` exists and works; `--virtual on` is refused.

mod common;

use common::{Temp, binary};
use nv_ipc::{Client, Request, Response};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

fn eventually(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ok()
}

fn start(temp: &Temp) -> Option<(common::Daemon, PathBuf)> {
    let daemon_bin = binary("norse-voiced")?;
    let engine_bin = binary("norse-voice-engine")?;
    let ctl_bin = binary("norse-voice-ctl")?;
    let args: [&OsStr; 3] = [
        OsStr::new("--engine"),
        engine_bin.as_os_str(),
        OsStr::new("--audio-fake"),
    ];
    let mut extra: Vec<&OsStr> = args.to_vec();
    extra.push(OsStr::new("signal=silence,channels=2"));
    Some((
        common::Daemon::start_with(&daemon_bin, temp, &extra),
        ctl_bin,
    ))
}

fn status(client: &mut Client) -> nv_ipc::SoundboardStatus {
    match client.call(&Request::SoundboardStatus).unwrap() {
        Response::SoundboardStatus { status } => status,
        other => panic!("expected SoundboardStatus, got {other:?}"),
    }
}

fn engine_running(client: &mut Client) -> bool {
    match client.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status.running,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

#[test]
fn f40_closing_the_app_connection_releases_the_lease_and_the_engine() {
    let temp = Temp::new();
    let Some((daemon, _ctl)) = start(&temp) else {
        return;
    };
    let mut watcher = Client::connect_to(&daemon.socket, "cli").unwrap();
    assert!(!engine_running(&mut watcher), "zero at rest to begin with");

    {
        let mut app = Client::connect_to(&daemon.socket, "gui").unwrap();
        let Response::SoundboardStatus { status: open } = app
            .call(&Request::SoundboardOpenSurface {
                open: true,
                surface: Some("tab".into()),
            })
            .unwrap()
        else {
            panic!("expected SoundboardStatus");
        };
        assert!(open.surface_open && open.lease_active);
        assert!(engine_running(&mut watcher));
        // The app is closed here without ever sending "closed".
    }

    assert!(
        eventually(Duration::from_secs(15), || {
            let st = status(&mut watcher);
            !st.surface_open && !st.lease_active
        }),
        "the surface and lease must be released after the app is gone"
    );
    assert!(
        eventually(Duration::from_secs(10), || !engine_running(&mut watcher)),
        "the engine must stop when nothing needs it"
    );
}

#[test]
fn soundboard_retry_exists_and_virtual_on_is_refused() {
    let temp = Temp::new();
    let Some((daemon, ctl)) = start(&temp) else {
        return;
    };
    let run = |args: &[&str]| {
        let mut c = Command::new(&ctl);
        c.arg("--socket").arg(&daemon.socket).args(args);
        temp.apply_env(&mut c);
        c.output().expect("run norse-voice-ctl")
    };
    let retry = run(&["soundboard", "retry"]);
    let out = String::from_utf8_lossy(&retry.stdout).into_owned();
    assert!(retry.status.success(), "retry failed: {retry:?}");
    assert!(out.contains("soundboard is on again"), "{out}");

    let virt = run(&["soundboard", "level", "--virtual", "on"]);
    assert!(!virt.status.success(), "--virtual on must be refused");
    let err = String::from_utf8_lossy(&virt.stderr).into_owned();
    assert!(err.contains("Norse Voice Mix is off"), "{err}");
}
