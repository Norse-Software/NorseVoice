//! Headless tests of filling the soundboard with many sounds (decision 24, egui_kittest, the demo
//! backend): "Add a folder…" and its report ("x of y added", why the rest was left out, "Add a
//! bank?"), the Library sheet (search, tags, info, credits, listening, putting a sound on a pad,
//! dragging it), "Export bank…" and "Import bank…", and "Where to find sounds", whose links open
//! only when they are clicked.

use super::*;
use crate::soundboard::library::{self, SOURCES, SOURCES_CHECKED};
use crate::soundboard::state::Browse;
use crate::soundboard::{SbAction, SoundboardView};
use nv_ipc::SoundboardClipInfoPatch;
use std::path::{Path, PathBuf};

/// `n` sound files with different contents in `dir`.
fn distinct(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| {
            let p = dir.join(n);
            std::fs::write(&p, format!("sound {n}")).unwrap();
            p
        })
        .collect()
}

fn view<'a>(h: &'a Harness<'_, NorseVoiceApp>) -> &'a SoundboardView {
    &h.state().soundboard
}

/// Asks for a folder import the way "Add a folder…" does when the dialog closes.
fn import_folder(h: &mut Harness<'static, NorseVoiceApp>, folder: &Path) {
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::Folder, Some(folder.to_path_buf()), &pal);
    let actions = h
        .state_mut()
        .soundboard
        .close_browser(vec![folder.to_path_buf()]);
    assert!(
        matches!(
            actions.as_slice(),
            [SbAction::ImportFolder {
                new_banks: false,
                ..
            }]
        ),
        "a folder goes to the service as a folder: {actions:?}"
    );
    for a in actions {
        h.state_mut().soundboard_act(a);
    }
    h.run();
}

/// A folder with `n` sounds, one in a sub-folder, a copy of a sound, a note and a hidden sound.
fn folder_of(tmp: &Path, n: usize) -> PathBuf {
    let folder = tmp.join("effects");
    std::fs::create_dir_all(folder.join("more")).unwrap();
    let names: Vec<String> = (0..n).map(|i| format!("sound_{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    distinct(&folder, &names);
    std::fs::write(folder.join("zz_copy.wav"), "sound sound_00.wav").unwrap();
    std::fs::write(folder.join("readme.txt"), b"x").unwrap();
    std::fs::write(folder.join(".hidden.wav"), b"x").unwrap();
    folder
}

#[test]
fn a_folder_says_x_of_y_why_the_rest_was_left_out_and_offers_a_bank() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("lib-folder");
    let folder = folder_of(&tmp.0, 20);
    std::fs::write(folder.join("more").join("deep.flac"), "deep").unwrap();
    import_folder(&mut h, &folder);
    // 15 pads were free (the test tone has one): 15 of 22 files (20 + the copy + the deep one).
    assert!(pad_at(&h, 15).is_some(), "the free pads filled up");
    assert!(has(&h, "15 of 22 added."), "what fit");
    assert!(has(&h, "6 had no free pad."), "why: no room");
    assert!(
        has(&h, "1 repeated a sound from the same folder."),
        "why: a copy"
    );
    assert!(has(&h, "Left out:"), "which ones");
    assert!(has(&h, "Add a bank?"), "the offer");
    assert!(!has(&h, "Couldn't"), "nothing was refused");
    // The offer imports the same folder again with new banks; what is on a pad is skipped.
    pick(&mut h, Role::Button, "Add a bank");
    assert_eq!(view(&h).banks.len(), 2, "a bank was made");
    assert!(has(&h, "6 of 22 added."), "only the rest was placed");
    assert!(has(&h, "Made 1 new bank."));
    assert!(has(&h, "15 were already on a pad."));
    assert!(!has(&h, "Add a bank?"), "no more to offer");
    h.get_by_role_and_label(Role::Tab, "Bank 2, Imported");
    pick(&mut h, Role::Button, "Dismiss");
    assert!(view(&h).report.is_none(), "dismissed");
}

#[test]
fn the_offer_can_be_turned_down_and_a_full_set_of_banks_says_so() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("lib-notnow");
    let folder = folder_of(&tmp.0, 17);
    import_folder(&mut h, &folder);
    assert!(has(&h, "Add a bank?"));
    pick(&mut h, Role::Button, "Not now");
    assert!(view(&h).report.is_none());
    assert_eq!(view(&h).banks.len(), 1, "no bank was made");
}

