//! "Generate a sound…" through the service (D17.44): a sound from a recipe is stored in the
//! service's own clips folder like an import (name, license, origin, -18 LUFS measurement), goes on
//! an empty pad as one undo step or into the library only, and a pad that is not empty is never
//! replaced. A preview stores nothing, and the assistant cannot ask for one.

use nv_daemon::audio::EngineConfig;
use nv_daemon::service::Service;
use nv_daemon::soundboard::SoundboardConfig;
use nv_guard::Sentinel;
use nv_ipc::{Request, Response, StudioCaller};
use nv_ipc::{SoundboardGeneratedSound, SoundboardSynthParams};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const LICENSE: &str = "CC0, generated with Norse Voice";

struct Env {
    svc: Arc<Service>,
    tmp: tempfile::TempDir,
}

/// The engine binary next to the test (built by `cargo test` of the workspace), if any.
fn find_engine() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().skip(1) {
        for candidate in [
            dir.join(nv_audio::ENGINE_BINARY),
            dir.join("debug").join(nv_audio::ENGINE_BINARY),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

impl Env {
    /// A service whose audio engine (if it starts at all) uses the fake backend: no audio device
    /// and no PipeWire are ever touched.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-gen").start_detached();
        let svc = Service::with_engine(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig {
                program: Some(find_engine().unwrap_or_else(|| tmp.path().join("no-engine-binary"))),
                fake: Some("signal=silence,channels=2".into()),
            },
        );
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(tmp.path().join("sb/banks")),
            clips_dir: Some(tmp.path().join("sb/clips")),
            idle_shutdown: Duration::from_millis(120),
        });
        Self { svc, tmp }
    }

    fn clips_dir(&self) -> std::path::PathBuf {
        self.tmp.path().join("sb/clips")
    }

    fn pads(&self) -> Vec<nv_ipc::SoundboardPad> {
        match self.svc.handle(Request::SoundboardList { bank_id: None }) {
            Response::SoundboardList { banks, .. } => banks.into_iter().next().unwrap().pads,
            other => panic!("{other:?}"),
        }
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

    fn generate(
        &self,
        recipe: &str,
        params: SoundboardSynthParams,
        slot: Option<u8>,
        library_only: bool,
        by: StudioCaller,
    ) -> Response {
        self.svc.handle(Request::SoundboardGenerateSound {
            recipe: recipe.to_owned(),
            params,
            bank_id: None,
            slot,
            library_only,
            by,
        })
    }
}

