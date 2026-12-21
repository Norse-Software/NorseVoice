//! A big profile written to a device that behaves like real hardware (the write rate, verified
//! parameters only) does not hold up the other clients (F29), and the safety rules still hold
//! end to end: an unverified parameter is refused, the rate limit applies, the read-back stays.

use nv_core::Value;
use nv_ipc::{Request, Response};
use nv_profile::{Profile, Store};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn service(store: Option<Store>) -> Arc<nv_daemon::service::Service> {
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-locks-test").start_detached();
    nv_daemon::service::Service::new(nv_guard::Sentinel::new(guard), store, None)
}

fn wireless_profile(dir: &std::path::Path) -> Store {
    let store = Store::new(dir.to_path_buf());
    let mut values = BTreeMap::new();
    values.insert("output.level".to_owned(), Value::Choice(2));
    values.insert("tx1.noise".to_owned(), Value::Choice(2));
    values.insert("tx2.noise".to_owned(), Value::Choice(1));
    values.insert("routing".to_owned(), Value::Choice(1));
    store
        .save(&Profile {
            name: "Big".into(),
            device: "wireless-micro".into(),
            values,
            ..Profile::default()
        })
        .unwrap();
    store
}

#[test]
fn another_client_is_answered_while_a_profile_waits_for_the_write_rate() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(Some(wireless_profile(dir.path())));
    let real = svc.add_simulated_as_hardware(&nv_drivers::models::WIRELESS_MICRO);
    let other = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    // One write a second: the four writes of the profile take about three seconds.
    svc.tighten_write_limits(Duration::ZERO, 1);

    let started = Instant::now();
    let profile = {
        let svc = Arc::clone(&svc);
        let real = real.clone();
        std::thread::spawn(move || {
            let r = svc.handle(Request::ApplyProfile {
                device: real,
                name: "Big".into(),
            });
            (r, Instant::now())
        })
    };
    // Let the first write go and the second start waiting.
    std::thread::sleep(Duration::from_millis(300));

    // Other clients are answered at once, not after the profile: the device list, the device
    // that is being written, and another device.
    let mut slowest = Duration::ZERO;
    for req in [
        Request::Devices,
        Request::State {
            device: real.clone(),
        },
        Request::State { device: other },
        Request::Devices,
    ] {
        let t = Instant::now();
        let r = svc.handle(req);
        slowest = slowest.max(t.elapsed());
        assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    }
    assert!(
        slowest < Duration::from_millis(500),
        "a request waited {slowest:?} while a profile was written"
    );
    assert!(
        !profile.is_finished(),
        "the profile should still be waiting for the write rate"
    );

    let (r, done) = profile.join().unwrap();
    assert_eq!(
        r,
        Response::Applied {
            applied: 4,
            skipped: Vec::new()
        }
    );
    // The limit is the same as before: one a second here means at least two seconds for four writes.
    assert!(
        done.duration_since(started) >= Duration::from_millis(2900),
        "the write rate was not kept: {:?}",
        done.duration_since(started)
    );
    // And the values were written and read back.
    let Response::State { params, .. } = svc.handle(Request::State { device: real }) else {
        panic!("state expected")
    };
    let value = |id: &str| params.iter().find(|p| p.id == id).unwrap().value;
    assert_eq!(value("output.level"), Some(Value::Choice(2)));
    assert_eq!(value("routing"), Some(Value::Choice(1)));
}

#[test]
fn an_unverified_parameter_is_refused_on_a_device_that_acts_real() {
    let svc = service(None);
    let id = svc.add_simulated_as_hardware(&nv_drivers::models::PODMIC_USB);
    // The monitor mix is not verified on the PodMic USB (D17.50): refused, and never read.
    let r = svc.handle(Request::Set {
        device: id.clone(),
        param: "monitor.mix".into(),
        value: Value::Number(40.0),
    });
    let Response::Error { message } = r else {
        panic!("an unverified setting must be refused, got {r:?}")
    };
    assert!(message.contains("not verified"), "{message}");
    // Gain is a USB audio control: verified, and set through the (made-up) sound card.
    let r = svc.handle(Request::Set {
        device: id.clone(),
        param: "input.gain".into(),
        value: Value::Number(41.0),
    });
    assert_eq!(
        r,
        Response::Set {
            value: Value::Number(41.0)
        }
    );
    let Response::State { params, .. } = svc.handle(Request::State { device: id }) else {
        panic!("state expected")
    };
    let p = |id: &str| params.iter().find(|p| p.id == id).unwrap();
    assert!(!p("monitor.mix").writable && p("monitor.mix").value.is_none());
    // Read-verified: shown, never writable. The mute above all (the wheel).
    assert!(!p("input.mute").writable && p("input.mute").value.is_some());
    // Everything Central sets was written from Linux (D17.53), the processing mode too.
    assert!(p("gate.enabled").writable && p("gate.enabled").value.is_some());
    assert!(p("processing.mode").writable);
    assert!(p("hpf.enabled").writable);
    assert!(p("input.gain").writable);
    assert_eq!(p("input.gain").value, Some(Value::Number(41.0)));
}
