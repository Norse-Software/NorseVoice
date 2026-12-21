//! The network half of a download (the `download` feature): HTTP with resume, the SHA-256 on
//! the fly and the atomic rename. Only the worker (`norse-voice-enhance`) compiles it; see
//! [`crate::download`] for the rules.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::catalog::{ModelInfo, check_start_url};
use crate::download::{ActiveDownload, CancelToken, DownloadRequest, Origin, Progress};
use crate::error::{Error, Result};
use crate::manager::{ModelManager, hash_into, hex, lock, sync_dir};
use crate::transport::{Transport, Ureq};

enum Msg {
    Head {
        status: u16,
        range: Option<(u64, Option<u64>)>,
    },
    Data(Vec<u8>),
    End,
    Failed(Error),
}

const CHUNK: usize = 256 * 1024;
const PROGRESS_EVERY: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(100);

/// Removes the model from the busy, active and cancel maps when the download ends.
struct ActiveGuard<'a> {
    mgr: &'a ModelManager,
    id: &'static str,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        lock(&self.mgr.active).remove(self.id);
        lock(&self.mgr.cancels).remove(self.id);
    }
}

struct Run<'a, F: FnMut(&Progress)> {
    mgr: &'a ModelManager,
    model: &'a ModelInfo,
    by: Origin,
    cancel: &'a CancelToken,
    progress: F,
    started: Instant,
    start_bytes: u64,
    last_sent: Option<Instant>,
}

impl<F: FnMut(&Progress)> Run<'_, F> {
    fn report(&mut self, bytes: u64, force: bool) {
        let now = Instant::now();
        if !force && self.last_sent.is_some_and(|t| now - t < PROGRESS_EVERY) {
            return;
        }
        self.last_sent = Some(now);
        let secs = self.started.elapsed().as_secs_f64();
        let got = bytes.saturating_sub(self.start_bytes);
        let bytes_per_s = if secs > 0.0 { got as f64 / secs } else { 0.0 };
        let eta_s = (bytes_per_s > 0.0)
            .then(|| self.model.bytes().saturating_sub(bytes) as f64 / bytes_per_s);
        let p = Progress {
            id: self.model.id(),
            by: self.by,
            bytes,
            total: self.model.bytes(),
            bytes_per_s,
            eta_s,
        };
        if let Some(a) = lock(&self.mgr.active).get_mut(self.model.id()) {
            a.progress = p.clone();
        }
        (self.progress)(&p);
    }
}

impl ModelManager {
    /// Downloads the model from its address on the list, blocking until it is installed,
    /// cancelled or failed. Returns the installed file.
    ///
    /// Opens the network only if the model is not already installed with the right sum. Checks
    /// the free space first. On a wrong sum the part file is deleted; on cancel, a network
    /// error or a stall it is kept for the next try.
    pub fn download(
        &self,
        req: &DownloadRequest,
        cancel: &CancelToken,
        progress: impl FnMut(&Progress),
    ) -> Result<PathBuf> {
        let model = self.model(req.id())?;
        check_start_url(model.url(), self.allow_loopback)?;
        let _busy = self.claim(model.id())?;
        let dest = self.file_path(model);

        // Already there? Then there is nothing to fetch.
        if let Ok(meta) = fs::metadata(&dest)
            && meta.is_file()
            && meta.len() == model.bytes()
        {
            let st = self.verify(model.id())?;
            if st.state == (crate::ModelState::Installed { verified: true }) {
                return Ok(dest);
            }
        }

        let _active = ActiveGuard {
            mgr: self,
            id: model.id(),
        };
        let mut run = Run {
            mgr: self,
            model,
            by: req.by(),
            cancel,
            progress,
            started: Instant::now(),
            start_bytes: 0,
            last_sent: None,
        };
        lock(&self.cancels).insert(model.id(), cancel.clone());
        lock(&self.active).insert(
            model.id(),
            ActiveDownload {
                title: model.title().to_string(),
                progress: Progress {
                    id: model.id(),
                    by: req.by(),
                    bytes: 0,
                    total: model.bytes(),
                    bytes_per_s: 0.0,
                    eta_s: None,
                },
            },
        );

        fs::create_dir_all(&self.dir)
            .map_err(|e| Error::io(format!("creating {}", self.dir.display()), e))?;
        let part_path = self.part_path(model);
        let mut part = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part_path)
            .map_err(|e| Error::io(format!("opening {}", part_path.display()), e))?;
        if part.try_lock().is_err() {
            return Err(Error::Busy(model.id().to_string()));
        }
        let mut have = part
            .metadata()
            .map_err(|e| Error::io("reading the part file", e))?
            .len();
        if have > model.bytes() {
            truncate(&mut part)?;
            have = 0;
        }
        // Resume: the sum covers the bytes already on disk.
        let mut hasher = Sha256::new();
        if have > 0 {
            part.seek(SeekFrom::Start(0))
                .map_err(|e| Error::io("reading the part file", e))?;
            hash_into(&mut part, &mut hasher, Some(have), Some(cancel))?;
        }
        if let Err(e) = self.check_space(model.bytes() - have) {
            if have == 0 {
                drop(part);
                let _ = fs::remove_file(&part_path);
            }
            return Err(e);
        }
        run.start_bytes = have;
        run.started = Instant::now();
        run.report(have, true);

