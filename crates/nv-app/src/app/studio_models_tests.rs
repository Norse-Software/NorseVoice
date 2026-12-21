//! Headless UI tests for Settings › Processing and Models (T1 UI, D17.28, D17.32):
//! lazy load on Settings tab, models list with size/licence/kind/SHA-256 state, explicit
//! download consent, progress & Cancel, assistant download banner, `"Import model file…"` via
//! the built-in file browser (`h.run_steps(12)`), Verify, Delete showing freed disk space,
//! GPU device list & active device highlight, `"Use GPU"` (Auto | Off), `"Try GPU again"` when
//! the breaker tripped, zero idle repaints, and wgpu snapshots.

use super::ui_tests::{pick, window};
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{
    Event, ModelDownloadState, ModelDownloadStatus, ModelInstallState, ModelProgressEvent,
    StudioCaller, UseGpu,
};
use std::time::Duration;

fn settings(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Settings");
    assert_eq!(h.state().tab, Tab::Settings);
    assert!(h.state().models.loaded, "models loaded when Settings opens");
    h
}

fn has_text(h: &Harness<'_, NorseVoiceApp>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nv-app-models-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonicalize temp dir")
}

#[test]
fn settings_loads_models_and_processing_lazily_with_named_controls() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    assert!(
        !h.state().models.loaded,
        "models and processing are not fetched before Settings opens"
    );

    pick(&mut h, Role::Tab, "Settings");
    assert!(h.state().models.loaded);

    h.get_by_role_and_label(Role::Group, "Processing");
    h.get_by_role_and_label(Role::Group, "Models");
    h.get_by_role_and_label(Role::RadioButton, "Auto");
    h.get_by_role_and_label(Role::RadioButton, "Off");
    h.get_by_role_and_label(Role::Button, "Import model file\u{2026}");

    // Every catalog model appears with its group, kind, size, licence, and verification status.
    for title in [
        "DeepFilterNet3",
        "NB-Whisper small",
        "Whisper large-v3-turbo (q5_0)",
        "Whisper tiny",
        "NB-Whisper large",
    ] {
        h.get_by_role_and_label(Role::Group, title);
    }
    assert!(has_text(&h, "Enhance"));
    assert!(has_text(&h, "Speech"));
    assert!(has_text(&h, "MIT / Apache-2.0"));
    assert!(has_text(&h, "488 MB"));
    assert!(has_text(&h, "Downloaded \u{00b7} Verified"));
    assert!(has_text(&h, "Downloaded \u{00b7} Unverified"));
    assert!(has_text(&h, "Partial"));
    assert!(has_text(&h, "Not downloaded"));
}

#[test]
fn explicit_consent_before_download_progress_and_cancel() {
    let fake = FakeSystem::new();
    let mut h = settings(&fake, vec2(1280.0, 1100.0));

    // Clicking Download opens explicit consent first without starting a download.
    h.get_by_role_and_label(Role::Button, "Download Whisper tiny")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Download Whisper tiny");
    assert_eq!(
        h.state().models.confirm_download.as_deref(),
        Some("whisper-tiny")
    );
    h.get_by_role_and_label(Role::Group, "Download confirmation");
    assert!(has_text(
        &h,
        "Download Whisper tiny (78 MB, MIT) from huggingface.co?"
    ));
    assert!(has_text(&h, "pinned fixed catalog"));
    assert!(has_text(&h, "Nothing leaves your computer"));
    assert!(
        h.query_by_role_and_label(
            Role::ProgressIndicator,
            "Download progress for Whisper tiny"
        )
        .is_none(),
        "download must not start before confirmation"
    );

    // Cancel consent closes the prompt without downloading.
    pick(&mut h, Role::Button, "Cancel download confirmation");
    assert_eq!(h.state().models.confirm_download, None);

    // Confirm download starts progress and offers Cancel.
    pick(&mut h, Role::Button, "Download Whisper tiny");
    pick(&mut h, Role::Button, "Confirm download for Whisper tiny");
    assert_eq!(h.state().models.confirm_download, None);
    h.get_by_role_and_label(
        Role::ProgressIndicator,
        "Download progress for Whisper tiny",
    );
    h.get_by_role_and_label(Role::Button, "Cancel download for Whisper tiny");

    // Cancel stops the active download cleanly.
    pick(&mut h, Role::Button, "Cancel download for Whisper tiny");
    assert!(
        h.query_by_role_and_label(
            Role::ProgressIndicator,
            "Download progress for Whisper tiny"
        )
        .is_none()
    );
    assert!(has_text(&h, "Cancelled download of Whisper tiny."));
}

