//! Tests for the model manager. The download tests use a server on 127.0.0.1 in this process;
//! the test list entries that point at it exist only in test builds.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::catalog::{ModelInfo, check_redirect_url, check_start_url, host_of, test_entry};
use crate::test_server::{Mode, Server};
use crate::transport::{Response, Transport, Ureq};
use crate::*;

/// The real transport, counting every call. Listing, verifying and importing must leave it at 0.
struct Counting {
    inner: Ureq,
    calls: Arc<AtomicUsize>,
}

impl Transport for Counting {
    fn get(&self, url: &str, from: u64) -> Result<Response> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(url, from)
    }
}

const ID: &str = "test-model";
const FILE: &str = "test-model.bin";
const SIZE: usize = 300_000;

fn data() -> Vec<u8> {
    (0..SIZE).map(|i| (i * 31 + i / 7) as u8).collect()
}

fn sum(bytes: &[u8]) -> &'static str {
    let s = crate::manager::hex(&Sha256::digest(bytes));
    Box::leak(s.into_boxed_str())
}

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    mgr: ModelManager,
    calls: Arc<AtomicUsize>,
    data: Vec<u8>,
}

/// A manager whose list has one test model at `url`, with `sha` and `bytes`.
fn fixture_with(url: String, sha: &'static str, bytes: u64) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("models");
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(Counting {
        inner: Ureq::new(),
        calls: calls.clone(),
    });
    let entry = test_entry(ID, FILE, url, sha, bytes);
    let mgr = ModelManager::with_parts(dir.clone(), vec![entry], transport);
    Fixture {
        _tmp: tmp,
        dir,
        mgr,
        calls,
        data: data(),
    }
}

