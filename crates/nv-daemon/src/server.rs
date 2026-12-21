//! The socket: one instance per socket, one thread per client, a clean exit on SIGTERM and SIGINT.

use crate::service::Service;
use nv_ipc::{Request, Response, VERSION};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The most client connections at once (each has a thread). Far more than the app, tray, MCP and
/// a few CLI calls need; a client in a loop cannot exhaust the service's threads.
pub const MAX_CLIENTS: usize = 64;

/// One counted client connection; gives its place back when dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(count: &Arc<AtomicUsize>) -> Option<Slot> {
        count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MAX_CLIENTS).then_some(n + 1)
            })
            .ok()
            .map(|_| Slot(Arc::clone(count)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A bound socket that only this process owns.
pub struct Listener {
    listener: UnixListener,
    socket: PathBuf,
    lock_path: PathBuf,
    /// Held for the life of the process: proves that this instance owns the socket.
    _lock: File,
    /// Open client connections.
    clients: Arc<AtomicUsize>,
}

impl Listener {
    /// Binds `socket`. The folder is created with mode 0700 when missing (and forced to 0700 when
    /// `own_dir` says it is ours), the socket gets 0600. Fails when another live instance owns the
    /// socket; a stale socket left by a crash is removed.
    pub fn bind(socket: &Path, own_dir: bool) -> Result<Listener, String> {
        let dir = socket
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // `create` (not "create if missing") so a folder made by someone else in between is not
        // taken for ours: an existing one is checked below either way.
        match fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("could not create {}: {e}", dir.display())),
        }
        check_private_dir(dir, own_dir)?;

        let mut lock_name = socket.file_name().unwrap_or_default().to_os_string();
        lock_name.push(".lock");
        let lock_path = socket.with_file_name(lock_name);
        let lock = take_lock(&lock_path, socket)?;

        // We hold the lock, so a socket file still there is left over from a crash.
        if fs::symlink_metadata(socket).is_ok() {
            if UnixStream::connect(socket).is_ok() {
                return Err(format!(
                    "something else is answering on {}; stop it first (or give this one another \
                     --socket)",
                    socket.display()
                ));
            }
            fs::remove_file(socket)
                .map_err(|e| format!("could not remove the stale {}: {e}", socket.display()))?;
        }
        let listener = UnixListener::bind(socket)
            .map_err(|e| format!("could not listen on {}: {e}", socket.display()))?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("could not make {} private: {e}", socket.display()))?;
        Ok(Listener {
            listener,
            socket: socket.to_owned(),
            lock_path,
            _lock: lock,
            clients: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        &self.socket
    }

    /// Serves clients until `stop` is set (the signal thread sets it and connects once to wake
    /// the blocking `accept`). One thread per client.
    pub fn serve(&self, service: &Arc<Service>, stop: &AtomicBool) {
        for stream in self.listener.incoming() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            match stream {
                Ok(mut stream) => {
                    let Some(slot) = Slot::take(&self.clients) else {
                        let _ = nv_ipc::send(
                            &mut stream,
                            &Response::Error {
                                message: format!(
                                    "The service already has {MAX_CLIENTS} connections open, which \
                                     is its limit, so this one is closed. Close Norse Voice \
                                     programs you do not need, then try again."
                                ),
                            },
                        );
                        service.guard().warn(
                            "socket.full",
                            format!("Refused a client: {MAX_CLIENTS} connections are open"),
                        );
                        continue;
                    };
                    let for_client = Arc::clone(service);
                    let spawned =
                        std::thread::Builder::new()
                            .name("nv-client".into())
                            .spawn(move || {
                                let _slot = slot;
                                serve_client(&for_client, stream);
                            });
                    if let Err(e) = spawned {
                        service
                            .guard()
                            .warn("socket.thread", format!("No thread for a new client: {e}"));
                    }
                }
                Err(e) => {
                    service
                        .guard()
                        .warn("socket.accept", format!("A client could not connect: {e}"));
                    // Out of file descriptors and the like: do not spin.
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
    }
}

/// The socket folder must be a real folder (not a link), owned by this user, and not writable by
/// anyone else; otherwise another user could swap the socket or the lock file. Our own folder
/// (`$XDG_RUNTIME_DIR/norse-voice`) is made 0700 when it is not.
fn check_private_dir(dir: &Path, own_dir: bool) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("could not look at {}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "{} is not a folder (it may be a link); remove it, or give another --socket",
            dir.display()
        ));
    }
    if meta.uid() != rustix::process::getuid().as_raw() {
        return Err(format!(
            "{} belongs to another user, so the socket cannot be kept private there; give a \
             --socket in a folder of your own",
            dir.display()
        ));
    }
    if own_dir {
        if meta.mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("could not make {} private: {e}", dir.display()))?;
        }
    } else if meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} can be written by other users, so the socket cannot be kept private there; give a \
             --socket in a folder only you can write to",
            dir.display()
        ));
    }
    Ok(())
}

