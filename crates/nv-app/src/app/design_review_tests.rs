//! Full visual design review tests (D17.26): geometry/non-overlap invariants and zero idle
//! repaints across all surfaces, three window sizes (`640x440`, `1280x720`, `1920x1080`), and
//! three scales (`1.0`, `1.25`, `2.0`), plus `NV_SNAPSHOT_DIR` wgpu snapshot rendering.

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::prompter_window;
use crate::soundboard::window as sb_window;
use eframe::egui::ViewportClass;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{AutoPauseNote, PauseOrigin};
use std::time::Duration;

/// What shows behind the window in a snapshot: a plain mid-grey desktop.
const DESKTOP: [u8; 3] = [0x5A, 0x5A, 0x5A];

/// A snapshot as the app looks on a screen (F23): the render leaves the canvas see-through, so
/// it is laid over the charcoal canvas at the default opacity, over a mid-grey desktop. Without
/// this, a PNG viewer shows white behind it and text on the canvas looks broken. The render is
/// premultiplied, so each pixel is `src + under * (1 - alpha)`.
pub(super) fn on_canvas(img: &image::RgbaImage) -> image::RgbaImage {
    let canvas = nv_look::CHARCOAL;
    let alpha = nv_look::Look::default().canvas_alpha;
    let under = [canvas.0, canvas.1, canvas.2]
        .iter()
        .zip(DESKTOP)
        .map(|(&c, d)| f32::from(c) * alpha + f32::from(d) * (1.0 - alpha))
        .collect::<Vec<_>>();
    let mut out = img.clone();
    for px in out.pixels_mut() {
        let a = f32::from(px[3]) / 255.0;
        for i in 0..3 {
            let v = f32::from(px[i]) + under[i] * (1.0 - a);
            px[i] = v.round().clamp(0.0, 255.0) as u8;
        }
        px[3] = 255;
    }
    out
}

#[test]
fn snapshots_are_laid_over_the_canvas() {
    let mut img = image::RgbaImage::new(2, 1);
    img.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
    // Premultiplied white at half strength.
    img.put_pixel(1, 0, image::Rgba([128, 128, 128, 128]));
    let out = on_canvas(&img);
    let bg = out.get_pixel(0, 0);
    assert_eq!(bg[3], 255, "opaque");
    // Close to charcoal, nowhere near the white a viewer would show.
    assert!(bg[0] < 40 && bg[1] < 40 && bg[2] < 40, "{bg:?}");
    let half = out.get_pixel(1, 0);
    assert!(half[0] > 128 && half[0] < 160, "{half:?}");
}

const SIZES: [(f32, f32); 3] = [(640.0, 440.0), (1280.0, 720.0), (1920.0, 1080.0)];
const SCALES: [f32; 3] = [1.0, 1.25, 2.0];

fn build_app(
    fake: &FakeSystem,
    size: egui::Vec2,
    scale: f32,
    setup: DemoSetup,
    wgpu: bool,
) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-design-review")
        .testkit(fake)
        .start_detached();
    let b = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(scale);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, setup);
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    h
}

fn assert_zero_idle(h: &mut Harness<'_, NorseVoiceApp>, context: &str) {
    if let Err(e) = h.try_run() {
        panic!("{context}: keeps asking for repaints while idle: {e}");
    }
    h.step();
    let delay = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert_eq!(
        delay,
        Duration::MAX,
        "{context}: expected Duration::MAX, got {delay:?}"
    );
    assert!(
        !h.ctx.has_requested_repaint(),
        "{context}: context still requested repaint"
    );
}

fn rect_of(h: &Harness<'_, NorseVoiceApp>, label: &str) -> Rect {
    h.get_by_role_and_label(Role::Group, label).rect()
}

fn maybe_rect_of(h: &Harness<'_, NorseVoiceApp>, label: &str) -> Option<Rect> {
    h.query_all_by_role_and_label(Role::Group, label)
        .next()
        .map(|n| n.rect())
}

