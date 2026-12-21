//! End-to-end tests for audio sources (D17.30) through the real `norse-voiced` and
//! `norse-voice-engine` binaries with the fake backend (`--audio-fake`):
//!
//! 1. `Request::AudioSources` probes the engine briefly and shuts it down immediately.
//! 2. `Meters` leases work for both generic unknown PipeWire sources (`pw:<node.name>`) and
//!    known devices (`sim-podmic-usb`, `usb-3-2`), delivering live meter readings.
//! 3. Zero engine/child processes and zero active streams remain at rest after `AudioSources` and
//!    after all meter leases are released.
//!
//! No real audio hardware or PipeWire session is ever touched.

mod common;

use common::{Daemon, Temp, binary};
use nv_ipc::{AudioSource, AudioStatus, Client, DeviceSummary, Event, Events, Request, Response};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// Processes whose parent is `pid` (including zombies, so unreaped children still fail the check).
fn children(pid: u32) -> Vec<(u32, String)> {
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

/// Thread names of `pid`, sorted for stable comparison.
fn threads(pid: u32) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .collect();
    names.sort();
    names
}

/// Waits up to `limit` for `ok` to return true.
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

fn start_fake_daemon(temp: &Temp, fake: &str) -> Option<Daemon> {
    let daemon = binary("norse-voiced")?;
    let engine = binary("norse-voice-engine")?;
    Some(Daemon::start_with(
        &daemon,
        temp,
        &[
            OsStr::new("--engine"),
            engine.as_os_str(),
            OsStr::new("--audio-fake"),
            OsStr::new(fake),
        ],
    ))
}

fn add_fake_usb_podmic(temp: &Temp, port: &str) {
    let dir = temp.0.join("usb").join(port);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("idVendor"), "19f7\n").unwrap();
    fs::write(dir.join("idProduct"), "004a\n").unwrap();
    fs::write(dir.join("bcdDevice"), "0119\n").unwrap();
}

fn status(socket: &Path) -> AudioStatus {
    let mut c = Client::connect_to(socket, "it-sources").unwrap();
    match c.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("expected AudioStatus, got {other:?}"),
    }
}

fn audio_sources(socket: &Path) -> Vec<AudioSource> {
    let mut c = Client::connect_to(socket, "it-sources").unwrap();
    match c.call(&Request::AudioSources).unwrap() {
        Response::AudioSources { sources } => sources,
        other => panic!("expected AudioSources, got {other:?}"),
    }
}

fn devices(socket: &Path) -> Vec<DeviceSummary> {
    let mut c = Client::connect_to(socket, "it-sources").unwrap();
    match c.call(&Request::Devices).unwrap() {
        Response::Devices { devices } => devices,
        other => panic!("expected Devices, got {other:?}"),
    }
}

/// Reads until the next `Event::Meter`, skipping `Event::AudioChanged`.
fn next_meter(events: &mut Events) -> (String, f64, Vec<nv_ipc::MeterPoint>) {
    loop {
        match events.next_event().unwrap() {
            Some(Event::AudioChanged { .. }) => {}
            Some(Event::Meter { device, t, points }) => return (device, t, points),
            other => panic!("expected Meter, got {other:?}"),
        }
    }
}

fn assert_idle(pid: u32, socket: &Path, at_rest: &[String]) {
    assert!(
        eventually(Duration::from_secs(5), || children(pid).is_empty()),
        "expected zero child processes at idle, found {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "expected idle threads {at_rest:?}, found {:?}",
        threads(pid)
    );
    assert!(
        !threads(pid).iter().any(|t| t == "nv-engine"),
        "nv-engine thread still present: {:?}",
        threads(pid)
    );
    let st = status(socket);
    assert!(!st.running, "engine still marked running: {st:?}");
    assert!(st.nodes.is_empty(), "active nodes remain at idle: {st:?}");
    assert!(
        eventually(Duration::from_secs(2), || threads(pid) == at_rest),
        "status connection thread did not exit: {:?}",
        threads(pid)
    );
}

