//! Headless UI tests with egui_kittest: the real window is drawn into a test harness (nothing
//! appears on any screen) and queried through the accessibility tree, the same tree a screen
//! reader sees. Cards, switches and choices are found by their accessible names.

use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, Node};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;

/// The window on the demo backend (a simulated PodMic USB and Wireless Micro), big enough that
/// every card is on screen.
pub(super) fn window(fake: &FakeSystem) -> Harness<'static, NorseVoiceApp> {
    window_on(fake, false)
}

/// [`window`] with voice effects switched on in the demo (D17.58).
pub(super) fn window_fx(fake: &FakeSystem) -> Harness<'static, NorseVoiceApp> {
    window_on(fake, true)
}

fn window_on(fake: &FakeSystem, voice_fx: bool) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    Harness::builder()
        .with_size(vec2(1400.0, 1600.0))
        // On a slow machine an answer from a thread comes after a few more frames.
        .with_max_steps(64)
        .build_eframe(move |cc| {
            let mut backend = DemoBackend::with_guard(guard, DemoSetup::default());
            backend.set_voice_fx(voice_fx);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        })
}

fn has(h: &Harness<'_, NorseVoiceApp>, label: &str) -> bool {
    h.query_all_by_label(label).next().is_some()
}

pub(super) fn pick(h: &mut Harness<'_, NorseVoiceApp>, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).click();
    h.run();
}

#[test]
fn the_podmic_shows_its_signal_chain_cards() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    assert_eq!(h.state().selected.as_deref(), Some("sim-podmic-usb"));
    pick(&mut h, Role::RadioButton, "Advanced");
    for card in [
        "Input",
        "Monitor",
        "High-pass",
        "Noise gate",
        "Compressor",
        "Exciter",
        "Bass",
    ] {
        assert!(has(&h, card), "the card {card} is missing");
    }
}

#[test]
fn the_wireless_micro_shows_no_compressor() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::RadioButton, "Advanced");
    assert!(has(&h, "Compressor"), "the PodMic has one (control)");
    pick(&mut h, Role::ListItem, "Wireless Micro");
    assert_eq!(h.state().selected.as_deref(), Some("sim-wireless-micro"));
    for card in ["Output level", "Noise reduction", "Channels"] {
        assert!(has(&h, card), "the card {card} is missing");
    }
    for card in ["Compressor", "Noise gate", "High-pass", "Exciter", "Bass"] {
        assert!(!has(&h, card), "the Wireless Micro must not show {card}");
    }
}

#[test]
fn basic_and_advanced_show_different_cards() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::RadioButton, "Advanced");
    assert!(has(&h, "Compressor") && !has(&h, "Tone"));
    pick(&mut h, Role::RadioButton, "Basic");
    assert!(has(&h, "Tone"), "Basic shows the tone card");
    assert!(!has(&h, "Compressor"), "Basic hides the chain");
    pick(&mut h, Role::RadioButton, "Advanced");
    assert!(has(&h, "Compressor") && !has(&h, "Tone"));
}

#[test]
fn the_colour_pack_changes_the_visuals() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::Tab, "Settings");
    let before = (h.state().look.pack, h.ctx.global_style().visuals.clone());
    pick(&mut h, Role::RadioButton, "Frost");
    assert_eq!(before.0, Pack::Seidr);
    assert_eq!(h.state().look.pack, Pack::Frost);
    let after = h.ctx.global_style().visuals.clone();
    assert_ne!(
        before.1.selection.bg_fill, after.selection.bg_fill,
        "the accent changes with the pack"
    );
    assert_eq!(h.state().pal, Palette::of(&Pack::Frost.tokens()));
}

#[test]
fn every_tab_and_choice_has_an_accessible_name() {
    let fake = FakeSystem::new();
    let mut h = window_fx(&fake);
    h.run();
    for tab in [
        "Device",
        "Recording studio",
        "Soundboard",
        "Live",
        "Profiles",
        "Settings",
    ] {
        h.get_by_role_and_label(Role::Tab, tab);
    }
    // The signal chain's switches are named after their stage.
    pick(&mut h, Role::RadioButton, "Advanced");
    assert!(
        h.query_all_by_role_and_label(Role::Switch, "Compressor")
            .next()
            .is_some(),
        "the compressor switch has a name a screen reader can read"
    );
}

