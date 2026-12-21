//! The root helper, with a hostile caller. No root, no `pkexec`, no real package manager: a
//! made-up system, and the debug build of the program with its test hooks.
#![cfg(debug_assertions)]

mod common;

use common::{Key, Manager, NEW, NOW, Release, package, version};
use nv_update::helper::{self, Setup};
use nv_update::package::{Format, Part};
use nv_update::{ErrorKind, Install};
use std::io::Write as _;
use std::process::{Command, Stdio};

fn setup(m: &Manager, key: &Key, install: Install) -> Setup {
    Setup {
        work_dir: m.work(),
        keys: key.trusted(),
        current: NOW.into(),
        install,
        manager: m.program(),
        marker: m.marker(),
    }
}

/// The stream the app sends: the list, its signature and `files`.
fn stream(r: &Release, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut v = format!("{}\n", helper::HELLO).into_bytes();
    let mut add = |name: &str, b: &[u8]| {
        v.extend(format!("file {} {name}\n", b.len()).into_bytes());
        v.extend(b);
    };
    add("SHA256SUMS", r.get("SHA256SUMS"));
    add("SHA256SUMS.sig", r.get("SHA256SUMS.sig"));
    for (n, b) in files {
        add(n, b);
    }
    v.extend(format!("{}\n", helper::END).into_bytes());
    v
}

fn good(r: &Release, f: Format, enhance: bool) -> Vec<u8> {
    let v = version(r.tag.trim_start_matches('v'));
    let names: Vec<String> = package(f, enhance)
        .parts()
        .iter()
        .map(|p| f.file_name(*p, &v))
        .collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), r.get(n))).collect();
    stream(r, &files)
}

