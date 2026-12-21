//! The Updates card, the question and the mark, against a made-up GitHub on 127.0.0.1 and a
//! stand-in for the installer. Nothing is installed and nothing leaves the machine.

use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::updates::{Parts, Updates};
use crate::watch::testdir::TempDir;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_update::detect::Origin;
use nv_update::job::{Installer, Plan};
use nv_update::package::Format;
use nv_update::prefs::Prefs;
use nv_update::{Error, ErrorKind, Install, release_page};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

#[path = "../../../nv-update/tests/common/mod.rs"]
mod common;
use common::{Key, NEW, Release, Server, version};

struct World {
    dir: TempDir,
    server: Server,
    recording: Arc<AtomicBool>,
    /// The packages the installer was given.
    installed: Arc<Mutex<Vec<String>>>,
    restarts: Arc<AtomicU32>,
    parts: Parts,
}

fn world(install: fn() -> Install, answer: fn() -> nv_update::Result<()>) -> World {
    let (server, key) = (Server::start(), Key::new(7));
    server.publish(&Release::new(NEW, &key));
    let dir = TempDir::new("updates");
    let cfg = server.config(&key);
    let recording = Arc::new(AtomicBool::new(false));
    let installed = Arc::new(Mutex::new(Vec::new()));
    let restarts = Arc::new(AtomicU32::new(0));
    let allowed: Arc<dyn Fn() -> nv_update::Result<()> + Send + Sync> = Arc::new({
        let r = recording.clone();
        move || match r.load(Ordering::SeqCst) {
            true => Err(Error::new(ErrorKind::Recording, "test")),
            false => Ok(()),
        }
    });
    let installer: Installer = Arc::new({
        let i = installed.clone();
        move |files, installing| {
            answer()?;
            installing();
            i.lock()
                .unwrap()
                .extend(files.packages.iter().map(|p| p.0.clone()));
            Ok(())
        }
    });
    let parts = Parts {
        prefs: Prefs {
            settings: Some(dir.path().join("app.toml")),
            state: Some(dir.path().join("updates.toml")),
        },
        install,
        plan: Arc::new({
            let (cfg, dir, allowed) = (cfg.clone(), dir.path().join("dl"), allowed.clone());
            move |install| Plan {
                cfg: cfg.clone(),
                install,
                dir: dir.clone(),
                allowed: allowed.clone(),
                installer: installer.clone(),
            }
        }),
        allowed,
        restart: Arc::new({
            let r = restarts.clone();
            move || {
                r.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }),
        cfg,
    };
    World {
        dir,
        server,
        recording,
        installed,
        restarts,
        parts,
    }
}

fn deb() -> Install {
    Install {
        origin: Origin::Package(Format::Deb),
        enhance: false,
    }
}

fn open(fake: &FakeSystem, w: &World) -> Harness<'static, NorseVoiceApp> {
    open_sized(fake, w, vec2(1400.0, 3200.0))
}

fn open_sized(fake: &FakeSystem, w: &World, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-updates-test")
        .testkit(fake)
        .start_detached();
    let updates = Updates::with(w.parts.clone());
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, DemoSetup::default());
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None).with_updates(updates)
    });
    h.run();
    h
}

fn has(h: &Harness<'_, NorseVoiceApp>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// Clicks and draws a few frames. The worker thread wakes the window whenever it likes, so this
/// does not wait for the window to be still.
fn pick(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).click();
    h.run_steps(4);
}

