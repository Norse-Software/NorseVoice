//! Headless tests of "Generate a sound…" (D17.44, egui_kittest, the demo backend): it opens from
//! the Library sheet and from an empty pad, lists the recipes from the service, "Preview" stores
//! nothing, "Add to pad" puts the sound on the pad it was opened from (else the first empty one),
//! and "Add to library" leaves the pads alone.

use super::*;

fn view<'a>(h: &'a Harness<'_, NorseVoiceApp>) -> &'a crate::soundboard::SoundboardView {
    &h.state().soundboard
}

/// The board with the generator open from the Library sheet.
fn generator(size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let fake = FakeSystem::new();
    let mut h = board(&fake, size);
    pick(&mut h, Role::Button, "Library");
    pick(&mut h, Role::Button, "Generate a sound\u{2026}");
    h.get_by_role_and_label(Role::Group, "Generate a sound");
    h
}

#[test]
fn the_library_opens_the_generator_with_the_recipes_from_the_service() {
    let h = generator(vec2(1920.0, 1080.0));
    let g = &view(&h).generate;
    assert!(g.open);
    assert_eq!(g.recipes.len(), 13, "every recipe is listed");
    assert_eq!(
        g.recipe.as_deref(),
        Some("censor-beep"),
        "the first is chosen"
    );
    for name in [
        "Recipe Censor beep",
        "Recipe Ding",
        "Recipe Applause (synthetic)",
    ] {
        assert!(
            h.query_by_role_and_label(Role::Button, name).is_some(),
            "{name} is in the list"
        );
    }
    for control in ["Length", "Pitch in semitones", "Brightness"] {
        h.get_by_role_and_label(Role::Slider, control);
    }
}

#[test]
fn preview_stores_nothing_and_says_so() {
    let mut h = generator(vec2(1920.0, 1080.0));
    let before = view(&h).banks[0].pads.len();
    pick(&mut h, Role::Button, "Preview");
    assert_eq!(view(&h).problem, None);
    assert_eq!(view(&h).banks[0].pads.len(), before, "no pad was added");
    let status = view(&h).generate.status.clone().unwrap_or_default();
    assert!(status.contains("Nothing was stored"), "{status}");
    assert!(!view(&h).generate.busy, "the buttons can be used again");
}

#[test]
fn add_to_pad_puts_the_chosen_sound_on_the_first_empty_pad() {
    let mut h = generator(vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Recipe Ding");
    assert_eq!(
        view(&h).generate.length_ms,
        1_500,
        "the recipe's own length"
    );
    // The test tone is on pad 1.
    pick(&mut h, Role::Button, "Add to pad 2");
    assert_eq!(view(&h).problem, None);
    let pad = pad_at(&h, 1).expect("pad 2 has the sound");
    assert_eq!(pad.label, "Ding");
    assert_eq!(pad.clip.original_name.as_deref(), Some("Ding.wav"));
    let status = view(&h).generate.status.clone().unwrap_or_default();
    assert!(status.contains("to pad 2"), "{status}");
    assert!(
        h.query_by_role_and_label(Role::Button, "Add to pad 3")
            .is_some(),
        "next empty pad"
    );
}

#[test]
fn an_empty_pad_opens_the_generator_for_itself() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1920.0, 1080.0));
    h.state_mut().soundboard.selected = Some(5);
    h.state_mut().soundboard.inspector = true;
    h.run();
    pick(&mut h, Role::Button, "Generate a sound\u{2026}");
    assert_eq!(view(&h).generate.slot, Some(5));
    pick(&mut h, Role::Button, "Recipe Pop");
    pick(&mut h, Role::Button, "Add to pad 6");
    assert_eq!(view(&h).problem, None);
    assert_eq!(pad_at(&h, 5).map(|p| p.label), Some("Pop".into()));
    assert_eq!(view(&h).generate.slot, None, "that pad is taken now");
}

#[test]
fn add_to_library_leaves_the_pads_alone_and_close_goes_back() {
    let mut h = generator(vec2(1920.0, 1080.0));
    let before = view(&h).banks[0].pads.len();
    pick(&mut h, Role::Button, "Add to library");
    assert_eq!(view(&h).problem, None);
    assert_eq!(view(&h).banks[0].pads.len(), before);
    let status = view(&h).generate.status.clone().unwrap_or_default();
    assert!(status.contains("to the library"), "{status}");
    pick(&mut h, Role::Button, "Back to library");
    assert!(!view(&h).generate.open);
    assert!(view(&h).library.open, "the library is still open");
}

#[test]
fn a_refused_sound_says_why_in_plain_words() {
    let mut h = generator(vec2(1920.0, 1080.0));
    // A pad that is taken (the test tone's): the service refuses, the window says why.
    h.state_mut().soundboard.generate.slot = Some(0);
    let a = h
        .state()
        .soundboard
        .generate
        .add_action(Some(0), false)
        .unwrap();
    h.state_mut().soundboard_act(a);
    h.run();
    let p = view(&h).problem.clone().expect("a refusal");
    assert_eq!(p.what, "Couldn't make the sound.");
    assert!(p.why.contains("not empty"), "{}", p.why);
    assert!(!view(&h).generate.busy);
}

#[test]
fn the_generator_works_in_a_small_window() {
    let mut h = generator(vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Recipe Applause (synthetic)");
    pick(&mut h, Role::Button, "Add to pad 2");
    assert_eq!(view(&h).problem, None);
    assert_eq!(
        pad_at(&h, 1).map(|p| p.label),
        Some("Applause (synthetic)".into())
    );
}

/// The sheet as a picture, for a design review. Runs only when `NV_SNAPSHOT_DIR` is set.
#[test]
fn snapshot_of_the_generator_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (w, ht) in [(1920.0, 1080.0), (1280.0, 720.0)] {
        let mut h = generator(vec2(w, ht));
        pick(&mut h, Role::Button, "Recipe Ding");
        pick(&mut h, Role::Button, "Preview");
        let img = h.render().expect("render with wgpu");
        super::super::design_review_tests::on_canvas(&img)
            .save(dir.join(format!("sb-generate-{w}x{ht}.png")))
            .unwrap();
    }
}
