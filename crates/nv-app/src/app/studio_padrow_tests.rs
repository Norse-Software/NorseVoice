//! Headless tests of the soundboard in the Recording studio (soundboard.md F3 and F4; egui_kittest,
//! the demo backend): the pad row over the transport (Ctrl+B and the Pads button, the pads of the
//! shown bank with their keys, the banks, Stop all, the empty board with its way to the tab, no
//! drawing at rest and a timer only while a pad plays, its height from the tracks and never from
//! the mixer), the soundboard's strip in the mixer (level and Mute on the soundboard bus), and
//! the sounds played into a take as named blocks on its Soundboard track. With `NV_SNAPSHOT_DIR`
//! set it also renders them at three sizes.

use super::ui_tests::pick;
use super::*;
use crate::demo::{DemoBackend, DemoSetup};
use crate::soundboard::SbAction;
use crate::soundboard::state::PadChange;
use crate::studio::padrow::EMPTY;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{SoundboardPadTint, SoundboardPlayMode as Mode, StudioCaller, StudioSoundboardHit};
use std::path::PathBuf;
use std::time::Duration;

/// The window on the Recording studio at `size` (with wgpu for pictures).
fn studio(fake: &FakeSystem, size: egui::Vec2, wgpu: bool) -> Harness<'static, NorseVoiceApp> {
    let guard = GuardBuilder::new("nv-app-padrow-test")
        .testkit(fake)
        .start_detached();
    let b = Harness::builder()
        .with_size(size)
        .with_max_steps(64)
        .with_step_dt(1.0 / 30.0);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let backend = DemoBackend::with_guard(guard, DemoSetup::default());
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    h
}