/// Draws until `text` shows.
#[track_caller]
fn wait(h: &mut Harness<'_, NorseVoiceApp>, text: &str) {
    for _ in 0..500 {
        h.step();
        if has(h, text) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("{text:?} never showed");
}

#[test]
fn nothing_is_asked_of_the_network_before_the_person_answers() {
    let fake = FakeSystem::new();
    let w = world(deb, || Ok(()));
    let mut h = open(&fake, &w);
    assert!(has(&h, "Should Voice look for new versions"));
    pick(&mut h, Role::Button, "No, do not look for new versions");
    assert!(!has(&h, "Should Voice look for new versions"));
    assert_eq!(w.parts.prefs.auto(), Some(false));
    // Asked once: a new window does not ask again.
    let h = open(&fake, &w);
    assert!(!has(&h, "Should Voice look for new versions"));
    assert_eq!(w.server.requests(), 0);
}

#[test]
fn a_yes_makes_one_check_and_the_mark_is_quiet() {
    let fake = FakeSystem::new();
    let w = world(deb, || Ok(()));
    let mut h = open(&fake, &w);
    pick(&mut h, Role::Button, "Yes, look for new versions");
    for _ in 0..500 {
        h.step();
        if h.state().updates.found().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(h.state().updates.found().unwrap().to_string(), NEW);
    // Another window the same day shows the mark without asking again.
    let mut h = open(&fake, &w);
    for _ in 0..5 {
        h.step();
    }
    assert!(h.state().updates.found().is_some());
    assert_eq!(w.server.requests(), 1);
    assert!(w.installed.lock().unwrap().is_empty());
}

#[test]
fn check_install_and_restart() {
    let fake = FakeSystem::new();
    let w = world(deb, || Ok(()));
    w.parts.prefs.set_auto(false).unwrap();
    let mut h = open(&fake, &w);
    pick(&mut h, Role::Tab, "Settings");
    assert!(has(&h, "You have Voice 99.1.1-alpha"));
    pick(&mut h, Role::Button, "Check for updates");
    wait(&mut h, "Version 99.1.2-alpha is available.");
    assert!(has(&h, "Better sound"));
    pick(&mut h, Role::Button, "Open the release notes");
    let opened = crate::soundboard::library::OPENED.with(|o| o.borrow().clone());
    assert_eq!(opened, [release_page(&version(NEW))]);

    // Not while a recording is open.
    w.recording.store(true, Ordering::SeqCst);
    pick(&mut h, Role::Button, "Download and install");
    wait(&mut h, "A recording is open.");
    assert!(w.installed.lock().unwrap().is_empty());

    w.recording.store(false, Ordering::SeqCst);
    pick(&mut h, Role::Button, "Download and install");
    wait(&mut h, "Version 99.1.2-alpha is installed.");
    assert_eq!(
        *w.installed.lock().unwrap(),
        ["norse-voice-99.1.2-alpha-x86_64.deb"]
    );
    assert!(h.state().updates.found().is_none(), "the mark is gone");

    // Restarting is refused while a recording is open too.
    w.recording.store(true, Ordering::SeqCst);
    pick(&mut h, Role::Button, "Restart Norse Voice");
    assert!(has(&h, "A recording is open."));
    assert_eq!(w.restarts.load(Ordering::SeqCst), 0);
    w.recording.store(false, Ordering::SeqCst);
    pick(&mut h, Role::Button, "Restart Norse Voice");
    assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
    // The download is gone, only the lock is left.
    let left = std::fs::read_dir(w.dir.path().join("dl")).unwrap().count();
    assert_eq!(left, 1);
}

#[test]
fn a_closed_password_dialog_changes_nothing_and_can_be_tried_again() {
    let fake = FakeSystem::new();
    let w = world(deb, || Err(Error::new(ErrorKind::Cancelled, "test")));
    w.parts.prefs.set_auto(false).unwrap();
    let mut h = open(&fake, &w);
    pick(&mut h, Role::Tab, "Settings");
    pick(&mut h, Role::Button, "Check for updates");
    wait(&mut h, "Version 99.1.2-alpha is available.");
    pick(&mut h, Role::Button, "Download and install");
    wait(&mut h, "Cancelled. Nothing was changed.");
    assert!(h.query_by_label("Download and install").is_some());
}

#[test]
fn a_copy_built_from_source_only_gets_the_address() {
    let fake = FakeSystem::new();
    let w = world(|| Install::SOURCE, || Ok(()));
    w.parts.prefs.set_auto(false).unwrap();
    let mut h = open(&fake, &w);
    pick(&mut h, Role::Tab, "Settings");
    pick(&mut h, Role::Button, "Check for updates");
    wait(&mut h, "Version 99.1.2-alpha is available.");
    assert!(h.query_by_label("Download and install").is_none());
    assert!(has(&h, Install::SOURCE.why_not().unwrap()));
    assert!(has(&h, "releases/tag/v99.1.2-alpha"));
}

/// Pictures of the question and the card, for looking at: into the folder `NV_SNAPSHOT_DIR`.
#[test]
fn pictures_of_the_question_and_the_card() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    let fake = FakeSystem::new();
    let w = world(deb, || Ok(()));
    let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
        let img = h.render().expect("render with wgpu");
        img.save(out.join(format!("updates-{name}.png"))).unwrap();
    };
    let mut h = open_sized(&fake, &w, vec2(1120.0, 760.0));
    save(&mut h, "question");
    let mut h = open_sized(&fake, &w, vec2(640.0, 440.0));
    save(&mut h, "question-narrow");
    w.parts.prefs.set_auto(false).unwrap();
    let mut h = open(&fake, &w);
    pick(&mut h, Role::Tab, "Settings");
    pick(&mut h, Role::Button, "Check for updates");
    wait(&mut h, "Version 99.1.2-alpha is available.");
    save(&mut h, "available");
}