fn fixture(server: &Server) -> Fixture {
    let d = data();
    fixture_with(server.url("/test-model.bin"), sum(&d), d.len() as u64)
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn state(mgr: &ModelManager) -> ModelState {
    mgr.status(ID).unwrap().state
}

fn you(mgr: &ModelManager) -> DownloadRequest {
    mgr.request(ID, Origin::You).unwrap()
}

// ---------------------------------------------------------------------------------------------
// The list

#[test]
fn the_list_has_every_model_with_a_pinned_sum() {
    let list = catalog();
    let df = find("deepfilternet3").expect("DeepFilterNet3 is on the list");
    assert_eq!(df.kind(), ModelKind::Enhance);
    assert_eq!(df.sha256(), crate::enhance::DEEPFILTERNET3.archive.sha256);
    assert_eq!(df.bytes(), 7_983_136);
    assert_eq!(df.file_name(), "DeepFilterNet3_onnx.tar.gz");
    for m in crate::speech::CATALOG {
        let info = find(m.id).unwrap_or_else(|| panic!("{} is missing", m.id));
        assert_eq!(Some(info.sha256()), m.sha256, "{}", m.id);
        assert_eq!(info.bytes(), m.bytes);
        assert_eq!(info.file_name(), m.file_name);
        assert_eq!(info.url(), m.url());
        assert_eq!(info.kind(), ModelKind::Speech);
    }
    assert_eq!(list.len(), 1 + crate::speech::CATALOG.len());
    for (i, m) in list.iter().enumerate() {
        assert_eq!(m.sha256().len(), 64, "{}", m.id());
        assert!(
            m.sha256()
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert!(m.bytes() > 0);
        for n in &list[i + 1..] {
            assert_ne!(m.id(), n.id());
            assert_ne!(m.file_name(), n.file_name());
        }
        // A file name never leaves the models folder.
        assert!(!m.file_name().contains('/') && !m.file_name().starts_with('.'));
    }
}

#[test]
fn the_list_only_points_at_the_allowed_hosts_over_https() {
    for m in catalog() {
        assert!(m.url().starts_with("https://"), "{}", m.url());
        assert!(ALLOWED_HOSTS.contains(&m.host()), "{}", m.url());
        check_start_url(m.url(), false).unwrap();
        assert!(m.page().starts_with("https://"));
        match m.kind() {
            ModelKind::Enhance => assert_eq!(m.host(), "github.com"),
            ModelKind::Speech => assert_eq!(m.host(), "huggingface.co"),
        }
    }
    assert_eq!(ALLOWED_HOSTS, ["huggingface.co", "github.com"]);
}

#[test]
fn addresses_off_the_list_are_refused() {
    for bad in [
        "http://huggingface.co/x",
        "https://evil.example/x",
        "https://huggingface.co.evil.example/x",
        // User info before the host (split so the repo's e-mail check does not flag it).
        concat!("https://user", "@huggingface.co/x"),
        "https://huggingface.co:8443/x",
        "ftp://github.com/x",
        "file:///etc/passwd",
        "https://raw.githubusercontent.com/x",
        "http://127.0.0.2:80/x",
        "http://localhost:80/x",
    ] {
        assert!(check_start_url(bad, false).is_err(), "{bad}");
    }
    for ok in [
        "https://us.aws.cdn.hf.co/xet-bridge-us/abc?sig=1",
        "https://cdn-lfs.huggingface.co/x",
        "https://raw.githubusercontent.com/Rikorose/x",
        "https://github.com/x",
    ] {
        check_redirect_url(ok, false).unwrap();
    }
    for bad in [
        "http://us.aws.cdn.hf.co/x",
        "https://evilhf.co/x",
        "https://notgithub.com/x",
        "https://githubusercontent.com.evil.example/x",
    ] {
        assert!(check_redirect_url(bad, false).is_err(), "{bad}");
    }
    assert_eq!(host_of("https://github.com").as_deref(), Some("github.com"));
}

#[test]
fn uppercase_ascii_hosts_are_normalized_and_validated() {
    assert_eq!(
        host_of("https://HuggingFace.CO/owner/repo/resolve/main/model.bin").as_deref(),
        Some("huggingface.co")
    );
    assert_eq!(
        host_of("https://CDN-LFS.HF.CO/path/file.bin?sig=1").as_deref(),
        Some("cdn-lfs.hf.co")
    );
    check_start_url(
        "https://HuggingFace.CO/owner/repo/resolve/main/model.bin",
        false,
    )
    .unwrap();
    check_start_url("https://HUGGINGFACE.co/x", false).unwrap();
    check_redirect_url("https://CDN-LFS.HF.CO/path/file.bin?sig=1", false).unwrap();
    check_redirect_url("https://RAW.GITHUBUSERCONTENT.COM/Rikorose/x", false).unwrap();

    for bad in [
        "http://HuggingFace.CO/x",
        "https://EVIL.EXAMPLE/x",
        "https://HuggingFace.CO:8443/x",
        concat!("https://user", "@HuggingFace.CO/x"),
    ] {
        assert!(check_start_url(bad, false).is_err(), "{bad}");
        assert!(check_redirect_url(bad, false).is_err(), "{bad}");
    }
    assert!(host_of("http://HuggingFace.CO/x").is_none());
    assert!(check_redirect_url("http://CDN-LFS.HF.CO/x", false).is_err());
}

#[test]
fn the_consent_text_names_size_licence_and_host() {
    let m = find("nb-whisper-small").unwrap();
    assert_eq!(m.title(), "NB-Whisper small");
    assert_eq!(
        m.consent_text(),
        "Download NB-Whisper small (488 MB, Apache-2.0) from huggingface.co?"
    );
    assert_eq!(
        find("whisper-large-v3-turbo-q5_0").unwrap().title(),
        "Whisper large-v3-turbo (q5_0)"
    );
    let json = serde_json::to_value(m).unwrap();
    assert_eq!(json["id"], "nb-whisper-small");
    assert_eq!(json["kind"], "speech");
}

#[test]
fn a_download_can_only_be_made_from_an_id_on_the_list() {
    for m in catalog() {
        let r = DownloadRequest::new(m.id(), Origin::Assistant).unwrap();
        assert_eq!(r.id(), m.id());
        assert_eq!(r.by(), Origin::Assistant);
    }
    for bad in [
        "nope",
        "",
        "https://huggingface.co/x/resolve/main/y.bin",
        "../etc",
    ] {
        assert!(matches!(
            DownloadRequest::new(bad, Origin::Assistant),
            Err(Error::UnknownModel(_))
        ));
    }
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(b"x"), 1);
    assert!(matches!(
        f.mgr.request("whisper-small", Origin::You),
        Err(Error::UnknownModel(_))
    ));
    // A request for a real model is refused by a manager whose list does not have it.
    let real = DownloadRequest::new("whisper-small", Origin::You).unwrap();
    let r = f.mgr.download(&real, &CancelToken::new(), |_| {});
    assert!(matches!(r, Err(Error::UnknownModel(_))));
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------------------------
// Downloads

#[test]
fn a_download_with_the_right_sum_is_installed() {
    let server = Server::start(data());
    let f = fixture(&server);
    assert_eq!(state(&f.mgr), ModelState::Missing);
    let mut seen = Vec::new();
    let path = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |p| seen.push(p.clone()))
        .unwrap();
    assert_eq!(path, f.dir.join(FILE));
    assert_eq!(fs::read(&path).unwrap(), f.data);
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: true });
    assert_eq!(files_in(&f.dir), [FILE, "test-model.bin.verified"]);
    let last = seen.last().unwrap();
    assert_eq!((last.bytes, last.total), (SIZE as u64, SIZE as u64));
    assert_eq!(last.by, Origin::You);
    assert!(seen.windows(2).all(|w| w[0].bytes <= w[1].bytes));
    assert_eq!(server.hits(), 1);
    assert!(f.mgr.active_downloads().is_empty());
    assert_eq!(f.mgr.verified_path(ID).unwrap(), Some(f.dir.join(FILE)));

    // Downloading it again opens no connection.
    f.mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap();
    assert_eq!(server.hits(), 1);
}

