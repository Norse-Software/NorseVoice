//! A tiny HTTP/1.1 server on 127.0.0.1 for download tests, in the test process. Only test builds
//! and the `test-support` feature (dev-dependencies) have it; it pairs with
//! [`test_entry`](crate::test_entry) and [`ModelManager::for_tests`](crate::ModelManager::for_tests).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How the server answers.
#[derive(Clone, Debug)]
pub enum Mode {
    /// The file, honouring `Range`.
    Normal,
    /// Sends the headers for the whole answer but closes after this many body bytes.
    CutAfter(usize),
    /// Always sends the whole file with 200, ignoring `Range`.
    IgnoreRange,
    /// Sends 16 KiB at a time with a pause in between.
    Slow(Duration),
    /// Sends the headers, then nothing.
    Hang,
    /// Answers 404.
    NotFound,
    /// Redirects to this address.
    Redirect(String),
}

/// The server; it runs until the test process ends.
pub struct Server {
    /// `http://127.0.0.1:<port>`.
    pub base: String,
    /// Connections so far.
    pub hits: Arc<AtomicUsize>,
    /// The `Range` start of each request.
    pub ranges: Arc<Mutex<Vec<Option<u64>>>>,
    mode: Arc<Mutex<Mode>>,
}

impl Server {
    /// Serves `data` at every path.
    pub fn start(data: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let mode = Arc::new(Mutex::new(Mode::Normal));
        let data = Arc::new(data);
        let (h, r, m) = (hits.clone(), ranges.clone(), mode.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                h.fetch_add(1, Ordering::SeqCst);
                let (r, m, data) = (r.clone(), m.clone(), data.clone());
                thread::spawn(move || serve(stream, &data, &r, &m));
            }
        });
        Server {
            base,
            hits,
            ranges,
            mode,
        }
    }

    /// Changes how the server answers.
    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// The address of `path`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Connections so far.
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn serve(stream: TcpStream, data: &[u8], ranges: &Mutex<Vec<Option<u64>>>, mode: &Mutex<Mode>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut range = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("range")
        {
            range = v
                .trim()
                .strip_prefix("bytes=")
                .and_then(|v| v.strip_suffix('-'))
                .and_then(|v| v.parse::<u64>().ok());
        }
    }
    ranges.lock().unwrap().push(range);
    let mode = mode.lock().unwrap().clone();
    let mut out = stream;
    let len = data.len() as u64;
    let start = match (&mode, range) {
        (Mode::IgnoreRange, _) | (_, None) => 0,
        (_, Some(s)) => s,
    };
    let head = match &mode {
        Mode::NotFound => {
            let _ = out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        Mode::Redirect(to) => {
            let _ = write!(
                out,
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
            );
            return;
        }
        _ if start >= len && start > 0 => {
            let _ = write!(
                out,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\n\
                 Content-Length: 0\r\n\r\n"
            );
            return;
        }
        _ if start > 0 => format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            len - 1,
            len - start
        ),
        _ => format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"),
    };
    if out.write_all(head.as_bytes()).is_err() {
        return;
    }
    let body = &data[start as usize..];
    match mode {
        Mode::CutAfter(n) => {
            let _ = out.write_all(&body[..n.min(body.len())]);
        }
        Mode::Slow(pause) => {
            for chunk in body.chunks(16 * 1024) {
                if out.write_all(chunk).is_err() {
                    return;
                }
                let _ = out.flush();
                thread::sleep(pause);
            }
        }
        Mode::Hang => thread::sleep(Duration::from_secs(30)),
        _ => {
            let _ = out.write_all(body);
        }
    }
    let _ = out.flush();
}
