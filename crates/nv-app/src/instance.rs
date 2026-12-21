//! Is a window already open? A window holds an advisory lock on a small file in
//! `$XDG_RUNTIME_DIR` for as long as it runs; the tray (and the mini window's "Open app") only start
//! a new window when nobody holds it. Wayland does not let one program raise another's window, so
//! when the window is open nothing happens.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Which window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// The main window, `norse-voice`.
    Main,
    /// The mini window, `norse-voice --mini`.
    Mini,
    /// The tray, `norse-voice --tray` (one icon is enough).
    Tray,
}

impl Window {
    fn file_name(self) -> &'static str {
        match self {
            Window::Main => "norse-voice-window.lock",
            Window::Mini => "norse-voice-mini.lock",
            Window::Tray => "norse-voice-tray.lock",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Window::Main => &[],
            Window::Mini => &["--mini"],
            Window::Tray => &["--tray"],
        }
    }
}

/// The lock file of a window, in `$XDG_RUNTIME_DIR` (not in the service's socket folder, which the
/// service owns).
pub fn lock_path(w: Window) -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join(w.file_name()))
}

/// Holds the lock while it lives.
pub struct Held {
    _file: File,
}

/// Takes the lock at `path`. `None` when another program holds it (or it cannot be made).
pub fn hold_at(path: &Path) -> Option<Held> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    f.try_lock().ok()?;
    Some(Held { _file: f })
}

/// Takes the lock of window `w`, for the window's lifetime.
pub fn hold(w: Window) -> Option<Held> {
    hold_at(&lock_path(w)?)
}

/// True when a window holds the lock at `path`.
pub fn running_at(path: &Path) -> bool {
    let Ok(f) = OpenOptions::new().write(true).open(path) else {
        return false;
    };
    f.try_lock().is_err()
}

/// Starts window `w` unless it is already open. The child is waited for on a thread that sleeps
/// until it exits, so no zombie is left behind.
pub fn open(w: Window) -> std::io::Result<()> {
    if lock_path(w).is_some_and(|p| running_at(&p)) {
        return Ok(());
    }
    // The same program, so a tray from a package opens the window from the same package.
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("norse-voice"));
    let mut child = Command::new(exe).args(w.args()).spawn()?;
    std::thread::Builder::new()
        .name("nv-child".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::testdir::TempDir;

    #[test]
    fn a_held_lock_says_running_and_is_freed_on_drop() {
        let tmp = TempDir::new("lock");
        let p = tmp.path().join("w.lock");
        assert!(!running_at(&p), "no file: not running");
        let held = hold_at(&p).unwrap();
        assert!(running_at(&p));
        assert!(hold_at(&p).is_none(), "only one holder");
        drop(held);
        assert!(!running_at(&p));
    }
}