#[test]
fn a_wrong_sum_deletes_the_part_file() {
    let server = Server::start(data());
    let wrong = sum(b"something else");
    let f = fixture_with(server.url("/x"), wrong, SIZE as u64);
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    match err {
        Error::ChecksumMismatch {
            expected, actual, ..
        } => {
            assert_eq!(expected, wrong);
            assert_eq!(actual, sum(&f.data));
        }
        e => panic!("{e}"),
    }
    assert!(files_in(&f.dir).is_empty(), "{:?}", files_in(&f.dir));
    assert_eq!(state(&f.mgr), ModelState::Missing);
}

#[test]
fn an_interrupted_download_resumes_with_a_range_request() {
    let server = Server::start(data());
    let f = fixture(&server);
    server.set_mode(Mode::CutAfter(100_000));
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Network(_)), "{err}");
    let ModelState::Partial { bytes } = state(&f.mgr) else {
        panic!("{:?}", state(&f.mgr));
    };
    assert!(bytes > 0 && bytes <= 100_000, "{bytes}");

    server.set_mode(Mode::Normal);
    let mut first = None;
    let path = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |p| {
            first.get_or_insert(p.bytes);
        })
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), f.data);
    assert_eq!(first, Some(bytes), "progress starts at the resumed size");
    assert_eq!(*server.ranges.lock().unwrap(), [None, Some(bytes)]);
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: true });
    assert_eq!(files_in(&f.dir), [FILE, "test-model.bin.verified"]);
}

#[test]
fn a_server_that_ignores_range_restarts_from_zero() {
    let server = Server::start(data());
    let f = fixture(&server);
    server.set_mode(Mode::CutAfter(50_000));
    assert!(
        f.mgr
            .download(&you(&f.mgr), &CancelToken::new(), |_| {})
            .is_err()
    );
    server.set_mode(Mode::IgnoreRange);
    let path = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), f.data);
}