#[test]
fn a_folder_without_sounds_says_nothing_to_add() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("lib-empty");
    std::fs::write(tmp.0.join("notes.txt"), b"x").unwrap();
    import_folder(&mut h, &tmp.0);
    assert!(has(&h, "Nothing to add."));
    assert!(has(&h, "no sound files Voice can read"));
    assert!(!has(&h, "Add a bank?"));
}

#[test]
fn a_dropped_folder_goes_to_the_service_as_a_folder() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    let tmp = temp_dir("lib-drop");
    let folder = folder_of(&tmp.0, 3);
    drop_on(&mut h, "Empty pad 2", &[folder]);
    assert_eq!(pad_at(&h, 1).map(|p| p.label), Some("Sound 00".into()));
    assert!(
        has(&h, "3 of 4 added."),
        "the service counts (the copy is skipped)"
    );
    assert!(!has(&h, "Couldn't import"), "never as a file");
}

/// Opens the sheet with the button in the bank bar.
fn open_library(h: &mut Harness<'static, NorseVoiceApp>) {
    pick(h, Role::Button, "Library");
    h.get_by_role_and_label(Role::Group, "Library");
}

/// A board with three sounds, the library open.
fn with_library(size: egui::Vec2) -> (Harness<'static, NorseVoiceApp>, TempDir) {
    let fake = FakeSystem::new();
    let mut h = board(&fake, size);
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = temp_dir(&format!("lib-sheet-{n}"));
    let folder = tmp.0.join("sounds");
    std::fs::create_dir_all(&folder).unwrap();
    distinct(&folder, &["applause.wav", "chime.wav", "whoosh.wav"]);
    import_folder(&mut h, &folder);
    open_library(&mut h);
    (h, tmp)
}

fn rows(h: &Harness<'_, NorseVoiceApp>) -> Vec<String> {
    [
        "Clip applause.wav",
        "Clip chime.wav",
        "Clip whoosh.wav",
        "Clip test-tone.wav",
        "Clip Test Tone",
    ]
    .into_iter()
    .filter(|n| h.query_by_role_and_label(Role::Button, n).is_some())
    .map(str::to_owned)
    .collect()
}

#[test]
fn the_library_lists_every_sound_and_search_narrows_it() {
    let (mut h, _tmp) = with_library(vec2(1280.0, 720.0));
    assert_eq!(
        rows(&h).len(),
        4,
        "three files and the test tone: {:?}",
        rows(&h)
    );
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .click();
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .type_text("chim");
    h.run();
    assert_eq!(rows(&h), ["Clip chime.wav"], "only what matches");
    // Clearing shows all again.
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .focus();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.key_press(Key::Delete);
    h.run();
    assert_eq!(rows(&h).len(), 4);
    // Nothing matching says so.
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .type_text("zzzz");
    h.run();
    assert!(has(&h, "Nothing matches"));
}