#[test]
fn a_profile_can_be_made_default_and_deleted_after_a_confirm_step() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::Tab, "Profiles");
    pick(&mut h, Role::ListItem, "Flat");
    assert_eq!(h.state().profile_pick.as_deref(), Some("Flat"));

    pick(&mut h, Role::Button, "Set as default");
    let flat = |h: &Harness<'_, NorseVoiceApp>| {
        h.state()
            .profiles
            .iter()
            .find(|p| p.name == "Flat")
            .cloned()
    };
    assert!(flat(&h).unwrap().default);
    assert!(has(&h, "Remove as default"));
    pick(&mut h, Role::Button, "Remove as default");
    assert!(!flat(&h).unwrap().default);

    // Delete asks first; "Keep it" keeps it.
    pick(&mut h, Role::Button, "Delete…");
    assert_eq!(h.state().confirm_delete.as_deref(), Some("Flat"));
    pick(&mut h, Role::Button, "Keep it");
    assert!(flat(&h).is_some() && h.state().confirm_delete.is_none());
    // Apply it, then delete it: the device's profile marker goes with it.
    pick(&mut h, Role::Button, "Apply to PodMic USB");
    assert_eq!(h.state().shown("sim-podmic-usb").0.as_deref(), Some("Flat"));
    pick(&mut h, Role::Button, "Delete…");
    pick(&mut h, Role::Button, "Delete profile");
    assert!(flat(&h).is_none());
    assert_eq!(h.state().profile_pick, None);
    assert_eq!(h.state().shown("sim-podmic-usb").0, None);
}

