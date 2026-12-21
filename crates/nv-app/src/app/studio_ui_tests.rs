//! Headless tests of the Recording studio tab (egui_kittest, the demo backend): it can be
//! reached, its regions are named and in the agreed order (D17.21), and it draws nothing while idle
//! (D17.13).

use super::ui_tests::{pick, window};
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use std::time::Duration;

/// The window on the studio tab at `size`.
fn studio(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    assert_eq!(
        h.state().tab,
        Tab::Studio,
        "the tab is clickable at {size:?}"
    );
    h
}

/// The y of a region's top, by its accessible name.
fn top(h: &Harness<'_, NorseVoiceApp>, name: &str) -> f32 {
    h.get_by_role_and_label(Role::Group, name).rect().top()
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

const SIZES: [(f32, f32); 4] = [
    (640.0, 440.0),
    (1280.0, 720.0),
    (1920.0, 1080.0),
    (2560.0, 1440.0),
];

#[test]
fn the_studio_is_reached_by_its_tab_and_by_ctrl_2() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    assert!(
        !h.state().studio.loaded,
        "nothing is read before the tab opens"
    );
    pick(&mut h, Role::Tab, "Recording studio");
    assert_eq!(h.state().tab, Tab::Studio);
    let s = &h.state().studio;
    assert!(s.loaded, "the state is read as the tab opens");
    assert_eq!(
        s.take.as_ref().map(|t| t.summary.name.as_str()),
        Some("Episode 13"),
        "the last take is shown"
    );
    assert!(!s.mixer.channels.is_empty() && !s.export_presets.is_empty());
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run();
    assert_eq!(h.state().tab, Tab::Device);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run();
    assert_eq!(h.state().tab, Tab::Studio);
}

#[test]
fn the_regions_are_named_and_the_mixer_sits_above_the_tracks_above_the_transport() {
    let fake = FakeSystem::new();
    for (w, ht) in SIZES {
        let mut h = studio(&fake, vec2(w, ht));
        let (m, t, tr) = (top(&h, "Mixer"), top(&h, "Tracks"), top(&h, "Transport"));
        assert!(
            m < t && t < tr,
            "{w}x{ht}: mixer {m}, tracks {t}, transport {tr}"
        );
        // The teleprompter takes the mixer's place, above the tracks (D17.29).
        h.key_press_modifiers(Modifiers::COMMAND, Key::T);
        h.run();
        assert!(
            h.state().studio.layout.prompter,
            "{w}x{ht}: Ctrl T shows it"
        );
        let p = top(&h, "Prompter");
        assert!(p < top(&h, "Tracks"), "{w}x{ht}: prompter {p}");
        assert!(top(&h, "Tracks") < top(&h, "Transport"));
        pick(&mut h, Role::Button, "Hide prompter");
        assert!(!h.state().studio.layout.prompter);
    }
}

#[test]
fn the_controls_have_names_and_the_divider_is_a_splitter() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    for name in [
        "Fold",
        "Show prompter",
        "Test mic",
        "Clean up",
        "Export\u{2026}",
    ] {
        h.get_by_role_and_label(Role::Button, name);
    }
    for name in ["Simple", "Advanced"] {
        h.get_by_role_and_label(Role::RadioButton, name);
    }
    h.get_by_role_and_label(Role::Splitter, "Mixer height");
    // Fold leaves one meter line and a way back.
    pick(&mut h, Role::Button, "Fold");
    assert!(h.state().studio.layout.mixer_folded);
    pick(&mut h, Role::Button, "Open mixer");
    assert!(!h.state().studio.layout.mixer_folded);
    // A sheet opens over the tracks and closes with Esc.
    pick(&mut h, Role::Button, "Clean up");
    h.get_by_role_and_label(Role::Group, "Clean up");
    h.key_press(Key::Escape);
    h.run();
    assert_eq!(h.state().studio.sheet, None);
}

