//! A made-up GitHub on 127.0.0.1, releases signed with throwaway keys, and a stand-in package
//! manager. Nothing here reaches the network, `pkexec` or a real package manager.
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ed25519_dalek::{Signer, SigningKey};
use nv_update::package::{Format, Part};
use nv_update::{Config, Feed, Install, TrustedKeys, Version, keys, sums};

/// The version the tests run as, and newer and older releases.
pub const NOW: &str = "99.1.1-alpha";
pub const NEW: &str = "99.1.2-alpha";

type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;
type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

pub struct Server {
    pub base: String,
    routes: Routes,
    /// Path and headers of every request.
    pub seen: Seen,
}

fn serve(conn: TcpStream, routes: &Routes, seen: &Seen) {
    let mut r = BufReader::new(conn.try_clone().unwrap());
    let mut first = String::new();
    if r.read_line(&mut first).is_err() {
        return;
    }
    let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
            break;
        }
        if let Some((k, v)) = l.trim_end().split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    seen.lock().unwrap().push((path.clone(), headers));
    let (code, body) = routes
        .lock()
        .unwrap()
        .get(&path)
        .cloned()
        .unwrap_or((404, Vec::new()));
    let mut w = conn;
    let _ = write!(
        w,
        "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = w.write_all(&body);
}

impl Server {
    pub fn start() -> Server {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (routes, seen) = (Routes::default(), Seen::default());
        let (r2, s2) = (routes.clone(), seen.clone());
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (r, s) = (r2.clone(), s2.clone());
                std::thread::spawn(move || serve(c, &r, &s));
            }
        });
        Server { base, routes, seen }
    }

    pub fn put(&self, path: &str, code: u16, body: impl Into<Vec<u8>>) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), (code, body.into()));
    }

    pub fn feed(&self) -> String {
        format!("{}/repos/x/y", self.base)
    }

    pub fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The settings of a program that runs version [`NOW`] and trusts `key`.
    pub fn config(&self, key: &Key) -> Config {
        Config {
            current: NOW.into(),
            feed: Feed::Test(self.feed()),
            keys: key.trusted(),
        }
    }

    /// Publishes `r` as the only release.
    pub fn publish(&self, r: &Release) {
        let assets: Vec<String> = r
            .files
            .iter()
            .enumerate()
            .map(|(i, (name, bytes))| {
                self.put(&format!("/dl/{i}"), 200, bytes.clone());
                format!(
                    r#"{{"name":"{name}","browser_download_url":"{}/dl/{i}","size":{}}}"#,
                    self.base,
                    bytes.len()
                )
            })
            .collect();
        let json = format!(
            r###"{{"tag_name":"{}","body":"## New\n- **Better** sound","html_url":"https://evil.example/","draft":false,"prerelease":true,"assets":[{}]}}"###,
            r.tag,
            assets.join(",")
        );
        self.put("/repos/x/y/releases/latest", 200, json.clone());
        self.put("/repos/x/y/releases?per_page=30", 200, format!("[{json}]"));
    }
}

/// A throwaway key made inside the test.
pub struct Key(SigningKey);

impl Key {
    pub fn new(seed: u8) -> Key {
        Key(SigningKey::from_bytes(&[seed; 32]))
    }

    pub fn line(&self) -> String {
        keys::public_line("test", &self.0.verifying_key())
    }

    pub fn trusted(&self) -> TrustedKeys {
        TrustedKeys::parse(&self.line()).unwrap()
    }

    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        keys::signature_line("test", &self.0.sign(data).to_bytes()).into_bytes()
    }
}

/// A release: its tag and files by name.
#[derive(Clone)]
pub struct Release {
    pub tag: String,
    pub files: Vec<(String, Vec<u8>)>,
}

pub fn version(v: &str) -> Version {
    Version::parse(v).unwrap()
}

impl Release {
    /// Every package of `v`, with `SHA256SUMS` signed by `key`.
    pub fn new(v: &str, key: &Key) -> Release {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for f in Format::ALL {
            for p in [Part::Main, Part::Enhance] {
                let name = f.file_name(p, &version(v));
                if !files.iter().any(|(n, _)| *n == name) {
                    let bytes = format!("package {name}\n").repeat(500).into_bytes();
                    files.push((name, bytes));
                }
            }
        }
        let mut r = Release {
            tag: format!("v{v}"),
            files,
        };
        r.sign(key);
        r
    }

    /// Writes `SHA256SUMS` for the packages as they are now, and signs it.
    pub fn sign(&mut self, key: &Key) {
        self.files.retain(|(n, _)| !n.starts_with("SHA256SUMS"));
        let list: String = self
            .files
            .iter()
            .map(|(n, b)| sums::line(&sums::sha256(&mut b.as_slice()).unwrap(), n))
            .collect();
        let sig = key.sign(list.as_bytes());
        self.files.push(("SHA256SUMS".into(), list.into_bytes()));
        self.files.push(("SHA256SUMS.sig".into(), sig));
    }

    pub fn get(&self, name: &str) -> &[u8] {
        &self.files.iter().find(|(n, _)| n == name).unwrap().1
    }

    pub fn get_mut(&mut self, name: &str) -> &mut Vec<u8> {
        &mut self.files.iter_mut().find(|(n, _)| n == name).unwrap().1
    }
}

/// A stand-in package manager: writes its arguments, its environment and what the files held to
/// `log`, and replaces `marker` as a real one replaces the helper.
pub struct Manager {
    pub dir: tempfile::TempDir,
}

impl Manager {
    pub fn new() -> Manager {
        Manager::with("exit 0")
    }

    /// `last` ends the script.
    pub fn with(last: &str) -> Manager {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display();
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do echo \"arg $a\"; done > '{d}/log'\nenv | sort > '{d}/env'\n\
             for a in \"$@\"; do case \"$a\" in /*) cat \"$a\";; esac; done > '{d}/content'\n\
             echo said something\n\
             echo new > '{d}/marker.new' && mv '{d}/marker.new' '{d}/marker'\n{last}\n"
        );
        let m = Manager { dir };
        std::fs::write(m.program(), script).unwrap();
        std::fs::set_permissions(m.program(), PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(m.marker(), "old").unwrap();
        m
    }

    pub fn program(&self) -> PathBuf {
        self.dir.path().join("manager")
    }

    pub fn marker(&self) -> PathBuf {
        self.dir.path().join("marker")
    }

    pub fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    pub fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    pub fn ran(&self) -> bool {
        self.dir.path().join("log").exists()
    }

    /// Nothing of a package is left in root's folder.
    pub fn is_clean(&self) -> bool {
        !self.work().join("job").exists()
    }

    /// The environment that makes a debug build of the helper use this stand-in.
    pub fn hooks(&self, key: &Key, install: Install) -> Vec<(&'static str, String)> {
        use nv_update::hooks as h;
        let p = |p: &Path| p.display().to_string();
        let mut kind = install.code().to_owned();
        if install.enhance {
            kind.push_str("+enhance");
        }
        vec![
            (h::KEYS, key.line()),
            (h::INSTALL, kind),
            (h::WORK_DIR, p(&self.work())),
            (h::MANAGER, p(&self.program())),
            (h::MARKER, p(&self.marker())),
        ]
    }
}

pub fn package(format: Format, enhance: bool) -> Install {
    Install {
        origin: nv_update::detect::Origin::Package(format),
        enhance,
    }
}