#[test]
fn a_detected_device_says_why_and_what_to_do() {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(&fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(vec2(1400.0, 1000.0))
        .build_eframe(move |cc| {
            let setup = DemoSetup {
                detected: true,
                empty: false,
            };
            let backend = DemoBackend::with_guard(guard, setup);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    let id = "usb-demo-podmic";
    h.state_mut().selected = Some(id.into());
    h.run();
    let reason = h.state().device(id).unwrap().reason.clone().unwrap();
    assert!(has(&h, "PodMic USB is detected, not controllable."));
    assert!(has(&h, &reason), "the reason is shown");
}

/// The detected-device window of the demo, with the PodMic selected and `blocker` set on it.
fn detected_window(fake: &FakeSystem, blocker: Option<Blocker>) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(vec2(1400.0, 1000.0))
        .build_eframe(move |cc| {
            let setup = DemoSetup {
                detected: true,
                empty: false,
            };
            let backend = DemoBackend::with_guard(guard, setup);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    let id = "usb-demo-podmic";
    h.state_mut().selected = Some(id.into());
    if let Some(d) = h.state_mut().devices.iter_mut().find(|d| d.id == id) {
        d.blocker = blocker;
    }
    h.run();
    h
}

#[test]
fn missing_access_offers_one_button_instead_of_a_terminal() {
    let fake = FakeSystem::new();
    let h = detected_window(&fake, Some(Blocker::NeedsAccess));
    assert!(has(&h, "Give Voice access"));
    // Never clicked here: it would open the real password dialog.
    if crate::access::rule_installed() {
        assert!(has(&h, "Check again"));
    } else {
        h.get_by_role_and_label(Role::Button, "Set up access");
        assert!(
            !has(&h, crate::access::BY_HAND),
            "no commands unless the dialog fails"
        );
    }
}

#[test]
fn a_failed_setup_offers_a_way_without_a_terminal_first() {
    let fake = FakeSystem::new();
    let mut h = detected_window(&fake, Some(Blocker::NeedsAccess));
    if crate::access::rule_installed() {
        return;
    }
    h.state_mut().access = AccessSetup::Failed(crate::access::SetupError::NoAgent);
    h.run();
    assert!(
        h.query_all_by_label_contains("password helper")
            .next()
            .is_some()
    );
    // A way without a terminal comes first: start the helper, or install one. Never clicked here.
    if h.state().password.to_start.is_some() {
        h.get_by_role_and_label(Role::Button, "Start password helper and try again");
    } else {
        assert!(
            h.query_all_by_label_contains("software centre")
                .next()
                .is_some()
        );
    }
    // The terminal is the fallback, folded away until opened.
    assert!(has(&h, "For terminal users"));
    assert!(!has(&h, crate::access::BY_HAND));
    h.get_by_label("For terminal users").click();
    h.run();
    assert!(has(&h, crate::access::BY_HAND));
}

#[test]
fn the_password_helper_found_at_start_is_named_before_anything_fails() {
    let fake = FakeSystem::new();
    let mut h = detected_window(&fake, Some(Blocker::NeedsAccess));
    if crate::access::rule_installed() {
        return;
    }
    let agent = crate::polkit::AGENTS
        .iter()
        .find(|a| a.name == "hyprpolkitagent")
        .unwrap();
    // None runs, one is installed: the card says it will be started.
    h.state_mut().password = crate::polkit::Status {
        desktop: Some("hyprland".into()),
        running: None,
        to_start: Some((agent, "/usr/lib/hyprpolkitagent/hyprpolkitagent".into())),
    };
    h.run();
    assert!(
        h.query_all_by_label_contains("first starts hyprpolkitagent")
            .next()
            .is_some()
    );
    // None installed: it names the one to install for this desktop.
    h.state_mut().password.to_start = None;
    h.run();
    assert!(
        h.query_all_by_label_contains("Install hyprpolkitagent")
            .next()
            .is_some()
    );
    // One runs: nothing to say, just the button.
    h.state_mut().password.running = Some(agent);
    h.run();
    assert!(
        h.query_all_by_label_contains("hyprpolkitagent")
            .next()
            .is_none()
    );
    h.get_by_role_and_label(Role::Button, "Set up access");
}

#[test]
fn unknown_firmware_says_firmware_is_never_updated_and_offers_no_button() {
    let fake = FakeSystem::new();
    let h = detected_window(&fake, Some(Blocker::FirmwareNotVerified));
    assert!(
        h.query_all_by_label_contains("never updates firmware")
            .next()
            .is_some()
    );
    assert!(!has(&h, "Set up access"));
    assert!(!has(&h, "Give Voice access"));
}

/// Zero idle cost: `run_ok` only returns when the window stops asking for repaints, so a window
/// with a timer or an animation loop would fail here (the harness gives up after its step limit).
#[test]
fn an_idle_window_asks_for_no_repaints_on_any_page() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    for tab in [
        "Device",
        "Recording studio",
        "Soundboard",
        "Profiles",
        "Settings",
        "Device",
    ] {
        h.get_by_role_and_label(Role::Tab, tab).click();
        if let Err(e) = h.try_run() {
            panic!("the {tab} page keeps asking for repaints while nothing happens: {e}");
        }
    }
}

// ---- the device view's layout -----------------------------------------------------------------

/// The card titles of each view, in order.
const ADVANCED: [&str; 7] = [
    "Input",
    "High-pass",
    "Noise gate",
    "Compressor",
    "Exciter",
    "Bass",
    "Monitor",
];
const BASIC: [&str; 3] = ["Input", "Tone", "Monitor"];
const WIRELESS: [&str; 3] = ["Output level", "Noise reduction", "Channels"];

pub(super) fn label_of(n: &Node<'_>) -> String {
    let a = n.accesskit_node();
    // Plain text carries its words as the value.
    a.label().or_else(|| a.value()).unwrap_or_default()
}

/// The card with this title (a group in the accessibility tree).
fn card<'a>(h: &'a Harness<'_, NorseVoiceApp>, title: &'a str) -> Node<'a> {
    h.get_by_role_and_label(Role::Group, title)
}

/// Every card of a view, checked for size and tidiness.
fn check_view(h: &Harness<'_, NorseVoiceApp>, titles: &[&str]) {
    let rects: Vec<Rect> = titles.iter().map(|t| card(h, t).rect()).collect();
    for (t, r) in titles.iter().zip(&rects) {
        assert!(
            (r.width() - rects[0].width()).abs() < 0.5,
            "{t} is {:?}, {} is {:?}: cards in a view have one width",
            r.size(),
            titles[0],
            rects[0].size()
        );
        // Cards side by side (same top) share one height: a grid row stays aligned.
        for (u, o) in titles.iter().zip(&rects) {
            if (o.top() - r.top()).abs() < 0.5 {
                assert!(
                    (o.height() - r.height()).abs() < 0.5,
                    "{t} is {:?}, {u} is {:?}: cards in a grid row have one height",
                    r.size(),
                    o.size()
                );
            }
        }
    }
    for (i, a) in rects.iter().enumerate() {
        for (j, b) in rects.iter().enumerate().skip(i + 1) {
            assert!(
                !a.shrink(0.5).intersects(*b),
                "{} and {} overlap",
                titles[i],
                titles[j]
            );
        }
    }
    for t in titles {
        check_card(h, t);
    }
}

/// Inside one card: the title is said once, no text runs into another text or a control, and
/// everything stays inside the card.
fn check_card(h: &Harness<'_, NorseVoiceApp>, title: &str) {
    let node = card(h, title);
    let outer = node.rect();
    let all: Vec<Node<'_>> = node.children_recursive().collect();
    let texts: Vec<(String, Rect)> = all
        .iter()
        .filter(|n| n.accesskit_node().role() == Role::Label)
        .map(|n| (label_of(n), n.rect()))
        .collect();
    let controls: Vec<(String, Rect)> = all
        .iter()
        .filter(|n| {
            matches!(
                n.accesskit_node().role(),
                Role::Slider | Role::Switch | Role::RadioButton | Role::Button
            )
        })
        .map(|n| (label_of(n), n.rect()))
        .collect();
    assert!(
        !texts.is_empty() && !controls.is_empty(),
        "{title} is empty"
    );
    assert_eq!(
        texts.iter().filter(|(t, _)| t == title).count(),
        1,
        "{title}: the title is said once, in the header (texts: {texts:?})"
    );
    for (i, (a, ra)) in texts.iter().enumerate() {
        assert!(
            outer.contains_rect(*ra),
            "{title}: {a:?} sticks out of the card"
        );
        for (b, rb) in texts.iter().skip(i + 1) {
            assert!(
                !ra.shrink(0.5).intersects(*rb),
                "{title}: {a:?} runs into {b:?}"
            );
        }
        for (b, rb) in &controls {
            assert!(
                !ra.shrink(0.5).intersects(*rb),
                "{title}: the text {a:?} lies over the control {b:?}"
            );
        }
    }
    for (b, rb) in &controls {
        assert!(
            outer.contains_rect(*rb),
            "{title}: {b:?} sticks out of the card"
        );
    }
}

fn window_sized(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    h
}

#[test]
fn cards_in_a_view_have_one_size_and_nothing_overlaps() {
    let fake = FakeSystem::new();
    for size in [
        vec2(2000.0, 1600.0),
        vec2(1200.0, 1600.0),
        vec2(700.0, 2600.0),
    ] {
        let mut h = window_sized(&fake, size);
        pick(&mut h, Role::RadioButton, "Advanced");
        check_view(&h, &ADVANCED);
        pick(&mut h, Role::RadioButton, "Basic");
        check_view(&h, &BASIC);
        pick(&mut h, Role::ListItem, "Wireless Micro");
        check_view(&h, &WIRELESS);
    }
}

#[test]
fn wireless_rows_say_which_transmitter_and_do_not_repeat_the_title() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    pick(&mut h, Role::ListItem, "Wireless Micro");
    let nr = card(&h, "Noise reduction");
    for tx in ["Transmitter 1", "Transmitter 2"] {
        assert!(
            nr.query_by_role_and_label(Role::Label, tx).is_some(),
            "{tx} is missing"
        );
    }
    assert!(!has(&h, "Noise reduction TX 1"));
}