fn settle(h: &mut Harness<'_, NorseVoiceApp>) {
    for _ in 0..120 {
        h.step();
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

fn has(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

/// Ctrl+B: the pad row's key in every preset.
fn ctrl_b(h: &mut Harness<'_, NorseVoiceApp>) {
    h.key_press_modifiers(Modifiers::COMMAND, Key::B);
    settle(h);
}

/// A fresh temporary folder, removed again when dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("nv-padrow-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// Puts sounds called `names` on pads 2, 3, … of the shown bank (the demo only checks the name).
fn add_sounds(h: &mut Harness<'static, NorseVoiceApp>, tmp: &TempDir, names: &[&str]) {
    if !h.state().soundboard.loaded {
        h.state_mut().soundboard_act(SbAction::Load);
    }
    for (i, n) in names.iter().enumerate() {
        let f = tmp.0.join(n);
        std::fs::write(&f, b"x").unwrap();
        h.state_mut().soundboard_act(SbAction::Import {
            path: f,
            slot: i as u8 + 1,
        });
    }
    settle(h);
}

fn playing(h: &Harness<'_, NorseVoiceApp>) -> Vec<String> {
    h.state()
        .soundboard
        .status
        .active_pads
        .iter()
        .map(|v| v.pad_id.clone())
        .collect()
}

fn pad_id(h: &Harness<'_, NorseVoiceApp>, slot: u8) -> String {
    h.state().soundboard.pad_at(slot).unwrap().id.clone()
}

#[test]
fn ctrl_b_and_the_pads_button_show_and_hide_the_row() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    assert!(!h.state().studio.layout.pad_row, "off until chosen");
    assert!(h.query_by_role_and_label(Role::Group, "Pad row").is_none());

    ctrl_b(&mut h);
    assert!(h.state().studio.layout.pad_row, "Ctrl+B shows it");
    h.get_by_role_and_label(Role::Group, "Pad row");
    assert!(h.state().soundboard.loaded, "read once for the row");

    ctrl_b(&mut h);
    assert!(!h.state().studio.layout.pad_row, "and hides it");
    assert!(h.query_by_role_and_label(Role::Group, "Pad row").is_none());

    pick(&mut h, Role::Button, "Pads");
    settle(&mut h);
    assert!(h.state().studio.layout.pad_row, "the Pads button shows it");
    h.get_by_role_and_label(Role::Group, "Pad row");
    pick(&mut h, Role::Button, "Pads");
    settle(&mut h);
    assert!(!h.state().studio.layout.pad_row);

    // Only in the studio: another tab never shows it, and it is back with the studio.
    ctrl_b(&mut h);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    settle(&mut h);
    assert_eq!(h.state().tab, Tab::Device);
    assert!(h.query_by_role_and_label(Role::Group, "Pad row").is_none());
    assert!(
        h.query_by_role_and_label(Role::Group, "Soundboard strip")
            .is_none()
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    settle(&mut h);
    h.get_by_role_and_label(Role::Group, "Pad row");
    // Remembered with the studio's other choices.
    assert_eq!(h.state().studio.prefs().pad_row, Some(true));

    // The key is the person's: it follows the keymap, and the button says which it is.
    assert_eq!(
        crate::studio::keymap::hint(&h.state().studio, nv_keys::Action::SoundboardPadRow),
        "Ctrl+B"
    );
}

#[test]
fn the_empty_board_says_where_sounds_come_from_and_goes_there() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    ctrl_b(&mut h);
    assert!(has(&h, EMPTY), "the board has only its test tone");
    h.get_by_role_and_label(Role::Button, "Open Soundboard tab")
        .click();
    // A real request to the app, not a Ctrl+3 pressed into the next frame: the click's frame
    // already switches the tab.
    h.step();
    assert_eq!(h.state().tab, Tab::Soundboard, "the button goes to the tab");
    settle(&mut h);
    assert_eq!(h.state().tab, Tab::Soundboard);
    h.get_by_role_and_label(Role::Tab, "Soundboard");
    assert!(
        h.state().soundboard.loaded,
        "the tab read the board as it opened"
    );
}

#[test]
fn the_row_plays_the_shown_banks_pads_and_stops_them() {
    let fake = FakeSystem::new();
    let tmp = temp_dir("plays");
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    ctrl_b(&mut h);
    add_sounds(&mut h, &tmp, &["applause.wav", "drum_roll.wav", "rain.ogg"]);
    assert!(!has(&h, EMPTY));
    h.get_by_role_and_label(Role::Button, "Pad 1, Test Tone");
    h.get_by_role_and_label(Role::Button, "Pad 2, Applause");
    h.get_by_role_and_label(Role::Button, "Pad 4, Rain");

    // A click plays, the same as on the tab.
    pick(&mut h, Role::Button, "Pad 2, Applause");
    let applause = pad_id(&h, 1);
    assert_eq!(playing(&h), vec![applause.clone()]);
    // A loop stops on the next click.
    let rain = pad_id(&h, 3);
    h.state_mut().soundboard_act(SbAction::Configure(PadChange {
        mode: Some(Mode::Loop),
        ..PadChange::of(&rain)
    }));
    settle(&mut h);
    pick(&mut h, Role::Button, "Pad 4, Rain");
    assert!(playing(&h).contains(&rain));
    pick(&mut h, Role::Button, "Pad 4, Rain");
    assert!(!playing(&h).contains(&rain), "a loop that plays stops");

    pick(&mut h, Role::Button, "Pad 4, Rain");
    assert!(!playing(&h).is_empty());
    pick(&mut h, Role::Button, "Stop all");
    assert!(playing(&h).is_empty(), "Stop all stops everything");

    // The pad keys show on the pads as the person set them.
    assert_eq!(
        crate::soundboard::keys::slot_key_text(&h.state().studio.keys, 1).as_deref(),
        Some("F14")
    );
}

#[test]
fn the_banks_switch_in_the_row_as_on_the_tab() {
    let fake = FakeSystem::new();
    let tmp = temp_dir("banks");
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    ctrl_b(&mut h);
    add_sounds(&mut h, &tmp, &["applause.wav"]);
    h.state_mut()
        .soundboard_act(SbAction::CreateBank("Stream".into()));
    settle(&mut h);
    add_sounds(&mut h, &tmp, &["laugh.wav"]);
    let shown = h.state().soundboard.shown_bank().unwrap().name.clone();
    assert_eq!(shown, "Stream", "the new bank is shown");
    h.get_by_role_and_label(Role::Button, "Pad 2, Laugh");
    let first = h.state().soundboard.banks[0].name.clone();
    pick(&mut h, Role::Tab, &format!("Bank 1, {first}"));
    settle(&mut h);
    assert_eq!(
        h.state().soundboard.shown_bank().unwrap().name,
        first,
        "a bank tab in the row shows that bank"
    );
    h.get_by_role_and_label(Role::Button, "Pad 2, Applause");
    assert!(
        h.query_by_role_and_label(Role::Button, "Pad 2, Laugh")
            .is_none()
    );
}

#[test]
fn the_row_draws_nothing_at_rest_and_on_a_timer_only_while_a_pad_plays() {
    let fake = FakeSystem::new();
    let tmp = temp_dir("idle");
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    ctrl_b(&mut h);
    add_sounds(&mut h, &tmp, &["rain.ogg"]);
    assert!(!h.state().studio.is_live(), "no take records");
    settle(&mut h);
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX, "nothing at rest");

    let rain = pad_id(&h, 1);
    h.state_mut().soundboard_act(SbAction::Configure(PadChange {
        mode: Some(Mode::Loop),
        ..PadChange::of(&rain)
    }));
    pick(&mut h, Role::Button, "Pad 2, Rain");
    h.step();
    let d = repaint_delay(&h);
    assert!(
        d <= Duration::from_millis(50),
        "the progress stripe moves while it plays ({d:?})"
    );
    pick(&mut h, Role::Button, "Stop all");
    settle(&mut h);
    h.step();
    assert_eq!(repaint_delay(&h), Duration::MAX, "and stops with it");
}

#[test]
fn the_row_takes_its_height_from_the_tracks_never_from_the_mixer() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let mut h = studio(&fake, size, false);
        let mixer = h.get_by_role_and_label(Role::Group, "Mixer").rect();
        let tracks = h.get_by_role_and_label(Role::Group, "Tracks").rect();
        let transport = h.get_by_role_and_label(Role::Group, "Transport").rect();
        ctrl_b(&mut h);
        let row = h.get_by_role_and_label(Role::Group, "Pad row").rect();
        assert_eq!(
            h.get_by_role_and_label(Role::Group, "Mixer").rect(),
            mixer,
            "{size:?}: the mixer keeps its height (D17.38)"
        );
        let t2 = h.get_by_role_and_label(Role::Group, "Tracks").rect();
        assert_eq!(t2.top(), tracks.top(), "{size:?}");
        assert!(
            t2.bottom() < tracks.bottom(),
            "{size:?}: the tracks give way"
        );
        assert!(row.top() >= t2.bottom(), "{size:?}: under the tracks");
        assert!(
            row.bottom() <= transport.top(),
            "{size:?}: over the transport"
        );
        assert!(
            transport.top() - row.bottom() <= crate::studio::layout::GAP + 0.5,
            "{size:?}: right over the transport"
        );
    }
}