fn give(s: &Setup, bytes: &[u8]) -> (Result<nv_update::Version, nv_update::Error>, String) {
    // The tests are threads of one process. A child that another one starts has a copy of our lock
    // until it runs its program, so a lock that was just let go can look taken for a moment. The
    // real helper is a process of its own, with one thread.
    let mut tries = 0;
    loop {
        let mut out = Vec::new();
        let r = helper::run(s, &mut &bytes[..], &mut out);
        if tries < 50 && r.as_ref().is_err_and(|e| e.kind == ErrorKind::Busy) {
            tries += 1;
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        return (r, String::from_utf8(out).unwrap());
    }
}

/// The helper refuses with `kind`, never runs the package manager and leaves nothing.
#[track_caller]
fn refuses(m: &Manager, s: &Setup, bytes: &[u8], kind: ErrorKind) {
    let e = give(s, bytes).0.unwrap_err();
    assert_eq!(e.kind, kind, "{e}");
    assert!(!m.ran(), "the package manager ran after {e}");
    assert!(m.is_clean());
}

#[test]
fn a_good_release_runs_the_fixed_command_on_the_checked_files() {
    let key = Key::new(1);
    let r = Release::new(NEW, &key);
    for f in Format::ALL {
        for enhance in [false, true] {
            let m = Manager::new();
            let s = setup(&m, &key, package(f, enhance));
            let (done, said) = give(&s, &good(&r, f, enhance));
            assert_eq!(done.unwrap(), version(NEW));
            assert_eq!(said, "started\ninstalling\n");
            let mut want: Vec<String> = f.command().1.iter().map(|a| format!("arg {a}")).collect();
            for p in s.install.parts() {
                let file = m.work().join("job").join(f.file_name(*p, &version(NEW)));
                want.push(format!("arg {}", file.display()));
            }
            assert_eq!(m.read("log").lines().collect::<Vec<_>>(), want);
            assert!(m.read("content").len() > 1000);
            assert!(m.is_clean());
        }
    }
}

#[test]
fn the_package_manager_gets_none_of_the_callers_environment() {
    let key = Key::new(1);
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    give(&s, &good(&Release::new(NEW, &key), Format::Deb, false))
        .0
        .unwrap();
    for l in m.read("env").lines() {
        let k = l.split('=').next().unwrap();
        assert!(
            matches!(
                k,
                "PATH" | "HOME" | "LC_ALL" | "DEBIAN_FRONTEND" | "NEEDRESTART_SUSPEND"
                    // Set by the stand-in's own shell.
                    | "PWD" | "OLDPWD" | "SHLVL" | "_"
            ),
            "{l}"
        );
    }
    assert!(m.read("env").contains("PATH=/usr/sbin:/usr/bin:/sbin:/bin"));
}

#[test]
fn unsigned_changed_and_foreign_lists_are_refused() {
    let key = Key::new(1);
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    let ok = Release::new(NEW, &key);
    let name = Format::Deb.file_name(Part::Main, &version(NEW));

    // Another key, also under the trusted key's name.
    let other = Release::new(NEW, &Key::new(2));
    refuses(
        &m,
        &s,
        &good(&other, Format::Deb, false),
        ErrorKind::BadSignature,
    );
    // A line added to the list after it was signed.
    let mut r = ok.clone();
    r.get_mut("SHA256SUMS").extend(b"0  x\n");
    refuses(
        &m,
        &s,
        &good(&r, Format::Deb, false),
        ErrorKind::BadSignature,
    );
    // No signature at all.
    let mut r = ok.clone();
    r.get_mut("SHA256SUMS.sig").clear();
    refuses(
        &m,
        &s,
        &good(&r, Format::Deb, false),
        ErrorKind::BadSignature,
    );
    // Another package under the right name.
    refuses(
        &m,
        &s,
        &stream(&ok, &[(&name, b"evil")]),
        ErrorKind::Checksum,
    );
    // The same key signs our other programs: their list does not name our package.
    let mut r = ok.clone();
    let list = "0".repeat(64) + "  NorseVecpixel-99.9.9-x86_64.AppImage\n";
    *r.get_mut("SHA256SUMS.sig") = key.sign(list.as_bytes());
    *r.get_mut("SHA256SUMS") = list.into_bytes();
    refuses(&m, &s, &good(&r, Format::Deb, false), ErrorKind::Checksum);
}

#[test]
fn downgrades_wrong_names_and_extra_files_are_refused() {
    let key = Key::new(1);
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    // Older and equal releases, truly signed.
    for v in ["99.1.0", NOW, "26.12.1-alpha"] {
        let r = Release::new(v, &key);
        refuses(&m, &s, &good(&r, Format::Deb, false), ErrorKind::NotNewer);
    }
    let r = Release::new(NEW, &key);
    let deb = Format::Deb.file_name(Part::Main, &version(NEW));
    let enhance = Format::Deb.file_name(Part::Enhance, &version(NEW));
    let rpm = Format::RpmDnf.file_name(Part::Main, &version(NEW));
    // An old package under the new version's name: the list has another checksum for it.
    let old = Release::new("99.1.0", &key);
    let old_deb = Format::Deb.file_name(Part::Main, &version("99.1.0"));
    refuses(
        &m,
        &s,
        &stream(&r, &[(&deb, old.get(&old_deb))]),
        ErrorKind::Checksum,
    );
    // Another format, another package, paths, options and odd names.
    for name in [
        rpm.as_str(),
        enhance.as_str(),
        "../../etc/passwd",
        "/etc/passwd",
        "--allow-downgrades",
        "",
        "norse-voice-99.1.2-alpha-x86_64.deb/../x",
        "SHA256SUMS",
    ] {
        refuses(&m, &s, &stream(&r, &[(name, b"x")]), ErrorKind::Refused);
    }
    // One file more than the system has, and none at all.
    let two = [
        (deb.as_str(), r.get(&deb)),
        (enhance.as_str(), r.get(&enhance)),
    ];
    refuses(&m, &s, &stream(&r, &two), ErrorKind::Refused);
    refuses(&m, &s, &stream(&r, &[]), ErrorKind::Refused);
    // With enhance installed both must come, in one update and as one version.
    let both = setup(&m, &key, package(Format::Deb, true));
    refuses(&m, &both, &stream(&r, &two[..1]), ErrorKind::Refused);
    let newer = "99.1.3-alpha";
    let other = Format::Deb.file_name(Part::Enhance, &version(newer));
    let mut mixed = r.clone();
    mixed.files.push((other.clone(), b"x".to_vec()));
    mixed.sign(&key);
    refuses(
        &m,
        &both,
        &stream(&mixed, &[two[0], (&other, b"x")]),
        ErrorKind::Refused,
    );
}

#[test]
fn broken_and_endless_input_is_refused() {
    let key = Key::new(1);
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    let bytes = good(&Release::new(NEW, &key), Format::Deb, false);
    // Cut anywhere: never installed.
    for cut in (0..bytes.len()).step_by(997).chain([bytes.len() - 1]) {
        let e = give(&s, &bytes[..cut]).0.unwrap_err();
        assert!(!m.ran(), "cut at {cut}: {e}");
    }
    for bad in [
        b"norse-voice-update 2\n".to_vec(),
        vec![b'x'; 100_000],
        format!("{}\nfile 99999999999 SHA256SUMS\n", helper::HELLO).into_bytes(),
        format!("{}\nfile -1 SHA256SUMS\n", helper::HELLO).into_bytes(),
    ] {
        refuses(&m, &s, &bad, ErrorKind::Refused);
    }
    // A package larger than any of ours is refused by its header.
    let r = Release::new(NEW, &key);
    let name = Format::Deb.file_name(Part::Main, &version(NEW));
    let mut big = stream(&r, &[]);
    big.truncate(big.len() - helper::END.len() - 1);
    big.extend(format!("file {} {name}\n", u64::MAX).into_bytes());
    refuses(&m, &s, &big, ErrorKind::Refused);
}

#[test]
fn a_folder_that_is_not_roots_own_is_not_used() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let key = Key::new(1);
    let bytes = good(&Release::new(NEW, &key), Format::Deb, false);

    // A link where the folder should be.
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    let trap = m.dir.path().join("trap");
    std::fs::create_dir(&trap).unwrap();
    symlink(&trap, m.work()).unwrap();
    refuses(&m, &s, &bytes, ErrorKind::Refused);
    assert_eq!(std::fs::read_dir(&trap).unwrap().count(), 0);

    // A folder others may enter.
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    std::fs::create_dir(m.work()).unwrap();
    std::fs::set_permissions(m.work(), PermissionsExt::from_mode(0o777)).unwrap();
    refuses(&m, &s, &bytes, ErrorKind::Refused);

    // A plain file.
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    std::fs::write(m.work(), "x").unwrap();
    refuses(&m, &s, &bytes, ErrorKind::Refused);

    // What an interrupted update left is cleared, a link in it is removed and not followed.
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    let keep = m.dir.path().join("keep");
    std::fs::create_dir(&keep).unwrap();
    std::fs::write(keep.join("file"), "x").unwrap();
    std::fs::create_dir(m.work()).unwrap();
    std::fs::set_permissions(m.work(), PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::create_dir(m.work().join("job")).unwrap();
    symlink(&keep, m.work().join("job/link")).unwrap();
    give(&s, &bytes).0.unwrap();
    assert!(keep.join("file").exists() && m.is_clean());
}

#[test]
fn two_updates_at_once_and_a_failing_package_manager() {
    let key = Key::new(1);
    let bytes = good(&Release::new(NEW, &key), Format::Deb, false);
    let m = Manager::new();
    let s = setup(&m, &key, package(Format::Deb, false));
    give(&s, &bytes).0.unwrap();
    let held = std::fs::File::create(m.work().join("lock")).unwrap();
    held.lock().unwrap();
    assert_eq!(give(&s, &bytes).0.unwrap_err().kind, ErrorKind::Busy);

    // It fails: what it said is passed on.
    let m = Manager::with("echo dependency problem; exit 100");
    let s = setup(&m, &key, package(Format::Deb, false));
    let e = give(&s, &bytes).0.unwrap_err();
    assert_eq!(e.kind, ErrorKind::PackageManager);
    assert!(e.detail.contains("dependency problem"), "{e}");
    assert!(m.is_clean());

    // It says all is well but changed nothing.
    let m = Manager::with("exit 0");
    let mut s = setup(&m, &key, package(Format::Deb, false));
    s.marker = m.program();
    let e = give(&s, &bytes).0.unwrap_err();
    assert_eq!(e.kind, ErrorKind::PackageManager);
    assert!(e.detail.contains("changed nothing"), "{e}");
}

// ---- the program itself (a debug build with its hooks) ------------------------------------------

const PROGRAM: &str = env!("CARGO_BIN_EXE_norse-voice-update-helper");

fn start(cmd: &mut Command, bytes: &[u8]) -> (Option<i32>, String) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(bytes);
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn the_program_takes_no_arguments_and_wants_to_be_installed() {
    let (code, said) = start(Command::new(PROGRAM).arg("--help"), b"");
    assert_eq!(
        (code, said.as_str()),
        (Some(1), "error refused this program takes no arguments\n")
    );
    // Without the hooks: not root, or not where a package puts it.
    let (code, said) = start(Command::new(PROGRAM).env_clear(), b"");
    assert_eq!(code, Some(1));
    assert!(said.starts_with("error refused "), "{said}");
}

#[test]
fn the_program_installs_and_answers_in_lines() {
    let key = Key::new(1);
    let m = Manager::new();
    let deb = package(Format::Deb, true);
    let bytes = good(&Release::new(NEW, &key), Format::Deb, true);
    let (code, said) = start(Command::new(PROGRAM).envs(m.hooks(&key, deb)), &bytes);
    assert_eq!(code, Some(0));
    assert_eq!(said, format!("started\ninstalling\ninstalled {NEW}\n"));
    assert!(m.ran());

    // Umask and limits of the caller do not reach the package manager.
    let m = Manager::with(
        "umask > \"$(dirname \"$0\")/umask\"; ulimit -t >> \"$(dirname \"$0\")/umask\"",
    );
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", "umask 000; exec \"$0\"", PROGRAM])
        .envs(m.hooks(&key, deb));
    assert_eq!(start(&mut sh, &bytes).0, Some(0));
    assert_eq!(m.read("umask"), "0022\nunlimited\n");

    // A failure is one line, whatever the package manager wrote.
    let m = Manager::with("printf 'one\\ntwo\\n'; exit 1");
    let (code, said) = start(Command::new(PROGRAM).envs(m.hooks(&key, deb)), &bytes);
    assert_eq!(code, Some(1));
    assert_eq!(said.lines().count(), 3, "{said}");
    assert!(
        said.lines()
            .last()
            .unwrap()
            .starts_with("error package_manager ")
    );
}