#[test]
fn the_top_panel_names_and_describes_the_device() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    let hero = h.get_by_role_and_label(Role::Group, "Device summary");
    assert!(
        hero.query_by_role_and_label(Role::Label, "PodMic USB")
            .is_some()
    );
    assert!(
        hero.query_by_role_and_label(Role::Label, "Dynamic USB and XLR microphone")
            .is_some()
    );
    assert!(hero.query_by_role(Role::Image).is_some(), "the drawing");
    assert!(
        hero.query_by_role_and_label(Role::Label, "Simulated")
            .is_some()
    );
    pick(&mut h, Role::ListItem, "Wireless Micro");
    let hero = h.get_by_role_and_label(Role::Group, "Device summary");
    assert!(
        hero.query_by_role_and_label(Role::Label, "Wireless Micro")
            .is_some()
    );
    assert!(
        hero.query_by_role(Role::RadioButton).is_none(),
        "no basic/advanced on a receiver"
    );
}

#[test]
fn more_opens_a_tall_card_in_place_and_its_row_grows_with_it() {
    let fake = FakeSystem::new();
    // Wide enough for four columns in row 1, compact vertically so Compressor collapses behind More.
    let mut h = window_sized(&fake, vec2(2000.0, 720.0));
    pick(&mut h, Role::RadioButton, "Advanced");
    let sliders = |h: &Harness<'_, NorseVoiceApp>| {
        card(h, "Compressor")
            .query_all_by_role(Role::Slider)
            .count()
    };
    assert_eq!(sliders(&h), 3);
    let closed = card(&h, "Compressor").rect();
    pick(&mut h, Role::Button, "More compressor settings");
    assert_eq!(sliders(&h), 5, "every compressor setting shows");
    assert!(
        card(&h, "Compressor")
            .query_by_role_and_label(Role::Slider, "Make-up gain")
            .is_some()
    );
    let open = card(&h, "Compressor").rect();
    assert!(open.height() > closed.height());
    assert!((open.width() - closed.width()).abs() < 0.5);
    // Its neighbours in the grid row grow with it, and the tidy rules still hold.
    for t in ["Input", "High-pass", "Noise gate"] {
        let r = card(&h, t).rect();
        assert!((r.height() - open.height()).abs() < 0.5, "{t}");
    }
    check_card(&h, "Compressor");
    pick(&mut h, Role::Button, "Fewer compressor settings");
    assert_eq!(sliders(&h), 3);
}