#[test]
fn the_mixer_strip_sets_the_soundboard_level_and_mute() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1280.0, 720.0), false);
    h.get_by_role_and_label(Role::Group, "Soundboard strip");
    assert!(
        h.state().soundboard.loaded,
        "the strip reads the soundboard"
    );
    assert!(!h.state().soundboard.status.mute);
    pick(&mut h, Role::Button, "Mute soundboard");
    settle(&mut h);
    assert!(
        h.state().soundboard.status.mute,
        "Mute goes to the soundboard bus"
    );
    pick(&mut h, Role::Button, "Mute soundboard");
    settle(&mut h);
    assert!(!h.state().soundboard.status.mute);

    let before = h.state().soundboard.status.gain_db;
    h.get_by_role_and_label(Role::Slider, "Soundboard level")
        .focus();
    h.run();
    h.key_press(Key::ArrowDown);
    settle(&mut h);
    let after = h.state().soundboard.status.gain_db;
    assert!(
        (after - (before - 0.5)).abs() < 0.01,
        "an arrow moves the level 0.5 dB and the service keeps it ({before} to {after})"
    );

    // A folded mixer has no strip.
    pick(&mut h, Role::Button, "Fold");
    settle(&mut h);
    assert!(
        h.query_by_role_and_label(Role::Group, "Soundboard strip")
            .is_none()
    );
}