fn generated(r: Response) -> (SoundboardGeneratedSound, Option<nv_ipc::SoundboardPad>) {
    match r {
        Response::SoundboardGenerated { sound, pad, .. } => (sound, pad.map(|p| *p)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_recipes_are_listed_with_their_limits() {
    let e = Env::new();
    let Response::SoundboardRecipes { recipes } = e.svc.handle(Request::SoundboardRecipes) else {
        panic!("recipes");
    };
    assert!(recipes.len() >= 13);
    for id in [
        "censor-beep",
        "countdown",
        "ding",
        "swoosh",
        "riser",
        "drum-hit",
        "rimshot",
        "wrong-buzzer",
        "correct-chime",
        "laser",
        "pop",
        "radio-static",
        "applause",
    ] {
        let r = recipes.iter().find(|r| r.id == id).expect(id);
        assert!(r.min_length_ms <= r.default_length_ms && r.default_length_ms <= r.max_length_ms);
        assert_eq!((r.min_pitch, r.max_pitch), (-12.0, 12.0));
    }
}

#[test]
fn a_generated_sound_goes_on_an_empty_pad_with_its_name_and_license() {
    let e = Env::new();
    let before = e.pads();
    let (sound, pad) = generated(e.generate(
        "censor-beep",
        SoundboardSynthParams {
            length_ms: Some(500),
            ..SoundboardSynthParams::default()
        },
        Some(5),
        false,
        StudioCaller::User,
    ));
    let pad = pad.expect("a pad");
    assert_eq!(pad.slot, Some(5));
    assert_eq!(pad.label, "Censor beep");
    assert_eq!(pad.clip.sha256.as_deref(), Some(sound.sha256.as_str()));
    assert_eq!(sound.info.license.as_deref(), Some(LICENSE));
    assert_eq!(sound.info.author.as_deref(), Some("Norse Voice"));
    assert_eq!(sound.info.tags, vec!["generated", "censor-beep"]);
    assert_eq!(pad.clip.original_name.as_deref(), Some("Censor beep.wav"));
    assert_eq!(sound.duration_ms, 500);
    assert_eq!(sound.params.length_ms, Some(500));
    assert_eq!(sound.params.pitch, Some(0.0));
    assert_eq!(sound.params.brightness, Some(50.0));
    // Measured like an import: the pad plays at -18 LUFS.
    let loud = pad.loudness.as_ref().expect("measured");
    assert!(loud.computed_gain_db.is_finite());
    assert!(pad.normalize);
    // A normal copy in the service's clips folder.
    assert!(e.clips_dir().join(&sound.file).is_file());
    assert_eq!(e.pads().len(), before.len() + 1);
    let clip = e
        .library()
        .into_iter()
        .find(|c| c.sha256.as_deref() == Some(sound.sha256.as_str()))
        .unwrap();
    assert_eq!(clip.used_by.len(), 1);
    assert_eq!(clip.info.license.as_deref(), Some(LICENSE));
    assert_eq!(clip.info.author.as_deref(), Some("Norse Voice"));
    assert_eq!(clip.info.tags, vec!["generated", "censor-beep"]);
}

#[test]
fn a_sound_for_the_library_only_keeps_its_name_and_can_go_on_a_pad_later() {
    let e = Env::new();
    let before = e.pads();
    let (sound, pad) = generated(e.generate(
        "ding",
        SoundboardSynthParams::default(),
        None,
        true,
        StudioCaller::User,
    ));
    assert!(pad.is_none());
    assert_eq!(e.pads(), before, "no pad changed");
    let clip = e
        .library()
        .into_iter()
        .find(|c| c.sha256.as_deref() == Some(sound.sha256.as_str()))
        .expect("in the library");
    assert_eq!(clip.title, "Ding");
    assert!(clip.used_by.is_empty());
    assert_eq!(clip.info.license.as_deref(), Some(LICENSE));
    assert_eq!(clip.info.tags, vec!["generated", "ding"]);

    // Put on a pad later, with the name and license from the file.
    let Response::SoundboardPad { pad, .. } = e.svc.handle(Request::SoundboardPutLibraryClip {
        sha256: sound.sha256.clone(),
        bank_id: None,
        slot: None,
        by: StudioCaller::User,
    }) else {
        panic!("put");
    };
    assert_eq!(pad.label, "Ding");
    assert_eq!(pad.clip.original_name.as_deref(), Some("Ding.wav"));
    let clip = e
        .library()
        .into_iter()
        .find(|c| c.sha256.as_deref() == Some(sound.sha256.as_str()))
        .unwrap();
    assert_eq!(clip.used_by.len(), 1, "the pad uses the file");
    assert_eq!(clip.info.license.as_deref(), Some(LICENSE));

    // A library-only sound with a slot is a contradiction.
    assert!(matches!(
        e.generate(
            "ding",
            SoundboardSynthParams::default(),
            Some(3),
            true,
            StudioCaller::User
        ),
        Response::Error { .. }
    ));
}

#[test]
fn a_pad_that_is_not_empty_is_never_replaced_and_bad_controls_are_refused() {
    let e = Env::new();
    let taken = e.pads().iter().find_map(|p| p.slot).expect("the test tone");
    let before = e.pads();
    let Response::Error { message } = e.generate(
        "pop",
        SoundboardSynthParams::default(),
        Some(taken),
        false,
        StudioCaller::User,
    ) else {
        panic!("a slot in use must be refused");
    };
    assert!(message.contains("not empty"), "{message}");
    assert_eq!(e.pads(), before);

    let Response::Error { message } = e.generate(
        "real-audience",
        SoundboardSynthParams::default(),
        None,
        false,
        StudioCaller::User,
    ) else {
        panic!("unknown recipe");
    };
    assert!(message.contains("applause"), "lists the recipes: {message}");
    for bad in [
        SoundboardSynthParams {
            length_ms: Some(60_000),
            ..SoundboardSynthParams::default()
        },
        SoundboardSynthParams {
            pitch: Some(24.0),
            ..SoundboardSynthParams::default()
        },
        SoundboardSynthParams {
            brightness: Some(101.0),
            ..SoundboardSynthParams::default()
        },
    ] {
        assert!(matches!(
            e.generate("pop", bad, None, false, StudioCaller::User),
            Response::Error { .. }
        ));
    }
    assert!(matches!(
        e.generate(
            "pop",
            SoundboardSynthParams::default(),
            Some(16),
            false,
            StudioCaller::User
        ),
        Response::Error { .. }
    ));
    assert_eq!(e.pads(), before, "nothing changed");
    // Nothing was stored for the refused requests (the test tone is the only file).
    assert_eq!(fs::read_dir(e.clips_dir()).unwrap().count(), 1);
}

#[test]
fn generating_onto_a_pad_is_one_undo_step() {
    let e = Env::new();
    let before = e.pads().len();
    let _ = generated(e.generate(
        "swoosh",
        SoundboardSynthParams::default(),
        None,
        false,
        StudioCaller::User,
    ));
    assert_eq!(e.pads().len(), before + 1);
    let r = e.svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    });
    assert!(matches!(r, Response::SoundboardList { .. }), "{r:?}");
    assert_eq!(e.pads().len(), before, "undone");
}

#[test]
fn the_assistant_waits_while_the_virtual_source_is_on_unless_allowed() {
    let e = Env::new();
    let r = e.svc.handle(Request::SoundboardSetLevel {
        gain_db: None,
        mute: None,
        duck: None,
        cue_only: None,
        send_to_virtual_source: Some(true),
    });
    assert!(matches!(r, Response::SoundboardStatus { .. }), "{r:?}");
    let Response::Error { message } = e.generate(
        "ding",
        SoundboardSynthParams::default(),
        None,
        false,
        StudioCaller::Agent,
    ) else {
        panic!("should be held back");
    };
    assert!(message.contains("Allow the assistant"), "{message}");
    let _ = e
        .svc
        .handle(Request::SoundboardSetAllowAgent { allow: true });
    let (_, pad) = generated(e.generate(
        "ding",
        SoundboardSynthParams::default(),
        None,
        false,
        StudioCaller::Agent,
    ));
    assert!(pad.is_some());
}

#[test]
fn a_preview_stores_nothing_and_the_assistant_cannot_ask_for_one() {
    let e = Env::new();
    let lib_before = e.library();
    let files_before = fs::read_dir(e.clips_dir()).unwrap().count();
    let preview = Request::SoundboardPreviewSound {
        recipe: "laser".into(),
        params: SoundboardSynthParams::default(),
    };
    // The fake engine plays it in the (fake) headphones; without the engine binary it cannot
    // play. Either way nothing is stored.
    match e.svc.handle(preview.clone()) {
        Response::SoundboardPreview { duration_ms } => {
            assert_eq!(duration_ms, 400);
            let Response::SoundboardStatus { status } = e.svc.handle(Request::SoundboardStatus)
            else {
                panic!("status");
            };
            assert!(
                status
                    .active_pads
                    .iter()
                    .all(|p| !p.pad_id.contains("preview")),
                "a preview is no pad: {:?}",
                status.active_pads
            );
        }
        Response::Error { message } => {
            assert!(
                std::env::var_os("NV_IT_REQUIRE").is_none(),
                "the preview should play with the fake engine: {message}"
            );
            assert!(!message.contains("recipe"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // The preview file sits next to the clips folder, never in it.
    let preview_file = e.tmp.path().join("sb/preview/generated-preview.wav");
    assert!(preview_file.is_file());
    assert_eq!(e.library(), lib_before);
    assert_eq!(
        fs::read_dir(e.clips_dir()).unwrap().count(),
        files_before,
        "the clips folder is untouched"
    );
    let Response::Error { message } = e.svc.handle(Request::SoundboardPreviewSound {
        recipe: "nope".into(),
        params: SoundboardSynthParams::default(),
    }) else {
        panic!("unknown recipe");
    };
    assert!(message.contains("censor-beep"), "{message}");

    let Response::Error { message } = e.svc.handle_for_client(preview, "mcp") else {
        panic!("refused for MCP");
    };
    assert!(message.contains("MCP"), "{message}");
}