#[test]
fn compressor_shows_all_sliders_at_tall_height_and_uses_more_when_compact() {
    let fake = FakeSystem::new();
    let sliders = |h: &Harness<'_, NorseVoiceApp>| {
        card(h, "Compressor")
            .query_all_by_role(Role::Slider)
            .count()
    };

    // Tall 1920x1080 window: all five sliders fit vertically without "More".
    let mut tall = window_sized(&fake, vec2(1920.0, 1080.0));
    pick(&mut tall, Role::RadioButton, "Advanced");
    assert_eq!(sliders(&tall), 5);
    assert!(
        tall.query_by_role_and_label(Role::Button, "More compressor settings")
            .is_none()
    );
    check_view(&tall, &ADVANCED);

    // Compact 640x440 window: collapses extra sliders behind "More", and expanding reveals all 5.
    let mut compact = window_sized(&fake, vec2(640.0, 440.0));
    pick(&mut compact, Role::RadioButton, "Advanced");
    assert_eq!(sliders(&compact), 3);
    compact
        .get_by_role_and_label(Role::Button, "More compressor settings")
        .scroll_to_me();
    compact.run();
    pick(&mut compact, Role::Button, "More compressor settings");
    assert_eq!(sliders(&compact), 5);
}

#[test]
fn settings_cards_are_centered_single_column_up_to_560px() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = window_sized(&fake, size);
        pick(&mut h, Role::Tab, "Settings");
        let proc_r = h.get_by_role_and_label(Role::Group, "Processing").rect();
        let models_r = h.get_by_role_and_label(Role::Group, "Models").rect();
        assert!(
            proc_r.bottom() < models_r.top(),
            "{size:?}: Settings cards should stack in one column"
        );
        assert!(
            (proc_r.left() - models_r.left()).abs() < 1.0
                && (proc_r.width() - models_r.width()).abs() < 1.0,
            "{size:?}: Settings cards should align in one column: {proc_r:?} vs {models_r:?}"
        );
        // Inner width <= 528 px (outer card <= 560 px including 16 px margin each side).
        assert!(
            proc_r.width() <= look::SETTINGS_CARD_MAX_WIDTH + 1.0,
            "{size:?}: Settings card too wide: {}",
            proc_r.width()
        );
        let center_x = size.x / 2.0;
        assert!(
            (proc_r.center().x - center_x).abs() <= 16.0,
            "{size:?}: Processing card not horizontally centered (center={}, viewport={center_x})",
            proc_r.center().x
        );
        assert!(
            (models_r.center().x - center_x).abs() <= 16.0,
            "{size:?}: Models card not horizontally centered (center={}, viewport={center_x})",
            models_r.center().x
        );
    }
}

#[test]
fn button_rule_preserves_accesskit_roles_and_names_in_header_settings_and_profiles() {
    let fake = FakeSystem::new();
    let mut h = window_sized(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::Button, "Save");

    pick(&mut h, Role::Tab, "Settings");
    h.get_by_role_and_label(Role::Button, "Edit keys\u{2026}");
    h.get_by_role_and_label(Role::Button, "Import model file\u{2026}");

    pick(&mut h, Role::Tab, "Profiles");
    pick(&mut h, Role::ListItem, "Flat");
    h.get_by_role_and_label(Role::Button, "Set as default");
    h.get_by_role_and_label(Role::Button, "Delete\u{2026}");
}

#[test]
fn the_profile_picker_and_save_are_only_on_the_device_page() {
    let fake = FakeSystem::new();
    let mut h = window_sized(&fake, vec2(1280.0, 720.0));
    let picker = |h: &Harness<'_, NorseVoiceApp>| {
        h.query_all_by_role_and_label(Role::ComboBox, "Profile")
            .next()
            .is_some()
    };
    assert!(picker(&h), "the Device page has the profile picker");
    h.get_by_role_and_label(Role::Button, "Save");
    for tab in ["Profiles", "Settings"] {
        pick(&mut h, Role::Tab, tab);
        assert!(!picker(&h), "{tab}: no profile picker in the header (F18)");
        assert!(
            h.query_all_by_role_and_label(Role::Button, "Save")
                .next()
                .is_none(),
            "{tab}: no Save in the header (F18)"
        );
    }
}