/// Gives the shown take a Soundboard track (the demo's takes have none) and lets the timeline
/// ask for its hits.
fn with_soundboard_track(h: &mut Harness<'static, NorseVoiceApp>) -> String {
    let take = h
        .state()
        .studio
        .take
        .clone()
        .expect("the demo shows a take");
    let mut sb = take
        .summary
        .tracks
        .iter()
        .find(|t| t.name == "Mix")
        .unwrap()
        .clone();
    sb.name = "Soundboard".into();
    sb.file = "Soundboard.wav".into();
    let t = h.state_mut().studio.take.as_mut().unwrap();
    let mix = t.summary.tracks.len() - 1;
    t.summary.tracks.insert(mix, sb);
    settle(h);
    take.summary.id
}

#[test]
fn the_sounds_of_a_take_show_as_named_blocks_on_its_soundboard_track() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1920.0, 1080.0), false);
    let id = with_soundboard_track(&mut h);
    assert_eq!(
        h.state().studio.soundboard_hits.take.as_deref(),
        Some(id.as_str()),
        "the timeline asked for the take's hits (StudioListSoundboardHits)"
    );
    let rate = h.state().studio.take.as_ref().unwrap().summary.rate;
    let hits = vec![
        StudioSoundboardHit {
            pad: "applause".into(),
            bank: Some("default".into()),
            label: "Applause".into(),
            from_frame: u64::from(rate) * 30,
            to_frame: Some(u64::from(rate) * 34),
            by: StudioCaller::User,
            removed: false,
        },
        StudioSoundboardHit {
            pad: "drum".into(),
            bank: None,
            label: "Drum roll".into(),
            from_frame: u64::from(rate) * 90,
            to_frame: None,
            by: StudioCaller::Agent,
            removed: false,
        },
    ];
    h.state_mut()
        .studio
        .soundboard_hits
        .arrived(id.clone(), rate, hits, false);
    settle(&mut h);
    let you = h
        .query_all_by_label_contains("Soundboard sound Applause, played by you")
        .count();
    assert_eq!(you, 1, "the person's sound, with who played it");
    assert!(has(
        &h,
        "Soundboard sound Drum roll, played by the assistant"
    ));
    assert_eq!(
        h.state().studio.soundboard_hits.of(&id).len(),
        2,
        "not asked again while the take has not changed"
    );
}

#[test]
fn the_studio_with_the_row_and_the_strip_has_unique_names() {
    let fake = FakeSystem::new();
    let tmp = temp_dir("names");
    let mut h = studio(&fake, vec2(1920.0, 1080.0), false);
    ctrl_b(&mut h);
    add_sounds(&mut h, &tmp, &["applause.wav", "laugh.wav"]);
    let mut seen: std::collections::HashMap<(Role, String), usize> = Default::default();
    for node in h.query_all_by(|_| true) {
        let ak = node.accesskit_node();
        if let Some(label) = ak.label()
            && matches!(
                ak.role(),
                Role::Button | Role::Slider | Role::Tab | Role::Group
            )
        {
            *seen.entry((ak.role(), label.to_owned())).or_insert(0) += 1;
        }
    }
    let dups: Vec<_> = seen.into_iter().filter(|(_, n)| *n > 1).collect();
    assert!(dups.is_empty(), "duplicate names: {dups:?}");
}