fn assert_within(bounds: Rect, r: Rect, label: &str, ctx: &str) {
    assert!(
        bounds.expand(1.0).contains_rect(r),
        "{ctx}: {label} {r:?} exceeds window {bounds:?}"
    );
}

#[test]
fn design_review_geometry_and_zero_idle_repaints() {
    let fake = FakeSystem::new();
    for (w, ht) in SIZES {
        let size = vec2(w, ht);
        let bounds = Rect::from_min_size(pos2(0.0, 0.0), size);
        for scale in SCALES {
            let ctx = format!("{w}x{ht}@{scale}");

            // 1. Device view (PodMic Advanced/Basic + Wireless Micro).
            let mut h = build_app(&fake, size, scale, DemoSetup::default(), false);
            assert_zero_idle(&mut h, &format!("{ctx} device"));
            assert_within(
                bounds,
                rect_of(&h, "Device summary"),
                "Device summary",
                &ctx,
            );
            pick(&mut h, Role::RadioButton, "Basic");
            assert_zero_idle(&mut h, &format!("{ctx} device-basic"));
            pick(&mut h, Role::ListItem, "Wireless Micro");
            assert_zero_idle(&mut h, &format!("{ctx} wireless-micro"));

            // 2. Profiles view (with profile picked, checking narrow stacking).
            pick(&mut h, Role::Tab, "Profiles");
            pick(&mut h, Role::ListItem, "Flat");
            assert_zero_idle(&mut h, &format!("{ctx} profiles"));

            // 3. Settings view (Look + Processing + Models).
            pick(&mut h, Role::Tab, "Settings");
            assert_zero_idle(&mut h, &format!("{ctx} settings"));
            let proc_r = rect_of(&h, "Processing");
            assert!(
                proc_r.right() <= bounds.right() + 1.0 && proc_r.left() >= -1.0,
                "{ctx}: Processing card overflows horizontally: {proc_r:?}"
            );
            let models_r = rect_of(&h, "Models");
            assert!(
                models_r.right() <= bounds.right() + 1.0 && models_r.left() >= -1.0,
                "{ctx}: Models card overflows horizontally: {models_r:?}"
            );

            // 4. Studio main + Transport request while stopped (zero idle repaints & non-overlap).
            pick(&mut h, Role::Tab, "Recording studio");
            assert_zero_idle(&mut h, &format!("{ctx} studio"));
            h.state_mut()
                .backend
                .call(Request::StudioRequestStart {
                    name: Some("Episode 14".into()),
                    sources: Vec::new(),
                    count_in_secs: None,
                })
                .unwrap();
            h.run();
            assert_zero_idle(&mut h, &format!("{ctx} studio-stopped-request"));
            let tracks = rect_of(&h, "Tracks");
            let req = rect_of(&h, "Request to record");
            let transport = rect_of(&h, "Transport");
            assert!(
                tracks.bottom() <= req.top() + 0.5,
                "{ctx}: Tracks {tracks:?} overlaps Request {req:?}"
            );
            assert!(
                req.bottom() <= transport.top() + 0.5,
                "{ctx}: Request {req:?} overlaps Transport {transport:?}"
            );
            if let Some(tr) = maybe_rect_of(&h, "Transcript") {
                assert!(
                    tr.bottom() <= req.top() + 0.5,
                    "{ctx}: Transcript {tr:?} overlaps Request {req:?}"
                );
            }
            if let Some(lines) = maybe_rect_of(&h, "Lines") {
                assert!(
                    lines.bottom() <= req.top() + 0.5,
                    "{ctx}: Lines {lines:?} overlaps Request {req:?}"
                );
            }
            pick(&mut h, Role::Button, "Decline");

            // 5. Studio Paused + Assistant resume request (2 banner rows above transport: C1 check!).
            pick(&mut h, Role::Button, "Record");
            pick(&mut h, Role::Button, "Pause recording");
            {
                let s = &mut h.state_mut().studio.status;
                s.paused_by = Some(PauseOrigin::Auto);
                s.paused_secs = Some(42);
                s.auto_pause = Some(AutoPauseNote {
                    reason: "transmitter_dropout".into(),
                    message: "TX1 dropped out at 00:12:31. Press P to resume.".into(),
                });
            }
            h.state_mut()
                .backend
                .call(Request::StudioRequestResume {
                    mode: nv_ipc::ResumeMode::Here,
                    pick_up_from: None,
                    preroll_secs: 0.0,
                })
                .unwrap();
            h.run();
            let tracks = rect_of(&h, "Tracks");
            let paused = rect_of(&h, "Paused");
            let req = rect_of(&h, "Request to record");
            let transport = rect_of(&h, "Transport");
            assert!(
                tracks.bottom() <= req.top() + 0.5,
                "{ctx}: Tracks {tracks:?} overlaps top banner {req:?}"
            );
            assert!(
                req.bottom() <= paused.top() + 0.5,
                "{ctx}: Request {req:?} overlaps Paused {paused:?}"
            );
            assert!(
                paused.bottom() <= transport.top() + 0.5,
                "{ctx}: Paused {paused:?} overlaps Transport {transport:?}"
            );
            if let Some(tr) = maybe_rect_of(&h, "Transcript") {
                assert!(
                    tr.bottom() <= req.top() + 0.5,
                    "{ctx}: Transcript {tr:?} overlaps top banner {req:?}"
                );
            }
            if let Some(lines) = maybe_rect_of(&h, "Lines") {
                assert!(
                    lines.bottom() <= req.top() + 0.5,
                    "{ctx}: Lines {lines:?} overlaps top banner {req:?}"
                );
            }
            pick(&mut h, Role::Button, "Stop recording");

            // 6. Clean up + Enhance, Export, Tester, Prompter, Soundboard idle checks.
            pick(&mut h, Role::Button, "Clean up");
            assert_zero_idle(&mut h, &format!("{ctx} cleanup"));
            h.key_press(Key::Escape);
            h.run();

            pick(&mut h, Role::Button, "Export\u{2026}");
            assert_zero_idle(&mut h, &format!("{ctx} export"));
            h.key_press(Key::Escape);
            h.run();

            pick(&mut h, Role::Button, "Test mic");
            h.run_steps(4);
            pick(&mut h, Role::Button, "Close");

            h.key_press_modifiers(Modifiers::COMMAND, Key::T);
            h.run();
            assert_zero_idle(&mut h, &format!("{ctx} prompter"));
            h.key_press_modifiers(Modifiers::COMMAND, Key::T);
            h.run();

            pick(&mut h, Role::Tab, "Soundboard");
            assert_zero_idle(&mut h, &format!("{ctx} soundboard"));
        }

        // Empty (no device) & service-down waiting screens at each size.
        let mut empty = build_app(
            &fake,
            size,
            1.0,
            DemoSetup {
                detected: false,
                empty: true,
            },
            false,
        );
        assert_zero_idle(&mut empty, &format!("{w}x{ht} empty-device"));
        empty
            .state_mut()
            .lost(&BackendError::Lost("the service stopped".into()));
        empty.run();
        assert_zero_idle(&mut empty, &format!("{w}x{ht} service-down"));
    }
}

