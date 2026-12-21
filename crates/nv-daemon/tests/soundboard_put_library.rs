//! "Put on pad" through the service: the sound is found by its SHA-256 in the service's own
//! library (whatever clips folder it uses), goes on an empty slot with its info as one undo step,
//! and a pad that is not empty is never replaced.

use nv_daemon::service::Service;
use nv_daemon::soundboard::SoundboardConfig;
use nv_guard::Sentinel;
use nv_ipc::{Request, Response, SoundboardClipInfoPatch, StudioCaller};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn write_tone_wav(path: &Path, freq: f64, duration_ms: u64) {
    let rate: u32 = 48_000;
    let frames = ((u64::from(rate) * duration_ms) / 1_000) as u32;
    let data_bytes = frames * 4;
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&(rate * 4).to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let phase = 2.0 * std::f64::consts::PI * freq * f64::from(i) / f64::from(rate);
        let s = (phase.sin() * 6_000.0) as i16;
        buf.extend_from_slice(&s.to_le_bytes());
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, buf).unwrap();
}

struct Env {
    svc: Arc<Service>,
    tmp: tempfile::TempDir,
}

impl Env {
    /// A service whose clips folder is NOT the default one in the data folder.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-put").start_detached();
        let svc = Service::new(Sentinel::new(guard), None, None);
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(tmp.path().join("elsewhere/banks")),
            clips_dir: Some(tmp.path().join("elsewhere/my-clips")),
            idle_shutdown: Duration::from_millis(120),
        });
        Self { svc, tmp }
    }

    /// Imports one tone as a pad and returns its SHA-256.
    fn import(&self, name: &str, freq: f64) -> String {
        let dir = self.tmp.path().join("src");
        write_tone_wav(&dir.join(name), freq, 80);
        let r = self.svc.handle(Request::SoundboardImportFolder {
            folder: dir.clone(),
            bank_id: None,
            new_banks: false,
            link_only: false,
            max_files: None,
            info: None,
            by: StudioCaller::User,
        });
        assert!(
            matches!(r, Response::SoundboardImportReport { .. }),
            "{r:?}"
        );
        fs::remove_file(dir.join(name)).unwrap();
        self.library()
            .into_iter()
            .find(|c| c.title == name)
            .and_then(|c| c.sha256)
            .expect("the sound is in the library")
    }

    fn library(&self) -> Vec<nv_ipc::SoundboardLibraryClip> {
        match self.svc.handle(Request::SoundboardLibraryList {
            query: None,
            tag: None,
        }) {
            Response::SoundboardLibrary { clips } => clips,
            other => panic!("{other:?}"),
        }
    }

    fn bank_id(&self) -> String {
        match self.svc.handle(Request::SoundboardList { bank_id: None }) {
            Response::SoundboardList { banks, .. } => banks.into_iter().next().unwrap().id,
            other => panic!("{other:?}"),
        }
    }

    fn pads(&self) -> Vec<nv_ipc::SoundboardPad> {
        match self.svc.handle(Request::SoundboardList { bank_id: None }) {
            Response::SoundboardList { banks, .. } => banks.into_iter().next().unwrap().pads,
            other => panic!("{other:?}"),
        }
    }

    fn put(&self, sha: &str, slot: Option<u8>, by: StudioCaller) -> Response {
        self.svc.handle(Request::SoundboardPutLibraryClip {
            sha256: sha.to_owned(),
            bank_id: None,
            slot,
            by,
        })
    }
}

fn info(license: &str) -> SoundboardClipInfoPatch {
    SoundboardClipInfoPatch {
        license: Some(license.into()),
        author: Some("An Author".into()),
        source_url: Some("https://example.org/a".into()),
        tags: Some(vec!["whoosh".into()]),
    }
}

#[test]
fn the_file_comes_from_the_services_own_library_and_the_info_follows() {
    let e = Env::new();
    let sha = e.import("chime.wav", 440.0);
    let r = e.svc.handle(Request::SoundboardSetClipInfo {
        sha256: sha.clone(),
        info: info("CC BY 4.0"),
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::SoundboardLibrary { .. }), "{r:?}");
    let before = e.pads().len();

    let Response::SoundboardPad { pad, .. } = e.put(&sha, Some(7), StudioCaller::User) else {
        panic!("put");
    };
    assert_eq!(pad.slot, Some(7));
    assert_eq!(pad.clip.sha256.as_deref(), Some(sha.as_str()));
    // The file lives in the service's folder, not in a path the app could have guessed.
    let file = e.tmp.path().join("elsewhere/my-clips").join(&pad.clip.path);
    assert!(file.is_file(), "{}", file.display());
    assert_eq!(e.pads().len(), before + 1);

    let clip = e
        .library()
        .into_iter()
        .find(|c| c.sha256.as_deref() == Some(sha.as_str()))
        .unwrap();
    assert_eq!(clip.used_by.len(), 2, "two pads use the sound");
    assert_eq!(clip.info.license.as_deref(), Some("CC BY 4.0"));
    assert_eq!(clip.info.author.as_deref(), Some("An Author"));
    assert_eq!(
        clip.info.source_url.as_deref(),
        Some("https://example.org/a")
    );
    assert_eq!(clip.info.tags, vec!["whoosh".to_owned()]);
}

