//! The service stops cleanly on SIGTERM, also when its socket file was removed under it (for
//! example when its runtime folder was deleted). Before this was fixed, such a service ignored
//! SIGTERM and kept running until killed.

mod common;

use common::{Daemon, Temp, binary};
use std::process::Command;
use std::time::{Duration, Instant};

fn sigterm(pid: u32) {
    let ok = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("run kill")
        .success();
    assert!(ok, "kill -TERM failed");
}

fn exits_within(daemon: &mut Daemon, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if daemon.child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn sigterm_stops_the_service() {
    let Some(bin) = binary("norse-voiced") else {
        return;
    };
    let temp = Temp::new();
    let mut daemon = Daemon::start(&bin, &temp);
    sigterm(daemon.child.id());
    assert!(exits_within(&mut daemon, Duration::from_secs(5)));
    assert!(!daemon.socket.exists(), "the socket file is left behind");
}

#[test]
fn sigterm_stops_the_service_after_its_socket_was_removed() {
    let Some(bin) = binary("norse-voiced") else {
        return;
    };
    let temp = Temp::new();
    let mut daemon = Daemon::start(&bin, &temp);
    std::fs::remove_file(&daemon.socket).unwrap();
    sigterm(daemon.child.id());
    assert!(
        exits_within(&mut daemon, Duration::from_secs(5)),
        "norse-voiced ignored SIGTERM after its socket file was removed"
    );
}
