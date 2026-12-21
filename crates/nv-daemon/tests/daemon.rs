//! Starts `norse-voiced` on a socket in a temporary XDG folder with simulated devices and talks to
//! it like a client does. Every temporary folder is removed afterwards, also when a test fails.

use nv_core::{Capability, Value};
use nv_ipc::{Event, Request, Response, VERSION};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

/// A temporary folder with `run/`, `config/`, `state/` and `usb/` inside, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-daemon-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["run", "config/norse-voice/profiles", "state", "usb"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Temp(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("run/norse-voice/daemon.sock")
    }

    fn write(&self, rel: &str, text: &str) {
        fs::write(self.0.join(rel), text).unwrap();
    }

    /// A fake PodMic USB on the bus, as sysfs shows it.
    fn fake_usb_podmic(&self, port: &str) {
        self.fake_usb(port, "004a", "0119");
    }

    /// A fake USB device of RØDE's on the bus: product id and `bcdDevice`, as sysfs shows them.
    fn fake_usb(&self, port: &str, product: &str, bcd: &str) {
        let d = self.0.join("usb").join(port);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("idVendor"), "19f7\n").unwrap();
        fs::write(d.join("idProduct"), format!("{product}\n")).unwrap();
        fs::write(d.join("bcdDevice"), format!("{bcd}\n")).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .arg("--usb-root")
            .arg(self.0.join("usb"))
            .env("XDG_RUNTIME_DIR", self.0.join("run"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("HOME", &self.0)
            .env_remove("RUSTGUARD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        c
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A running service, killed on drop if a test did not stop it.
struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(temp: &Temp, args: &[&str]) -> Daemon {
        Daemon::start_with(temp, args, &[])
    }

    fn start_with(temp: &Temp, args: &[&str], env: &[(&str, &str)]) -> Daemon {
        let mut cmd = temp.command(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        let mut d = Daemon {
            child,
            socket: temp.socket(),
        };
        d.wait_ready();
        d
    }

    fn wait_ready(&mut self) {
        let timeout = Duration::from_secs(20);
        let deadline = Instant::now() + timeout;
        let mut last_err: Option<String> = None;
        while Instant::now() < deadline {
            if self.socket.exists() {
                match UnixStream::connect(&self.socket) {
                    Ok(mut s) => {
                        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                        let hello = Request::Hello {
                            version: VERSION,
                            client: "wait-ready".into(),
                        };
                        match nv_ipc::send(&mut s, &hello) {
                            Ok(()) => {
                                let mut reader = BufReader::new(s);
                                match nv_ipc::recv::<Response>(&mut reader) {
                                    Ok(Some(Response::Hello { .. })) => return,
                                    Ok(other) => {
                                        last_err = Some(format!(
                                            "unexpected handshake response: {other:?}"
                                        ));
                                    }
                                    Err(e) => {
                                        last_err = Some(format!("handshake read failed: {e}"));
                                    }
                                }
                            }
                            Err(e) => last_err = Some(format!("handshake write failed: {e}")),
                        }
                    }
                    Err(e) => last_err = Some(format!("connect failed: {e}")),
                }
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                let mut err = String::new();
                if let Some(mut stderr) = self.child.stderr.take() {
                    let _ = stderr.read_to_string(&mut err);
                }
                panic!("norse-voiced exited early ({status}): {err}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "norse-voiced did not start listening on {} within {:?} (socket_exists={}, last_err={})",
            self.socket.display(),
            timeout,
            self.socket.exists(),
            last_err.as_deref().unwrap_or("none")
        );
    }

    fn conn(&self) -> Conn {
        let mut c = Conn::raw(&self.socket);
        assert_eq!(
            c.call(&Request::Hello {
                version: VERSION,
                client: "test".into()
            }),
            Response::Hello {
                version: VERSION,
                experimental: Default::default()
            }
        );
        c
    }

    /// Sends SIGTERM and waits; returns the exit code and stderr.
    fn terminate(mut self) -> (Option<i32>, String) {
        let ok = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let status = self.child.wait().unwrap();
        let mut err = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (status.code(), err)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Conn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Conn {
    fn raw(path: &Path) -> Conn {
        let timeout = Duration::from_secs(10);
        let deadline = Instant::now() + timeout;
        let s = loop {
            match UnixStream::connect(path) {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    panic!(
                        "failed to connect to daemon socket {} within {:?} (exists={}): {e}",
                        path.display(),
                        timeout,
                        path.exists()
                    );
                }
            }
        };
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Conn {
            reader: BufReader::new(s.try_clone().unwrap()),
            writer: s,
        }
    }

    fn call(&mut self, req: &Request) -> Response {
        nv_ipc::send(&mut self.writer, req).unwrap();
        self.recv().expect("an answer")
    }

    fn recv<T: for<'de> serde::Deserialize<'de>>(&mut self) -> Option<T> {
        nv_ipc::recv(&mut self.reader).unwrap()
    }

    fn raw_line(&mut self, line: &str) -> Response {
        use std::io::Write;
        self.writer.write_all(line.as_bytes()).unwrap();
        let mut out = String::new();
        self.reader.read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    }
}

fn set(device: &str, param: &str, value: Value) -> Request {
    Request::Set {
        device: device.into(),
        param: param.into(),
        value,
    }
}

fn state(c: &mut Conn, device: &str) -> (nv_ipc::DeviceSummary, Vec<nv_ipc::ParamState>) {
    match c.call(&Request::State {
        device: device.into(),
    }) {
        Response::State { device, params } => (device, params),
        other => panic!("expected state, got {other:?}"),
    }
}

fn value_of(params: &[nv_ipc::ParamState], id: &str) -> Option<Value> {
    params.iter().find(|p| p.id == id).unwrap().value
}

fn error_text(r: Response) -> String {
    match r {
        Response::Error { message } => message,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[test]
fn every_request_works_against_simulated_devices() {
    let temp = Temp::new();
    temp.fake_usb_podmic("3-2");
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb,wireless-micro"]);
    let mut c = daemon.conn();

    // Devices: two simulated, one real PodMic that is only listed.
    let Response::Devices { devices } = c.call(&Request::Devices) else {
        panic!("devices")
    };
    let ids: Vec<&str> = devices.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["sim-podmic-usb", "sim-wireless-micro", "usb-3-2"]);
    assert!(devices[0].simulated && devices[0].controllable);
    assert!(devices[0].allowed.contains(&Capability::Compressor));
    assert!(
        !devices[1].allowed.contains(&Capability::Compressor),
        "D4: no compressor on a receiver"
    );
    assert!(!devices[2].controllable && !devices[2].simulated && devices[2].allowed.is_empty());
    assert_eq!(devices[2].firmware.as_deref(), Some("1.1.9"));

    // State: simulated values are readable and writable; the real device is never read.
    let (_, params) = state(&mut c, "sim-podmic-usb");
    assert_eq!(value_of(&params, "input.gain"), Some(Value::Number(40.0)));
    assert!(params.iter().all(|p| p.writable && p.value.is_some()));
    let (dev, params) = state(&mut c, "usb-3-2");
    assert_eq!(dev.model, "podmic-usb");
    assert!(!params.is_empty() && params.iter().all(|p| !p.writable && p.value.is_none()));

    // Set, also a choice (sent as JSON `1`).
    assert_eq!(
        c.call(&set("sim-podmic-usb", "input.gain", Value::Number(45.0))),
        Response::Set {
            value: Value::Number(45.0)
        }
    );
    assert!(matches!(
        c.call(&set("sim-podmic-usb", "processing.mode", Value::Choice(2))),
        Response::Set { .. }
    ));
    assert!(matches!(
        c.call(&set("sim-wireless-micro", "routing", Value::Choice(1))),
        Response::Set { .. }
    ));
    let msg = error_text(c.call(&set("usb-3-2", "input.gain", Value::Number(45.0))));
    assert!(msg.contains("cannot control"), "{msg}");
    let msg = error_text(c.call(&set("sim-nothing", "input.gain", Value::Number(45.0))));
    assert!(msg.contains("No device called sim-nothing"), "{msg}");

    // Profiles: save, list, change, apply.
    assert_eq!(
        c.call(&Request::Profiles),
        Response::Profiles { profiles: vec![] }
    );
    assert_eq!(
        c.call(&Request::SaveProfile {
            device: "sim-podmic-usb".into(),
            name: "Test voice".into(),
            create_only: false,
        }),
        Response::Saved {
            name: "Test voice".into()
        }
    );
    let Response::Profiles { profiles } = c.call(&Request::Profiles) else {
        panic!("profiles")
    };
    assert_eq!(profiles.len(), 1);
    assert_eq!(
        (profiles[0].name.as_str(), profiles[0].device.as_str()),
        ("Test voice", "podmic-usb")
    );
    assert!(
        temp.0
            .join("config/norse-voice/profiles/test-voice.toml")
            .exists()
    );

    c.call(&set("sim-podmic-usb", "input.gain", Value::Number(30.0)));
    c.call(&set("sim-podmic-usb", "processing.mode", Value::Choice(0)));
    let r = c.call(&Request::ApplyProfile {
        device: "sim-podmic-usb".into(),
        name: "Test voice".into(),
    });
    let n = nv_drivers::models::PODMIC_USB.params.len();
    assert_eq!(
        r,
        Response::Applied {
            applied: n,
            skipped: vec![]
        }
    );
    let (_, params) = state(&mut c, "sim-podmic-usb");
    assert_eq!(value_of(&params, "input.gain"), Some(Value::Number(45.0)));
    // Choices come back as whole numbers over JSON (nv-core's `Value` is untagged).
    assert!(matches!(
        value_of(&params, "processing.mode"),
        Some(Value::Number(2.0) | Value::Choice(2))
    ));

    let msg = error_text(c.call(&Request::ApplyProfile {
        device: "sim-wireless-micro".into(),
        name: "Test voice".into(),
    }));
    assert!(msg.contains("is for the podmic-usb model"), "{msg}");
    let msg = error_text(c.call(&Request::ApplyProfile {
        device: "sim-podmic-usb".into(),
        name: "Nope".into(),
    }));
    assert!(msg.contains("no profile called"), "{msg}");

    // Graceful stop removes the socket and the lock file.
    drop(c);
    let (code, err) = daemon.terminate();
    assert_eq!(code, Some(0), "{err}");
    assert!(!temp.socket().exists());
    assert!(!temp.0.join("run/norse-voice/daemon.sock.lock").exists());
}

#[test]
fn the_socket_is_private() {
    let temp = Temp::new();
    let _daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&temp.0.join("run/norse-voice")), 0o700);
    assert_eq!(mode(&temp.socket()), 0o600);
}

#[test]
fn subscribers_hear_changes_from_other_connections_and_nothing_else() {
    let temp = Temp::new();
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let mut sub = daemon.conn();
    assert_eq!(sub.call(&Request::Subscribe), Response::Subscribed);

    let mut c = daemon.conn();
    c.call(&set("sim-podmic-usb", "comp.ratio", Value::Number(3.0)));
    let ev: Event = sub.recv().unwrap();
    assert_eq!(
        ev,
        Event::ParamChanged {
            device: "sim-podmic-usb".into(),
            param: "comp.ratio".into(),
            value: Value::Number(3.0)
        }
    );

    // Setting the same value again is no change, and a refused write changes nothing: the next
    // event must be the one from saving a profile.
    c.call(&set("sim-podmic-usb", "comp.ratio", Value::Number(3.0)));
    c.call(&set("sim-podmic-usb", "comp.ratio", Value::Number(99.0)));
    c.call(&Request::SaveProfile {
        device: "sim-podmic-usb".into(),
        name: "After".into(),
        create_only: false,
    });
    let ev: Event = sub.recv().unwrap();
    let Event::DeviceChanged { device } = ev else {
        panic!("expected DeviceChanged, got {ev:?}")
    };
    assert_eq!(device.profile.as_deref(), Some("After"));
    assert!(!device.edited);
    let ev: Event = sub.recv().unwrap();
    assert_eq!(ev, Event::ProfilesChanged);

    // Nothing else arrives while nothing happens.
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut line = String::new();
    let idle = sub.reader.read_line(&mut line);
    assert!(idle.is_err(), "unexpected event while idle: {line}");

    // The subscriber is told when the service stops.
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (code, _) = daemon.terminate();
    assert_eq!(code, Some(0));
    let ev: Event = sub.recv().unwrap();
    assert_eq!(
        ev,
        Event::DeviceRemoved {
            id: "sim-podmic-usb".into()
        }
    );
}

#[test]
fn refused_writes_say_why() {
    let temp = Temp::new();
    // RustGuard switches the compressor off, as a user can with the RUSTGUARD variable.
    let daemon = Daemon::start_with(
        &temp,
        &["--sim", "podmic-usb,wireless-micro"],
        &[("RUSTGUARD", "cap.compressor=off")],
    );
    let mut c = daemon.conn();

    let msg = error_text(c.call(&set("sim-podmic-usb", "input.gain", Value::Number(99.0))));
    assert_eq!(
        msg,
        "Gain on PodMic USB was not changed: 99 is outside 22 to 63."
    );
    let msg = error_text(c.call(&set("sim-podmic-usb", "input.gain", Value::Bool(true))));
    assert!(msg.contains("another kind of value"), "{msg}");
    let msg = error_text(c.call(&set("sim-podmic-usb", "comp.ratio", Value::Number(3.0))));
    assert!(msg.contains("Compressor is switched off"), "{msg}");
    let msg = error_text(c.call(&set("sim-wireless-micro", "comp.ratio", Value::Number(3.0))));
    assert!(
        msg.contains("Wireless Micro has no setting called comp.ratio"),
        "{msg}"
    );

    let (dev, params) = state(&mut c, "sim-podmic-usb");
    assert!(!dev.allowed.contains(&Capability::Compressor));
    for p in &params {
        let comp = p.capability == Capability::Compressor;
        assert_eq!(p.writable, !comp, "{}", p.id);
        assert_eq!(p.value.is_some(), !comp, "{}", p.id);
    }
}

#[test]
fn default_profiles_are_applied_and_bad_settings_are_skipped() {
    let temp = Temp::new();
    temp.write(
        "config/norse-voice/profiles/loud.toml",
        "name = \"Loud\"\ndevice = \"podmic-usb\"\n\n[values]\n\"input.gain\" = 50.0\n\
         \"comp.ratio\" = 9.0\n\"no.such\" = true\n\"processing.mode\" = 1\n",
    );
    temp.write(
        "config/norse-voice/config.toml",
        "[default-profile]\n\"podmic-usb\" = \"Loud\"\n",
    );
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let mut c = daemon.conn();

    let (_, params) = state(&mut c, "sim-podmic-usb");
    assert_eq!(value_of(&params, "input.gain"), Some(Value::Number(50.0)));

    c.call(&set("sim-podmic-usb", "input.gain", Value::Number(30.0)));
    let Response::Applied { applied, skipped } = c.call(&Request::ApplyProfile {
        device: "sim-podmic-usb".into(),
        name: "Loud".into(),
    }) else {
        panic!("applied")
    };
    assert_eq!(applied, 2);
    assert_eq!(
        skipped,
        vec![
            (
                "comp.ratio".to_owned(),
                "9 is outside 1.5 to 4.5".to_owned()
            ),
            (
                "no.such".to_owned(),
                "PodMic USB has no setting called no.such".to_owned()
            ),
        ]
    );
}

#[test]
fn only_one_service_per_socket_and_stale_sockets_are_replaced() {
    let temp = Temp::new();
    // A socket left over from a crash.
    fs::create_dir_all(temp.0.join("run/norse-voice")).unwrap();
    drop(std::os::unix::net::UnixListener::bind(temp.socket()).unwrap());
    assert!(temp.socket().exists());

    let first = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let out = temp.command(&["--sim", "podmic-usb"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already running"));
    // The first one is untouched.
    let mut c = first.conn();
    assert!(matches!(
        c.call(&Request::Devices),
        Response::Devices { .. }
    ));
}

#[test]
fn the_handshake_comes_first_and_checks_the_version() {
    let temp = Temp::new();
    // Also checks --socket: the service listens there instead of the XDG path.
    let sock = temp.0.join("other.sock");
    let mut cmd = temp.command(&["--socket", sock.to_str().unwrap()]);
    let mut d = Daemon {
        child: cmd.spawn().unwrap(),
        socket: sock.clone(),
    };
    d.wait_ready();

    let mut c = Conn::raw(&sock);
    let msg = error_text(c.call(&Request::Devices));
    assert!(msg.starts_with("Say hello first"), "{msg}");
    let msg = error_text(c.raw_line("this is not json\n"));
    assert!(msg.contains("could not be read"), "{msg}");

    let mut old = Conn::raw(&sock);
    assert_eq!(
        old.call(&Request::Hello {
            version: VERSION + 1,
            client: "test".into()
        }),
        Response::Hello {
            version: VERSION,
            experimental: Default::default()
        }
    );
    assert!(
        old.recv::<Response>().is_none(),
        "a client with another version is disconnected"
    );
    assert!(!temp.socket().exists());
    let (code, _) = d.terminate();
    assert_eq!(code, Some(0));
    assert!(!sock.exists());
}

#[test]
fn help_and_version() {
    let temp = Temp::new();
    let out = temp
        .command(&["--help"])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--sim") && text.contains("--socket"));
    let out = temp
        .command(&["--version"])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("norse-voiced "));
    let out = temp.command(&["--bogus"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// A fake sysfs and /dev under `temp` for a PodMic on `port`: the hidraw class link to its HID
/// device (below interface 7, a number no capture has: interfaces are never matched by number),
/// with a made-up vendor-page report descriptor, and with `dev_node` a plain file standing in for
/// `/dev/hidraw4`. Never a real device node.
fn fake_hidraw(temp: &Temp, port: &str, dev_node: bool) {
    let hid = temp
        .0
        .join("sys/devices/usb1")
        .join(port)
        .join(format!("{port}:1.7/0003:19F7:004A.0001"));
    fs::create_dir_all(&hid).unwrap();
    fs::write(hid.join("../../idVendor"), "19f7\n").unwrap();
    fs::write(
        hid.join("report_descriptor"),
        [
            0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x75, 0x08, 0x95, 0x08, 0x91, 0x02, 0xC0,
        ],
    )
    .unwrap();
    let class = temp.0.join("sys/class/hidraw/hidraw4");
    fs::create_dir_all(&class).unwrap();
    std::os::unix::fs::symlink(&hid, class.join("device")).unwrap();
    fs::create_dir_all(temp.0.join("dev")).unwrap();
    if dev_node {
        fs::write(temp.0.join("dev/hidraw4"), b"").unwrap();
    }
}

#[test]
fn a_real_device_is_bound_only_on_tested_firmware_and_never_sent_what_it_does_not_declare() {
    let temp = Temp::new();
    // A Wireless Micro on the firmware we captured, one on firmware we did not, and a PodMic USB
    // on firmware older than the one verified from Linux (1.1.9, D17.50).
    temp.fake_usb("3-2", "006a", "0231");
    temp.fake_usb("3-3", "006a", "0240");
    temp.fake_usb("3-4", "004a", "0118");
    fake_hidraw(&temp, "3-2", true);
    let hidraw_root = temp.0.join("sys/class/hidraw");
    let dev_root = temp.0.join("dev");
    let daemon = Daemon::start(
        &temp,
        &[
            "--hidraw-root",
            hidraw_root.to_str().unwrap(),
            "--dev-root",
            dev_root.to_str().unwrap(),
        ],
    );
    let mut c = daemon.conn();
    let (dev, params) = state(&mut c, "usb-3-2");
    assert!(dev.controllable && !dev.simulated, "{dev:?}");
    assert!(!dev.allowed.is_empty());
    assert_eq!(dev.reason, None, "a controllable device has no reason");
    // Verified, so writable; but the made-up descriptor declares no report 0x09, so nothing is
    // read and the write is refused before it is sent.
    assert!(params.iter().all(|p| p.writable && p.value.is_none()));
    let msg = error_text(c.call(&set("usb-3-2", "routing", Value::Choice(1))));
    assert!(msg.contains("declares no output report"), "{msg}");
    // The stand-in node was never written to.
    assert_eq!(fs::read(dev_root.join("hidraw4")).unwrap(), b"");

    // Other firmware: listed, never opened, and the app can tell why.
    let (other, _) = state(&mut c, "usb-3-3");
    assert!(!other.controllable);
    assert_eq!(other.blocker, Some(nv_ipc::Blocker::FirmwareNotVerified));
    let reason = other.reason.unwrap();
    assert!(
        reason.contains("2.4.0") && reason.contains("2.3.1"),
        "{reason}"
    );

    // The PodMic on 1.1.8: listed, never opened, never written, and it says which firmware is.
    let (podmic, _) = state(&mut c, "usb-3-4");
    assert!(!podmic.controllable);
    assert_eq!(
        podmic.blocker,
        Some(nv_ipc::Blocker::FirmwareNotVerified),
        "{podmic:?}"
    );
    let reason = podmic.reason.unwrap();
    assert!(
        reason.contains("1.1.8") && reason.contains("1.1.9"),
        "{reason}"
    );
    let msg = error_text(c.call(&set("usb-3-4", "hpf.enabled", Value::Bool(true))));
    assert!(!msg.is_empty());
}

#[test]
fn no_hardware_keeps_real_devices_listed_only() {
    let temp = Temp::new();
    temp.fake_usb_podmic("3-2");
    fake_hidraw(&temp, "3-2", true);
    let hidraw_root = temp.0.join("sys/class/hidraw");
    let daemon = Daemon::start(
        &temp,
        &[
            "--no-hardware",
            "--hidraw-root",
            hidraw_root.to_str().unwrap(),
        ],
    );
    let mut c = daemon.conn();
    let (dev, _) = state(&mut c, "usb-3-2");
    assert!(!dev.controllable);
    let msg = error_text(c.call(&set("usb-3-2", "input.mute", Value::Bool(true))));
    assert!(msg.contains("--no-hardware"), "{msg}");
    // The device list says why, and what to do, for every client to show.
    let Response::Devices { devices } = c.call(&Request::Devices) else {
        panic!("devices")
    };
    let reason = devices[0].reason.clone().unwrap();
    assert!(
        reason.contains("start norse-voiced without --no-hardware"),
        "{reason}"
    );
}

fn profiles(c: &mut Conn) -> Vec<nv_ipc::ProfileSummary> {
    match c.call(&Request::Profiles) {
        Response::Profiles { profiles } => profiles,
        other => panic!("expected profiles, got {other:?}"),
    }
}

fn save(name: &str, create_only: bool) -> Request {
    Request::SaveProfile {
        device: "sim-podmic-usb".into(),
        name: name.into(),
        create_only,
    }
}

#[test]
fn profiles_can_be_made_default_and_deleted_and_create_only_never_overwrites() {
    let temp = Temp::new();
    let cfg = "config/norse-voice/config.toml";
    temp.write(
        cfg,
        "# kept\nfuture-key = true\n\n[default-profile]\n\"wireless-micro\" = \"Interview\"\n",
    );
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb,wireless-micro"]);
    let mut c = daemon.conn();
    let mut sub = daemon.conn();
    assert_eq!(sub.call(&Request::Subscribe), Response::Subscribed);

    // create_only: a new name is saved, an existing one (any case) is refused and kept.
    assert!(matches!(
        c.call(&save("Evening", true)),
        Response::Saved { .. }
    ));
    c.call(&set("sim-podmic-usb", "input.gain", Value::Number(30.0)));
    let msg = error_text(c.call(&save(" evening ", true)));
    assert!(msg.contains("already exists"), "{msg}");
    let file = temp.0.join("config/norse-voice/profiles/evening.toml");
    assert!(
        fs::read_to_string(&file).unwrap().contains("40.0"),
        "not overwritten"
    );
    // Without create_only the person's own save replaces it, also in another case.
    assert!(matches!(
        c.call(&save("EVENING", false)),
        Response::Saved { .. }
    ));
    let list = profiles(&mut c);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "EVENING");
    assert!(!list[0].default);

    // Set as default: written to config.toml, the rest of the file kept.
    assert_eq!(
        c.call(&Request::SetDefaultProfile {
            model: "podmic-usb".into(),
            name: Some("evening".into()),
        }),
        Response::DefaultSet {
            model: "podmic-usb".into(),
            name: Some("EVENING".into())
        }
    );
    let text = fs::read_to_string(temp.0.join(cfg)).unwrap();
    assert!(
        text.contains("# kept") && text.contains("future-key = true"),
        "{text}"
    );
    assert!(text.contains("\"Interview\""), "{text}");
    assert!(text.contains("EVENING"), "{text}");
    assert!(profiles(&mut c)[0].default);
    // Wrong model, unknown model, unknown profile.
    let msg = error_text(c.call(&Request::SetDefaultProfile {
        model: "wireless-micro".into(),
        name: Some("EVENING".into()),
    }));
    assert!(msg.contains("is for the podmic-usb model"), "{msg}");
    let msg = error_text(c.call(&Request::SetDefaultProfile {
        model: "toaster".into(),
        name: None,
    }));
    assert!(msg.contains("no device model called"), "{msg}");
    let msg = error_text(c.call(&Request::SetDefaultProfile {
        model: "podmic-usb".into(),
        name: Some("Nope".into()),
    }));
    assert!(msg.contains("no profile called"), "{msg}");

    // Delete the active profile: the file goes, the device's marker is cleared, the default too.
    let (dev, _) = state(&mut c, "sim-podmic-usb");
    assert_eq!(dev.profile.as_deref(), Some("EVENING"));
    // Drop the events so far; the next ones must be those of the delete.
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    while let Ok(Some(_)) = nv_ipc::recv::<Event>(&mut sub.reader) {}
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert_eq!(
        c.call(&Request::DeleteProfile {
            name: "EVENING".into()
        }),
        Response::Deleted {
            name: "EVENING".into()
        }
    );
    let d = device_changed(&mut sub);
    assert_eq!((d.profile, d.edited), (None, false));
    assert_eq!(sub.recv::<Event>(), Some(Event::ProfilesChanged));
    assert!(profiles(&mut c).is_empty());
    let left = fs::read_dir(temp.0.join("config/norse-voice/profiles"))
        .unwrap()
        .count();
    assert_eq!(left, 0, "the profile file is gone");
    let text = fs::read_to_string(temp.0.join(cfg)).unwrap();
    assert!(
        !text.contains("EVENING") && text.contains("\"Interview\""),
        "{text}"
    );
    let msg = error_text(c.call(&Request::DeleteProfile {
        name: "EVENING".into(),
    }));
    assert!(msg.contains("nothing was deleted"), "{msg}");

    // Clearing a default.
    c.call(&save("Second", false));
    c.call(&Request::SetDefaultProfile {
        model: "podmic-usb".into(),
        name: Some("Second".into()),
    });
    assert_eq!(
        c.call(&Request::SetDefaultProfile {
            model: "podmic-usb".into(),
            name: None
        }),
        Response::DefaultSet {
            model: "podmic-usb".into(),
            name: None
        }
    );
    assert!(!profiles(&mut c)[0].default);

    // A settings file the service cannot read is never overwritten.
    temp.write(cfg, "[default-profile\n");
    let msg = error_text(c.call(&Request::SetDefaultProfile {
        model: "podmic-usb".into(),
        name: Some("Second".into()),
    }));
    assert!(msg.contains("left unchanged"), "{msg}");
    assert_eq!(
        fs::read_to_string(temp.0.join(cfg)).unwrap(),
        "[default-profile\n"
    );
}

#[test]
fn profile_entries_of_the_wrong_kind_are_skipped_with_a_reason_and_never_sent() {
    let temp = Temp::new();
    temp.write(
        "config/norse-voice/profiles/odd.toml",
        "name = \"Odd\"\ndevice = \"podmic-usb\"\n\n[values]\n\"input.gain\" = \"loud\"\n\
         \"comp.enabled\" = 3.5\n\"input.mute\" = true\n\"processing.mode\" = [1]\n\"no.such\" = 1\n",
    );
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let mut c = daemon.conn();
    // The file is listed although some entries are not values at all.
    assert_eq!(profiles(&mut c)[0].name, "Odd");
    let Response::Applied { applied, skipped } = c.call(&Request::ApplyProfile {
        device: "sim-podmic-usb".into(),
        name: "Odd".into(),
    }) else {
        panic!("applied")
    };
    assert_eq!(applied, 1, "only input.mute fits");
    let ids: Vec<&str> = skipped.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        ids,
        ["comp.enabled", "input.gain", "no.such", "processing.mode"]
    );
    let why = |id: &str| &skipped.iter().find(|(p, _)| p == id).unwrap().1;
    assert!(
        why("input.gain").contains("string"),
        "{}",
        why("input.gain")
    );
    assert!(
        why("comp.enabled").contains("another kind of value"),
        "{}",
        why("comp.enabled")
    );
    assert!(
        why("no.such").contains("no setting called"),
        "{}",
        why("no.such")
    );
    // Nothing of the wrong kind reached the device.
    let (_, params) = state(&mut c, "sim-podmic-usb");
    assert_eq!(value_of(&params, "input.gain"), Some(Value::Number(40.0)));
    assert_eq!(value_of(&params, "input.mute"), Some(Value::Bool(true)));
}

#[test]
fn a_too_long_request_line_closes_the_connection_and_the_service_goes_on() {
    use std::io::Write;
    let temp = Temp::new();
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    let mut c = daemon.conn();
    let huge = vec![b'x'; nv_ipc::MAX_REQUEST_LINE + 10];
    // The service stops reading at the limit, so the write may fail half way; that is fine.
    let _ = c.writer.write_all(&huge);
    let r: Option<Response> = nv_ipc::recv(&mut c.reader).ok().flatten();
    if let Some(r) = r {
        assert!(error_text(r).contains("connection is closed"));
    }
    assert!(
        nv_ipc::recv::<Response>(&mut c.reader)
            .ok()
            .flatten()
            .is_none()
    );
    // Others are served as before.
    let mut d = daemon.conn();
    assert!(matches!(
        d.call(&Request::Devices),
        Response::Devices { .. }
    ));
}

#[test]
fn event_streams_are_limited_and_a_stuck_subscriber_does_not_stall_the_service() {
    let temp = Temp::new();
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb"]);
    // One subscriber that never reads.
    let mut stuck = daemon.conn();
    assert_eq!(stuck.call(&Request::Subscribe), Response::Subscribed);
    let mut subs = vec![];
    for _ in 1..nv_daemon::service::MAX_SUBSCRIBERS {
        let mut s = daemon.conn();
        assert_eq!(s.call(&Request::Subscribe), Response::Subscribed);
        subs.push(s);
    }
    let mut extra = daemon.conn();
    let msg = error_text(extra.call(&Request::Subscribe));
    assert!(msg.contains("limit"), "{msg}");

    // Fill the stuck subscriber's buffer: many changes, each answered quickly.
    let mut c = daemon.conn();
    let started = Instant::now();
    for i in 0..3000 {
        let gain = if i % 2 == 0 { 30.0 } else { 31.0 };
        assert!(matches!(
            c.call(&set("sim-podmic-usb", "input.gain", Value::Number(gain))),
            Response::Set { .. }
        ));
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the service waited on a subscriber: {:?}",
        started.elapsed()
    );
    // The stuck one was dropped (its stream ends after what was buffered), which frees a place.
    drop(stuck);
    drop(subs.pop());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut s = daemon.conn();
        if s.call(&Request::Subscribe) == Response::Subscribed {
            break;
        }
        assert!(Instant::now() < deadline, "no place freed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_socket_folder_must_be_private() {
    let temp = Temp::new();
    let open = temp.0.join("open");
    fs::create_dir_all(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    let sock = open.join("d.sock");
    let out = temp
        .command(&["--socket", sock.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("can be written by other users"), "{err}");

    // A link where the folder should be is refused too.
    let link = temp.0.join("linked");
    std::os::unix::fs::symlink(&open, &link).unwrap();
    let out = temp
        .command(&["--socket", link.join("d.sock").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!open.join("d.sock").exists());
}

/// The next event on a subscribed connection, which must be a `DeviceChanged`.
fn device_changed(sub: &mut Conn) -> nv_ipc::DeviceSummary {
    match sub.recv::<Event>().expect("an event") {
        Event::DeviceChanged { device } => device,
        other => panic!("expected DeviceChanged, got {other:?}"),
    }
}

fn summary_of(c: &mut Conn, id: &str) -> nv_ipc::DeviceSummary {
    state(c, id).0
}

#[test]
fn the_active_profile_and_its_edited_flag_are_shared_state() {
    let temp = Temp::new();
    temp.write(
        "config/norse-voice/profiles/loud.toml",
        "name = \"Loud\"\ndevice = \"podmic-usb\"\n\n[values]\n\"input.gain\" = 50.0\n\
         \"processing.mode\" = 1\n",
    );
    temp.write(
        "config/norse-voice/config.toml",
        "[default-profile]\n\"podmic-usb\" = \"Loud\"\n",
    );
    let daemon = Daemon::start(&temp, &["--sim", "podmic-usb,wireless-micro"]);
    let mut c = daemon.conn();
    let mut sub = daemon.conn();
    assert_eq!(sub.call(&Request::Subscribe), Response::Subscribed);
    let id = "sim-podmic-usb";

    // The default profile was applied at start.
    let s = summary_of(&mut c, id);
    assert_eq!(s.profile.as_deref(), Some("Loud"));
    assert!(!s.edited);
    // A device without a profile has none.
    let other = summary_of(&mut c, "sim-wireless-micro");
    assert_eq!((other.profile, other.edited), (None, false));

    // A Set after that marks it edited, with one DeviceChanged after the ParamChanged.
    c.call(&set(id, "input.gain", Value::Number(30.0)));
    assert!(matches!(
        sub.recv::<Event>().unwrap(),
        Event::ParamChanged { .. }
    ));
    let d = device_changed(&mut sub);
    assert_eq!((d.profile.as_deref(), d.edited), (Some("Loud"), true));
    assert!(summary_of(&mut c, id).edited);

    // Another Set does not announce again: the next event is the one from re-applying.
    c.call(&set(id, "input.gain", Value::Number(31.0)));
    assert!(matches!(
        sub.recv::<Event>().unwrap(),
        Event::ParamChanged { .. }
    ));
    let Response::Applied { applied, .. } = c.call(&Request::ApplyProfile {
        device: id.into(),
        name: "Loud".into(),
    }) else {
        panic!("applied")
    };
    assert_eq!(applied, 2);
    // Two parameters changed (gain, and the choice if it differed), but only one DeviceChanged.
    let mut changed = 0;
    let mut last = None;
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    while let Ok(Some(ev)) = nv_ipc::recv::<Event>(&mut sub.reader) {
        if let Event::DeviceChanged { device } = ev {
            changed += 1;
            last = Some(device);
        }
    }
    assert_eq!(changed, 1);
    let last = last.unwrap();
    assert_eq!(
        (last.profile.as_deref(), last.edited),
        (Some("Loud"), false)
    );
    assert!(!summary_of(&mut c, id).edited);
    sub.reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    // Saving under a new name makes that the active profile; a refused Set changes nothing.
    c.call(&set(id, "comp.ratio", Value::Number(99.0)));
    assert!(!summary_of(&mut c, id).edited);
    c.call(&set(id, "comp.ratio", Value::Number(3.0)));
    assert!(summary_of(&mut c, id).edited);
    assert_eq!(
        c.call(&Request::SaveProfile {
            device: id.into(),
            name: "Mine".into(),
            create_only: false,
        }),
        Response::Saved {
            name: "Mine".into()
        }
    );
    let s = summary_of(&mut c, id);
    assert_eq!((s.profile.as_deref(), s.edited), (Some("Mine"), false));
    let Response::Devices { devices } = c.call(&Request::Devices) else {
        panic!("devices")
    };
    let listed = devices.iter().find(|d| d.id == id).unwrap();
    assert_eq!(listed.profile.as_deref(), Some("Mine"));
}