#[test]
fn snapshots_of_the_pad_row_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let tmp = temp_dir("snap");
    let fake = FakeSystem::new();
    // 640 x 440 has no room for the row beside a whole track; 640 x 520 shows the slim one.
    for size in [
        vec2(640.0, 440.0),
        vec2(640.0, 520.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let mut h = studio(&fake, size, true);
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            settle(h);
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        ctrl_b(&mut h);
        save(&mut h, "padrow-empty");
        add_sounds(
            &mut h,
            &tmp,
            &[
                "Applause.wav",
                "Drum roll.wav",
                "Rain loop.ogg",
                "Censor beep.wav",
                "Intro theme.flac",
                "Laugh.wav",
                "Outro.flac",
                "Rimshot.wav",
                "Crowd.wav",
            ],
        );
        for (slot, tint, mode) in [
            (1, SoundboardPadTint::Accent, Mode::OneShot),
            (2, SoundboardPadTint::Success, Mode::Toggle),
            (3, SoundboardPadTint::Muted, Mode::Loop),
            (4, SoundboardPadTint::Danger, Mode::Hold),
        ] {
            let id = pad_id(&h, slot);
            h.state_mut().soundboard_act(SbAction::Configure(PadChange {
                tint: Some(tint),
                mode: Some(mode),
                ..PadChange::of(&id)
            }));
        }
        let loop_id = pad_id(&h, 3);
        h.state_mut().soundboard_act(SbAction::Play {
            pad_id: loop_id,
            cue_only: false,
        });
        let id = with_soundboard_track(&mut h);
        let rate = h.state().studio.take.as_ref().unwrap().summary.rate;
        let s = |sec: u64| u64::from(rate) * sec;
        h.state_mut().studio.soundboard_hits.arrived(
            id,
            rate,
            vec![
                StudioSoundboardHit {
                    pad: "a".into(),
                    bank: None,
                    label: "Applause".into(),
                    from_frame: s(40),
                    to_frame: Some(s(52)),
                    by: StudioCaller::User,
                    removed: false,
                },
                StudioSoundboardHit {
                    pad: "b".into(),
                    bank: None,
                    label: "Drum roll".into(),
                    from_frame: s(300),
                    to_frame: Some(s(330)),
                    by: StudioCaller::Agent,
                    removed: false,
                },
                StudioSoundboardHit {
                    pad: "c".into(),
                    bank: None,
                    label: "Rimshot".into(),
                    from_frame: s(620),
                    to_frame: None,
                    by: StudioCaller::User,
                    removed: false,
                },
            ],
            false,
        );
        save(&mut h, "padrow-pads");
        h.state_mut().soundboard_act(SbAction::StopAll);
        h.state_mut().studio.advanced = true;
        save(&mut h, "padrow-advanced");
    }
}

/// The bounds of the first node with `role` and `label`.
fn bounds(h: &Harness<'_, NorseVoiceApp>, role: Role, label: &str) -> egui::Rect {
    let b = h
        .get_by_role_and_label(role, label)
        .accesskit_node()
        .bounding_box()
        .unwrap_or_else(|| panic!("{label} has bounds"));
    egui::Rect::from_min_max(
        egui::pos2(b.x0 as f32, b.y0 as f32),
        egui::pos2(b.x1 as f32, b.y1 as f32),
    )
}

#[test]
fn the_soundboard_strip_leaves_compare_written_out_in_1280_and_1920() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let mut h = studio(&fake, size, false);
        for advanced in [false, true] {
            h.state_mut().studio.advanced = advanced;
            settle(&mut h);
            let sb = bounds(&h, Role::Group, "Soundboard strip");
            let tx1 = bounds(&h, Role::Group, "TX1 strip");
            let compare = bounds(&h, Role::Button, "Compare TX1");
            // "C" is a square chip as tall as the row; "Compare" is about three times as wide.
            assert!(
                compare.width() > compare.height() * 2.0,
                "{size:?} advanced={advanced}: Compare is written out ({compare:?})"
            );
            assert!(
                tx1.width() >= 150.0,
                "{size:?}: TX1 keeps room for Mute, Solo and Compare ({tx1:?})"
            );
            assert!(
                sb.left() > tx1.right(),
                "the soundboard strip is after the strips"
            );
            let mixer = bounds(&h, Role::Group, "Mixer");
            assert!(sb.right() < mixer.right(), "{size:?}: and inside the mixer");
            if !advanced {
                // Simple keeps its two columns of tone sliders beside it: nothing is hidden.
                for s in ["Warmth", "Body", "Shine", "Noise reduction"] {
                    let r = bounds(&h, Role::Slider, s);
                    assert!(r.right() <= mixer.right(), "{size:?}: {s} is shown");
                }
            }
        }
    }
}

