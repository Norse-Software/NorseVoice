//! The PipeWire backend against a **private** PipeWire instance: its own runtime folder, its own
//! config with only a null source in it, no session manager, no ALSA, no D-Bus. The person's own
//! PipeWire and every real audio device stay untouched: the engine is pointed at the private
//! instance by `PIPEWIRE_RUNTIME_DIR` and `XDG_RUNTIME_DIR` (and `PIPEWIRE_REMOTE` is removed).
//!
//! Skipped (with a note) when no `pipewire` program is installed. Without a session manager
//! nothing links the engine's stream to the source, so no samples flow: this checks that the
//! engine finds the source with its properties, opens and closes a stream on it, and stops at the
//! end of its input. Audio flowing through real PipeWire is not tested here.

#![cfg(feature = "pipewire")]

use nv_audio::proto::{Command, PROTOCOL, Probe, Report, Target};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

const ENGINE: &str = env!("CARGO_BIN_EXE_norse-voice-engine");

/// Everything inside one temporary folder; the private PipeWire is killed and the folder removed
/// on drop.
struct Private {
    dir: PathBuf,
    daemon: Option<Child>,
}

impl Drop for Private {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Keeps a program inside the private instance. The person's own PipeWire settings in
/// `~/.config/pipewire` are never read (`XDG_CONFIG_HOME` points here); the installed defaults
/// (`client.conf`) are, since a client needs them.
fn private_env(c: &mut Process, dir: &Path) {
    c.env("PIPEWIRE_RUNTIME_DIR", dir.join("run"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env_remove("PIPEWIRE_CONFIG_DIR")
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("PIPEWIRE_DEBUG");
}

const CONFIG: &str = r#"
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    support.dbus = false
    default.clock.rate = 48000
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access args = { } }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
]
context.objects = [
    { factory = adapter
        args = {
            factory.name      = support.null-audio-sink
            node.name         = nv-test-source
            node.description  = "Norse Voice test source"
            media.class       = "Audio/Source/Virtual"
            audio.position    = "FL,FR"
            device.vendor.id  = "0x19f7"
            device.product.id = "0x006a"
            device.sysfs.path = "/devices/test/usb9/9-9/9-9:1.0/sound/card99"
        }
    }
    { factory = adapter
        args = {
            factory.name      = support.null-audio-sink
            node.name         = nv-generic-mic
            node.description  = "Generic Laptop Mic"
            media.class       = "Audio/Source/Virtual"
            audio.position    = "MONO"
        }
    }
]
"#;

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(program))
        .find(|p| p.is_file())
}

