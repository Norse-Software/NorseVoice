//! The assistant (MCP) cannot write to a device while a recording runs (night decision 4).
//! Simulated device only; the same rule applies to real ones.

use nv_core::Value;
use nv_ipc::{Client, Request, Response, StudioCaller};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

#[allow(dead_code)]
struct SecurityEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    home: PathBuf,
    recordings: PathBuf,
    exports: PathBuf,
    outside: PathBuf,
}

impl SecurityEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("home");
        let outside = root.join("outside");
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "state",
            "music/Norse Voice",
            "exports",
            "usb",
            "home",
            "outside",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            socket: root.join("run/norse-voice/daemon.sock"),
            home,
            recordings: root.join("music/Norse Voice"),
            exports: root.join("exports"),
            outside,
            tmp,
        }
    }

    fn start(&self, args: &[&str]) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .arg("--usb-root")
            .arg(root.join("usb"))
            .arg("--no-hardware")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", &self.home)
            .env("NV_LOGIND_BUS", "off")
            .env("NV_TRASH_NO_MOUNT", "1")
            .env_remove("RUSTGUARD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = cmd.spawn().unwrap();
        let mut d = RunningDaemon {
            child,
            socket: self.socket.clone(),
        };
        d.wait_ready();
        d
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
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

fn set(c: &mut Client, v: u8) -> Response {
    c.call(&Request::Set {
        device: "sim-wireless-micro".into(),
        param: "output.level".into(),
        value: Value::Choice(v),
    })
    .unwrap()
}

#[test]
fn the_assistant_cannot_set_mute_or_apply_while_recording() {
    let env = SecurityEnv::new();
    let daemon = env.start(&["--sim", "wireless-micro"]);
    let mut app = daemon.client("gui");
    let mut mcp = daemon.client("mcp");

    // Before a recording the assistant may write (within its own limits).
    assert!(matches!(set(&mut mcp, 2), Response::Set { .. }));

    let started = app
        .call(&Request::StudioStart {
            name: Some("Guarded".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    assert!(
        matches!(started, Response::StudioTransport { .. }),
        "{started:?}"
    );

    let refused = set(&mut mcp, 0);
    let Response::Error { message } = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(
        message.contains("while a recording is running"),
        "{message}"
    );
    let applied = mcp
        .call(&Request::ApplyProfile {
            device: "sim-wireless-micro".into(),
            name: "Anything".into(),
        })
        .unwrap();
    let Response::Error { message } = applied else {
        panic!("expected a refusal, got {applied:?}");
    };
    assert!(
        message.contains("while a recording is running"),
        "{message}"
    );

    // The person can still change settings during the recording.
    assert!(matches!(set(&mut app, 1), Response::Set { .. }));

    let stopped = app
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();
    assert!(
        matches!(stopped, Response::StudioTransport { .. }),
        "{stopped:?}"
    );
    assert!(matches!(set(&mut mcp, 2), Response::Set { .. }));
}
