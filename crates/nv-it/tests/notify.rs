//! The messages about transmitters (D17, point 2) and microphones (D17.62), end to end: the real `norse-voice --tray` against a
//! fake service that speaks the socket protocol, and a fake notification server on a PRIVATE
//! `dbus-daemon --session`. Nothing here touches the real session bus or the real service.
//!
//! Each test takes about 15 s: it waits out the 2 s debounce and the 10 s limit between two
//! messages about one transmitter or microphone. They are skipped (and says why) when `dbus-daemon` or the
//! `norse-voice` binary is missing; `NV_IT_REQUIRE=1` makes a missing binary a failure.

mod common;

use common::{Temp, binary};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One `Notify` call the fake server got.
#[derive(Clone, Debug)]
struct Call {
    app_name: String,
    replaces_id: u32,
    summary: String,
    body: String,
    urgency: Option<u8>,
    transient: Option<bool>,
    expire: i32,
    id: u32,
    at: Instant,
}

struct FakeNotifications {
    calls: Arc<Mutex<Vec<Call>>>,
    next: u32,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        hints: HashMap<String, zbus::zvariant::OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            self.next += 1;
            self.next
        };
        self.calls.lock().unwrap().push(Call {
            app_name,
            replaces_id,
            summary,
            body,
            urgency: hints
                .get("urgency")
                .and_then(|v| u8::try_from(v.clone()).ok()),
            transient: hints
                .get("transient")
                .and_then(|v| bool::try_from(v.clone()).ok()),
            expire: expire_timeout,
            id,
            at: Instant::now(),
        });
        id
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("fake".into(), "norse".into(), "0".into(), "1.2".into())
    }
}

/// A private session bus, removed on drop.
struct Bus {
    child: Child,
    address: String,
}