#[test]
fn audio_sources_and_meters_work_for_pw_and_known_devices_with_zero_idle() {
    let temp = Temp::new();
    add_fake_usb_podmic(&temp, "3-2");
    let Some(daemon) = start_fake_daemon(&temp, "signal=sine,level=-20,layout=left") else {
        return;
    };
    let pid = daemon.child.id();

    let mut subscriber = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_events()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    // 1. Query AudioSources (generic unknown PipeWire source) and Devices (known devices).
    let sources = audio_sources(&daemon.socket);
    let generic = sources
        .iter()
        .find(|s| s.name == "fake-mic")
        .unwrap_or_else(|| panic!("expected fake-mic in {sources:?}"));
    assert_eq!(
        generic.device, None,
        "generic source must not claim a device"
    );
    assert_eq!(generic.description, "Fake Microphone");
    assert_eq!(generic.serial, Some(1));
    assert_eq!(generic.channels, Some(2));
    let pw_id = nv_ipc::pipewire_source_id(&generic.name);
    assert_eq!(pw_id, "pw:fake-mic");

    let known = devices(&daemon.socket);
    assert!(
        known.iter().any(|d| d.id == "sim-podmic-usb"),
        "missing simulated PodMic in {known:?}"
    );
    assert!(
        known.iter().any(|d| d.id == "usb-3-2"),
        "missing USB PodMic in {known:?}"
    );

    // Immediately after the AudioSources probe, zero engine processes or streams remain.
    assert_idle(pid, &daemon.socket, &at_rest);

    // 2. Open/lease meters on the generic pw:<node.name> source and receive live meter updates.
    let mut pw_meters = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_meters(&pw_id, vec!["in.1".into(), "in.2".into()])
        .unwrap();
    let (dev, t, points) = next_meter(&mut pw_meters);
    assert_eq!(dev, "pw:fake-mic");
    assert!(t > 0.0, "expected positive timestamp, got {t}");
    assert_eq!(points.len(), 2, "{points:?}");
    assert_eq!(points[0].id, "in.1");
    assert!((points[0].peak_db + 20.0).abs() < 0.1, "{points:?}");
    assert_eq!(points[1].id, "in.2");
    assert_eq!(points[1].peak_db, nv_ipc::METER_FLOOR_DB, "{points:?}");

    // Also open/lease meters on both known devices (simulated and USB) on the shared engine.
    let mut sim_meters = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_meters("sim-podmic-usb", vec!["in.1".into()])
        .unwrap();
    let (dev, t, points) = next_meter(&mut sim_meters);
    assert_eq!(dev, "sim-podmic-usb");
    assert!(t > 0.0);
    assert_eq!(points.len(), 1);
    assert!((points[0].peak_db + 20.0).abs() < 0.1, "{points:?}");

    let mut usb_meters = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_meters("usb-3-2", vec!["in.1".into()])
        .unwrap();
    let (dev, t, points) = next_meter(&mut usb_meters);
    assert_eq!(dev, "usb-3-2");
    assert!(t > 0.0);
    assert_eq!(points.len(), 1);
    assert!((points[0].peak_db + 20.0).abs() < 0.1, "{points:?}");

    let kids = children(pid);
    assert!(
        matches!(&kids[..], [(_, comm)] if comm.starts_with("norse-voice-eng")),
        "expected a single shared engine process, got {kids:?}"
    );
    let st = status(&daemon.socket);
    assert!(st.running, "{st:?}");
    assert_eq!(st.backend.as_deref(), Some("fake"));
    assert_eq!(st.rate, Some(48_000));
    assert_eq!(st.nodes.len(), 3, "{st:?}");
    let pw_node = st
        .nodes
        .iter()
        .find(|n| n.device == "pw:fake-mic")
        .expect("pw:fake-mic node");
    assert_eq!(pw_node.node.as_deref(), Some("fake-mic"));
    assert_eq!(pw_node.channels, Some(2));
    assert!(st.nodes.iter().any(|n| n.device == "sim-podmic-usb"));
    assert!(st.nodes.iter().any(|n| n.device == "usb-3-2"));

    // Closing the pw: and usb-3-2 leases keeps sim-podmic-usb alive on the engine.
    drop(pw_meters);
    drop(usb_meters);
    assert!(
        eventually(Duration::from_secs(2), || {
            let st = status(&daemon.socket);
            st.running && st.nodes.len() == 1 && st.nodes[0].device == "sim-podmic-usb"
        }),
        "expected only sim-podmic-usb to remain open: {:?}",
        status(&daemon.socket)
    );
    let (dev, _, _) = next_meter(&mut sim_meters);
    assert_eq!(dev, "sim-podmic-usb");

    // 3. Release the last lease and verify zero processes, threads, and active streams remain.
    drop(sim_meters);
    loop {
        match subscriber.next_event().unwrap() {
            Some(Event::AudioChanged { status }) if !status.running => break,
            Some(Event::AudioChanged { .. }) => {}
            other => panic!("expected AudioChanged stop event, got {other:?}"),
        }
    }
    assert_idle(pid, &daemon.socket, &at_rest);
}

#[test]
fn invalid_and_missing_pw_sources_leave_zero_processes_and_streams() {
    let temp = Temp::new();
    let Some(daemon) = start_fake_daemon(&temp, "") else {
        return;
    };
    let pid = daemon.child.id();

    let mut subscriber = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_events()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let at_rest = threads(pid);
    assert_idle(pid, &daemon.socket, &at_rest);

    // Empty pw: prefix is rejected immediately without spawning an engine.
    let err = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_meters("pw:", Vec::new())
        .err()
        .expect("empty pw: must be rejected");
    assert!(err.to_string().contains("missing the node name"), "{err}");
    assert_idle(pid, &daemon.socket, &at_rest);

    // Missing PipeWire node closes cleanly with a plain-English error and stops the engine.
    let mut missing = Client::connect_to(&daemon.socket, "it-sources")
        .unwrap()
        .into_meters("pw:no-such-mic", Vec::new())
        .unwrap();
    let mut saw_error = false;
    while let Some(ev) = missing.next_event().unwrap() {
        if let Event::AudioChanged { status } = ev
            && status.nodes.iter().any(|n| {
                n.device == "pw:no-such-mic"
                    && n.error
                        .as_deref()
                        .is_some_and(|e| e.contains("no-such-mic"))
            })
        {
            saw_error = true;
        }
    }
    assert!(saw_error, "expected AudioChanged with missing node error");
    drop(missing);

    loop {
        match subscriber.next_event().unwrap() {
            Some(Event::AudioChanged { status }) if !status.running => break,
            Some(Event::AudioChanged { .. }) => {}
            other => panic!("expected AudioChanged stop event, got {other:?}"),
        }
    }
    assert_idle(pid, &daemon.socket, &at_rest);
}
