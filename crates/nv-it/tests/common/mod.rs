//! Shared helpers: finding the binaries, a temporary XDG tree, and a running service.
//!
//! # How the binaries are found
//!
//! Cargo only builds a package's binaries for that package's own integration tests, and these
//! tests live in their own package. So the tests look for the binaries in the folders above
//! the test executable (`<target>/<profile>/norse-voiced` and so on, which works for any
//! `CARGO_TARGET_DIR`), under `CARGO_TARGET_DIR`, or in the folder named by `NV_BIN_DIR`. Build
//! them first:
//!
//! ```text
//! cargo build -p nv-daemon -p nv-cli -p nv-mcp && cargo test -p nv-it
//! ```
//!
//! When a binary is missing the test prints why and passes without running (a skip), so a plain
//! `cargo test --workspace` stays green. Set `NV_IT_REQUIRE=1` to make a missing binary a failure
//! (for CI).

#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Looks for `name` in `NV_BIN_DIR`, then in every folder above the test executable (and the
/// `debug` and `release` folders next to each), then under `CARGO_TARGET_DIR`. Cargo's folder
/// layout differs between setups (a separate build-dir puts test executables deep inside the
/// target folder), so walking upwards is more robust than counting parents.
fn find(name: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("NV_BIN_DIR") {
        candidates.push(PathBuf::from(d));
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1) {
            candidates.push(dir.to_path_buf());
            candidates.push(dir.join("debug"));
            candidates.push(dir.join("release"));
        }
    }
    if let Some(t) = std::env::var_os("CARGO_TARGET_DIR") {
        let t = PathBuf::from(t);
        candidates.push(t.join("debug"));
        candidates.push(t.join("release"));
    }
    candidates
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The path of a built binary, or `None` after printing why the test is skipped.
pub fn binary(name: &str) -> Option<PathBuf> {
    if let Some(path) = find(name) {
        return Some(path);
    }
    let msg = format!(
        "{name} was not found. Build it first: cargo build -p nv-daemon -p nv-cli -p nv-mcp \
         (or set NV_BIN_DIR to the folder holding the binaries)"
    );
    assert!(
        std::env::var_os("NV_IT_REQUIRE").is_none(),
        "required binary missing: {msg}"
    );
    eprintln!("SKIPPED: {msg}");
    None
}

/// A temporary folder with `run/`, `config/`, `state/` and `usb/` inside, removed on drop.
pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new() -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-it-{}-{}",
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

    pub fn socket(&self) -> PathBuf {
        self.0.join("run/norse-voice/daemon.sock")
    }

    /// Environment that keeps a program inside this folder.
    pub fn apply_env(&self, c: &mut Command) {
        c.env("XDG_RUNTIME_DIR", self.0.join("run"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("HOME", &self.0)
            // Never a real disk's Trash, even when the temp folder is on a mounted disk.
            .env("NV_TRASH_NO_MOUNT", "1")
            .env_remove("RUSTGUARD");
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A running `norse-voiced` with a simulated PodMic USB and Wireless Micro; killed on drop.
pub struct Daemon {
    pub child: Child,
    pub socket: PathBuf,
}

impl Daemon {
    pub fn start(bin: &Path, temp: &Temp) -> Daemon {
        Daemon::start_with(bin, temp, &[])
    }

    /// [`Daemon::start`] with more options for the service.
    pub fn start_with(bin: &Path, temp: &Temp, extra: &[&std::ffi::OsStr]) -> Daemon {
        let mut c = Command::new(bin);
        c.args(["--sim", "podmic-usb,wireless-micro", "--socket"])
            .arg(temp.socket())
            .args(extra)
            .arg("--usb-root")
            .arg(temp.0.join("usb"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        temp.apply_env(&mut c);
        let child = c.spawn().expect("start norse-voiced");
        let mut d = Daemon {
            child,
            socket: temp.socket(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if UnixStream::connect(&d.socket).is_ok() {
                return d;
            }
            if let Some(status) = d.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "norse-voiced did not start listening"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