fn start() -> Option<Private> {
    let Some(pipewire) = which("pipewire") else {
        eprintln!("SKIPPED: no pipewire program is installed");
        return None;
    };
    let dir = std::env::temp_dir().join(format!("nv-audio-pw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["run", "config", "state"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let conf = dir.join("config/nv-test.conf");
    std::fs::write(&conf, CONFIG).unwrap();
    let mut private = Private { dir, daemon: None };
    let mut c = Process::new(pipewire);
    c.arg("-c")
        .arg(&conf)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    private_env(&mut c, &private.dir);
    private.daemon = Some(c.spawn().expect("start the private pipewire"));
    let socket = private.dir.join("run/pipewire-0");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "the private pipewire did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(private)
}

fn engine(private: &Private, args: &[&str]) -> Process {
    let mut c = Process::new(ENGINE);
    c.args(args);
    private_env(&mut c, &private.dir);
    c
}

#[test]
fn the_engine_finds_opens_and_closes_a_private_null_source() {
    let Some(private) = start() else {
        return;
    };

    let out = engine(&private, &["--probe"])
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let probe: Probe = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(probe.backend, "pipewire");
    assert!(probe.version.is_some(), "{probe:?}");
    let ours = probe
        .nodes
        .iter()
        .find(|n| n.name == "nv-test-source")
        .unwrap_or_else(|| panic!("no test source in {probe:?}"));
    assert_eq!(
        ours.props.get("media.class").map(String::as_str),
        Some("Audio/Source/Virtual")
    );
    assert_eq!(ours.description, "Norse Voice test source");
    assert_eq!(ours.channels, Some(2));
    assert!(
        ours.serial.is_some(),
        "PipeWire assigns object.serial: {ours:?}"
    );
    let ours_serial = ours.serial;

    let generic = probe
        .nodes
        .iter()
        .find(|n| n.name == "nv-generic-mic")
        .unwrap_or_else(|| panic!("no generic source in {probe:?}"));
    assert_eq!(generic.description, "Generic Laptop Mic");
    assert_eq!(generic.channels, Some(1));
    assert!(generic.serial.is_some(), "{generic:?}");

    let mut child = engine(&private, &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut next = || -> Report {
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0, "the engine ended");
        serde_json::from_str(&line).unwrap()
    };
    assert!(matches!(
        next(),
        Report::Ready { protocol: PROTOCOL, ref backend, version: Some(_) } if backend == "pipewire"
    ));

    // Not this device: no node, and no other node instead.
    let other = Target::Usb {
        vendor: 0x19f7,
        product: 0x006a,
        port: "9-8".into(),
    };
    nv_ipc::send(
        &mut input,
        &Command::Open {
            device: "other".into(),
            target: other,
        },
    )
    .unwrap();
    assert!(
        matches!(next(), Report::Closed { error: Some(e), .. } if e.contains("no audio input"))
    );

    let ours = Target::Usb {
        vendor: 0x19f7,
        product: 0x006a,
        port: "9-9".into(),
    };
    nv_ipc::send(
        &mut input,
        &Command::Open {
            device: "d".into(),
            target: ours,
        },
    )
    .unwrap();
    assert_eq!(
        next(),
        Report::Opened {
            device: "d".into(),
            node: Some("nv-test-source".into())
        }
    );
    nv_ipc::send(&mut input, &Command::Close { device: "d".into() }).unwrap();
    loop {
        match next() {
            Report::Closed { device, error } if device == "d" => {
                assert_eq!(error, None);
                break;
            }
            Report::Format { .. } | Report::Meter { .. } => {}
            other => panic!("{other:?}"),
        }
    }

    // Generic PipeWire source (no USB vendor/product/sysfs overlay) addressed by node name.
    nv_ipc::send(
        &mut input,
        &Command::Open {
            device: "pw:nv-generic-mic".into(),
            target: Target::Node {
                name: "nv-generic-mic".into(),
                serial: None,
            },
        },
    )
    .unwrap();
    assert_eq!(
        next(),
        Report::Opened {
            device: "pw:nv-generic-mic".into(),
            node: Some("nv-generic-mic".into())
        }
    );
    nv_ipc::send(
        &mut input,
        &Command::Close {
            device: "pw:nv-generic-mic".into(),
        },
    )
    .unwrap();
    loop {
        match next() {
            Report::Closed { device, error } if device == "pw:nv-generic-mic" => {
                assert_eq!(error, None);
                break;
            }
            Report::Format { .. } | Report::Meter { .. } => {}
            other => panic!("{other:?}"),
        }
    }

    // Node target with matching serial succeeds; wrong serial is refused cleanly.
    nv_ipc::send(
        &mut input,
        &Command::Open {
            device: "pw:nv-test-source".into(),
            target: Target::Node {
                name: "nv-test-source".into(),
                serial: ours_serial,
            },
        },
    )
    .unwrap();
    assert_eq!(
        next(),
        Report::Opened {
            device: "pw:nv-test-source".into(),
            node: Some("nv-test-source".into())
        }
    );
    nv_ipc::send(
        &mut input,
        &Command::Close {
            device: "pw:nv-test-source".into(),
        },
    )
    .unwrap();
    loop {
        match next() {
            Report::Closed { device, error } if device == "pw:nv-test-source" => {
                assert_eq!(error, None);
                break;
            }
            Report::Format { .. } | Report::Meter { .. } => {}
            other => panic!("{other:?}"),
        }
    }

    nv_ipc::send(
        &mut input,
        &Command::Open {
            device: "pw:wrong-serial".into(),
            target: Target::Node {
                name: "nv-test-source".into(),
                serial: Some(u64::MAX),
            },
        },
    )
    .unwrap();
    assert!(matches!(
        next(),
        Report::Closed { device, error: Some(e) } if device == "pw:wrong-serial" && e.contains("serial")
    ));

    drop(input);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(Instant::now() < deadline, "the engine did not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
}