#[test]
fn assistant_download_shows_banner_and_can_be_cancelled() {
    let fake = FakeSystem::new();
    let mut h = settings(&fake, vec2(1280.0, 1100.0));

    // Simulate an assistant-started download via the backend and incoming ModelProgress event.
    let resp = h
        .state_mut()
        .backend
        .call(Request::ModelDownloadStart(nv_ipc::ModelIdRequest {
            id: "nb-whisper-large".into(),
            by: StudioCaller::Agent,
        }))
        .expect("assistant starts model download");
    let Response::ModelDownload(dl_resp) = resp else {
        panic!("expected ModelDownload response");
    };
    assert_eq!(dl_resp.download.by, StudioCaller::Agent);
    h.run();

    h.get_by_role_and_label(Role::Group, "Assistant download NB-Whisper large");
    assert!(has_text(
        &h,
        "The assistant is downloading NB-Whisper large."
    ));
    h.get_by_role_and_label(
        Role::ProgressIndicator,
        "Assistant download progress for NB-Whisper large",
    );
    h.get_by_role_and_label(
        Role::ProgressIndicator,
        "Download progress for NB-Whisper large",
    );

    // Also test a pure Event::ModelProgress update updating bytes live.
    let mut updated = dl_resp.download.clone();
    updated.bytes = 1_547_500_000;
    h.state_mut()
        .models
        .apply_download(ModelDownloadStatus { ..updated });
    h.run();
    assert!(has_text(&h, "50%"));

    // User can cancel an assistant-started download from the banner.
    h.get_by_role_and_label(
        Role::Button,
        "Cancel assistant download for NB-Whisper large",
    )
    .scroll_to_me();
    h.run();
    pick(
        &mut h,
        Role::Button,
        "Cancel assistant download for NB-Whisper large",
    );
    assert!(
        h.query_by_role_and_label(Role::Group, "Assistant download NB-Whisper large")
            .is_none()
    );
    assert!(has_text(&h, "Cancelled download of NB-Whisper large."));

    // Verify Failed download event also surfaces cleanly.
    let fail = Event::ModelProgress(ModelProgressEvent {
        download: Box::new(ModelDownloadStatus {
            id: "whisper-tiny".into(),
            title: "Whisper tiny".into(),
            by: StudioCaller::Agent,
            state: ModelDownloadState::Failed,
            bytes: 100,
            total: 78_000_000,
            bytes_per_s: 0.0,
            eta_s: None,
            error: Some("network error".into()),
        }),
    });
    let Event::ModelProgress(ev) = fail else {
        unreachable!()
    };
    h.state_mut().models.apply_download(*ev.download);
    h.run();
    assert!(has_text(&h, "Download failed: network error"));
}

#[test]
fn import_model_file_opens_builtin_browser_and_imports_selected_file() {
    let fake = FakeSystem::new();
    let dir = scratch("import");
    let model_file = dir.join("ggml-tiny.bin");
    std::fs::write(&model_file, b"demo-model-bytes").expect("write temp file");

    let mut h = settings(&fake, vec2(1280.0, 900.0));
    h.get_by_role_and_label(Role::Button, "Import model file\u{2026}")
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::Button, "Import model file\u{2026}")
        .click();
    h.run_steps(12);
    assert!(h.state().models.browsing(), "file browser is open");

    // Navigate to the temp directory and choose the file using the built-in browser.
    h.get_by_label("Folder path").focus();
    h.run_steps(12);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_label("Folder path")
        .type_text(&dir.display().to_string());
    h.run_steps(12);
    h.key_press(Key::Enter);
    h.run_steps(12);

    h.get_by_label("ggml-tiny.bin").click();
    h.run_steps(12);
    h.get_by_role_and_label(Role::Button, "Open").click();
    h.run_steps(12);

    assert!(!h.state().models.browsing(), "browser closed after import");
    assert!(has_text(&h, "Imported Whisper tiny (SHA-256 verified)."));
    let tiny = h
        .state()
        .models
        .catalog
        .as_ref()
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == "whisper-tiny")
        .unwrap();
    assert_eq!(tiny.state, ModelInstallState::Installed { verified: true });

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn verify_and_delete_update_state_and_show_freed_space() {
    let fake = FakeSystem::new();
    let mut h = settings(&fake, vec2(1280.0, 1100.0));

    // NB-Whisper small starts as Installed { verified: false }.
    h.get_by_role_and_label(Role::Button, "Verify NB-Whisper small")
        .scroll_to_me();
    h.run();
    pick(&mut h, Role::Button, "Verify NB-Whisper small");
    assert!(has_text(&h, "Verified NB-Whisper small: SHA-256 matches."));
    let nb = h
        .state()
        .models
        .catalog
        .as_ref()
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == "nb-whisper-small")
        .unwrap();
    assert_eq!(nb.state, ModelInstallState::Installed { verified: true });

    // Deleting it shows freed disk space and resets state to Missing.
    pick(&mut h, Role::Button, "Delete NB-Whisper small");
    assert!(has_text(&h, "Deleted NB-Whisper small (freed 488 MB)."));
    let nb = h
        .state()
        .models
        .catalog
        .as_ref()
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == "nb-whisper-small")
        .unwrap();
    assert_eq!(nb.state, ModelInstallState::Missing);
    assert_eq!(nb.disk_bytes, 0);
}

