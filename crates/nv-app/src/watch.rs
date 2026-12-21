//! Waits for the service's socket to appear, without polling (zero idle cost).
//!
//! The socket lives in `$XDG_RUNTIME_DIR/norse-voice/`, a folder the service makes. [`SocketWatch`]
//! watches that folder with inotify for the socket being created; while the folder does not exist
//! it watches the folder above for the folder being created. The thread sleeps in a blocking read
//! and wakes only when something happens there.
//!
//! Use: make the watch first, then try to connect, then [`SocketWatch::wait`] if that failed. A
//! socket made between the two steps is not missed, because the watch was already set.

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

/// Watches for a socket file being (re)created.
pub struct SocketWatch {
    inotify: Inotify,
    /// The folder the socket lives in.
    dir: PathBuf,
    /// The socket's file name.
    name: OsString,
    /// The folder's name inside its parent.
    dir_name: OsString,
    /// Watch on the socket folder, when it exists.
    dir_wd: Option<WatchDescriptor>,
    /// Watch on the folder above, while the socket folder does not exist.
    parent_wd: Option<WatchDescriptor>,
}

impl SocketWatch {
    /// Starts watching for `socket`.
    pub fn new(socket: &Path) -> io::Result<SocketWatch> {
        let bad = || io::Error::new(io::ErrorKind::InvalidInput, "the socket path has no folder");
        let dir = socket.parent().ok_or_else(bad)?.to_path_buf();
        let name = socket.file_name().ok_or_else(bad)?.to_os_string();
        let dir_name = dir.file_name().ok_or_else(bad)?.to_os_string();
        let mut w = SocketWatch {
            inotify: Inotify::init()?,
            dir,
            name,
            dir_name,
            dir_wd: None,
            parent_wd: None,
        };
        w.arm()?;
        Ok(w)
    }

    /// For the standard socket ([`nv_ipc::socket_path`]).
    pub fn standard() -> io::Result<SocketWatch> {
        let path = nv_ipc::socket_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
        SocketWatch::new(&path)
    }

    /// The socket's path.
    pub fn socket(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    /// Sets the watches the current state needs. True when the socket folder was just found and
    /// the socket is already in it.
    fn arm(&mut self) -> io::Result<bool> {
        if self.dir_wd.is_some() {
            return Ok(false);
        }
        let mask = WatchMask::CREATE
            | WatchMask::ATTRIB
            | WatchMask::MOVED_TO
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF;
        match self.inotify.watches().add(&self.dir, mask) {
            Ok(wd) => {
                self.dir_wd = Some(wd);
                if let Some(p) = self.parent_wd.take() {
                    // The folder above is busy (other programs keep files there); stop listening.
                    let _ = self.inotify.watches().remove(p);
                }
                Ok(self.dir.join(&self.name).exists())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if self.parent_wd.is_none() {
                    let parent = self.dir.parent().ok_or(e)?;
                    let wd = self.inotify.watches().add(
                        parent,
                        WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::ONLYDIR,
                    )?;
                    self.parent_wd = Some(wd);
                    // The folder may have been made between the two calls.
                    if self.dir.is_dir() {
                        return self.arm();
                    }
                }
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Blocks until the socket is created (or replaced) in its folder.
    pub fn wait(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 4096];
        loop {
            let mut found = false;
            let mut dir_gone = false;
            let mut dir_made = false;
            for ev in self.inotify.read_events_blocking(&mut buf)? {
                if Some(&ev.wd) == self.dir_wd.as_ref() {
                    if ev.mask.intersects(
                        EventMask::IGNORED | EventMask::DELETE_SELF | EventMask::MOVE_SELF,
                    ) {
                        dir_gone = true;
                    } else if ev.name == Some(self.name.as_os_str()) {
                        found = true;
                    }
                } else if Some(&ev.wd) == self.parent_wd.as_ref()
                    && ev.name == Some(self.dir_name.as_os_str())
                {
                    dir_made = true;
                }
            }
            if dir_gone && let Some(wd) = self.dir_wd.take() {
                let _ = self.inotify.watches().remove(wd);
            }
            if (dir_gone || dir_made) && self.arm()? {
                found = true;
            }
            if found {
                return Ok(());
            }
        }
    }
}

/// Tries `connect` a few times over a short moment. Used right after the socket appeared: the
/// service binds the socket a moment before it accepts. Bounded: never a polling loop.
pub fn connect_soon<T, E>(mut connect: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let mut tries = 0;
    loop {
        match connect() {
            Ok(v) => return Ok(v),
            Err(e) if tries >= 4 => return Err(e),
            Err(_) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50 * tries));
            }
        }
    }
}