#[test]
fn the_idle_studio_asks_for_no_repaints() {
    let fake = FakeSystem::new();
    for (w, ht) in SIZES {
        let mut h = studio(&fake, vec2(w, ht));
        if let Err(e) = h.try_run() {
            panic!("{w}x{ht}: the idle studio keeps asking for repaints: {e}");
        }
        h.step();
        assert_eq!(
            repaint_delay(&h),
            Duration::MAX,
            "{w}x{ht}: no timer either while nothing is recorded"
        );
        assert!(!h.ctx.has_requested_repaint());
    }
}

#[test]
fn a_take_draws_on_a_timer_until_it_stops() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    h.state_mut().studio_act(StudioAction::Record {
        name: Some("Episode 14".into()),
        count_in_secs: None,
    });
    h.run();
    assert!(h.state().studio.is_live());
    assert_eq!(
        h.state()
            .studio
            .take
            .as_ref()
            .map(|t| t.summary.name.as_str()),
        Some("Episode 14"),
        "the new take is shown"
    );
    h.step();
    let d = repaint_delay(&h);
    // A hair over the interval is egui's float rounding.
    assert!(
        d <= Duration::from_secs_f64(LIVE_INTERVAL + 0.001),
        "the time and meters run while recording ({d:?})"
    );
    h.state_mut().studio_act(StudioAction::Stop);
    h.run();
    h.step();
    assert!(!h.state().studio.is_live());
    assert_eq!(repaint_delay(&h), Duration::MAX, "idle again after Stop");
}

#[test]
fn the_studio_waits_for_the_service_like_the_other_tabs() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0));
    h.state_mut()
        .lost(&BackendError::Lost("the service stopped".into()));
    h.run();
    assert!(
        h.state().studio.take.is_none(),
        "what the service said is gone"
    );
    assert!(
        h.query_all_by_label("The Norse Voice service is not running")
            .next()
            .is_some()
    );
}

