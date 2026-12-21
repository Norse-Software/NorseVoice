//! Zero idle cost (research 03): with one subscriber connected and nothing happening, the service
//! may not wake up. Counts the context switches of every thread of the real `norse-voiced`.

mod common;

use common::{Daemon, Temp, binary};
use std::fs;
use std::time::Duration;

/// Voluntary plus involuntary context switches of every thread of a process.
fn switches(pid: u32) -> u64 {
    let mut total = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        let Ok(status) = fs::read_to_string(task.path().join("status")) else {
            continue; // the thread ended
        };
        for line in status.lines() {
            if let Some(n) = line
                .strip_prefix("voluntary_ctxt_switches:")
                .or_else(|| line.strip_prefix("nonvoluntary_ctxt_switches:"))
            {
                total += n.trim().parse::<u64>().unwrap_or(0);
            }
        }
    }
    total
}

#[test]
fn the_service_does_not_wake_up_while_idle() {
    let Some(bin) = binary("norse-voiced") else {
        return;
    };
    let temp = Temp::new();
    let daemon = Daemon::start(&bin, &temp);
    let pid = daemon.child.id();

    // One subscriber, as the app or the tray would be. Kept open until the end of the test.
    let _events = nv_ipc::Client::connect_to(&daemon.socket, "it-idle")
        .unwrap()
        .into_events()
        .unwrap();

    // Let start-up work (device scan, first events) settle.
    std::thread::sleep(Duration::from_secs(1));
    let before = switches(pid);
    std::thread::sleep(Duration::from_secs(3));
    let woke = switches(pid) - before;
    assert!(
        woke <= 5,
        "the idle service switched context {woke} times in 3 s (limit 5): something polls or ticks"
    );
}