#[test]
fn cancel_keeps_the_part_file_and_the_next_download_resumes() {
    let server = Server::start(data());
    let f = fixture(&server);
    server.set_mode(Mode::Slow(Duration::from_millis(40)));
    let mgr = &f.mgr;
    let seen_text = thread::scope(|s| {
        let watcher = s.spawn(|| {
            let t0 = Instant::now();
            loop {
                let active = mgr.active_downloads();
                if let Some(a) = active.first()
                    && a.progress.bytes >= 64 * 1024
                {
                    assert!(mgr.cancel_download(ID));
                    return a.text();
                }
                assert!(t0.elapsed() < Duration::from_secs(20), "no progress");
                thread::sleep(Duration::from_millis(5));
            }
        });
        let req = mgr.request(ID, Origin::Assistant).unwrap();
        let err = mgr.download(&req, &CancelToken::new(), |_| {}).unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err}");
        watcher.join().unwrap()
    });
    assert_eq!(
        seen_text,
        "The assistant is downloading Test model test-model"
    );
    assert!(!mgr.cancel_download(ID), "nothing runs any more");
    assert!(mgr.active_downloads().is_empty());
    let ModelState::Partial { bytes } = state(mgr) else {
        panic!("{:?}", state(mgr));
    };
    assert!(bytes >= 64 * 1024 && bytes < SIZE as u64, "{bytes}");

    server.set_mode(Mode::Normal);
    let path = mgr
        .download(&you(mgr), &CancelToken::new(), |_| {})
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), f.data);
    assert_eq!(server.ranges.lock().unwrap().last(), Some(&Some(bytes)));
}

#[test]
fn cancel_works_at_once_when_the_server_hangs_and_a_stall_is_an_error() {
    let server = Server::start(data());
    let mut f = fixture(&server);
    server.set_mode(Mode::Hang);
    let cancel = CancelToken::new();
    let c = cancel.clone();
    let t0 = Instant::now();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        c.cancel();
    });
    let err = f.mgr.download(&you(&f.mgr), &cancel, |_| {}).unwrap_err();
    canceller.join().unwrap();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());

    f.mgr.stall = Duration::from_millis(400);
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Stalled), "{err}");
}

#[test]
fn one_download_at_a_time_per_model() {
    let server = Server::start(data());
    let f = fixture(&server);
    server.set_mode(Mode::Slow(Duration::from_millis(40)));
    let mgr = &f.mgr;
    let cancel = CancelToken::new();
    thread::scope(|s| {
        let first = s.spawn(|| mgr.download(&you(mgr), &cancel, |_| {}));
        let t0 = Instant::now();
        while mgr.active_downloads().is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(5));
        }
        let second = mgr.download(&you(mgr), &CancelToken::new(), |_| {});
        assert!(matches!(second, Err(Error::Busy(_))), "{second:?}");
        assert!(matches!(mgr.delete(ID), Err(Error::Busy(_))));
        cancel.cancel();
        assert!(matches!(first.join().unwrap(), Err(Error::Cancelled)));
    });
}

#[test]
fn the_part_file_lock_stops_a_second_process() {
    let server = Server::start(data());
    let f = fixture(&server);
    fs::create_dir_all(&f.dir).unwrap();
    let part = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(f.dir.join("test-model.bin.part"))
        .unwrap();
    part.lock().unwrap();
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Busy(_)), "{err}");
    assert!(matches!(f.mgr.delete(ID), Err(Error::Busy(_))));
    assert_eq!(server.hits(), 0);
}

#[test]
fn not_enough_disk_space_stops_the_download_before_the_network() {
    let server = Server::start(data());
    let mut f = fixture(&server);
    f.mgr.reserve = u64::MAX / 2;
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::NotEnoughSpace { .. }), "{err}");
    assert_eq!(server.hits(), 0);
    assert!(files_in(&f.dir).is_empty(), "{:?}", files_in(&f.dir));
    assert!(f.mgr.free_space().unwrap() > 0);
}

#[test]
fn a_file_larger_than_the_pin_is_dropped() {
    let server = Server::start(data());
    let f = fixture_with(server.url("/x"), sum(&data()[..1000]), 1000);
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::SizeMismatch { .. }), "{err}");
    assert!(files_in(&f.dir).is_empty(), "{:?}", files_in(&f.dir));
}

#[test]
fn http_errors_and_redirects() {
    let server = Server::start(data());
    let f = fixture(&server);
    server.set_mode(Mode::NotFound);
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::Http(404)), "{err}");

    // A redirect off the allowed hosts is refused before it is followed.
    server.set_mode(Mode::Redirect("http://evil.example/model.bin".into()));
    let err = f
        .mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap_err();
    assert!(matches!(err, Error::ForbiddenUrl(_)), "{err}");
    assert_eq!(server.hits(), 2);
    assert!(files_in(&f.dir).is_empty(), "{:?}", files_in(&f.dir));
}

