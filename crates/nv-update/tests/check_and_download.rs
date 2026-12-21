//! Checking and downloading, against a made-up GitHub on 127.0.0.1.
#![cfg(debug_assertions)] // the test feed does not exist in a release build

mod common;

use common::{Key, NEW, NOW, Release, Server, package, version};
use nv_update::package::{Format, Part};
use nv_update::{Config, ErrorKind, Feed, Install, check, download};
use std::cell::RefCell;

fn go_on(_: u64, _: u64) -> bool {
    true
}

/// Checks and downloads as `install`; gives the error's kind and that nothing was left behind.
fn refused(s: &Server, cfg: &Config, install: Install) -> ErrorKind {
    let c = check(cfg).unwrap();
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("update");
    let e = download(cfg, &c.release, install, &dir, &go_on)
        .err()
        .expect("refused");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n != "lock")
        .collect();
    assert!(left.is_empty(), "{left:?} left after {e}");
    let _ = s;
    e.kind
}

#[test]
fn a_good_release_is_found_and_downloaded_for_every_format() {
    let (s, key) = (Server::start(), Key::new(1));
    let r = Release::new(NEW, &key);
    s.publish(&r);
    let cfg = s.config(&key);
    let c = check(&cfg).unwrap();
    assert!(c.update_available());
    assert_eq!(c.release.version, version(NEW));
    for f in Format::ALL {
        let d = tempfile::tempdir().unwrap();
        let seen = RefCell::new(Vec::new());
        let got = download(&cfg, &c.release, package(f, true), d.path(), &|a, b| {
            seen.borrow_mut().push((a, b));
            true
        })
        .unwrap();
        let names: Vec<_> = got.packages.iter().map(|p| p.0.clone()).collect();
        assert_eq!(
            names,
            [Part::Main, Part::Enhance].map(|p| f.file_name(p, &version(NEW)))
        );
        for (name, path, _) in &got.packages {
            assert_eq!(std::fs::read(path).unwrap(), r.get(name));
        }
        let last = *seen.borrow().last().unwrap();
        assert_eq!(last.0, last.1, "the progress ends at the total");
        drop(got);
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            1,
            "only the lock is left"
        );
    }
    // Without enhance installed only the main package is fetched.
    let d = tempfile::tempdir().unwrap();
    let got = download(
        &cfg,
        &c.release,
        package(Format::Deb, false),
        d.path(),
        &go_on,
    )
    .unwrap();
    assert_eq!(got.packages.len(), 1);

    // Nothing but the generic User-Agent and Accept: no cookie, token, version or machine data.
    for (path, headers) in s.seen.lock().unwrap().iter() {
        assert!(!path.contains(NOW), "{path}");
        for (k, v) in headers {
            match k.as_str() {
                "host" | "accept" | "connection" => {}
                "user-agent" => assert_eq!(v, "norse-voice-update"),
                "accept-encoding" => assert_eq!(v, "identity"),
                other => panic!("{path}: header {other}: {v}"),
            }
        }
    }
}

#[test]
fn same_and_older_releases_are_up_to_date() {
    let (s, key) = (Server::start(), Key::new(1));
    let cfg = s.config(&key);
    for v in [NOW, "99.1.0", "26.12.1-alpha"] {
        s.publish(&Release::new(v, &key));
        assert!(!check(&cfg).unwrap().update_available(), "{v}");
        let kind = refused(&s, &cfg, package(Format::Deb, false));
        assert_eq!(kind, ErrorKind::NotNewer);
    }
}

#[test]
fn the_version_before_the_first_release_finds_the_first_alpha() {
    let (s, key) = (Server::start(), Key::new(1));
    s.publish(&Release::new("26.12.1-alpha", &key));
    let mut cfg = s.config(&key);
    cfg.current = "0.0.1".into();
    assert!(check(&cfg).unwrap().update_available());
    // A final version asks only for final releases.
    cfg.current = "26.11.1".into();
    s.put("/repos/x/y/releases/latest", 404, "");
    assert_eq!(check(&cfg).unwrap_err().kind, ErrorKind::NoRelease);
    s.put(
        "/repos/x/y/releases/latest",
        200,
        r#"{"tag_name":"v26.12.1"}"#,
    );
    assert!(check(&cfg).unwrap().update_available());
}