#[test]
fn a_sound_no_pad_uses_is_found_in_the_clips_folder() {
    let e = Env::new();
    let sha = e.import("rain.wav", 300.0);
    let pad_id = e
        .pads()
        .iter()
        .find(|p| p.clip.sha256.as_deref() == Some(sha.as_str()))
        .unwrap()
        .id
        .clone();
    let r = e.svc.handle(Request::SoundboardClearPad {
        bank_id: e.bank_id(),
        pad_id,
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::SoundboardBank { .. }), "{r:?}");
    assert!(
        e.pads()
            .iter()
            .all(|p| p.clip.sha256.as_deref() != Some(sha.as_str())),
        "no pad has the sound now"
    );
    let free = (0..16u8)
        .find(|s| e.pads().iter().all(|p| p.slot != Some(*s)))
        .unwrap();
    let Response::SoundboardPad { pad, .. } = e.put(&sha, None, StudioCaller::User) else {
        panic!("put");
    };
    assert_eq!(pad.slot, Some(free), "the first empty slot");
    assert_eq!(pad.clip.sha256.as_deref(), Some(sha.as_str()));
}

#[test]
fn a_pad_that_is_not_empty_is_never_replaced() {
    let e = Env::new();
    let sha = e.import("a.wav", 220.0);
    let other = e.import("b.wav", 330.0);
    let taken = e.pads().iter().find_map(|p| p.slot).unwrap();
    let pads_before = e.pads();
    let Response::Error { message } = e.put(&other, Some(taken), StudioCaller::User) else {
        panic!("a slot in use must be refused");
    };
    assert!(message.contains("not empty"), "{message}");
    assert_eq!(e.pads(), pads_before, "nothing changed");
    // Without a slot the first empty one is used, not a pad's.
    let Response::SoundboardPad { pad, .. } = e.put(&sha, None, StudioCaller::User) else {
        panic!("put");
    };
    assert!(pads_before.iter().all(|p| p.slot != pad.slot));
    // A slot that does not exist and a sound that is not there are errors too.
    assert!(matches!(
        e.put(&sha, Some(16), StudioCaller::User),
        Response::Error { .. }
    ));
    assert!(matches!(
        e.put(&"0".repeat(64), None, StudioCaller::User),
        Response::Error { .. }
    ));
    assert!(matches!(
        e.put("../etc/passwd", None, StudioCaller::User),
        Response::Error { .. }
    ));
}

#[test]
fn putting_a_sound_on_a_pad_is_one_undo_step() {
    let e = Env::new();
    let sha = e.import("a.wav", 220.0);
    let before = e.pads().len();
    assert!(matches!(
        e.put(&sha, None, StudioCaller::User),
        Response::SoundboardPad { .. }
    ));
    assert_eq!(e.pads().len(), before + 1);
    let r = e.svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::SoundboardList { .. }), "{r:?}");
    assert_eq!(e.pads().len(), before, "the put is undone");
}

#[test]
fn the_assistant_waits_while_the_virtual_source_is_on_unless_allowed() {
    let e = Env::new();
    let sha = e.import("a.wav", 220.0);
    let r = e.svc.handle(Request::SoundboardSetLevel {
        gain_db: None,
        mute: None,
        duck: None,
        cue_only: None,
        send_to_virtual_source: Some(true),
    });
    assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");
    let Response::Error { message } = e.put(&sha, None, StudioCaller::Agent) else {
        panic!("should be held back");
    };
    assert!(message.contains("Allow the assistant"), "{message}");
    assert!(matches!(
        e.put(&sha, None, StudioCaller::User),
        Response::SoundboardPad { .. }
    ));
    let _ = e
        .svc
        .handle(Request::SoundboardSetAllowAgent { allow: true });
    assert!(matches!(
        e.put(&sha, None, StudioCaller::Agent),
        Response::SoundboardPad { .. }
    ));
}