// ---------------------------------------------------------------------------------------------
// The folder: list, verify, delete, import, and no network for any of it

#[test]
fn listing_shows_missing_partial_installed_and_corrupt() {
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(&data()), SIZE as u64);
    assert_eq!(state(&f.mgr), ModelState::Missing);
    assert_eq!(f.mgr.list().len(), 1);
    fs::create_dir_all(&f.dir).unwrap();

    fs::write(f.dir.join("test-model.bin.part"), &f.data[..1234]).unwrap();
    assert_eq!(state(&f.mgr), ModelState::Partial { bytes: 1234 });

    fs::write(f.dir.join(FILE), &f.data).unwrap();
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: false });
    assert_eq!(f.mgr.verified_path(ID).unwrap(), None);
    assert_eq!(
        f.mgr.verify(ID).unwrap().state,
        ModelState::Installed { verified: true }
    );
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: true });

    // Same size, other bytes: listing no longer trusts the note; verifying finds the damage.
    let mut bad = f.data.clone();
    bad[777] ^= 1;
    thread::sleep(Duration::from_millis(20));
    fs::write(f.dir.join(FILE), &bad).unwrap();
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: false });
    assert!(matches!(
        f.mgr.verify(ID).unwrap().state,
        ModelState::Corrupt { .. }
    ));
    assert!(matches!(state(&f.mgr), ModelState::Corrupt { .. }));
    assert!(f.dir.join(FILE).exists(), "verify never deletes");

    fs::write(f.dir.join(FILE), b"short").unwrap();
    assert!(matches!(state(&f.mgr), ModelState::Corrupt { .. }));

    let note = fs::metadata(f.dir.join("test-model.bin.verified"))
        .unwrap()
        .len();
    assert_eq!(f.mgr.delete(ID).unwrap(), 5 + 1234 + note);
    assert_eq!(state(&f.mgr), ModelState::Missing);
    assert!(files_in(&f.dir).is_empty());
    assert_eq!(f.mgr.delete(ID).unwrap(), 0);
    assert!(matches!(f.mgr.delete("nope"), Err(Error::UnknownModel(_))));
}

#[test]
fn import_copies_a_file_that_matches_the_list() {
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(&data()), SIZE as u64);
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("downloaded-elsewhere.bin");
    fs::write(&src, &f.data).unwrap();

    let r = f.mgr.import_file(&src).unwrap();
    assert_eq!(r.id, ID);
    assert_eq!(r.path, f.dir.join(FILE));
    assert!(!r.replaced);
    assert_eq!(fs::read(&r.path).unwrap(), f.data);
    assert!(src.exists(), "import copies, it does not move");
    assert_eq!(state(&f.mgr), ModelState::Installed { verified: true });

    let r = f.mgr.import_file_as(ID, &src).unwrap();
    assert!(r.replaced);
    assert_eq!(files_in(&f.dir), [FILE, "test-model.bin.verified"]);
}

#[test]
fn import_refuses_unknown_files_and_wrong_sums() {
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(&data()), SIZE as u64);
    let src_dir = tempfile::tempdir().unwrap();

    // Same size, wrong bytes.
    let mut bad = f.data.clone();
    bad[0] ^= 0xff;
    let wrong = src_dir.path().join("wrong.bin");
    fs::write(&wrong, &bad).unwrap();
    let err = f.mgr.import_file_as(ID, &wrong).unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch { .. }), "{err}");
    let err = f.mgr.import_file(&wrong).unwrap_err();
    assert!(
        err.to_string().contains("matches no model on the list"),
        "{err}"
    );

    // A size no model has.
    let odd = src_dir.path().join("odd.bin");
    fs::write(&odd, b"hello").unwrap();
    let err = f.mgr.import_file(&odd).unwrap_err();
    assert!(
        err.to_string()
            .contains("no model on the list has that size"),
        "{err}"
    );
    assert!(matches!(
        f.mgr.import_file_as(ID, &odd),
        Err(Error::SizeMismatch { .. })
    ));

    // Not a file, not there.
    assert!(matches!(
        f.mgr.import_file(src_dir.path()),
        Err(Error::UnknownFile { .. })
    ));
    assert!(matches!(
        f.mgr.import_file(&src_dir.path().join("missing.bin")),
        Err(Error::UnknownFile { .. })
    ));
    assert!(matches!(
        f.mgr.import_file_as("nope", &wrong),
        Err(Error::UnknownModel(_))
    ));

    // Nothing was left behind.
    assert!(files_in(&f.dir).is_empty(), "{:?}", files_in(&f.dir));
    assert_eq!(state(&f.mgr), ModelState::Missing);
}