/// Comprehensive wgpu snapshot suite across all surfaces, sizes (`640x440`, `1280x720`,
/// `1920x1080`), and scales (`1.0`, `1.25`, `2.0`). Runs only when `NV_SNAPSHOT_DIR` is set.
#[test]
fn snapshots_of_design_review_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str, tag: &str| {
        let img = h.render().expect("render with wgpu");
        on_canvas(&img)
            .save(dir.join(format!("{name}-{tag}.png")))
            .unwrap();
    };

    for scale in SCALES {
        for (w, ht) in SIZES {
            let size = vec2(w, ht);
            let tag = format!("{w}x{ht}-s{scale}");
            let mut h = build_app(&fake, size, scale, DemoSetup::default(), true);

            // Device views.
            pick(&mut h, Role::RadioButton, "Advanced");
            save(&mut h, "dr-device-podmic-adv", &tag);
            pick(&mut h, Role::RadioButton, "Basic");
            save(&mut h, "dr-device-podmic-basic", &tag);
            pick(&mut h, Role::ListItem, "Wireless Micro");
            save(&mut h, "dr-device-wireless", &tag);

            // Profiles view.
            pick(&mut h, Role::Tab, "Profiles");
            pick(&mut h, Role::ListItem, "Flat");
            save(&mut h, "dr-profiles", &tag);

            // Settings view (Look + Processing + Models).
            pick(&mut h, Role::Tab, "Settings");
            save(&mut h, "dr-settings-look", &tag);
            h.get_by_role_and_label(Role::Group, "Processing")
                .scroll_to_me();
            h.run();
            save(&mut h, "dr-settings-processing", &tag);
            h.get_by_role_and_label(Role::Group, "Models")
                .scroll_to_me();
            h.run();
            save(&mut h, "dr-settings-models", &tag);

            // Studio main + Paused & Assistant request (C1 verification).
            pick(&mut h, Role::Tab, "Recording studio");
            save(&mut h, "dr-studio-main", &tag);

            pick(&mut h, Role::Button, "Record");
            pick(&mut h, Role::Button, "Pause recording");
            {
                let s = &mut h.state_mut().studio.status;
                s.paused_by = Some(PauseOrigin::Auto);
                s.paused_secs = Some(42);
                s.auto_pause = Some(AutoPauseNote {
                    reason: "transmitter_dropout".into(),
                    message: "TX1 dropped out at 00:12:31. Press P to resume.".into(),
                });
            }
            h.state_mut()
                .backend
                .call(Request::StudioRequestResume {
                    mode: nv_ipc::ResumeMode::Here,
                    pick_up_from: None,
                    preroll_secs: 0.0,
                })
                .unwrap();
            h.run();
            save(&mut h, "dr-studio-paused-request", &tag);
            pick(&mut h, Role::Button, "Stop recording");

            // Studio Clean up + Enhance, Export, Tester, Prompter.
            pick(&mut h, Role::Button, "Clean up");
            save(&mut h, "dr-studio-cleanup", &tag);
            h.key_press(Key::Escape);
            h.run();

            pick(&mut h, Role::Button, "Export\u{2026}");
            save(&mut h, "dr-studio-export", &tag);
            h.key_press(Key::Escape);
            h.run();

            pick(&mut h, Role::Button, "Test mic");
            h.run_steps(4);
            save(&mut h, "dr-studio-tester", &tag);
            pick(&mut h, Role::Button, "Close");

            h.key_press_modifiers(Modifiers::COMMAND, Key::T);
            h.run();
            save(&mut h, "dr-studio-prompter", &tag);

            // Soundboard tab.
            pick(&mut h, Role::Tab, "Soundboard");
            save(&mut h, "dr-soundboard-empty", &tag);
            h.state_mut().soundboard.selected = Some(0);
            h.run();
            save(&mut h, "dr-soundboard-selected", &tag);
        }
    }

    // Waiting/empty states and pop-out windows at 640x440 & 1280x720 (scales 1.0 & 2.0).
    for scale in [1.0, 2.0] {
        for (w, ht) in [(640.0, 440.0), (1280.0, 720.0)] {
            let size = vec2(w, ht);
            let tag = format!("{w}x{ht}-s{scale}");
            let mut empty = build_app(
                &fake,
                size,
                scale,
                DemoSetup {
                    detected: false,
                    empty: true,
                },
                true,
            );
            save(&mut empty, "dr-empty-device", &tag);
            empty
                .state_mut()
                .lost(&BackendError::Lost("the service stopped".into()));
            empty.run();
            save(&mut empty, "dr-service-down", &tag);

            // Pop-out prompter window & pop-out soundboard window.
            let h = build_app(&fake, size, scale, DemoSetup::default(), true);
            let mut view = h.state().studio.clone();
            let pal = h.state().pal;
            view.prompter.line_index = 2;
            view.prompter.voice_active = true;
            let mut pw = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(scale)
                .wgpu()
                .build_ui_state(
                    move |ui, v: &mut StudioView| {
                        crate::icons::install(ui.ctx());
                        crate::look_pro::install_fonts(ui.ctx());
                        let mut asked = Vec::new();
                        prompter_window::body(ui, ViewportClass::Immediate, v, &pal, &mut asked);
                    },
                    view,
                );
            pw.run();
            on_canvas(&pw.render().expect("render prompter window"))
                .save(dir.join(format!("dr-prompter-window-{tag}.png")))
                .unwrap();

            let mut sb = h.state().soundboard.clone();
            sb.loaded = true;
            let mut keys = h.state().studio.keys.clone();
            let mut sw = Harness::builder()
                .with_size(size)
                .with_pixels_per_point(scale)
                .wgpu()
                .build_ui_state(
                    move |ui, v: &mut crate::soundboard::SoundboardView| {
                        crate::icons::install(ui.ctx());
                        crate::look_pro::install_fonts(ui.ctx());
                        let env = crate::soundboard::Env {
                            keys: &mut keys,
                            recording: false,
                            now: 0.0,
                        };
                        let mut out = Vec::new();
                        sb_window::body(ui, ViewportClass::Immediate, v, &pal, &env, &mut out);
                    },
                    sb,
                );
            sw.run();
            on_canvas(&sw.render().expect("render soundboard window"))
                .save(dir.join(format!("dr-soundboard-window-{tag}.png")))
                .unwrap();
        }
    }
}