        if have < model.bytes()
            && let Err(e) = self.fetch(&mut run, &mut part, &mut hasher, &mut have)
        {
            // An empty part file is no use for resuming.
            if have == 0 {
                drop(part);
                let _ = fs::remove_file(&part_path);
            }
            return Err(e);
        }

        let actual = hex(&hasher.finalize());
        if actual != model.sha256() {
            drop(part);
            let _ = fs::remove_file(&part_path);
            return Err(Error::ChecksumMismatch {
                id: model.id().to_string(),
                expected: model.sha256().to_string(),
                actual,
            });
        }
        part.sync_all()
            .map_err(|e| Error::io("writing the part file", e))?;
        fs::rename(&part_path, &dest)
            .map_err(|e| Error::io(format!("moving the file to {}", dest.display()), e))?;
        drop(part);
        sync_dir(&self.dir);
        self.write_stamp(model, &actual);
        run.report(model.bytes(), true);
        Ok(dest)
    }

    /// Fetches the rest of the file into `part`. The network runs on its own thread, so Cancel
    /// works at once even when the server hangs.
    fn fetch<F: FnMut(&Progress)>(
        &self,
        run: &mut Run<'_, F>,
        part: &mut File,
        hasher: &mut Sha256,
        have: &mut u64,
    ) -> Result<()> {
        let total = run.model.bytes();
        let from = *have;
        let (tx, rx) = mpsc::sync_channel::<Msg>(16);
        let transport = self.transport();
        let url = run.model.url().to_string();
        thread::Builder::new()
            .name("nv-models-download".into())
            .spawn(move || {
                let resp = match transport.get(&url, from) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.send(Msg::Failed(e));
                        return;
                    }
                };
                let head = Msg::Head {
                    status: resp.status,
                    range: resp.range,
                };
                if tx.send(head).is_err() {
                    return;
                }
                let mut body = resp.body;
                loop {
                    let mut buf = vec![0u8; CHUNK];
                    match body.read(&mut buf) {
                        Ok(0) => {
                            let _ = tx.send(Msg::End);
                            return;
                        }
                        Ok(n) => {
                            buf.truncate(n);
                            if tx.send(Msg::Data(buf)).is_err() {
                                return;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            let _ = tx.send(Msg::Failed(Error::Network(e.to_string())));
                            return;
                        }
                    }
                }
            })
            .map_err(|e| Error::io("starting the download thread", e))?;

        part.seek(SeekFrom::Start(from))
            .map_err(|e| Error::io("writing the part file", e))?;
        let mut last_data = Instant::now();
        loop {
            if run.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let msg = match rx.recv_timeout(POLL) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    if last_data.elapsed() > self.stall {
                        return Err(Error::Stalled);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::Network("the download stopped".into()));
                }
            };
            last_data = Instant::now();
            match msg {
                Msg::Head { status: 206, range } if range.map(|r| r.0) == Some(from) => {}
                Msg::Head { status: 200, .. } => {
                    // The server sent the whole file: start over.
                    if *have > 0 {
                        truncate(part)?;
                        *hasher = Sha256::new();
                        *have = 0;
                        run.start_bytes = 0;
                    }
                }
                Msg::Head { status: 206, .. } => {
                    return Err(Error::Network(
                        "the server sent the wrong byte range".into(),
                    ));
                }
                Msg::Head { status: 416, .. } => {
                    // The part file no longer fits the file on the server: drop it.
                    let _ = fs::remove_file(self.part_path(run.model));
                    return Err(Error::Http(416));
                }
                Msg::Head { status, .. } => return Err(Error::Http(status)),
                Msg::Data(buf) => {
                    let n = buf.len() as u64;
                    if *have + n > total {
                        let _ = fs::remove_file(self.part_path(run.model));
                        return Err(Error::SizeMismatch {
                            id: run.model.id().to_string(),
                            expected: total,
                            actual: *have + n,
                        });
                    }
                    part.write_all(&buf)
                        .map_err(|e| Error::io("writing the part file", e))?;
                    hasher.update(&buf);
                    *have += n;
                    run.report(*have, false);
                }
                Msg::End if *have == total => return Ok(()),
                Msg::End => {
                    return Err(Error::Network(format!(
                        "the connection closed after {have} of {total} bytes"
                    )));
                }
                Msg::Failed(e) => return Err(e),
            }
        }
    }
}

impl ModelManager {
    /// The HTTP client, made on first use.
    fn transport(&self) -> Arc<dyn Transport> {
        let mut t = lock(&self.transport);
        Arc::clone(t.get_or_insert_with(|| Arc::new(Ureq::with_loopback(self.allow_loopback))))
    }
}

fn truncate(part: &mut File) -> Result<()> {
    part.set_len(0)
        .and_then(|()| part.seek(SeekFrom::Start(0)).map(|_| ()))
        .map_err(|e| Error::io("emptying the part file", e))
}