#[test]
fn listing_verifying_importing_and_deleting_open_no_socket() {
    // A server that would count any connection, and a transport that counts any call.
    let server = Server::start(data());
    let f = fixture(&server);
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("m.bin");
    fs::write(&src, &f.data).unwrap();

    let _ = f.mgr.list();
    let _ = f.mgr.status(ID).unwrap();
    let _ = f.mgr.verify(ID).unwrap();
    f.mgr.import_file(&src).unwrap();
    let _ = f.mgr.verify(ID).unwrap();
    let _ = f.mgr.list();
    let _ = f.mgr.verified_path(ID).unwrap();
    let _ = f.mgr.free_space().unwrap();
    let _ = f.mgr.active_downloads();
    // A download of an installed model checks the file and stops there.
    f.mgr
        .download(&you(&f.mgr), &CancelToken::new(), |_| {})
        .unwrap();
    f.mgr.delete(ID).unwrap();
    let _ = f.mgr.list();
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    assert_eq!(server.hits(), 0);

    // The same for the real list, with the counting transport.
    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = tempfile::tempdir().unwrap();
    let real = ModelManager::with_parts(
        tmp.path().join("models"),
        catalog().to_vec(),
        Arc::new(Counting {
            inner: Ureq::new(),
            calls: calls.clone(),
        }),
    );
    for st in real.list() {
        assert_eq!(st.state, ModelState::Missing);
        let _ = real.verify(st.model.id()).unwrap();
        assert_eq!(real.delete(st.model.id()).unwrap(), 0);
    }
    assert!(real.import_file(&src).is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn the_default_folder_follows_xdg() {
    // Read-only: whatever the environment is, the folder ends in norse-voice/models.
    if let Ok(m) = ModelManager::open_default() {
        assert!(m.dir().ends_with("norse-voice/models"));
        assert!(m.dir().is_absolute());
    }
    let m: &ModelInfo = &catalog()[0];
    let mgr = ModelManager::new("/nonexistent-nv-models-test");
    assert_eq!(
        mgr.path_of(m.id()).unwrap(),
        Path::new("/nonexistent-nv-models-test").join(m.file_name())
    );
    assert_eq!(mgr.list().len(), catalog().len());
    assert!(mgr.free_space().unwrap() > 0);
}

#[test]
fn status_serialises_for_mcp() {
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(&data()), SIZE as u64);
    let st = f.mgr.status(ID).unwrap();
    let json = serde_json::to_value(&st).unwrap();
    assert_eq!(json["state"], "missing");
    assert_eq!(json["model"]["id"], ID);
    let p = Progress {
        id: ID,
        by: Origin::Assistant,
        bytes: 1,
        total: 2,
        bytes_per_s: 0.0,
        eta_s: None,
    };
    assert_eq!(serde_json::to_value(&p).unwrap()["by"], "assistant");
}

/// Real downloads from the real list, only when asked (`NV_MODELS_NET=1`): DeepFilterNet3 from
/// GitHub in full (8 MB), and the first megabyte of NB-Whisper tiny from Hugging Face, then
/// cancelled. Checks TLS, the CA store and the redirect rules against the real hosts.
#[test]
fn real_downloads_when_asked() {
    if std::env::var_os("NV_MODELS_NET").is_none_or(|v| v != "1") {
        eprintln!("real_downloads_when_asked: skipped, set NV_MODELS_NET=1");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mgr = ModelManager::new(tmp.path().join("models"));
    let req = DownloadRequest::new("deepfilternet3", Origin::You).unwrap();
    let path = mgr.download(&req, &CancelToken::new(), |_| {}).unwrap();
    assert_eq!(
        mgr.status("deepfilternet3").unwrap().state,
        ModelState::Installed { verified: true }
    );
    // The archive itself is unpacked and checked member by member in nv-enhance (real_model).
    assert_eq!(
        sha256_file(&path).unwrap().0,
        crate::enhance::DEEPFILTERNET3.archive.sha256
    );

    let req = DownloadRequest::new("nb-whisper-tiny", Origin::Assistant).unwrap();
    let cancel = CancelToken::new();
    let err = mgr
        .download(&req, &cancel, |p| {
            if p.bytes >= 1_000_000 {
                cancel.cancel();
            }
        })
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    let ModelState::Partial { bytes } = mgr.status("nb-whisper-tiny").unwrap().state else {
        panic!("no part file");
    };
    assert!(bytes >= 1_000_000);
}

#[test]
fn stamp_readers_validate_format_size_and_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let model_path = tmp.path().join("custom.bin");
    let bytes = b"hello model";
    fs::write(&model_path, bytes).unwrap();
    let good_sum = sum(bytes);
    let meta = fs::metadata(&model_path).unwrap();
    assert_eq!(read_stamp_raw(&model_path), None);
    assert_eq!(read_stamp_for(&model_path, &meta), None);

    let stamp = stamp_path_for(&model_path);
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    fs::write(
        &stamp,
        format!(
            "{}\n{}\n{mtime}\n",
            good_sum.to_ascii_uppercase(),
            bytes.len()
        ),
    )
    .unwrap();
    assert_eq!(
        read_stamp_raw(&model_path),
        Some((good_sum.to_owned(), bytes.len() as u64, mtime))
    );
    assert_eq!(
        read_stamp_for(&model_path, &meta).as_deref(),
        Some(good_sum)
    );

    // Malformed / non-hex / extra lines are rejected.
    fs::write(
        &stamp,
        format!("{good_sum}\n{}\n{mtime}\nextra\n", bytes.len()),
    )
    .unwrap();
    assert_eq!(read_stamp_raw(&model_path), None);
    fs::write(&stamp, format!("not-hex\n{}\n{mtime}\n", bytes.len())).unwrap();
    assert_eq!(read_stamp_raw(&model_path), None);

    // Stale size or mtime returns None from read_stamp_for while read_stamp_raw keeps the sum.
    fs::write(&stamp, format!("{good_sum}\n{}\n{mtime}\n", bytes.len())).unwrap();
    thread::sleep(Duration::from_millis(20));
    fs::write(&model_path, b"hello world!").unwrap();
    let new_meta = fs::metadata(&model_path).unwrap();
    assert_eq!(
        read_stamp_raw(&model_path),
        Some((good_sum.to_owned(), bytes.len() as u64, mtime))
    );
    assert_eq!(read_stamp_for(&model_path, &new_meta), None);
}

#[test]
fn import_leaves_locked_part_file_intact_and_removes_unlocked_part_file() {
    let f = fixture_with("http://127.0.0.1:9/x".into(), sum(&data()), SIZE as u64);
    let src_dir = tempfile::tempdir().unwrap();
    let src = src_dir.path().join("source.bin");
    fs::write(&src, &f.data).unwrap();

    fs::create_dir_all(&f.dir).unwrap();
    let part_path = f.dir.join("test-model.bin.part");
    fs::write(&part_path, b"in-progress-download").unwrap();
    let lock_file = fs::OpenOptions::new().write(true).open(&part_path).unwrap();
    lock_file.lock().unwrap();

    let report = f.mgr.import_file(&src).unwrap();
    assert_eq!(report.id, ID);
    assert!(
        part_path.exists(),
        "locked .part file must not be unlinked during import"
    );
    assert_eq!(fs::read(&part_path).unwrap(), b"in-progress-download");

    drop(lock_file);
    let report2 = f.mgr.import_file(&src).unwrap();
    assert!(report2.replaced);
    assert!(
        !part_path.exists(),
        "unlocked stale .part file must be removed during import"
    );
}
