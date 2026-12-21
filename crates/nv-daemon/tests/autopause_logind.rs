//! End-to-end integration test for `norse-voiced` + `norse-voice-engine --audio-fake` +
//! `org.freedesktop.login1.Manager` on a private `dbus-daemon`.
//!
//! Verifies:
//! * Zero engine processes, zero `nv-engine`/`nv-sleep` threads, and zero D-Bus inhibitors at idle.
//! * `StudioStart` / `StudioPause` / `StudioResume` / `StudioStop` / `StudioContinueTake` /
//!   `StudioRecordMarker` drive `norse-voice-engine` and hold a recording lease.
//! * `PrepareForSleep(true)` pauses the engine recording, syncs WAV + `take.toml`, emits
//!   `StudioTransportChanged` with `PauseOrigin::Auto`, and drops the inhibitor FD immediately.
//! * Stopping returns all threads and child processes to zero at idle.

use nv_ipc::{
    Client, Event, PauseOrigin, PendingState, Request, Response, ResumeMode, StudioCaller,
    StudioMarkerKind, StudioTransportState,
};
use nv_record::{Journal, TakeState};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DAEMON_BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

fn find_engine() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1) {
            for candidate in [
                dir.join(nv_audio::ENGINE_BINARY),
                dir.join("debug").join(nv_audio::ENGINE_BINARY),
                dir.join("release").join(nv_audio::ENGINE_BINARY),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(t) = std::env::var_os("CARGO_TARGET_DIR") {
        let t = PathBuf::from(t);
        for candidate in [
            t.join("debug").join(nv_audio::ENGINE_BINARY),
            t.join("release").join(nv_audio::ENGINE_BINARY),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct InhibitRecord {
    peer_read: Arc<Mutex<Option<std::io::PipeReader>>>,
}

impl InhibitRecord {
    fn is_held(&self) -> bool {
        let mut guard = self.peer_read.lock().unwrap();
        let Some(reader) = guard.as_mut() else {
            return false;
        };
        let mut pfd = [rustix::event::PollFd::new(
            &*reader,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut pfd, Some(&rustix::time::Timespec::default())) {
            Ok(_) => !pfd[0].revents().contains(rustix::event::PollFlags::HUP),
            Err(_) => false,
        }
    }
}

struct FakeLogind {
    inhibits: Arc<Mutex<Vec<InhibitRecord>>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogind {
    fn inhibit(
        &mut self,
        _what: String,
        _who: String,
        _why: String,
        _mode: String,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let (reader, writer) =
            std::io::pipe().map_err(|e| zbus::fdo::Error::Failed(format!("pipe failed: {e}")))?;
        self.inhibits.lock().unwrap().push(InhibitRecord {
            peer_read: Arc::new(Mutex::new(Some(reader))),
        });
        Ok(zbus::zvariant::OwnedFd::from(OwnedFd::from(writer)))
    }

    #[zbus(signal)]
    async fn prepare_for_sleep(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        start: bool,
    ) -> zbus::Result<()>;
}

struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    fn start(dir: &Path) -> Option<Self> {
        let address = format!("unix:path={}", dir.join("dbus.sock").display());
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--address"])
            .arg(&address)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut bus = Self { child, address };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("dbus.sock").exists() {
            assert!(
                Instant::now() < deadline,
                "private dbus-daemon did not start"
            );
            if bus.child.try_wait().unwrap().is_some() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Some(bus)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("norse-voiced did not start listening");
    }

    fn client(&self, name: &str) -> Client {
        Client::connect_to(&self.socket, name).unwrap()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn children_of(pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head.split_once('(').map(|x| x.1).unwrap_or("").to_owned();
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            found.push((child, comm));
        }
    }
    found
}

fn threads_of(pid: u32) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .collect();
    names.sort();
    names
}

fn eventually(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    ok()
}

#[test]
fn engine_recording_bridge_and_logind_prepare_for_sleep_end_to_end() {
    let Some(engine_bin) = find_engine() else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing; run cargo build --workspace --bins first"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
        return;
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for sub in [
        "run",
        "config/norse-voice/profiles",
        "state",
        "music/Norse Voice",
        "usb",
    ] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();

    let Some(bus) = PrivateBus::start(root) else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "dbus-daemon is required when NV_IT_REQUIRE=1"
        );
        eprintln!("SKIPPED: dbus-daemon not installed");
        return;
    };

    let inhibits: Arc<Mutex<Vec<InhibitRecord>>> = Arc::default();
    let bus_conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            FakeLogind {
                inhibits: Arc::clone(&inhibits),
            },
        )
        .unwrap()
        .build()
        .unwrap();

    let mut cmd = Command::new(DAEMON_BIN);
    cmd.args(["--sim", "wireless-micro", "--no-hardware"])
        .arg("--usb-root")
        .arg(root.join("usb"))
        .arg("--engine")
        .arg(&engine_bin)
        .arg("--audio-fake")
        .arg("signal=sine,level=-20,channels=2,layout=merged")
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_MUSIC_DIR", root.join("music"))
        .env("HOME", root)
        .env("NV_LOGIND_BUS", &bus.address)
        .env_remove("RUSTGUARD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut daemon = RunningDaemon {
        child: cmd.spawn().unwrap(),
        socket: root.join("run/norse-voice/daemon.sock"),
    };
    daemon.wait_ready();

    let mut c = daemon.client("it-engine-bridge");
    let mut events = daemon.client("it-events").into_events().unwrap();
    let stopper = events.stopper().unwrap();
    let collected_events: Arc<Mutex<Vec<Event>>> = Arc::default();
    let ev_sink = Arc::clone(&collected_events);
    let ev_thread = std::thread::spawn(move || {
        while let Ok(Some(ev)) = events.next_event() {
            ev_sink.lock().unwrap().push(ev);
        }
    });

    // At idle: zero child engine processes, zero nv-engine / nv-sleep threads, zero inhibitors.
    std::thread::sleep(Duration::from_millis(200));
    assert!(children_of(daemon.pid()).is_empty());
    let t_idle = threads_of(daemon.pid());
    assert!(!t_idle.iter().any(|t| t == "nv-engine" || t == "nv-sleep"));
    assert!(inhibits.lock().unwrap().is_empty());

    // Start recording via pending confirmation -> spawns engine + acquires sleep inhibitor.
    let Response::StudioPending { pending } = c
        .call(&Request::StudioRequestStart {
            name: Some("Engine Bridge".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
        })
        .unwrap()
    else {
        panic!("expected StudioPending");
    };
    let Response::StudioPendingResolved {
        pending: resolved,
        status: Some(started),
    } = c
        .call(&Request::StudioConfirmPending {
            id: pending.id,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected confirmed start");
    };
    assert_eq!(resolved.state, PendingState::Confirmed);
    assert_eq!(started.state, StudioTransportState::Recording);
    let take_id = started.take_id.clone().unwrap();
    let take_dir = started.take_dir.clone().unwrap();

    // Engine process + nv-engine + nv-sleep + held inhibitor FD are active.
    assert!(eventually(Duration::from_secs(2), || {
        children_of(daemon.pid())
            .iter()
            .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
    }));
    assert!(threads_of(daemon.pid()).iter().any(|t| t == "nv-sleep"));
    assert_eq!(inhibits.lock().unwrap().len(), 1);
    assert!(inhibits.lock().unwrap()[0].is_held());

    // Record audio for ~300 ms and add a marker through the engine.
    std::thread::sleep(Duration::from_millis(300));
    let Response::StudioMarkerAdded { marker } = c
        .call(&Request::StudioRecordMarker {
            label: Some("Engine Marker".into()),
            kind: StudioMarkerKind::User,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected marker");
    };
    assert_eq!(marker.label, "Engine Marker");
    assert!(marker.frame > 0, "expected engine frames > 0 before marker");

    // Emit PrepareForSleep(true) on the private bus.
    let iface_ref = bus_conn
        .object_server()
        .interface::<_, FakeLogind>("/org/freedesktop/login1")
        .unwrap();
    zbus::block_on(FakeLogind::prepare_for_sleep(
        iface_ref.signal_emitter(),
        true,
    ))
    .unwrap();

    assert!(eventually(Duration::from_secs(5), || {
        let Response::StudioStatus { status } = c.call(&Request::StudioStatus).unwrap() else {
            return false;
        };
        status.state == StudioTransportState::Paused
            && status.paused_by == Some(PauseOrigin::Auto)
            && status
                .auto_pause
                .as_ref()
                .is_some_and(|n| n.reason == "before_sleep")
    }));
    // Inhibitor FD must be dropped and nv-sleep thread gone, while engine stays alive for Paused.
    assert!(eventually(Duration::from_secs(2), || {
        !inhibits.lock().unwrap()[0].is_held()
            && !threads_of(daemon.pid()).iter().any(|t| t == "nv-sleep")
    }));
    assert!(!children_of(daemon.pid()).is_empty());

    // PrepareForSleep(false) keeps recording paused.
    zbus::block_on(FakeLogind::prepare_for_sleep(
        iface_ref.signal_emitter(),
        false,
    ))
    .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let Response::StudioStatus {
        status: still_paused,
    } = c.call(&Request::StudioStatus).unwrap()
    else {
        panic!("expected status");
    };
    assert_eq!(still_paused.state, StudioTransportState::Paused);
    assert!(still_paused.position_frames > 0);

    // Resume via pending confirmation -> acquires second inhibitor FD, records more audio, then stop.
    let Response::StudioPending { pending: p_res } = c
        .call(&Request::StudioRequestResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
        })
        .unwrap()
    else {
        panic!("expected StudioPending for resume");
    };
    let Response::StudioPendingResolved {
        status: Some(resumed),
        ..
    } = c
        .call(&Request::StudioConfirmPending {
            id: p_res.id,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected confirmed resume");
    };
    assert_eq!(resumed.state, StudioTransportState::Recording);
    assert_eq!(inhibits.lock().unwrap().len(), 2);
    assert!(inhibits.lock().unwrap()[1].is_held());

    std::thread::sleep(Duration::from_millis(200));
    let Response::StudioTransport { status: stopped } = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected stop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);

    // Zero engine processes, zero inhibitor FDs, zero nv-engine / nv-sleep threads after stop!
    assert!(eventually(Duration::from_secs(5), || {
        children_of(daemon.pid()).is_empty()
            && !inhibits.lock().unwrap()[1].is_held()
            && !threads_of(daemon.pid())
                .iter()
                .any(|t| t == "nv-engine" || t == "nv-sleep")
    }));

    let j = Journal::read(&take_dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert_eq!(j.pauses.len(), 1);
    assert!(j.markers.iter().any(|m| m.label == "Engine Marker"));
    assert!(j.tracks[0].frames_written > 0);

    // Continue take through the engine, record briefly, and stop again -> back to zero idle!
    let Response::StudioTransport { status: cont } = c
        .call(&Request::StudioContinueTake {
            take: take_id,
            allow_edited: false,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected continue");
    };
    assert_eq!(cont.state, StudioTransportState::Recording);
    assert_eq!(inhibits.lock().unwrap().len(), 3);
    assert!(inhibits.lock().unwrap()[2].is_held());
    std::thread::sleep(Duration::from_millis(150));

    let Response::StudioTransport { status: stopped2 } = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected second stop");
    };
    assert_eq!(stopped2.state, StudioTransportState::Stopped);
    assert!(eventually(Duration::from_secs(5), || {
        children_of(daemon.pid()).is_empty()
            && !inhibits.lock().unwrap()[2].is_held()
            && !threads_of(daemon.pid())
                .iter()
                .any(|t| t == "nv-engine" || t == "nv-sleep")
    }));

    let j2 = Journal::read(&take_dir).unwrap();
    assert_eq!(j2.state, TakeState::Complete);
    assert!(j2.pauses.iter().any(|p| p.reason == "continued"));
    assert!(j2.tracks[0].frames_written > j.tracks[0].frames_written);

    stopper.stop();
    ev_thread.join().unwrap();
    let evs = collected_events.lock().unwrap();
    assert!(evs.iter().any(|e| matches!(
        e,
        Event::StudioTransportChanged { status }
            if status.state == StudioTransportState::Paused
                && status.paused_by == Some(PauseOrigin::Auto)
                && status.auto_pause.as_ref().is_some_and(|n| n.reason == "before_sleep")
    )));

    // Meter + recording lease coexistence: closing meters keeps engine alive while recording,
    // and stopping recording shuts the engine down cleanly.
    let meters = daemon
        .client("it-meters")
        .into_meters("sim-wireless-micro", Vec::new())
        .unwrap();
    assert!(eventually(Duration::from_secs(2), || {
        !children_of(daemon.pid()).is_empty()
    }));
    let Response::StudioTransport { status: s2 } = c
        .call(&Request::StudioStart {
            name: Some("Coexist".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected start");
    };
    assert_eq!(s2.state, StudioTransportState::Recording);
    drop(meters);
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !children_of(daemon.pid()).is_empty(),
        "engine must remain alive while recording lease is held"
    );
    let Response::StudioTransport { status: s3 } = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected stop");
    };
    assert_eq!(s3.state, StudioTransportState::Stopped);
    assert!(eventually(Duration::from_secs(5), || {
        children_of(daemon.pid()).is_empty()
            && inhibits.lock().unwrap().iter().all(|r| !r.is_held())
            && !threads_of(daemon.pid())
                .iter()
                .any(|t| t == "nv-engine" || t == "nv-sleep")
    }));

    drop(bus_conn);
}
