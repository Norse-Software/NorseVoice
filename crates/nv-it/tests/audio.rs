//! The audio engine (D17) as the real binaries run it: `meters` starts `norse-voice-engine`,
//! closing the stream stops it, and no process and no thread are left at rest. A crashing engine
//! is told to the clients and switched off by RustGuard after three crashes.
//!
//! The engine runs with the fake backend (`--audio-fake`): synthetic sound, no audio device and
//! no PipeWire are touched.

mod common;

use common::{Daemon, Temp, binary};
use nv_ipc::{AudioStatus, Client, Event, Events, Request, Response};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// The processes whose parent is `pid` (zombies too: one that was not reaped still counts).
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
        // pid (comm) state ppid ...: comm may hold spaces, so split after the last ')'.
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

/// The threads of `pid`, by name.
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

/// Waits up to `limit` for `ok`.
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

fn status(socket: &Path) -> AudioStatus {
    let mut c = Client::connect_to(socket, "it-audio").unwrap();
    match c.call(&Request::AudioStatus).unwrap() {
        Response::AudioStatus { status } => status,
        other => panic!("{other:?}"),
    }
}

fn start(temp: &Temp, fake: &str) -> Option<Daemon> {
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

/// The next meter event, skipping `audio-changed`.
fn next_meter(events: &mut Events) -> Event {
    loop {
        match events.next_event().unwrap() {
            Some(Event::AudioChanged { .. }) => {}
            Some(ev @ Event::Meter { .. }) => return ev,
            other => panic!("expected a meter, got {other:?}"),
        }
    }
}

#[test]
fn meters_start_the_engine_and_closing_them_leaves_nothing_running() {
    let temp = Temp::new();
    let Some(daemon) = start(&temp, "signal=sine,level=-20,layout=left") else {
        return;
    };
    let pid = daemon.child.id();
    // A subscriber, as the app or the tray would hold, for the whole test.
    let mut subscriber = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_events()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));

    // At rest: no engine process, no engine thread.
    assert!(children(pid).is_empty(), "{:?}", children(pid));
    let at_rest = threads(pid);
    assert!(!at_rest.iter().any(|t| t == "nv-engine"), "{at_rest:?}");
    let s = status(&daemon.socket);
    assert!(!s.running && s.available, "{s:?}");
    assert!(
        eventually(Duration::from_secs(2), || threads(pid) == at_rest),
        "the status call's thread is gone again"
    );

    let mut meters = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_meters("sim-podmic-usb", vec!["in.1".into()])
        .unwrap();
    // The first readings hold the silence of the recorded path's fixed delay (25 ms).
    let by = Instant::now() + Duration::from_secs(5);
    let (device, points, t) = loop {
        let Event::Meter { device, points, t } = next_meter(&mut meters) else {
            unreachable!()
        };
        if points.iter().all(|p| p.rms_db > -23.2) || Instant::now() > by {
            break (device, points, t);
        }
    };
    assert_eq!(device, "sim-podmic-usb");
    assert_eq!(points.len(), 1, "only the point asked for: {points:?}");
    assert_eq!(points[0].id, "in.1");
    assert!((points[0].peak_db + 20.0).abs() < 0.1, "{points:?}");
    assert!((points[0].rms_db + 23.0).abs() < 0.2, "{points:?}");
    assert!(t > 0.0);
    // About 30 a second, never more.
    let first = Instant::now();
    for _ in 0..15 {
        next_meter(&mut meters);
    }
    let took = first.elapsed();
    assert!(took >= Duration::from_millis(400), "15 meters in {took:?}");

    let kids = children(pid);
    assert!(
        matches!(&kids[..], [(_, comm)] if comm.starts_with("norse-voice-eng")),
        "{kids:?}"
    );
    assert!(threads(pid).iter().any(|t| t == "nv-engine"));
    let s = status(&daemon.socket);
    assert!(s.running, "{s:?}");
    assert_eq!(s.backend.as_deref(), Some("fake"));
    assert_eq!(s.rate, Some(48_000));
    assert_eq!(s.nodes.len(), 1);
    assert_eq!(s.nodes[0].channels, Some(2));

    // The subscriber heard that the engine started.
    match subscriber.next_event().unwrap() {
        Some(Event::AudioChanged { status }) => assert!(status.running, "{status:?}"),
        other => panic!("{other:?}"),
    }

    // The lease ends with the connection: the engine and its thread go away.
    drop(meters);
    assert!(
        eventually(Duration::from_secs(5), || children(pid).is_empty()),
        "the engine is still there: {:?}",
        children(pid)
    );
    assert!(
        eventually(Duration::from_secs(5), || threads(pid) == at_rest),
        "threads at rest {at_rest:?}, now {:?}",
        threads(pid)
    );
    // After the start (and what the engine reported), the stop.
    loop {
        match subscriber.next_event().unwrap() {
            Some(Event::AudioChanged { status }) if !status.running => break,
            Some(Event::AudioChanged { .. }) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(!status(&daemon.socket).running);
}

#[test]
fn a_simulated_device_has_no_meters_without_the_fake_backend() {
    let Some(bin) = binary("norse-voiced") else {
        return;
    };
    let temp = Temp::new();
    let daemon = Daemon::start(&bin, &temp);
    let err = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_meters("sim-podmic-usb", Vec::new())
        .err()
        .expect("refused");
    assert!(err.to_string().contains("simulated"), "{err}");
    let err = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_meters("no-such-device", Vec::new())
        .err()
        .expect("refused");
    assert!(err.to_string().contains("no-such-device"), "{err}");
    assert!(children(daemon.child.id()).is_empty());
}

#[test]
fn crashes_are_told_and_the_third_switches_the_engine_off() {
    let temp = Temp::new();
    let Some(daemon) = start(&temp, "crash=200") else {
        return;
    };
    let pid = daemon.child.id();
    let mut subscriber = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_events()
        .unwrap();
    let mut meters = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_meters("sim-wireless-micro", Vec::new())
        .unwrap();
    // The stream carries meters, then an audio-changed per crash; after the third the service
    // ends it.
    let mut last = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while let Some(ev) = meters.next_event().unwrap() {
        assert!(Instant::now() < deadline, "the stream did not end");
        if let Event::AudioChanged { status } = ev {
            last = Some(status);
        }
    }
    let last = last.expect("audio-changed before the end");
    assert_eq!(last.crashes, 3, "{last:?}");
    assert!(!last.available && !last.running, "{last:?}");
    assert!(last.reason.is_some(), "{last:?}");

    // The subscriber was told about each crash.
    let mut crashes_seen = Vec::new();
    while crashes_seen.last() != Some(&3) {
        match subscriber.next_event().unwrap() {
            Some(Event::AudioChanged { status }) => crashes_seen.push(status.crashes),
            Some(_) => {}
            None => panic!("the subscriber stream ended"),
        }
    }
    assert!(
        crashes_seen.contains(&1) && crashes_seen.contains(&2),
        "{crashes_seen:?}"
    );

    // Off: a new stream is refused with why, and nothing runs.
    let err = Client::connect_to(&daemon.socket, "it-audio")
        .unwrap()
        .into_meters("sim-wireless-micro", Vec::new())
        .err()
        .expect("refused");
    assert!(err.to_string().contains("audio engine is off"), "{err}");
    assert!(
        eventually(Duration::from_secs(5), || children(pid).is_empty()),
        "{:?}",
        children(pid)
    );
    assert!(!threads(pid).iter().any(|t| t == "nv-engine"));

    // "Try again" switches it on again, without starting anything.
    let mut c = Client::connect_to(&daemon.socket, "it-audio").unwrap();
    let Response::AudioStatus { status } = c.call(&Request::AudioRetry).unwrap() else {
        panic!("no status")
    };
    assert!(status.available && !status.running, "{status:?}");
    assert!(children(pid).is_empty());
}