/// Opens and locks the lock file. Never follows a link, and checks that the locked file is still
/// the one at `lock_path` (an instance that just stopped removes its lock file; locking the
/// removed file would let two instances run).
fn take_lock(lock_path: &Path, socket: &Path) -> Result<File, String> {
    for _ in 0..3 {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(lock_path)
            .map_err(|e| format!("could not open {}: {e}", lock_path.display()))?;
        let _ = lock.set_permissions(fs::Permissions::from_mode(0o600));
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(format!(
                    "another norse-voiced is already running on {}; stop it first (or give this one \
                     another --socket)",
                    socket.display()
                ));
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(format!("could not lock {}: {e}", lock_path.display()));
            }
        }
        let held = lock
            .metadata()
            .map_err(|e| format!("could not look at {}: {e}", lock_path.display()))?;
        let same = fs::symlink_metadata(lock_path)
            .is_ok_and(|now| now.dev() == held.dev() && now.ino() == held.ino());
        if same {
            return Ok(lock);
        }
        // Removed (or replaced) while we locked it: try again with the file that is there now.
    }
    Err(format!(
        "the lock file {} keeps changing; is another norse-voiced starting and stopping?",
        lock_path.display()
    ))
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Closes the soundboard surfaces a connection opened when the connection ends, however it ends.
struct SurfaceGuard<'a> {
    service: &'a Service,
    open: HashSet<String>,
}

impl Drop for SurfaceGuard<'_> {
    fn drop(&mut self) {
        self.service.soundboard_connection_closed(&self.open);
    }
}

/// Handles one client until it disconnects. A panic while answering a request is caught: the
/// client gets an error and the service goes on.
fn serve_client(service: &Service, stream: UnixStream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    let mut client_name: Option<String> = None;
    let mut line = String::new();
    // The soundboard surfaces and leases this connection opened; closed again when it ends, so a
    // closed or crashed app does not keep the engine running (F40): when the last open surface
    // goes, endless sounds (Loop, Toggle, Hold) are stopped too.
    let mut surfaces = SurfaceGuard {
        service,
        open: HashSet::new(),
    };
    loop {
        match nv_ipc::read_line_limited(&mut reader, &mut line, nv_ipc::MAX_REQUEST_LINE) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                // Too long, or not UTF-8: answer once, then hang up (what follows is not usable).
                let message = format!(
                    "That request could not be read ({e}), so the connection is closed. Send one \
                     JSON object per line, at most {} KiB, as nv-ipc describes.",
                    nv_ipc::MAX_REQUEST_LINE / 1024
                );
                let _ = nv_ipc::send(&mut writer, &Response::Error { message });
                return;
            }
            Err(_) => return,
        }
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(line.trim_end()) {
            Ok(r) => r,
            Err(e) => {
                let msg = format!(
                    "That request could not be read ({e}). Send one JSON object per line, as \
                     nv-ipc describes."
                );
                if nv_ipc::send(&mut writer, &Response::Error { message: msg }).is_err() {
                    return;
                }
                continue;
            }
        };
        let response = match req {
            Request::Hello { version, client } => {
                if client_name.is_some() {
                    Response::Error {
                        message: "Hello was already sent on this connection.".into(),
                    }
                } else {
                    let ok = version == VERSION;
                    let _ = nv_ipc::send(
                        &mut writer,
                        &Response::Hello {
                            version: VERSION,
                            experimental: service.experimental(),
                        },
                    );
                    if !ok {
                        return; // the client sees the version and explains; we hang up
                    }
                    client_name = Some(client.trim().to_ascii_lowercase());
                    continue;
                }
            }
            _ if client_name.is_none() => Response::Error {
                message: format!(
                    "Say hello first: send {{\"op\":\"hello\",\"version\":{VERSION},\"client\":\"...\"}}."
                ),
            },
            Request::Subscribe => {
                let Ok(id) = service.subscribe(&writer) else {
                    return;
                };
                // The connection is now an event stream. Wait (blocking) until the client hangs up;
                // anything it sends is ignored.
                let mut sink = [0u8; 1024];
                while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                service.unsubscribe(id);
                return;
            }
            Request::Meters { device, points } => {
                match service.start_meters(&writer, &device, points) {
                    Ok(id) => {
                        // A meter stream now, holding a lease on the audio engine until the
                        // client hangs up (or the service ends the stream).
                        let mut sink = [0u8; 1024];
                        while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                        service.end_meters(id);
                        return;
                    }
                    Err(Some(message)) => Response::Error { message },
                    Err(None) => return,
                }
            }
            req => {
                let client = client_name.as_deref().unwrap_or("");
                let surface = crate::soundboard::surface_key(&req);
                // The service counts how many connections hold a surface, so a connection that
                // opens one it already holds, or closes one it does not hold, changes nothing.
                let repeat = surface
                    .as_ref()
                    .is_some_and(|(name, open)| surfaces.open.contains(name) == *open);
                let answer = if repeat {
                    Response::SoundboardStatus {
                        status: service.soundboard_status_snapshot(),
                    }
                } else {
                    catch_unwind(AssertUnwindSafe(|| service.handle_for_client(req, client)))
                        .unwrap_or_else(|_| {
                            service.guard().warn(
                                "client.panic",
                                "Answering a request failed; the service goes on",
                            );
                            Response::Error {
                                message:
                                    "The service hit an internal error with this request. It is \
                                          logged (norse-voiced --rustguard-log); the service keeps \
                                          running."
                                        .into(),
                            }
                        })
                };
                if let Some((name, open)) = surface
                    && !matches!(answer, Response::Error { .. })
                {
                    if open {
                        surfaces.open.insert(name);
                    } else {
                        surfaces.open.remove(&name);
                    }
                }
                answer
            }
        };
        if nv_ipc::send(&mut writer, &response).is_err() {
            return;
        }
    }
}