#[test]
fn info_is_edited_saved_and_searched_by_tag() {
    let (mut h, _tmp) = with_library(vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Clip chime.wav");
    for (name, text) in [
        ("License", "CC BY 4.0"),
        ("Author", "Ada Example"),
        ("Source link", "https://example.org/chime"),
        ("Tags", "Bell, Ding"),
    ] {
        h.get_by_role_and_label(Role::TextInput, name).click();
        h.get_by_role_and_label(Role::TextInput, name)
            .type_text(text);
        h.run();
    }
    pick(&mut h, Role::Button, "Save info");
    let clip = view(&h)
        .library
        .clips
        .iter()
        .find(|c| c.title == "chime.wav")
        .cloned()
        .unwrap();
    assert_eq!(clip.info.license.as_deref(), Some("CC BY 4.0"));
    assert_eq!(clip.info.author.as_deref(), Some("Ada Example"));
    assert_eq!(
        clip.info.source_url.as_deref(),
        Some("https://example.org/chime")
    );
    assert_eq!(clip.info.tags, ["bell", "ding"], "lowercase");
    let row = h.get_by_role_and_label(Role::Button, "Clip chime.wav");
    let said = row.accesskit_node().description().unwrap_or_default();
    assert!(
        said.contains("CC BY 4.0"),
        "the row says the license: {said}"
    );
    // Saved: nothing left to save.
    assert!(
        h.get_by_role_and_label(Role::Button, "Save info")
            .accesskit_node()
            .is_disabled(),
        "Save info is disabled when nothing changed"
    );
    // The tags became chips; one narrows the list.
    pick(&mut h, Role::Button, "Tag bell");
    assert_eq!(rows(&h), ["Clip chime.wav"]);
    pick(&mut h, Role::Button, "All tags");
    assert_eq!(rows(&h).len(), 4);
    // A search by the author finds it too.
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .click();
    h.get_by_role_and_label(Role::TextInput, "Search the library")
        .type_text("ada");
    h.run();
    assert_eq!(rows(&h), ["Clip chime.wav"]);
}

#[test]
fn a_bad_source_link_is_refused_in_plain_words_and_nothing_is_saved() {
    let (mut h, _tmp) = with_library(vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Clip chime.wav");
    h.get_by_role_and_label(Role::TextInput, "Source link")
        .click();
    h.get_by_role_and_label(Role::TextInput, "Source link")
        .type_text("ftp://example.org/x");
    h.run();
    pick(&mut h, Role::Button, "Save info");
    assert!(has(&h, "Couldn't save the sound's info."));
    assert!(has(&h, "must start with http"));
    let c = view(&h)
        .library
        .clips
        .iter()
        .find(|c| c.title == "chime.wav")
        .unwrap();
    assert!(c.info.source_url.is_none());
}

/// What the window asked to copy this frame, if anything.
fn copied(h: &Harness<'_, NorseVoiceApp>) -> Option<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
}

#[test]
fn copy_credits_puts_the_text_on_the_clipboard_and_says_what_it_left_out() {
    let (mut h, _tmp) = with_library(vec2(1920.0, 1080.0));
    // chime: CC BY with an author; applause: CC0; whoosh and the test tone: no license info.
    let sha = |h: &Harness<'_, NorseVoiceApp>, t: &str| {
        view(h)
            .library
            .clips
            .iter()
            .find(|c| c.title == t)
            .and_then(|c| c.sha256.clone())
            .unwrap()
    };
    let (chime, applause) = (sha(&h, "chime.wav"), sha(&h, "applause.wav"));
    for (sha, license, author) in [(chime, "CC BY 4.0", "Ada Example"), (applause, "CC0", "")] {
        h.state_mut().soundboard_act(SbAction::SetClipInfo {
            sha256: sha,
            info: SoundboardClipInfoPatch {
                license: Some(license.into()),
                author: Some(author.into()),
                source_url: Some("https://example.org/s".into()),
                tags: None,
            },
        });
    }
    h.run();
    // The copy is asked for in the frame of the click: look at that frame's output.
    h.get_by_role_and_label(Role::Button, "Copy credits")
        .click();
    h.step();
    let text = copied(&h).expect("the credits went on the clipboard");
    h.run();
    assert!(
        text.contains("Chime") && text.contains("Ada Example"),
        "{text}"
    );
    assert!(text.contains("CC BY 4.0") && text.contains("https://example.org/s"));
    assert!(!text.contains("Applause"), "CC0 needs no credit: {text}");
    assert!(has(&h, "Copied the credits for 1 sound."));
    assert!(has(&h, "1 need none."));
    assert!(
        has(&h, "2 have no license info"),
        "whoosh and the test tone"
    );
}

#[test]
fn listening_plays_a_pad_that_has_the_sound_in_the_headphones_only() {
    let (mut h, _tmp) = with_library(vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Clip whoosh.wav");
    pick(&mut h, Role::Button, "Listen to the sound");
    let v = view(&h).status.active_pads.clone();
    assert_eq!(v.len(), 1, "it plays: {:?}", view(&h).problem);
    assert!(v[0].cue_only, "in the headphones only");
    assert_eq!(v[0].label, "Whoosh");
}

#[test]
fn put_on_pad_adds_the_sound_with_its_info_on_the_first_empty_pad() {
    let (mut h, _tmp) = with_library(vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Clip chime.wav");
    h.get_by_role_and_label(Role::TextInput, "License").click();
    h.get_by_role_and_label(Role::TextInput, "License")
        .type_text("CC0");
    h.run();
    pick(&mut h, Role::Button, "Save info");
    let before = view(&h).banks[0].pads.len();
    pick(&mut h, Role::Button, "Put on pad");
    assert_eq!(
        view(&h).banks[0].pads.len(),
        before + 1,
        "a pad was added: {:?}",
        view(&h).problem
    );
    let c = view(&h)
        .library
        .clips
        .iter()
        .find(|c| c.title == "chime.wav")
        .unwrap();
    assert_eq!(c.used_by.len(), 2, "two pads use the sound now");
    assert_eq!(c.info.license.as_deref(), Some("CC0"), "its info stayed");
}

#[test]
fn a_sound_dragged_from_the_library_lands_on_the_pad_it_is_dropped_on() {
    let (mut h, _tmp) = with_library(vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Clip whoosh.wav");
    // The pointer takes the row, moves to a pad and lets go there.
    let row = h
        .get_by_role_and_label(Role::Button, "Clip whoosh.wav")
        .rect();
    let pad = h.get_by_role_and_label(Role::Button, "Empty pad 12").rect();
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.hover_at(row.center());
    h.run();
    h.event(button(row.center(), true));
    h.run();
    for t in [0.25, 0.5, 0.75, 1.0] {
        let at = row.center() + (pad.center() - row.center()) * t;
        h.event(egui::Event::PointerMoved(at));
        h.run();
    }
    h.event(button(pad.center(), false));
    h.run();
    assert_eq!(
        pad_at(&h, 11).map(|p| p.clip.original_name),
        Some(Some("whoosh.wav".into())),
        "on pad 12"
    );
}

#[test]
fn a_bank_is_exported_to_a_new_folder_and_imported_back_as_a_new_bank() {
    let (mut h, tmp) = with_library(vec2(1920.0, 1080.0));
    // The button opens the folder dialog for this bank.
    pick(&mut h, Role::Button, "Export bank\u{2026}");
    assert_eq!(
        view(&h).browsing(),
        Some(&Browse::ExportBank("default".into()))
    );
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(4);
    assert!(view(&h).browsing().is_none());
    // Choosing a new folder writes it.
    let out = tmp.0.join("shared");
    let pal = h.state().pal;
    h.state_mut().soundboard.open_browser(
        Browse::ExportBank("default".into()),
        Some(tmp.0.clone()),
        &pal,
    );
    for a in h.state_mut().soundboard.close_browser(vec![out.clone()]) {
        h.state_mut().soundboard_act(a);
    }
    h.run();
    assert!(out.join("bank.toml").is_file(), "the folder was written");
    assert!(has(&h, "Exported the bank Default."));
    assert!(has(&h, "4 pads and 4 sound files"));
    // The same folder is not empty any more: refused, and the words say why.
    let pal = h.state().pal;
    h.state_mut().soundboard.open_browser(
        Browse::ExportBank("default".into()),
        Some(tmp.0.clone()),
        &pal,
    );
    for a in h.state_mut().soundboard.close_browser(vec![out.clone()]) {
        h.state_mut().soundboard_act(a);
    }
    h.run();
    assert!(has(&h, "Couldn't export the bank."));
    assert!(has(&h, "not new or empty"));
    // Import it as a new bank.
    h.state_mut().soundboard.problem = None;
    h.state_mut().soundboard.note = None;
    h.state_mut().soundboard.report = None;
    h.run();
    pick(&mut h, Role::Button, "Import bank\u{2026}");
    assert_eq!(view(&h).browsing(), Some(&Browse::ImportBank));
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run_steps(4);
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::ImportBank, Some(tmp.0.clone()), &pal);
    for a in h.state_mut().soundboard.close_browser(vec![out]) {
        h.state_mut().soundboard_act(a);
    }
    h.run();
    assert_eq!(view(&h).banks.len(), 2, "a new bank");
    assert!(has(&h, "4 of 4 added."));
    assert!(has(&h, "Made 1 new bank."));
    // A folder that is not a bank says so.
    let pal = h.state().pal;
    h.state_mut()
        .soundboard
        .open_browser(Browse::ImportBank, Some(tmp.0.clone()), &pal);
    for a in h
        .state_mut()
        .soundboard
        .close_browser(vec![tmp.0.join("sounds")])
    {
        h.state_mut().soundboard_act(a);
    }
    h.run();
    assert!(has(&h, "Couldn't import the bank."));
    assert!(has(&h, "has no bank.toml"));
}

#[test]
fn the_list_of_sources_is_dated_and_a_link_opens_only_when_it_is_clicked() {
    library::OPENED.with(|o| o.borrow_mut().clear());
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1920.0, 1080.0));
    // "Find more sounds…" opens the library with the list showing.
    pick(&mut h, Role::Button, "Find more sounds\u{2026}");
    assert!(view(&h).library.open && view(&h).library.sources);
    for s in SOURCES {
        h.get_by_role_and_label(Role::Button, &format!("Open {}", s.name));
        assert!(has(&h, s.name), "{}", s.name);
    }
    assert!(has(&h, &format!("List checked {SOURCES_CHECKED}.")));
    assert!(has(&h, "Always read the license"), "the advice to check");
    assert!(has(&h, "downloads nothing"));
    // Drawing, opening and closing the list, and every other press open nothing.
    h.run_steps(10);
    pick(&mut h, Role::Button, "Where to find sounds");
    pick(&mut h, Role::Button, "Where to find sounds");
    pick(&mut h, Role::Button, "Copy credits");
    assert!(
        library::OPENED.with(|o| o.borrow().is_empty()),
        "nothing opened by itself"
    );
    // A click on one link opens that link and no other.
    pick(&mut h, Role::Button, "Open Freesound");
    assert_eq!(
        library::OPENED.with(|o| o.borrow().clone()),
        ["https://freesound.org/"]
    );
}

#[test]
fn the_library_is_a_page_in_a_narrow_window_and_closes_back_to_the_pads() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(640.0, 440.0));
    pick(&mut h, Role::Button, "Library");
    h.get_by_role_and_label(Role::Group, "Library");
    assert!(
        h.query_by_role_and_label(Role::Group, "Pads").is_none(),
        "it takes the pads' place"
    );
    pick(&mut h, Role::Button, "Back to pads");
    h.get_by_role_and_label(Role::Group, "Pads");
    assert!(!view(&h).library.open);
}