#[test]
fn the_demo_shows_the_sounds_of_a_take_from_its_soundboard_markers() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1920.0, 1080.0), false);
    // Episode 12 in the demo has a Soundboard track and four sounds played into it.
    h.state_mut()
        .studio_act(crate::studio::StudioAction::OpenTake(
            "2026-12-12_2011_episode-12".into(),
        ));
    settle(&mut h);
    assert_eq!(
        h.state()
            .studio
            .soundboard_hits
            .of("2026-12-12_2011_episode-12")
            .len(),
        4,
        "the demo answered StudioListSoundboardHits from the take's soundboard markers"
    );
    assert!(has(&h, "Soundboard sound Applause, played by you"));
    assert!(has(
        &h,
        "Soundboard sound Drum roll, played by the assistant"
    ));

    // A pad heard while a take records adds a sound to it, and a Soundboard track.
    let tmp = temp_dir("demo-hits");
    add_sounds(&mut h, &tmp, &["Rimshot.wav"]);
    h.state_mut()
        .studio_act(crate::studio::StudioAction::Record {
            name: None,
            count_in_secs: None,
        });
    settle(&mut h);
    let id = pad_id(&h, 1);
    h.state_mut().soundboard_act(SbAction::Play {
        pad_id: id,
        cue_only: false,
    });
    settle(&mut h);
    let take = h
        .state()
        .studio
        .take
        .clone()
        .expect("the new take is shown");
    assert!(
        take.markers
            .iter()
            .any(|m| m.kind == nv_ipc::StudioMarkerKind::Soundboard && m.label == "Rimshot"),
        "a soundboard marker on the take: {:?}",
        take.markers
    );
    h.state_mut().studio_act(crate::studio::StudioAction::Stop);
    settle(&mut h);
}

#[test]
fn a_sound_is_taken_out_of_the_mix_from_its_block_and_shows_as_removed() {
    let fake = FakeSystem::new();
    let mut h = studio(&fake, vec2(1920.0, 1080.0), false);
    let id = with_soundboard_track(&mut h);
    let rate = h.state().studio.take.as_ref().unwrap().summary.rate;
    let hit = |label: &str, at: u64, removed: bool| StudioSoundboardHit {
        pad: label.to_lowercase(),
        bank: None,
        label: label.into(),
        from_frame: u64::from(rate) * at,
        to_frame: Some(u64::from(rate) * (at + 4)),
        by: StudioCaller::User,
        removed,
    };
    let hits = vec![hit("Applause", 30, false), hit("Airhorn", 90, true)];
    h.state_mut()
        .studio
        .soundboard_hits
        .arrived(id.clone(), rate, hits, true);
    settle(&mut h);
    assert!(has(&h, "Soundboard sound Airhorn, played by you"));
    assert!(
        has(&h, "(removed from the mix)"),
        "a removed hit says so, and is still listed"
    );

    // Right-click: "Remove from mix…" asks once, then "Remove" sends the change.
    h.get_by_label_contains("Soundboard sound Applause")
        .click_secondary();
    settle(&mut h);
    assert!(
        has(&h, "Undo mix change"),
        "the mix has a version to go back to"
    );
    h.get_by_label("Remove from mix…").click();
    settle(&mut h);
    assert_eq!(h.state().studio.soundboard_hits.confirm, Some(0));
    assert!(has(&h, "out of the mix?"));
    h.get_by_label("Remove").click();
    settle(&mut h);
    let sb = &h.state().studio.soundboard_hits;
    assert_eq!(sb.confirm, None);
    assert_eq!(sb.job, None, "no job is left waiting after the answer");

    // A removed hit offers Restore instead.
    h.get_by_label_contains("Soundboard sound Airhorn")
        .click_secondary();
    settle(&mut h);
    assert!(has(&h, "Restore to mix"));
    assert!(!has(&h, "Remove from mix…"));
}