#[test]
fn divider_drag_double_click_fit_and_keyboard_control_persist_per_mode_in_config_toml() {
    let dir = crate::watch::testdir::TempDir::new("studio-divider-config");
    let cfg = dir.path().join("norse-voice").join("config.toml");
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "[default-profile]\n\"podmic-usb\" = \"Flat\"\n").unwrap();

    let fake = FakeSystem::new();
    let build = |cfg_path: std::path::PathBuf| {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(vec2(2000.0, 1020.0))
            .with_step_dt(1.0 / 30.0)
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
                    .with_studio_config(Some(cfg_path))
            });
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h
    };

    let mut h = build(cfg.clone());
    let simple_default_h = h
        .get_by_role_and_label(Role::Group, "Mixer")
        .rect()
        .height();
    assert_eq!(simple_default_h, studio::layout::MIXER_DEFAULT);

    // Focus the splitter and resize with Shift+ArrowDown in Simple mode.
    h.get_by_role_and_label(Role::Splitter, "Mixer height")
        .focus();
    h.run();
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowDown);
    h.run();
    let simple_after_key = h
        .get_by_role_and_label(Role::Group, "Mixer")
        .rect()
        .height();
    assert!(
        (simple_after_key - (simple_default_h + 32.0)).abs() < 1.0,
        "Shift+ArrowDown should grow Simple mixer by 32 px: {simple_default_h} -> {simple_after_key}"
    );

    // Switch to Advanced: gets content-measured height (> Simple), without touching Simple's saved height.
    pick(&mut h, Role::RadioButton, "Advanced");
    let adv_content_h = h
        .get_by_role_and_label(Role::Group, "Mixer")
        .rect()
        .height();
    assert!(
        adv_content_h >= 360.0,
        "Advanced mixer should get content height >= 360 px at 2000x1020, got {adv_content_h}"
    );

    // Drag the divider down by 64 px in Advanced mode.
    let div_r = h
        .get_by_role_and_label(Role::Splitter, "Mixer height")
        .rect();
    h.hover_at(div_r.center());
    h.drag_at(div_r.center());
    h.run();
    h.hover_at(div_r.center() + vec2(0.0, 64.0));
    h.run();
    h.drop_at(div_r.center() + vec2(0.0, 64.0));
    h.run();
    let adv_dragged_h = h
        .get_by_role_and_label(Role::Group, "Mixer")
        .rect()
        .height();
    assert!(
        adv_dragged_h > adv_content_h + 40.0,
        "dragging divider down in Advanced should expand mixer: {adv_content_h} -> {adv_dragged_h}"
    );

    // Switching back to Simple restores Simple's remembered height; switching to Advanced restores
    // Advanced's dragged height.
    pick(&mut h, Role::RadioButton, "Simple");
    assert_eq!(
        h.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height(),
        simple_after_key
    );
    pick(&mut h, Role::RadioButton, "Advanced");
    assert_eq!(
        h.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height(),
        adv_dragged_h
    );

    // Double-click the divider in Advanced to fit back to content height (let pointer click gap
    // after switching tabs/modes settle past egui's 0.3 s double-click window).
    h.run_steps(12);
    h.get_by_role_and_label(Role::Splitter, "Mixer height")
        .click();
    h.step();
    h.get_by_role_and_label(Role::Splitter, "Mixer height")
        .click();
    h.run();
    let adv_fitted_h = h
        .get_by_role_and_label(Role::Group, "Mixer")
        .rect()
        .height();
    assert_eq!(
        adv_fitted_h, adv_content_h,
        "double-click should fit Advanced mixer back to content height"
    );

    // Verify config.toml persisted both heights cleanly and preserved [default-profile].
    let raw = std::fs::read_to_string(&cfg).unwrap();
    let table: toml::Table = raw.parse().unwrap();
    assert_eq!(
        table
            .get("default-profile")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("podmic-usb"))
            .and_then(|v| v.as_str()),
        Some("Flat")
    );
    let prefs = studio::state::load_studio_prefs(&cfg);
    assert_eq!(prefs.simple_mixer_height, Some(simple_after_key));
    assert_eq!(prefs.advanced_mixer_height, Some(adv_content_h));

    // Also test Home key after ArrowUp restores content height.
    h.get_by_role_and_label(Role::Splitter, "Mixer height")
        .focus();
    h.run();
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowUp);
    h.run();
    assert!(
        h.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height()
            < adv_content_h,
        "Shift+ArrowUp shrinks mixer"
    );
    h.key_press(Key::Home);
    h.run();
    assert_eq!(
        h.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height(),
        adv_content_h,
        "Home fits mixer back to content"
    );

    // Zoom track height once and verify config.toml persists track_row_height as well.
    pick(&mut h, Role::Button, "Taller tracks");
    let expected_row_h = studio::timeline::TRACK_ROW_DEFAULT + studio::timeline::TRACK_ROW_STEP;
    let prefs = studio::state::load_studio_prefs(&cfg);
    assert_eq!(prefs.track_row_height, Some(expected_row_h));

    // Reload a fresh app from the same config.toml and verify Simple, Advanced & track row height.
    let mut h2 = build(cfg);
    assert_eq!(
        h2.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height(),
        simple_after_key
    );
    assert_eq!(h2.state().studio.timeline.row_height, expected_row_h);
    pick(&mut h2, Role::RadioButton, "Advanced");
    assert_eq!(
        h2.get_by_role_and_label(Role::Group, "Mixer")
            .rect()
            .height(),
        adv_content_h
    );
}

#[test]
fn snapshots_of_the_studio_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(2000.0, 1020.0),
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
        pick(&mut h, Role::Tab, "Recording studio");
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "studio");
        if h.query_by_role_and_label(Role::RadioButton, "Advanced")
            .is_some()
        {
            pick(&mut h, Role::RadioButton, "Advanced");
            save(&mut h, "studio-advanced");
            pick(&mut h, Role::RadioButton, "Simple");
        }
        h.key_press_modifiers(Modifiers::COMMAND, Key::T);
        h.run();
        save(&mut h, "studio-prompter");
        // --- export --- the dialog, then each part exported with the loudness report.
        h.key_press_modifiers(Modifiers::COMMAND, Key::T);
        h.run();
        pick(&mut h, Role::Button, "Export\u{2026}");
        save(&mut h, "studio-export");
        pick(&mut h, Role::RadioButton, "One file per chapter");
        pick(&mut h, Role::Button, "Export 3 files");
        save(&mut h, "studio-export-done");
    }
}