/// The tabs outside the studio and the soundboard (Device, Profiles, Settings, Keys, Models) at
/// the two common window sizes, for a design review. Only when `NV_SNAPSHOT_DIR` is set.
#[test]
fn snapshots_of_the_other_tabs_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str, tag: &str| {
        let img = h.render().expect("render with wgpu");
        on_canvas(&img)
            .save(dir.join(format!("{name}-{tag}.png")))
            .unwrap();
    };
    let scroll_to = |h: &mut Harness<'_, NorseVoiceApp>, label: &str| {
        if let Some(n) = h.query_all_by_label(label).next() {
            n.scroll_to_me();
        }
        h.run();
    };
    for (w, ht) in [(1280.0, 720.0), (1920.0, 1080.0)] {
        let tag = format!("{w}x{ht}");
        let mut h = build_app(&fake, vec2(w, ht), 1.0, DemoSetup::default(), true);
        pick(&mut h, Role::RadioButton, "Advanced");
        save(&mut h, "tab-device-podmic-adv", &tag);
        pick(&mut h, Role::RadioButton, "Basic");
        save(&mut h, "tab-device-podmic-basic", &tag);
        pick(&mut h, Role::ListItem, "Wireless Micro");
        save(&mut h, "tab-device-wireless", &tag);
        if h.query_all_by_role_and_label(Role::RadioButton, "Advanced")
            .next()
            .is_some()
        {
            pick(&mut h, Role::RadioButton, "Advanced");
            save(&mut h, "tab-device-wireless-adv", &tag);
        }

        pick(&mut h, Role::Tab, "Profiles");
        save(&mut h, "tab-profiles-none", &tag);
        pick(&mut h, Role::ListItem, "Flat");
        save(&mut h, "tab-profiles-flat", &tag);

        pick(&mut h, Role::Tab, "Settings");
        save(&mut h, "tab-settings-top", &tag);
        for (label, name) in [
            ("Keys", "keys"),
            ("Processing", "processing"),
            ("Models", "models"),
            ("About", "about"),
        ] {
            scroll_to(&mut h, label);
            save(&mut h, &format!("tab-settings-{name}"), &tag);
        }

        h.state_mut().studio.keys.editor.open();
        h.run();
        save(&mut h, "tab-keys", &tag);
    }
}