#[test]
fn clear_errors_when_there_is_no_answer() {
    let (s, key) = (Server::start(), Key::new(1));
    let mut cfg = s.config(&key);
    let list = "/repos/x/y/releases?per_page=30";
    let kind = |cfg: &Config| check(cfg).unwrap_err().kind;
    assert_eq!(kind(&cfg), ErrorKind::NoRelease, "no such repository");
    s.put(list, 200, "[]");
    assert_eq!(kind(&cfg), ErrorKind::NoRelease, "no release yet");
    for code in [403, 429] {
        s.put(list, code, "rate limit exceeded");
        assert_eq!(kind(&cfg), ErrorKind::RateLimited);
    }
    s.put(list, 500, "");
    assert_eq!(kind(&cfg), ErrorKind::Http);
    s.put(list, 200, "<html>");
    assert_eq!(kind(&cfg), ErrorKind::BadResponse);
    // A port nobody listens on: offline.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    cfg.feed = Feed::Test(format!("http://{port}/repos/x/y"));
    assert_eq!(kind(&cfg), ErrorKind::Network);
}

#[test]
fn a_changed_list_a_wrong_key_and_a_changed_package_are_refused() {
    let (s, key) = (Server::start(), Key::new(1));
    let cfg = s.config(&key);
    let deb = package(Format::Deb, false);

    let mut r = Release::new(NEW, &key);
    r.get_mut("SHA256SUMS").extend(b"\n");
    s.publish(&r);
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::BadSignature);

    s.publish(&Release::new(NEW, &Key::new(2)));
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::BadSignature);

    let mut r = Release::new(NEW, &key);
    r.get_mut(&Format::Deb.file_name(Part::Main, &version(NEW)))[0] ^= 1;
    s.publish(&r);
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::Checksum);

    let mut cfg = cfg;
    cfg.keys = Default::default();
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::NoTrustedKeys);
}

#[test]
fn an_old_signed_release_cannot_pose_as_a_newer_one() {
    let (s, key) = (Server::start(), Key::new(1));
    let cfg = s.config(&key);
    let deb = package(Format::Deb, false);
    // The old release, truly signed, under a new tag.
    let mut r = Release::new("99.1.0", &key);
    r.tag = format!("v{NEW}");
    s.publish(&r);
    let before = s.requests();
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::NoAsset);
    assert_eq!(s.requests(), before + 1, "nothing was downloaded");
    // Its packages renamed as well: the signed list does not know the new name.
    for (n, _) in &mut r.files {
        *n = n.replace("99.1.0", NEW);
    }
    s.publish(&r);
    assert_eq!(refused(&s, &cfg, deb), ErrorKind::Checksum);
}

#[test]
fn a_release_without_this_systems_package_says_so() {
    let (s, key) = (Server::start(), Key::new(1));
    let cfg = s.config(&key);
    let full = Release::new(NEW, &key);
    let without = |name: &str| {
        let mut r = full.clone();
        r.files.retain(|(n, _)| n != name);
        r
    };
    for name in [
        Format::Pacman.file_name(Part::Main, &version(NEW)),
        Format::Pacman.file_name(Part::Enhance, &version(NEW)),
        "SHA256SUMS".into(),
        "SHA256SUMS.sig".into(),
    ] {
        s.publish(&without(&name));
        let kind = refused(&s, &cfg, package(Format::Pacman, true));
        assert_eq!(kind, ErrorKind::NoAsset, "{name}");
    }
    // A copy without a package manager is told where to go, before anything is asked for.
    s.publish(&full);
    let before = s.requests();
    assert_eq!(refused(&s, &cfg, Install::SOURCE), ErrorKind::NotPackaged);
    assert_eq!(s.requests(), before + 1);
}

#[test]
fn a_download_can_be_stopped_and_a_wrong_size_is_noticed() {
    let (s, key) = (Server::start(), Key::new(1));
    s.publish(&Release::new(NEW, &key));
    let cfg = s.config(&key);
    let mut c = check(&cfg).unwrap();
    let d = tempfile::tempdir().unwrap();
    let deb = package(Format::Deb, false);
    let kind = |c: &nv_update::Check, go: &dyn Fn(u64, u64) -> bool| {
        let r = download(&cfg, &c.release, deb, d.path(), go);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
        r.err().unwrap().kind
    };
    assert_eq!(kind(&c, &|_, _| false), ErrorKind::Cancelled);
    let name = Format::Deb.file_name(Part::Main, &version(NEW));
    let a = c
        .release
        .assets
        .iter_mut()
        .find(|a| a.name == name)
        .unwrap();
    a.size -= 1;
    assert_eq!(kind(&c, &go_on), ErrorKind::Network);
    // A second one at the same time.
    let held = std::fs::File::create(d.path().join("lock")).unwrap();
    held.lock().unwrap();
    assert_eq!(kind(&c, &go_on), ErrorKind::Busy);
}