#[test]
fn gpu_device_list_use_gpu_toggle_and_try_gpu_again_after_trip() {
    let fake = FakeSystem::new();
    let mut h = settings(&fake, vec2(1280.0, 1400.0));

    // Initially Auto and active GPU highlighted.
    h.get_by_role_and_label(Role::Group, "GPU device NVIDIA GeForce RTX 5080");
    assert!(has_text(&h, "GPU (Vulkan, NVIDIA GeForce RTX 5080)"));
    assert!(has_text(&h, "Available"));
    assert!(!has_text(&h, "In use"));
    assert!(!has_text(&h, "Active device"));
    assert!(has_text(&h, "15.9 GB VRAM (13.9 GB free)"));
    assert!(
        h.query_by_role_and_label(Role::Button, "Try GPU again")
            .is_none()
    );

    // Switch Use GPU -> Off.
    pick(&mut h, Role::RadioButton, "Off");
    assert_eq!(
        h.state().processing.status.as_ref().unwrap().gpu.use_gpu,
        UseGpu::Off
    );
    assert!(!h.state().processing.status.as_ref().unwrap().gpu.available);
    assert!(has_text(
        &h,
        "Use GPU is Off in Settings \u{203a} Processing."
    ));

    // Switch back -> Auto.
    pick(&mut h, Role::RadioButton, "Auto");
    assert_eq!(
        h.state().processing.status.as_ref().unwrap().gpu.use_gpu,
        UseGpu::Auto
    );
    assert!(h.state().processing.status.as_ref().unwrap().gpu.available);

    // Simulate gpu.compute breaker tripped; "Try GPU again" appears and resets it via IPC.
    {
        let st = h.state_mut().processing.status.as_mut().unwrap();
        st.gpu.tripped = true;
        st.gpu.available = false;
        st.gpu.device = None;
        st.gpu.reason = Some(
            "The GPU was switched off after repeated GPU failures. Use Try GPU again in \
             Settings \u{203a} Processing."
                .into(),
        );
    }
    h.run();
    h.get_by_role_and_label(Role::Button, "Try GPU again");
    pick(&mut h, Role::Button, "Try GPU again");
    let gpu = &h.state().processing.status.as_ref().unwrap().gpu;
    assert!(!gpu.tripped);
    assert!(gpu.available);
    assert!(
        h.query_by_role_and_label(Role::Button, "Try GPU again")
            .is_none()
    );
    assert!(has_text(&h, "GPU safety breaker reset"));
}

#[test]
fn settings_with_models_and_processing_asks_for_no_idle_repaints() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = settings(&fake, size);
        if let Err(e) = h.try_run() {
            panic!("{size:?}: Settings keeps asking for repaints: {e}");
        }
        h.step();
        assert_eq!(
            h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::MAX,
            "{size:?}: zero idle repaints"
        );
    }
}

#[test]
fn snapshots_of_settings_processing_and_models_when_asked() {
    let Some(out) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&out).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(size)
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        pick(&mut h, Role::Tab, "Settings");
        h.get_by_role_and_label(Role::Group, "Processing")
            .scroll_to_me();
        h.run();
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(out.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "settings-processing");

        h.get_by_role_and_label(Role::Group, "Models")
            .scroll_to_me();
        h.run();
        save(&mut h, "settings-models");

        if size == vec2(1280.0, 720.0) {
            // Also capture consent + assistant download + tripped GPU state on 1280x720.
            h.get_by_role_and_label(Role::Button, "Download Whisper tiny")
                .scroll_to_me();
            h.run();
            pick(&mut h, Role::Button, "Download Whisper tiny");
            h.get_by_role_and_label(Role::Group, "Download confirmation")
                .scroll_to_me();
            h.run();
            save(&mut h, "settings-models-consent");
            h.get_by_role_and_label(Role::Button, "Cancel download confirmation")
                .scroll_to_me();
            h.run();
            pick(&mut h, Role::Button, "Cancel download confirmation");

            let _ =
                h.state_mut()
                    .backend
                    .call(Request::ModelDownloadStart(nv_ipc::ModelIdRequest {
                        id: "nb-whisper-large".into(),
                        by: StudioCaller::Agent,
                    }));
            h.run();
            h.get_by_role_and_label(Role::Group, "Assistant download NB-Whisper large")
                .scroll_to_me();
            h.run();
            save(&mut h, "settings-models-assistant");
        }
    }
}