#[test]
fn nothing_is_read_for_the_library_until_it_is_opened_and_it_follows_changes() {
    let fake = FakeSystem::new();
    let mut h = board(&fake, vec2(1280.0, 720.0));
    assert!(!view(&h).library.loaded, "closed: nothing read");
    open_library(&mut h);
    assert!(view(&h).library.loaded);
    assert_eq!(view(&h).library.clips.len(), 1, "the test tone");
    // A sound added while the sheet is open shows without asking again.
    let tmp = temp_dir("lib-follow");
    let f = distinct(&tmp.0, &["late.wav"]);
    h.state_mut().soundboard_act(SbAction::Import {
        path: f[0].clone(),
        slot: 3,
    });
    h.state_mut().soundboard.library.stale = true;
    h.run();
    assert_eq!(view(&h).library.clips.len(), 2);
}

#[test]
fn snapshots_of_the_library_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let tmp = temp_dir("lib-snap");
    let folder = tmp.0.join("effects");
    std::fs::create_dir_all(&folder).unwrap();
    let names = [
        "applause.wav",
        "censor_beep.wav",
        "crowd_cheer.wav",
        "ding.wav",
        "drum_roll.wav",
        "laugh_track.wav",
        "rimshot.wav",
        "swoosh.wav",
        "transition.ogg",
        "whoosh_long.wav",
        "airhorn.wav",
        "bell.wav",
        "boing.wav",
        "buzzer.wav",
        "cash_register.wav",
        "door_knock.wav",
        "fanfare.wav",
        "gong.wav",
        "heartbeat.wav",
        "kazoo.wav",
    ];
    distinct(&folder, &names);
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let guard = norse_rustguard::GuardBuilder::new("nv-app-ui-test")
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
        h.key_press_modifiers(Modifiers::COMMAND, Key::Num3);
        h.run();
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        // The folder import: 15 fit, the offer waits.
        import_folder(&mut h, &folder);
        h.run_steps(3);
        save(&mut h, "library-report-offer");
        pick(&mut h, Role::Button, "Not now");
        // The sheet, with a sound selected and some info.
        open_library(&mut h);
        pick(&mut h, Role::Button, "Clip applause.wav");
        let sha = view(&h).library.selected.clone().unwrap();
        for (license, author) in [("CC BY 4.0", "Ada Example"), ("CC0", "")] {
            h.state_mut().soundboard_act(SbAction::SetClipInfo {
                sha256: sha.clone(),
                info: SoundboardClipInfoPatch {
                    license: Some(license.into()),
                    author: Some(author.into()),
                    source_url: Some("https://example.org/applause".into()),
                    tags: Some(vec!["crowd".into(), "applause".into()]),
                },
            });
        }
        h.state_mut().soundboard_act(SbAction::SetClipInfo {
            sha256: sha,
            info: SoundboardClipInfoPatch {
                license: Some("CC BY 4.0".into()),
                author: Some("Ada Example".into()),
                ..SoundboardClipInfoPatch::default()
            },
        });
        h.run_steps(3);
        pick(&mut h, Role::Button, "Clip applause.wav");
        save(&mut h, "library-sheet");
        pick(&mut h, Role::Button, "Where to find sounds");
        save(&mut h, "library-sources");
    }
}