#[test]
fn profiles_sit_in_a_centred_block_with_a_reason_when_apply_is_off() {
    let fake = FakeSystem::new();
    for size in [
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
        vec2(640.0, 440.0),
    ] {
        let mut h = window_sized(&fake, size);
        pick(&mut h, Role::ListItem, "Wireless Micro");
        pick(&mut h, Role::Tab, "Profiles");
        assert!(
            h.query_by_label_contains("Pick a profile in the list")
                .is_some(),
            "{size:?}: nothing picked says what the list is for"
        );
        pick(&mut h, Role::ListItem, "Flat");
        assert!(
            h.query_by_label_contains("pick a PodMic USB on the Device page")
                .is_some(),
            "{size:?}: Apply is off and says why"
        );
        // The list and the details together are centred in the window.
        let list = h.get_by_role_and_label(Role::ListItem, "Flat").rect();
        let save = h.get_by_role_and_label(Role::Button, "Save profile").rect();
        let left = list.left();
        let right = save.right().max(list.right());
        assert!(left > 0.0 && right < size.x, "{size:?}");
        if size.x >= 1280.0 {
            let gap_left = left;
            let gap_right = size.x - h.get_by_label("Profile name").rect().right();
            assert!(
                gap_left > 100.0 && gap_right > 100.0,
                "{size:?}: the block is centred, not pinned left ({gap_left} / {gap_right})"
            );
        }
    }
}

#[test]
fn a_wide_window_keeps_cards_at_their_widest_and_centres_the_device_block() {
    let fake = FakeSystem::new();
    let mut h = window_sized(&fake, vec2(1920.0, 1080.0));
    pick(&mut h, Role::RadioButton, "Basic");
    check_view(&h, &BASIC);
    let input = card(&h, "Input").rect();
    let monitor = card(&h, "Monitor").rect();
    assert!(
        input.width() <= cards::grid::MAX_CARD_WIDTH + 0.5,
        "{input:?}"
    );
    let hero = h
        .get_by_role_and_label(Role::Group, "Device summary")
        .rect();
    assert!(
        (hero.left() - input.left()).abs() < 0.5,
        "{hero:?} {input:?}"
    );
    assert!(
        (hero.right() - monitor.right()).abs() < 0.5,
        "{hero:?} {monitor:?}"
    );
    // Centred in the space beside the device list.
    let devices_right = h
        .get_by_role_and_label(Role::ListItem, "Wireless Micro")
        .rect()
        .right();
    let left_gap = hero.left() - devices_right;
    let right_gap = 1920.0 - hero.right();
    assert!(
        left_gap > 40.0 && right_gap > 40.0,
        "{left_gap} / {right_gap}"
    );
    // A grid row of short cards is not padded out to the tallest card of the view.
    pick(&mut h, Role::RadioButton, "Advanced");
    check_view(&h, &ADVANCED);
    let compressor = card(&h, "Compressor").rect();
    let monitor = card(&h, "Monitor").rect();
    if (compressor.top() - monitor.top()).abs() > 0.5 {
        assert!(
            monitor.height() < compressor.height(),
            "{monitor:?} {compressor:?}"
        );
    }
}