/// Waits on a thread for the service's socket, for a window showing "the service is not running".
/// At most one thread at a time; it sleeps in an inotify read and ends after it fired once.
#[derive(Default)]
pub struct ServiceWait {
    rx: Option<Receiver<()>>,
}

impl ServiceWait {
    /// Starts waiting, unless a wait is already running. `wake` is called (on the watch thread)
    /// once the service accepts connections, so the window can repaint and call [`Self::appeared`].
    pub fn start(&mut self, wake: impl FnOnce() + Send + 'static) {
        if self.rx.is_some() {
            return;
        }
        let Ok(mut watch) = SocketWatch::standard() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("nv-socket-watch".into())
            .spawn(move || {
                if watch.wait().is_ok() {
                    let path = watch.socket();
                    let _ = connect_soon(|| UnixStream::connect(&path));
                    let _ = tx.send(());
                    wake();
                }
            });
        if spawned.is_ok() {
            self.rx = Some(rx);
        }
    }

    /// True once, after the socket appeared. Never blocks.
    pub fn appeared(&mut self) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        match rx.try_recv() {
            Ok(()) => {
                self.rx = None;
                true
            }
            Err(TryRecvError::Disconnected) => {
                self.rx = None;
                false
            }
            Err(TryRecvError::Empty) => false,
        }
    }
}

#[cfg(test)]
pub mod testdir {
    //! A temporary folder for tests, removed on drop.

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh, empty folder under the system temp folder.
    pub struct TempDir(PathBuf);

    impl TempDir {
        /// Makes one.
        pub fn new(tag: &str) -> TempDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let p =
                std::env::temp_dir().join(format!("nv-app-test-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        /// Its path.
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testdir::TempDir;
    use super::*;
    use std::os::unix::net::UnixListener;

    fn waits_for(socket: PathBuf, make: impl FnOnce() + Send + 'static) {
        let mut w = SocketWatch::new(&socket).unwrap();
        let (tx, rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            w.wait().unwrap();
            tx.send(()).unwrap();
        });
        // Not woken by nothing.
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        make();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the watch saw the socket");
        t.join().unwrap();
    }

    #[test]
    fn sees_a_socket_made_in_an_existing_folder() {
        let tmp = TempDir::new("watch-a");
        let dir = tmp.path().join("norse-voice");
        std::fs::create_dir(&dir).unwrap();
        // Other files in the folder do not count.
        let sock = dir.join("daemon.sock");
        let s2 = sock.clone();
        let d2 = dir.clone();
        waits_for(sock, move || {
            std::fs::write(d2.join("other"), b"x").unwrap();
            let _l = UnixListener::bind(&s2).unwrap();
        });
    }

    #[test]
    fn sees_a_socket_when_the_folder_is_made_later() {
        let tmp = TempDir::new("watch-b");
        let dir = tmp.path().join("norse-voice");
        let sock = dir.join("daemon.sock");
        let s2 = sock.clone();
        waits_for(sock, move || {
            std::fs::create_dir(&dir).unwrap();
            // Give the watcher a moment to move its watch into the new folder, as the service
            // takes a moment between making the folder and binding.
            std::thread::sleep(Duration::from_millis(50));
            let _l = UnixListener::bind(&s2).unwrap();
        });
    }

    #[test]
    fn sees_a_socket_made_again_after_the_folder_was_removed() {
        let tmp = TempDir::new("watch-c");
        let dir = tmp.path().join("norse-voice");
        std::fs::create_dir(&dir).unwrap();
        let sock = dir.join("daemon.sock");
        let mut w = SocketWatch::new(&sock).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let d2 = dir.clone();
        let s2 = sock.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            std::fs::create_dir(&d2).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let _l = UnixListener::bind(&s2).unwrap();
        });
        w.wait().unwrap();
        t.join().unwrap();
        assert!(sock.exists());
    }

    #[test]
    fn connect_soon_gives_up_after_a_few_tries() {
        let mut n = 0;
        let r: Result<(), ()> = connect_soon(|| {
            n += 1;
            Err(())
        });
        assert!(r.is_err());
        assert_eq!(n, 5);
        let mut m = 0;
        let r: Result<u32, ()> = connect_soon(|| {
            m += 1;
            if m == 2 { Ok(7) } else { Err(()) }
        });
        assert_eq!(r, Ok(7));
    }
}