impl Bus {
    fn start(dir: &Path) -> Option<Bus> {
        let address = format!("unix:path={}", dir.join("bus").display());
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--address"])
            .arg(&address)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut bus = Bus { child, address };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("bus").exists() {
            assert!(Instant::now() < deadline, "the private bus did not start");
            if bus.child.try_wait().unwrap().is_some() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(bus)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Kills the tray on drop.
struct Tray(Child);

impl Drop for Tray {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn device() -> Value {
    json!({
        "id": "usb-1", "model": "wireless-micro", "name": "Wireless Micro", "firmware": "2.3.1",
        "simulated": false, "controllable": true, "allowed": ["noise-reduction"]
    })
}

fn param(id: &str, label: &str) -> Value {
    json!({
        "id": id, "capability": "noise-reduction", "label": label, "kind": {"kind": "choice"},
        "choices": ["Off", "Low", "High"], "verification": "write-verified", "value": 1,
        "writable": true
    })
}

fn podmic(id: &str) -> Value {
    json!({
        "id": id, "model": "podmic-usb", "name": "PodMic USB", "firmware": "1.1.9",
        "simulated": false, "controllable": false, "allowed": []
    })
}

/// What the fake service has and what it was asked.
#[derive(Default)]
struct Shared {
    subscribers: Mutex<Vec<UnixStream>>,
    /// Every connection, so a stop can break them.
    connections: Mutex<Vec<UnixStream>>,
    devices: Mutex<Vec<Value>>,
    device_requests: AtomicUsize,
    state_requests: AtomicUsize,
    stopped: AtomicBool,
}

/// A fake `norse-voiced`: answers the few requests the tray makes, and sends events on demand.
struct Service(Arc<Shared>);

impl std::ops::Deref for Service {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

impl Service {
    fn start(socket: &Path, devices: &[Value]) -> Service {
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        let shared = Arc::new(Shared {
            devices: Mutex::new(devices.to_vec()),
            ..Shared::default()
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if s.stopped.load(Ordering::SeqCst) {
                    return;
                }
                s.connections
                    .lock()
                    .unwrap()
                    .push(stream.try_clone().unwrap());
                let s = s.clone();
                std::thread::spawn(move || serve(stream, &s));
            }
        });
        Service(shared)
    }

    /// Stops as the real one does: its devices go first, then the socket and the connections.
    fn stop(self, socket: &Path) {
        for d in self.devices.lock().unwrap().iter() {
            self.send(&json!({"event": "device-removed", "id": d["id"]}));
        }
        self.stopped.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(socket);
        fs::remove_file(socket).unwrap();
        for c in self.connections.lock().unwrap().iter() {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
    }

    fn plug(&self, device: Value) {
        self.devices.lock().unwrap().push(device.clone());
        self.send(&json!({"event": "device-added", "device": device}));
    }

    fn unplug(&self, id: &str) {
        self.devices.lock().unwrap().retain(|d| d["id"] != id);
        self.send(&json!({"event": "device-removed", "id": id}));
    }

    fn send(&self, event: &Value) {
        let mut line = event.to_string();
        line.push('\n');
        for s in self.subscribers.lock().unwrap().iter_mut() {
            s.write_all(line.as_bytes()).unwrap();
        }
    }

    fn absent(&self, param: &str) {
        self.send(&json!({
            "event": "param-absent", "device": "usb-1", "param": param,
            "reason": "transmitter is not connected (in its case or out of range)"
        }));
    }

    fn present(&self, param: &str) {
        self.send(
            &json!({"event": "param-changed", "device": "usb-1", "param": param, "value": 1}),
        );
    }
}

fn serve(stream: UnixStream, shared: &Shared) {
    let mut out = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let req: Value = serde_json::from_str(&line).unwrap();
        line.clear();
        let reply = match req["op"].as_str().unwrap_or("") {
            "hello" => json!({"ok": "hello", "version": nv_ipc::VERSION}),
            "devices" => {
                shared.device_requests.fetch_add(1, Ordering::SeqCst);
                json!({"ok": "devices", "devices": *shared.devices.lock().unwrap()})
            }
            "state" => {
                shared.state_requests.fetch_add(1, Ordering::SeqCst);
                json!({"ok": "state", "device": device(), "params": [
                    param("tx1.noise", "Noise reduction TX 1"),
                    param("tx2.noise", "Noise reduction TX 2"),
                ]})
            }
            "profiles" => json!({"ok": "profiles", "profiles": []}),
            "subscribe" => {
                writeln!(out, "{}", json!({"ok": "subscribed"})).unwrap();
                shared.subscribers.lock().unwrap().push(out);
                return;
            }
            _ => json!({"ok": "error", "message": "not part of this test"}),
        };
        writeln!(out, "{reply}").unwrap();
    }
}

/// Writes the switch the way the app does: a temporary file, renamed over `app.toml`.
fn write_switch(config: &Path, on: bool) {
    let dir = config.join("norse-voice");
    fs::create_dir_all(&dir).unwrap();
    let tmp = dir.join(".app.toml.test.tmp");
    fs::write(&tmp, format!("transmitter_messages = {on}\n")).unwrap();
    fs::rename(&tmp, dir.join("app.toml")).unwrap();
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// The fake notification server on the private bus, and what it is asked to show.
fn notifications(bus: &Bus) -> (Calls, zbus::blocking::Connection) {
    let calls: Calls = Arc::default();
    let server = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            FakeNotifications {
                calls: calls.clone(),
                next: 40,
            },
        )
        .unwrap()
        .build()
        .unwrap();
    (calls, server)
}

/// The real tray, on the private bus and against the fake service.
fn tray(bin: &Path, temp: &Temp, bus: &Bus) -> Tray {
    let mut cmd = Command::new(bin);
    cmd.arg("--tray")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    temp.apply_env(&mut cmd);
    Tray(cmd.spawn().expect("start norse-voice --tray"))
}

/// Waits until the tray has read the devices (its baseline) and listens.
fn wait_connected(service: &Service) {
    wait_for("the tray to connect", 20, || {
        (!service.subscribers.lock().unwrap().is_empty()
            && service.device_requests.load(Ordering::SeqCst) > 0)
            .then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
}

/// The icon's name on the bus: there only while the tray shows its icon.
fn icon_is_shown(server: &zbus::blocking::Connection) -> bool {
    zbus::blocking::fdo::DBusProxy::new(server)
        .unwrap()
        .list_names()
        .unwrap()
        .iter()
        .any(|n| n.starts_with("org.kde.StatusNotifierItem"))
}

/// A microphone plugged in while the tray is hidden (D17.62): the case of a PodMic USB on a
/// desktop that showed nothing.
#[test]
fn a_microphone_plugged_in_while_the_tray_is_hidden_gets_a_message() {
    let Some(tray_bin) = binary("norse-voice") else {
        return;
    };
    let temp = Temp::new();
    let Some(bus) = Bus::start(&temp.0) else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let (calls, server) = notifications(&bus);
    let service = Service::start(&temp.socket(), &[]);
    let _tray = tray(&tray_bin, &temp, &bus);
    wait_connected(&service);
    assert!(!icon_is_shown(&server), "hidden without a microphone");
    let said = || calls.lock().unwrap().len();
    assert_eq!(said(), 0);

    // Plugged in: one message, at once.
    let t0 = Instant::now();
    service.plug(podmic("usb-3-2"));
    let first = wait_for("the connect message", 10, || {
        calls.lock().unwrap().first().cloned()
    });
    assert!(first.at.duration_since(t0) < Duration::from_secs(2));
    assert_eq!(first.app_name, "Voice");
    assert_eq!(first.summary, "PodMic USB connected");
    assert_eq!(first.body, "The microphone is plugged in.");
    assert_eq!((first.urgency, first.transient), (Some(0), Some(true)));

    // Out and in again, into another port: nothing. A model Norse Voice does not know: nothing.
    service.unplug("usb-3-2");
    std::thread::sleep(Duration::from_millis(500));
    service.plug(podmic("usb-3-4"));
    let mut other = podmic("usb-3-9");
    other["model"] = json!("usb-19f7-ffff");
    service.plug(other);
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(said(), 1, "{:?}", calls.lock().unwrap());

    // A receiver with its transmitters: one message for the set.
    service.plug(device());
    let second = wait_for("the receiver's message", 10, || {
        calls.lock().unwrap().get(1).cloned()
    });
    assert_eq!(second.summary, "Wireless Micro connected");
    assert_eq!(second.replaces_id, 0, "another microphone, another message");
    service.absent("tx2.noise");
    std::thread::sleep(Duration::from_millis(500));
    service.present("tx2.noise");
    // The service starts again with the same devices there: not news.
    let socket = temp.socket();
    let devices = [podmic("usb-3-4"), device()];
    service.stop(&socket);
    std::thread::sleep(Duration::from_millis(500));
    let service = Service::start(&socket, &devices);
    wait_connected(&service);
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(said(), 2, "{:?}", calls.lock().unwrap());

    // Unplugged for good: one message, after the debounce, in place of its own first one.
    let t1 = Instant::now();
    service.unplug("usb-3-4");
    let third = wait_for("the disconnect message", 15, || {
        calls.lock().unwrap().get(2).cloned()
    });
    assert!(third.at.duration_since(t1) >= Duration::from_millis(1800));
    assert_eq!(third.summary, "PodMic USB disconnected");
    assert_eq!(third.body, "The microphone is unplugged.");
    assert_eq!(third.replaces_id, first.id);

    // Switched off in Settings: the receiver goes without a word.
    write_switch(&temp.0.join("config"), false);
    std::thread::sleep(Duration::from_millis(300));
    service.unplug("usb-1");
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(said(), 3, "{:?}", calls.lock().unwrap());
}

#[test]
fn the_tray_shows_a_transmitter_message_through_the_notification_service() {
    let Some(tray_bin) = binary("norse-voice") else {
        return;
    };
    let temp = Temp::new();
    let Some(bus) = Bus::start(&temp.0) else {
        eprintln!("SKIPPED: dbus-daemon is not installed");
        return;
    };
    let (calls, _server) = notifications(&bus);

    // The fake service, and the real tray against both.
    let service = Service::start(&temp.socket(), &[device()]);
    let _tray = tray(&tray_bin, &temp, &bus);
    wait_connected(&service);
    // The tray loads each transmitter's state as its baseline before it listens for changes.
    wait_for("the tray to load the state", 20, || {
        (service.state_requests.load(Ordering::SeqCst) > 0).then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        calls.lock().unwrap().is_empty(),
        "no message for the state at start"
    );

    // TX1 goes out of range: one message, after the 2 s debounce.
    let t0 = Instant::now();
    service.absent("tx1.noise");
    // TX2 drops out for half a second and comes back: nothing.
    service.absent("tx2.noise");
    std::thread::sleep(Duration::from_millis(500));
    service.present("tx2.noise");
    let first = wait_for("the disconnect message", 10, || {
        calls.lock().unwrap().first().cloned()
    });
    assert!(
        first.at.duration_since(t0) >= Duration::from_millis(1800),
        "shown after {:?}, before the 2 s debounce",
        first.at.duration_since(t0)
    );
    assert_eq!(first.app_name, "Voice");
    assert_eq!(first.summary, "TX1 disconnected");
    assert!(first.body.starts_with("Wireless Micro"), "{}", first.body);
    assert_eq!(first.replaces_id, 0);
    assert_eq!(first.urgency, Some(0), "low urgency");
    assert_eq!(first.transient, Some(true));
    assert!(
        (1..=10_000).contains(&first.expire),
        "short timeout, got {}",
        first.expire
    );

    // Switched off in the window (the file is written): TX2 going away says nothing.
    write_switch(&temp.0.join("config"), false);
    std::thread::sleep(Duration::from_millis(300));
    service.absent("tx2.noise");
    std::thread::sleep(Duration::from_millis(3200));
    assert_eq!(calls.lock().unwrap().len(), 1, "off means off");

    // Switched on again: TX2's absence happened while off, so it is not announced now. TX1
    // comes back, and its message replaces the first one, but not before 10 s after it.
    write_switch(&temp.0.join("config"), true);
    std::thread::sleep(Duration::from_millis(300));
    service.present("tx1.noise");
    let second = wait_for("the connect message", 15, || {
        calls.lock().unwrap().get(1).cloned()
    });
    assert!(
        second.at.duration_since(first.at) >= Duration::from_millis(9900),
        "at most one new message per transmitter per 10 s, got {:?}",
        second.at.duration_since(first.at)
    );
    assert_eq!(second.summary, "TX1 connected");
    assert_eq!(second.replaces_id, first.id, "it replaces its own message");
    assert_eq!(calls.lock().unwrap().len(), 2);
}