/// Pictures of the device view for a person to look at. Written only when `NV_SNAPSHOT_DIR` names
/// a folder: they need a GPU adapter through wgpu, and they are not compared with anything.
#[test]
fn snapshots_of_the_device_view_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [vec2(2000.0, 1000.0), vec2(1200.0, 800.0)] {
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
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        pick(&mut h, Role::RadioButton, "Advanced");
        save(&mut h, "podmic-advanced");
        pick(&mut h, Role::RadioButton, "Basic");
        save(&mut h, "podmic-basic");
        pick(&mut h, Role::ListItem, "Wireless Micro");
        save(&mut h, "wireless-micro");
    }
    // The access card, once with its button and once after the dialog failed.
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(&fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(vec2(1200.0, 800.0))
        .wgpu()
        .build_eframe(move |cc| {
            let setup = DemoSetup {
                detected: true,
                empty: false,
            };
            let backend = DemoBackend::with_guard(guard, setup);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    h.state_mut().selected = Some("usb-demo-podmic".into());
    for d in &mut h.state_mut().devices {
        d.blocker = Some(Blocker::NeedsAccess);
    }
    h.run();
    super::design_review_tests::on_canvas(&h.render().unwrap())
        .save(dir.join("access-1200x800.png"))
        .unwrap();
    h.state_mut().access = AccessSetup::Failed(crate::access::SetupError::NoAgent);
    h.run();
    super::design_review_tests::on_canvas(&h.render().unwrap())
        .save(dir.join("access-failed-1200x800.png"))
        .unwrap();
}

/// The window with the transmitter-message switch kept in a file of the test's own.
fn window_with_messages(
    fake: &FakeSystem,
    file: std::path::PathBuf,
    server: Option<bool>,
) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.state_mut().messages = crate::osd::Prefs::for_test(file, server);
    h.run();
    pick(&mut h, Role::Tab, "Settings");
    h
}

const MESSAGE_SWITCH: &str =
    "Show a message when a microphone or transmitter connects or disconnects";

#[test]
fn the_connection_message_has_a_switch_that_is_on_and_saved() {
    let dir = crate::watch::testdir::TempDir::new("ui-messages");
    let file = dir.path().join("norse-voice").join("app.toml");
    let fake = FakeSystem::new();
    let mut h = window_with_messages(&fake, file.clone(), Some(true));
    let switch = h.get_by_role_and_label(Role::CheckBox, MESSAGE_SWITCH);
    assert_eq!(
        switch.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert!(
        !has_contains(&h, "No notification service"),
        "a service runs: no hint"
    );
    // Turning it off is written for the tray (to the test's own folder).
    pick(&mut h, Role::CheckBox, MESSAGE_SWITCH);
    assert!(!crate::osd::load_on(&file));
    let switch = h.get_by_role_and_label(Role::CheckBox, MESSAGE_SWITCH);
    assert_eq!(
        switch.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    pick(&mut h, Role::CheckBox, MESSAGE_SWITCH);
    assert!(crate::osd::load_on(&file));
}

#[test]
fn without_a_notification_service_settings_suggests_mako_or_swaync() {
    let dir = crate::watch::testdir::TempDir::new("ui-messages-none");
    let file = dir.path().join("app.toml");
    let fake = FakeSystem::new();
    let h = window_with_messages(&fake, file, Some(false));
    h.get_by_role_and_label(Role::CheckBox, MESSAGE_SWITCH);
    assert!(has_contains(&h, "No notification service is running"));
    assert!(has_contains(&h, "mako or swaync"));
}

#[test]
fn tabs_follow_d17_36_order_focus_accesskit_tooltips_and_shortcuts() {
    let fake = FakeSystem::new();
    let expected = [
        (Tab::Device, "Device", "Ctrl+1", Key::Num1),
        (Tab::Studio, "Recording studio", "Ctrl+2", Key::Num2),
        (Tab::Soundboard, "Soundboard", "Ctrl+3", Key::Num3),
        // D17.57: Live comes after Soundboard; Profiles and Settings keep their keys.
        (Tab::Live, "Live", "Ctrl+6", Key::Num6),
        (Tab::Profiles, "Profiles", "Ctrl+4", Key::Num4),
        (Tab::Settings, "Settings", "Ctrl+5", Key::Num5),
    ];

    // With voice effects switched on (D17.58); without them there is no Live tab
    // (`voice_fx_off_tests.rs`).
    let window_sized = |fake: &FakeSystem, size: egui::Vec2| {
        let mut h = window_fx(fake);
        h.set_size(size);
        h.run();
        h
    };
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let mut h = window_sized(&fake, size);

        // 1. AccessKit tree order & left-to-right header geometry.
        let ak_tabs: Vec<(String, Rect)> = h
            .query_all_by_role(Role::Tab)
            .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.rect()))
            .collect();
        let names: Vec<&str> = ak_tabs.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            names,
            [
                "Device",
                "Recording studio",
                "Soundboard",
                "Live",
                "Profiles",
                "Settings"
            ],
            "{size:?}: AccessKit tab order must follow D17.36"
        );
        for w in ak_tabs.windows(2) {
            assert!(
                w[0].1.right() <= w[1].1.left() + 0.5,
                "{size:?}: tab {:?} ({:?}) should sit strictly left of {:?} ({:?})",
                w[0].0,
                w[0].1,
                w[1].0,
                w[1].1
            );
            assert!(
                (w[0].1.top() - w[1].1.top()).abs() < 1.0,
                "{size:?}: header tabs must share one row: {:?} vs {:?}",
                w[0].1,
                w[1].1
            );
        }

        // 2. Tab-key focus traversal order from the first focusable header control.
        h.key_press(Key::Tab);
        h.run();
        for (i, (_, label, _, _)) in expected.iter().enumerate() {
            assert!(
                h.get_by_role_and_label(Role::Tab, label).is_focused(),
                "{size:?}: Tab press #{i} should focus {label:?}"
            );
            h.key_press(Key::Tab);
            h.run();
        }
    }

    // 3. Tooltips and Ctrl+1..Ctrl+6 keyboard switching.
    let mut h = window_sized(&fake, vec2(1280.0, 720.0));
    for (_, label, tip, _) in expected {
        let rect = h.get_by_role_and_label(Role::Tab, label).rect();
        h.hover_at(rect.center());
        for _ in 0..8 {
            h.step();
        }
        assert!(has(&h, tip), "tab {label:?} should expose tooltip {tip:?}");
    }

    // Start on Settings (Ctrl+5) so Ctrl+1 switches back from another tab too.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num5);
    h.run();
    assert_eq!(h.state().tab, Tab::Settings);
    for (tab, label, _, key) in expected {
        h.key_press_modifiers(Modifiers::COMMAND, key);
        h.run();
        assert_eq!(
            h.state().tab,
            tab,
            "Ctrl+{key:?} should switch to {label:?}"
        );
        let header_names: Vec<String> = h
            .query_all_by_role(Role::Tab)
            .take(6)
            .map(|n| n.accesskit_node().label().unwrap_or_default())
            .collect();
        assert_eq!(
            header_names,
            [
                "Device",
                "Recording studio",
                "Soundboard",
                "Live",
                "Profiles",
                "Settings"
            ],
            "header tab AccessKit order must stay locked on {label:?}"
        );
    }
}

fn has_contains(h: &Harness<'_, NorseVoiceApp>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> std::time::Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

#[test]
fn the_empty_device_page_leads_to_the_studio() {
    let fake = FakeSystem::new();
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(&fake)
        .start_detached();
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 720.0))
        .build_eframe(move |cc| {
            let setup = DemoSetup {
                detected: false,
                empty: true,
            };
            let backend = DemoBackend::with_guard(guard, setup);
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    assert!(has(&h, "No supported microphone found"));
    // D17.30: the studio records with any microphone; the page says so and leads there (F17).
    assert!(has_contains(&h, "works with any microphone"));
    pick(&mut h, Role::Button, "Record with any microphone");
    assert_eq!(h.state().tab, Tab::Studio);
}

#[test]
fn an_open_take_shows_as_a_pill_in_the_header_on_the_other_tabs() {
    use nv_ipc::StudioTransportState as T;
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    let pill = |h: &Harness<'_, NorseVoiceApp>| {
        h.query_all_by_label_contains("Go to Recording studio")
            .next()
            .map(|n| n.accesskit_node().label().unwrap_or_default())
    };
    assert_eq!(pill(&h), None, "nothing recorded, no pill");

    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Record");
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert_eq!(pill(&h), None, "the studio shows it itself");

    pick(&mut h, Role::Tab, "Device");
    assert_eq!(
        pill(&h).as_deref(),
        Some("Recording. Go to Recording studio")
    );
    // The time moves once a second, from the timer that runs while recording (D17.13).
    assert!(repaint_delay(&h) <= std::time::Duration::from_secs(1));
    pick(&mut h, Role::Button, "Recording. Go to Recording studio");
    assert_eq!(h.state().tab, Tab::Studio, "a click goes to the studio");

    pick(&mut h, Role::Button, "Pause recording");
    pick(&mut h, Role::Tab, "Settings");
    assert_eq!(
        pill(&h).as_deref(),
        Some("Recording paused. Go to Recording studio")
    );

    pick(&mut h, Role::Tab, "Recording studio");
    pick(&mut h, Role::Button, "Stop recording");
    pick(&mut h, Role::Tab, "Profiles");
    assert_eq!(pill(&h), None, "stopped, no pill");
    h.run();
    assert_eq!(
        repaint_delay(&h),
        std::time::Duration::MAX,
        "nothing asks for frames when nothing is recorded"
    );
}

#[test]
fn a_microphone_changed_elsewhere_offers_both_choices_and_writes_nothing_by_itself() {
    let fake = FakeSystem::new();
    let mut h = window(&fake);
    h.run();
    let id = "sim-podmic-usb";
    if let Some(d) = h.state_mut().devices.iter_mut().find(|d| d.id == id) {
        d.kept = Some(nv_ipc::KeptStatus {
            state: nv_ipc::KeptState::Conflict,
            differences: vec![nv_ipc::KeptDifference {
                param: "hpf.mode".into(),
                label: "High-pass filter".into(),
                mine: Value::Choice(1),
                on_device: Value::Choice(0),
                choices: vec!["Off".into(), "75 Hz".into(), "100 Hz".into()],
            }],
            message: "Changed elsewhere.".into(),
        });
    }
    h.run();
    assert!(has(&h, "The PodMic USB was changed elsewhere"));
    assert!(has(
        &h,
        "High-pass filter: Norse Voice 75 Hz, the microphone Off"
    ));
    h.get_by_role_and_label(Role::Button, "Use my Norse Voice settings");
    h.get_by_role_and_label(Role::Button, "Keep what's on the microphone");
}
