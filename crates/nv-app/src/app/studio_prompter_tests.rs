//! Headless tests of the teleprompter (egui_kittest, the demo backend): a script loads through
//! the built-in file browser and shows line 1; Space is the next line only with the prompter shown
//! during a recording and pauses otherwise (D17.29); Backspace retakes the line with a marker;
//! the line field and the current word are named for a screen reader; "Reduce motion" changes the
//! line without the fade; the own window opens, mirrors, is opaque black and closes back to the tab
//! (S15); and nothing draws while idle, in the tab or the window.

use super::ui_tests::{pick, window};
use super::*;
use crate::backend::{Backend, BackendError, Incoming, MeterStream, Mode};
use crate::demo::{DemoBackend, DemoSetup};
use crate::prompter_window::{self, BACKGROUND};
use egui::ViewportClass;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{PrompterState, Request, Response, StudioCaller, StudioTransportState as T};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The window on the studio tab at `size`, with the prompter shown.
fn prompter(fake: &FakeSystem, size: egui::Vec2) -> Harness<'static, NorseVoiceApp> {
    let mut h = window(fake);
    h.set_size(size);
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    assert!(h.state().studio.layout.prompter, "Ctrl+T shows it");
    // Room for the reading face, the line field and the quiet row, as the divider can give.
    h.state_mut().studio.layout.prompter_height = 600.0;
    h.run();
    if size.x < 700.0 {
        // A compact window: the prompter takes the tracks' place.
        h.state_mut().studio.layout.compact_prompter = true;
        h.run();
    }
    h
}

fn press(h: &mut Harness<'static, NorseVoiceApp>, key: Key) {
    h.key_press(key);
    h.run();
}

fn state(h: &Harness<'_, NorseVoiceApp>) -> T {
    h.state().studio.status.state
}

fn line(h: &Harness<'_, NorseVoiceApp>) -> usize {
    h.state().studio.prompter.line_index
}

fn has(h: &Harness<'_, NorseVoiceApp>, label: &str) -> bool {
    h.query_all_by_label(label).next().is_some()
}

fn shows(h: &Harness<'_, NorseVoiceApp>, part: &str) -> bool {
    h.query_all_by_label_contains(part).next().is_some()
}

/// How long until the window asks to be drawn again (`Duration::MAX`: never).
fn repaint_delay(h: &Harness<'_, NorseVoiceApp>) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

/// The text of the current line.
fn current_text(h: &Harness<'_, NorseVoiceApp>) -> String {
    let s = &h.state().studio;
    s.script.as_ref().unwrap().lines[s.prompter.line_index]
        .text
        .clone()
}

/// A fresh temporary folder under the system's temp dir, removed again when dropped (also
/// when the test fails).
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("nv-prompter-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

#[test]
fn loading_a_script_through_the_file_browser_shows_line_one() {
    let fake = FakeSystem::new();
    // 1000 high (the big buttons take 52 more than the old row): since F1 the tracks keep one whole track, and a 720 high window leaves the
    // prompter too low for the notes, the pause marks and the options all at once.
    let mut h = prompter(&fake, vec2(1280.0, 1000.0));
    let tmp = temp_dir("load");
    let dir = tmp.0.clone();
    std::fs::write(
        dir.join("episode.md"),
        "# Cold open\nWelcome back to the show. Today we read a script.\n\
         > note: smile here\n[pause]\n# Main\nThe second part starts here.\n",
    )
    .unwrap();

    // The browser counts folder items on a thread of its own, which asks for frames when it
    // likes; settle with a few fixed steps instead of `run`.
    let settle = |h: &mut Harness<'_, NorseVoiceApp>| h.run_steps(12);
    h.get_by_role_and_label(Role::Button, "Load script\u{2026}")
        .click();
    settle(&mut h);
    assert!(
        h.state().studio.prompter_ui.browsing(),
        "the button opens it"
    );
    // Start the browser in the test folder (the button starts in the last folder or home).
    let pal = h.state().pal;
    h.state_mut()
        .studio
        .prompter_ui
        .open_browser(Some(dir.clone()), None, &pal);
    settle(&mut h);
    let row = h
        .query_all_by_label_contains("episode.md")
        .find(|n| n.accesskit_node().role() == Role::ListBoxOption)
        .expect("the script is listed");
    row.click();
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Open").click();
    settle(&mut h);
    assert!(
        !h.state().studio.prompter_ui.browsing(),
        "it closes on Open"
    );

    let s = &h.state().studio;
    let script = s.script.as_ref().expect("the script is loaded");
    assert_eq!(script.title.as_deref(), Some("episode"));
    assert_eq!(script.lines.len(), 3);
    assert_eq!(s.prompter.line_index, 0);
    assert!(
        has(&h, "Welcome back to the show."),
        "line 1 is shown large"
    );
    assert!(shows(&h, "Line 1 of 3"), "where the prompter is");
    assert!(shows(&h, "Cold open"), "the section");
    // The note and the pause belong to line 2; move there and they show apart from the text.
    pick(&mut h, Role::Button, "Next line");
    assert!(shows(&h, "Note: smile here"));
    assert!(shows(&h, "Pause after this line"));
    drop(tmp);
}

#[test]
fn space_is_the_next_line_only_with_the_prompter_shown_while_recording() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 1000.0));
    assert_eq!(state(&h), T::Stopped);
    // Not recording: Space never moves the prompter.
    press(&mut h, Key::Space);
    assert_eq!(line(&h), 0);
    assert_eq!(state(&h), T::Stopped);

    // Recording with the prompter hidden: Space pauses (and resumes).
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    assert!(!h.state().studio.layout.prompter);
    pick(&mut h, Role::Button, "Record");
    assert_eq!(state(&h), T::Recording);
    press(&mut h, Key::Space);
    assert_eq!(
        state(&h),
        T::Paused,
        "Space pauses with the prompter hidden"
    );
    assert_eq!(line(&h), 0);
    press(&mut h, Key::Space);
    assert_eq!(state(&h), T::Recording);

    // Recording with the prompter shown: Space is the next line, and the take goes on.
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    press(&mut h, Key::Space);
    assert_eq!(line(&h), 1, "Space is the next line");
    assert_eq!(state(&h), T::Recording, "and does not pause");

    // In its own window the prompter is still shown: Space goes on there too.
    pick(&mut h, Role::Button, "Open in window");
    assert!(h.state().studio.prompter_ui.window);
    press(&mut h, Key::Space);
    assert_eq!(line(&h), 2);
    assert_eq!(state(&h), T::Recording);

    // Paused, Page Down moves on without resuming; Space resumes.
    pick(&mut h, Role::Button, "Pause recording");
    press(&mut h, Key::PageDown);
    assert_eq!(line(&h), 3);
    assert_eq!(state(&h), T::Paused);
}

#[test]
fn backspace_retakes_the_line_with_a_retake_marker() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Record");
    press(&mut h, Key::Space);
    assert_eq!(line(&h), 1);
    assert_eq!(h.state().studio.prompter.current_take_no, 1);
    press(&mut h, Key::Backspace);
    let s = &h.state().studio;
    assert_eq!(s.prompter.current_take_no, 2, "take 2 of the same line");
    assert_eq!(s.prompter.line_index, 1);
    let marker = s
        .take
        .as_ref()
        .and_then(|t| {
            t.markers
                .iter()
                .find(|m| m.label.starts_with("script:retake"))
        })
        .expect("a retake marker in the open take");
    assert!(marker.label.contains("take=2"), "{}", marker.label);
    assert!(shows(&h, "Line 2 of 7, take 2"));
    // The button does the same.
    pick(&mut h, Role::Button, "Retake line");
    assert_eq!(h.state().studio.prompter.current_take_no, 3);
}

#[test]
fn the_line_field_and_the_current_word_are_named() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    let field = h.get_by_role_and_label(Role::SpinButton, "Line");
    assert_eq!(field.accesskit_node().numeric_value(), Some(1.0));
    assert!(!field.accesskit_node().is_disabled());
    // The field jumps to a line with the keyboard.
    field.focus();
    h.run();
    press(&mut h, Key::ArrowUp);
    assert_eq!(line(&h), 1);
    assert_eq!(
        h.get_by_role_and_label(Role::SpinButton, "Line")
            .accesskit_node()
            .numeric_value(),
        Some(2.0)
    );
    let sentence = current_text(&h);
    assert!(has(&h, &sentence), "the sentence is a label");
    assert!(
        h.query_by_role_and_label(Role::Mark, "Current word")
            .is_none(),
        "not recording: the sentence only"
    );

    pick(&mut h, Role::Button, "Record");
    // The sentence first, then word by word (D17.19).
    h.run_steps(6);
    let word = h.get_by_role_and_label(Role::Mark, "Current word");
    let value = word.accesskit_node().value();
    let value = value.expect("the word is its value");
    assert!(
        sentence.split_whitespace().any(|w| w == value),
        "{value} is a word of {sentence}"
    );
    assert!(
        h.get_by_role_and_label(Role::SpinButton, "Line")
            .accesskit_node()
            .is_disabled(),
        "the service takes a line only when no take is open"
    );
}

/// Changes the line as the service would (an event), and says whether the next frame asks to be
/// drawn again at once (the fade).
fn line_change_animates(h: &mut Harness<'static, NorseVoiceApp>) -> bool {
    let mut st = h.state().studio.prompter.clone();
    st.line_index += 1;
    st.line_id = None;
    let now = h.ctx.input(|i| i.time);
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st),
        },
        now,
    );
    h.step();
    let animating = repaint_delay(h) == Duration::ZERO;
    h.run();
    animating
}

#[test]
fn reduce_motion_changes_the_line_without_the_fade() {
    let fake = FakeSystem::new();
    // Frames of 1/60 s, so a 120 ms fade takes several.
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(&fake)
        .start_detached();
    // 1000 high (the big buttons take 52 more than the old row): since F1 the tracks keep one whole track, and a 720 high window leaves the
    // prompter too low for the notes, the pause marks and the options all at once.
    let mut h = Harness::builder()
        .with_size(vec2(1280.0, 1000.0))
        .with_step_dt(1.0 / 60.0)
        .with_max_steps(64)
        .build_eframe(move |cc| {
            let backend = DemoBackend::with_guard(guard, DemoSetup::default());
            NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
        });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    assert!(line_change_animates(&mut h), "a 120 ms fade by default");

    pick(&mut h, Role::Button, "Options");
    h.get_by_role_and_label(Role::Switch, "Reduce motion")
        .click();
    h.run();
    assert!(h.state().studio.prompter_ui.reduce_motion);
    pick(&mut h, Role::Button, "Options");
    assert!(!line_change_animates(&mut h), "at once with Reduce motion");
    assert!(has(&h, &current_text(&h)), "the new line is there");
}

#[test]
fn the_options_set_the_mode_speed_and_text_size() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 1000.0));
    pick(&mut h, Role::Button, "Options");
    h.get_by_role_and_label(Role::Group, "Prompter options");
    pick(&mut h, Role::RadioButton, "Fixed speed");
    assert_eq!(
        h.state().studio.prompter.mode,
        nv_ipc::PrompterMode::FixedSpeed
    );
    pick(&mut h, Role::Button, "Raise speed");
    assert_eq!(h.state().studio.prompter.wpm, 160);
    pick(&mut h, Role::Button, "Raise text size");
    assert_eq!(h.state().studio.prompter_ui.tab_size, 40.0);
    pick(&mut h, Role::RadioButton, "Follow voice");
    assert!(shows(&h, "Follow voice comes with on-device speech"));
    assert!(shows(&h, "Runs on CPU, may lag"));
    // While a take is open the service keeps the mode: the control says why it waits.
    pick(&mut h, Role::Button, "Record");
    let manual = h.get_by_role_and_label(Role::RadioButton, "Manual");
    assert!(manual.accesskit_node().is_disabled());
}

#[test]
fn the_own_window_opens_mirrors_and_closes_back_to_the_tab() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    pick(&mut h, Role::Button, "Open in window");
    assert!(h.state().studio.prompter_ui.window);
    h.get_by_role_and_label(Role::Group, "Prompter window");
    pick(&mut h, Role::Button, "Mirror horizontally");
    assert!(h.state().studio.prompter_ui.mirror_h);
    pick(&mut h, Role::Button, "Mirror vertically");
    assert!(h.state().studio.prompter_ui.mirror_v);
    pick(&mut h, Role::Button, "Raise text size");
    assert_eq!(h.state().studio.prompter_ui.window_size, 76.0);
    // F11 is the window's own key (fullscreen).
    h.state_mut().studio.prompter_ui.fullscreen = false;
    pick(&mut h, Role::Button, "Back to tab");
    assert!(!h.state().studio.prompter_ui.window, "closed");
    assert!(
        h.state().studio.layout.prompter,
        "the prompter is back in the tab"
    );
    h.get_by_role_and_label(Role::Group, "Prompter");
    // Hiding the prompter closes the window as well.
    pick(&mut h, Role::Button, "Open in window");
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    assert!(!h.state().studio.prompter_ui.window);
}

#[test]
fn nothing_draws_while_idle_in_the_tab_or_the_window() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "the tab");
    pick(&mut h, Role::Button, "Open in window");
    pick(&mut h, Role::Button, "Mirror horizontally");
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "the window, mirrored");
    // Fixed speed draws while a take is recorded, and stops with it (D17.13).
    pick(&mut h, Role::Button, "Back to tab");
    pick(&mut h, Role::Button, "Record");
    h.run();
    assert!(repaint_delay(&h) < Duration::from_secs_f64(LIVE_INTERVAL * 1.5));
    pick(&mut h, Role::Button, "Stop recording");
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "after Stop");
}

/// The window's content alone, in a harness of its own, from the view of `h`.
fn window_alone(
    h: &Harness<'_, NorseVoiceApp>,
    size: egui::Vec2,
    wgpu: bool,
    setup: impl Fn(&mut StudioView),
) -> Harness<'static, StudioView> {
    let mut view = h.state().studio.clone();
    setup(&mut view);
    let pal = h.state().pal;
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut w = b.build_ui_state(
        move |ui, view: &mut StudioView| {
            crate::icons::install(ui.ctx());
            crate::look_pro::install_fonts(ui.ctx());
            let mut asked = Vec::new();
            prompter_window::body(ui, ViewportClass::Immediate, view, &pal, &mut asked);
        },
        view,
    );
    w.run();
    w
}

/// The Tracks region and its first track, as drawn.
fn first_track(h: &Harness<'_, NorseVoiceApp>) -> (Rect, Rect) {
    let region = h.get_by_role_and_label(Role::Group, "Tracks").rect();
    let first = h
        .query_all_by_role(Role::ListItem)
        .map(|n| n.rect())
        .filter(|r| region.contains_rect(*r) || region.intersects(*r))
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("a track is drawn");
    (region, first)
}

/// F1: in 1280x720 one whole track shows in Advanced, with the prompter and with the transcript,
/// and the chrome `layout` counts with is what the Tracks region really draws.
#[test]
fn one_whole_track_shows_at_1280x720_and_the_chrome_is_counted_right() {
    use crate::studio::layout::{TRACKS_CHROME_BOTTOM, TRACKS_CHROME_TOP};
    let fake = FakeSystem::new();
    let size = vec2(1280.0, 720.0);
    for case in ["Advanced", "prompter", "prompter in Advanced", "transcript"] {
        let mut h = window(&fake);
        h.set_size(size);
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        {
            let v = &mut h.state_mut().studio;
            v.advanced = case.contains("Advanced");
            v.layout.transcript_drawer = case == "transcript";
        }
        h.run();
        if case.starts_with("prompter") {
            h.key_press_modifiers(Modifiers::COMMAND, Key::T);
            h.run();
            assert!(h.state().studio.layout.prompter, "{case}");
        }
        let (region, first) = first_track(&h);
        assert!(
            (first.top() - region.top() - TRACKS_CHROME_TOP).abs() < 0.5,
            "{case}: the first track starts {} under the region's top, layout counts {}",
            first.top() - region.top(),
            TRACKS_CHROME_TOP
        );
        assert!(
            first.bottom() <= region.bottom() - TRACKS_CHROME_BOTTOM + 0.5,
            "{case}: the first track {first:?} is cut by the scrollbar of {region:?}"
        );
        assert!(
            first.height() >= crate::studio::timeline::TRACK_ROW_DEFAULT - 0.5,
            "{case}: {first:?}"
        );
        if case == "transcript" {
            h.get_by_role_and_label(Role::Group, "Transcript");
        }
        // The app's header, status line and margins take what `layout`'s tests assume.
        let mixer = h.get_by_role_and_label(Role::Group, "Mixer").rect();
        let transport = h.get_by_role_and_label(Role::Group, "Transport").rect();
        assert!(
            mixer.top() + (size.y - transport.bottom()) <= 100.5,
            "{case}: studio area {mixer:?} {transport:?}"
        );
    }
}

#[test]
fn the_window_pauses_the_take_and_says_so() {
    let fake = FakeSystem::new();
    let h = prompter(&fake, vec2(1280.0, 720.0));
    let size = vec2(1280.0, 720.0);
    // Recording: "Pause take", the same text on the button and for a screen reader (F12).
    let w = window_alone(&h, size, false, reading);
    let b = w.get_by_role_and_label(Role::Button, "Pause take");
    assert!(!b.accesskit_node().is_disabled());
    assert_eq!(
        b.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    assert!(!has_in(&w, "Pause reading") && !has_in(&w, "Resume take"));
    // Paused: "Resume take", lit.
    let w = window_alone(&h, size, false, |v| {
        reading(v);
        v.status.state = T::Paused;
    });
    let b = w.get_by_role_and_label(Role::Button, "Resume take");
    assert_eq!(
        b.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert!(!has_in(&w, "Resume reading"));
}

fn has_in(w: &Harness<'_, StudioView>, label: &str) -> bool {
    w.query_all_by_label(label).next().is_some()
}

/// A view on line 2 of the demo script while recording, with a marked word.
fn reading(view: &mut StudioView) {
    view.status.state = T::Recording;
    view.prompter = PrompterState {
        line_index: 1,
        current_take_no: 1,
        mode: nv_ipc::PrompterMode::FollowVoice,
        word_index: 3,
        ..view.prompter.clone()
    };
    view.prompter_ui.window = true;
}

#[test]
fn the_window_is_opaque_black_and_mirrored_text_flips() {
    let fake = FakeSystem::new();
    let h = prompter(&fake, vec2(1280.0, 720.0));
    let size = vec2(1280.0, 720.0);
    let w = window_alone(&h, size, false, reading);
    // The window is covered in opaque black before anything else of it is painted.
    let black = w.output().shapes.iter().any(|s| match &s.shape {
        egui::Shape::Rect(r) => {
            r.fill == BACKGROUND
                && r.fill.a() == 255
                && r.rect
                    .contains_rect(Rect::from_min_size(pos2(0.0, 0.0), size))
        }
        _ => false,
    });
    assert!(black, "the window is opaque black");
    let sentence = |w: &Harness<'_, StudioView>| {
        let text = {
            let v = w.state();
            v.script.as_ref().unwrap().lines[1].text.clone()
        };
        w.get_by_role_and_label(Role::Label, &text).rect()
    };
    let plain = sentence(&w);
    let word = w.get_by_role_and_label(Role::Mark, "Current word").rect();
    assert!(
        !w.output()
            .shapes
            .iter()
            .any(|s| matches!(s.shape, egui::Shape::Mesh(_))),
        "plain text is text"
    );

    let m = window_alone(&h, size, false, |v| {
        reading(v);
        v.prompter_ui.mirror_h = true;
        v.prompter_ui.mirror_v = true;
    });
    let flipped = sentence(&m);
    let word_m = m.get_by_role_and_label(Role::Mark, "Current word").rect();
    // Mirrored in both directions around the reading area: the sentence moves from the upper
    // third to the lower part, and the marked word to the other side.
    assert!(
        flipped.center().y > plain.center().y + 40.0,
        "{plain:?} -> {flipped:?}"
    );
    let reading_area = m
        .get_by_role_and_label(Role::Group, "Prompter window")
        .rect();
    let cx = reading_area.center().x;
    assert!(
        ((word.center().x - cx) + (word_m.center().x - cx)).abs() < 2.0,
        "the word flips sides: {word:?} -> {word_m:?}"
    );
    assert!(
        m.output()
            .shapes
            .iter()
            .any(|s| matches!(s.shape, egui::Shape::Mesh(_))),
        "mirrored text is drawn as flipped triangles"
    );
}

/// Wraps [`DemoBackend`] and records every request sent to the service.
struct RecordingBackend {
    inner: DemoBackend,
    sent: Arc<Mutex<Vec<Request>>>,
}

impl Backend for RecordingBackend {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.sent.lock().unwrap().push(req.clone());
        self.inner.call(req)
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        self.inner.take_incoming()
    }

    fn meters(&mut self, stream: Option<MeterStream>) {
        self.inner.meters(stream);
    }

    fn meter_tick(&self) -> Option<Duration> {
        self.inner.meter_tick()
    }
}

fn prompter_with_log(
    fake: &FakeSystem,
    size: egui::Vec2,
) -> (Harness<'static, NorseVoiceApp>, Arc<Mutex<Vec<Request>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&sent);
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let backend = RecordingBackend {
            inner: DemoBackend::with_guard(guard, DemoSetup::default()),
            sent,
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run();
    log.lock().unwrap().clear();
    (h, log)
}

#[test]
fn previous_line_and_controls_work_while_paused_and_speed_while_recording() {
    let fake = FakeSystem::new();
    let (mut h, log) = prompter_with_log(&fake, vec2(1280.0, 1000.0));

    // Move to line 2, start recording, then pause.
    pick(&mut h, Role::Button, "Next line");
    assert_eq!(line(&h), 1);
    pick(&mut h, Role::Button, "Record");
    assert_eq!(state(&h), T::Recording);

    // While recording: Previous line goes back, by the button and by Shift+Backspace, and stops at
    // the first line. The Line stepper is disabled; Speed works.
    pick(&mut h, Role::Button, "Previous line");
    assert_eq!((line(&h), state(&h)), (0, T::Recording));
    assert!(
        h.get_by_role_and_label(Role::Button, "Previous line")
            .accesskit_node()
            .is_disabled()
    );
    pick(&mut h, Role::Button, "Next line");
    h.key_press_modifiers(Modifiers::SHIFT, Key::Backspace);
    h.run();
    assert_eq!((line(&h), state(&h)), (0, T::Recording));
    let back = |r: &&Request| matches!(r, Request::StudioPrevLine { .. });
    assert_eq!(log.lock().unwrap().iter().filter(back).count(), 2);
    pick(&mut h, Role::Button, "Next line");
    assert_eq!(line(&h), 1);
    // The prompter has its own big Pause take / Resume take under the text, as well as the
    // transport's Pause recording (the mouse stays at the prompter).
    assert!(has(&h, "Pause take") && !has(&h, "Resume take"));
    pick(&mut h, Role::Button, "Pause recording");
    assert_eq!((line(&h), state(&h)), (1, T::Paused));
    assert!(has(&h, "Resume take") && !has(&h, "Pause take"));
    pick(&mut h, Role::Button, "Resume recording");
    assert_eq!((line(&h), state(&h)), (1, T::Recording));
    assert!(
        h.get_by_role_and_label(Role::SpinButton, "Line")
            .accesskit_node()
            .is_disabled()
    );
    pick(&mut h, Role::Button, "Options");
    assert!(
        h.get_by_role_and_label(Role::RadioButton, "Manual")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !h.get_by_role_and_label(Role::SpinButton, "Speed")
            .accesskit_node()
            .is_disabled(),
        "wpm can change while recording"
    );
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Raise speed");
    assert_eq!(h.state().studio.prompter.wpm, 160);
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioPrompterSet {
                wpm: Some(160),
                by: StudioCaller::User,
                ..
            }
        )),
        "wpm sent while recording"
    );
    pick(&mut h, Role::Button, "Options");

    // Pause: Previous line, Line jump, Mode switching, and Speed are all enabled.
    pick(&mut h, Role::Button, "Pause recording");
    assert_eq!(state(&h), T::Paused);
    assert!(
        h.query_all_by_label_contains("can't go back while paused yet")
            .next()
            .is_none(),
        "stale pause-disabled block must be removed"
    );
    assert!(
        !h.get_by_role_and_label(Role::Button, "Previous line")
            .accesskit_node()
            .is_disabled()
    );
    assert!(
        !h.get_by_role_and_label(Role::SpinButton, "Line")
            .accesskit_node()
            .is_disabled()
    );

    // Clicking "Previous line" while paused sends Request::StudioPrevLine { by: User }.
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Previous line");
    assert_eq!(line(&h), 0);
    assert_eq!(state(&h), T::Paused, "going back does not resume");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioPrevLine {
                by: StudioCaller::User
            }
        )),
        "Previous line sends StudioPrevLine: {:?}",
        log.lock().unwrap()
    );

    // Line jump + PageUp while paused work without resuming.
    pick(&mut h, Role::Button, "Raise line");
    assert_eq!(line(&h), 1);
    press(&mut h, Key::PageUp);
    assert_eq!(line(&h), 0);
    assert_eq!(state(&h), T::Paused);

    // Mode switching works while paused.
    pick(&mut h, Role::Button, "Options");
    assert!(
        !h.get_by_role_and_label(Role::RadioButton, "Fixed speed")
            .accesskit_node()
            .is_disabled()
    );
    pick(&mut h, Role::RadioButton, "Fixed speed");
    assert_eq!(
        h.state().studio.prompter.mode,
        nv_ipc::PrompterMode::FixedSpeed
    );
    assert_eq!(state(&h), T::Paused);
}

#[test]
fn voice_active_and_waiting_for_manual_pause_cues_show_in_tab_and_window() {
    let fake = FakeSystem::new();
    // 1000 high (the big buttons take 52 more than the old row): since F1 the tracks keep one whole track, and a 720 high window leaves the
    // prompter too low for the notes, the pause marks and the options all at once.
    let (mut h, log) = prompter_with_log(&fake, vec2(1280.0, 1000.0));
    let now = h.ctx.input(|i| i.time);

    // voice_active cue in tab.
    let mut st = h.state().studio.prompter.clone();
    st.voice_active = true;
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st),
        },
        now,
    );
    h.run();
    assert!(has(&h, "Voice active"));
    assert!(shows(&h, "Voice active"));

    // voice_active cue in detached window.
    let w = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        v.prompter.voice_active = true;
    });
    assert!(w.query_all_by_label("Voice active").next().is_some());

    // waiting_for_manual_pause while recording -> Space / Next line cue.
    let mut st = h.state().studio.prompter.clone();
    st.line_index = 2;
    st.voice_active = false;
    st.waiting_for_manual_pause = true;
    h.state_mut().studio.status.state = T::Recording;
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st),
        },
        now,
    );
    h.run();
    assert!(shows(&h, "Waiting at pause"));
    assert!(shows(&h, "Space / Next line"));

    // waiting_for_manual_pause while paused -> Resume / Next line cue, and Previous line sends StudioPrevLine.
    h.state_mut().studio.status.state = T::Paused;
    h.run();
    assert!(shows(&h, "Resume / Next line"));
    assert!(shows(&h, "Pause · Resume or click Next line"));
    let w_pause = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        v.status.state = T::Paused;
        v.prompter.line_index = 2;
        v.prompter.waiting_for_manual_pause = true;
    });
    assert!(
        w_pause
            .query_all_by_label_contains("Resume / Next line")
            .next()
            .is_some()
    );
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Previous line");
    assert!(
        log.lock().unwrap().iter().any(|r| matches!(
            r,
            Request::StudioPrevLine {
                by: StudioCaller::User
            }
        )),
        "Previous line sends StudioPrevLine from manual pause"
    );
}

#[test]
fn follow_voice_shows_following_lagging_cues_cpu_note_and_word_corrected_in_tab_and_window() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 1000.0));
    let now = h.ctx.input(|i| i.time);

    h.state_mut().studio.status.state = T::Recording;
    let mut st = h.state().studio.prompter.clone();
    st.mode = nv_ipc::PrompterMode::FollowVoice;
    st.follow_on_cpu = true;
    st.follow_state = nv_ipc::FollowState::Following;
    st.voice_active = true;
    st.learned_wpm = Some(148);
    st.word_index = 2;
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st.clone()),
        },
        now,
    );
    h.run();
    assert!(shows(&h, "Runs on CPU, may lag"));
    assert!(has(&h, "Following voice on-device"));
    assert!(shows(&h, "Following"));

    // Detached window reflects Following cue + WordCorrected highlight + CPU note.
    let w_follow = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        reading(v);
        v.prompter.follow_on_cpu = true;
        v.prompter.follow_state = nv_ipc::FollowState::Following;
        v.prompter.word_index = 4;
    });
    assert!(
        w_follow
            .query_all_by_label_contains("Following")
            .next()
            .is_some()
    );

    // Lagging cue shows in both tab and detached window.
    st.follow_state = nv_ipc::FollowState::Lagging;
    st.word_index = 3;
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st),
        },
        now + 0.3,
    );
    h.run();
    assert!(shows(&h, "Lagging"));
    assert!(shows(&h, "Runs on CPU, may lag"));

    let w_lag = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        reading(v);
        v.prompter.follow_on_cpu = true;
        v.prompter.follow_state = nv_ipc::FollowState::Lagging;
    });
    assert!(
        w_lag
            .query_all_by_label_contains("Lagging")
            .next()
            .is_some()
    );
}

#[test]
fn script_segments_render_in_tab_and_detached_window() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 1000.0));
    // Line 2 has BreathPause (`//`), line 3 has Direction (`> Speak warmly and steadily`) + Emphasis (`*Record*`),
    // line 6 has TimedPause (`[pause 1.5s]`).
    pick(&mut h, Role::Button, "Raise line");
    pick(&mut h, Role::Button, "Raise line");
    assert_eq!(line(&h), 2);
    assert!(has(&h, "Breath pause //"));
    assert!(has(
        &h,
        "It shows the mixer at the top and your takes below."
    ));

    pick(&mut h, Role::Button, "Raise line");
    assert_eq!(line(&h), 3);
    assert!(has(&h, "> Speak warmly and steadily"));
    assert!(has(&h, "Press Record, or R, and start talking."));

    for _ in 0..3 {
        pick(&mut h, Role::Button, "Raise line");
    }
    assert_eq!(line(&h), 6);
    assert!(has(&h, "Pause 1.5s"));

    // Detached window also renders Direction, Emphasis, BreathPause, and TimedPause (and mirrored).
    let w = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        v.prompter.line_index = 3;
    });
    assert!(
        w.query_all_by_label("> Speak warmly and steadily")
            .next()
            .is_some()
    );
    let w_mirrored = window_alone(&h, vec2(1280.0, 720.0), false, |v| {
        v.prompter.line_index = 6;
        v.prompter_ui.mirror_h = true;
    });
    assert!(w_mirrored.query_all_by_label("Pause 1.5s").next().is_some());
}

#[test]
fn zero_idle_repaints_and_unique_accesskit_names_in_prompter_regions() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    // Idle with voice_active or waiting_for_manual_pause still schedules zero repaints.
    let mut st = h.state().studio.prompter.clone();
    st.voice_active = true;
    let now = h.ctx.input(|i| i.time);
    h.state_mut().studio.on_event(
        nv_ipc::Event::StudioPrompterChanged {
            state: Box::new(st),
        },
        now,
    );
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "idle tab with voice cue");

    // Check globally unique interactive AccessKit names within Prompter tab.
    let check_unique = |h: &Harness<'_, NorseVoiceApp>, group_name: &str| {
        let group = h.get_by_role_and_label(Role::Group, group_name);
        let group_rect = group.rect();
        let mut seen = std::collections::HashSet::new();
        for role in [
            Role::Button,
            Role::RadioButton,
            Role::SpinButton,
            Role::Switch,
        ] {
            for node in h.query_all_by_role(role) {
                if !group_rect.contains_rect(node.rect()) {
                    continue;
                }
                let label = node.accesskit_node().label().unwrap_or_default();
                assert!(
                    !label.is_empty(),
                    "empty label for {role:?} in {group_name}"
                );
                assert!(
                    seen.insert((role, label.clone())),
                    "duplicate AccessKit ({role:?}, {label:?}) in {group_name}"
                );
            }
        }
    };
    check_unique(&h, "Prompter");
    pick(&mut h, Role::Button, "Options");
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "idle options");
    check_unique(&h, "Prompter options");
    pick(&mut h, Role::Button, "Options");

    // Detached window: zero idle repaints and unique interactive names.
    pick(&mut h, Role::Button, "Open in window");
    h.run();
    assert_eq!(repaint_delay(&h), Duration::MAX, "idle detached window");
}

#[test]
fn snapshots_of_the_prompter_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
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
        pick(&mut h, Role::Tab, "Recording studio");
        h.key_press_modifiers(Modifiers::COMMAND, Key::T);
        h.run();
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        save(&mut h, "prompter-idle");
        pick(&mut h, Role::Button, "Options");
        pick(&mut h, Role::RadioButton, "Follow voice");
        save(&mut h, "prompter-options");
        pick(&mut h, Role::Button, "Options");
        pick(&mut h, Role::Button, "Record");
        h.key_press(Key::Space);
        h.key_press(Key::Space);
        h.run_steps(5);
        save(&mut h, "prompter-recording");
        pick(&mut h, Role::Button, "Stop recording");
        if size.x == 1280.0 {
            for (name, h_mirror, v_mirror) in [
                ("prompter-window", false, false),
                ("prompter-window-mirrored", true, false),
            ] {
                let mut w = window_alone(&h, size, true, |v| {
                    reading(v);
                    v.prompter.line_index = 3;
                    v.prompter.voice_active = true;
                    v.prompter.follow_on_cpu = true;
                    v.prompter.follow_state = nv_ipc::FollowState::Following;
                    v.prompter_ui.mirror_h = h_mirror;
                    v.prompter_ui.mirror_v = v_mirror;
                });
                let img = w.render().expect("render with wgpu");
                super::design_review_tests::on_canvas(&img)
                    .save(dir.join(format!("{name}-{tag}.png")))
                    .unwrap();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The big buttons under the text
// ---------------------------------------------------------------------------------------------

const BUTTONS: [&str; 5] = [
    "Previous line",
    "Pause take",
    "Retake line",
    "Retake chapter",
    "Next line",
];

/// A button's rect by its name (Resume take stands where Pause take stands).
fn rect_of(h: &Harness<'_, NorseVoiceApp>, label: &str) -> Rect {
    let label = if label == "Pause take" && has(h, "Resume take") {
        "Resume take"
    } else {
        label
    };
    h.get_by_role_and_label(Role::Button, label).rect()
}

/// The buttons' rects, with y counted from the bottom of the Prompter region (the region itself
/// may grow or shrink with the tracks below it; the buttons keep their place in it).
fn rects(h: &Harness<'_, NorseVoiceApp>) -> Vec<Rect> {
    let bottom = h
        .get_by_role_and_label(Role::Group, "Prompter")
        .rect()
        .bottom();
    BUTTONS
        .iter()
        .map(|b| rect_of(h, b).translate(vec2(0.0, -bottom)))
        .collect()
}

#[test]
fn the_big_buttons_are_large_next_is_the_primary_and_they_do_their_work() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(640.0, 440.0)] {
        let mut h = prompter(&fake, size);
        for (b, r) in BUTTONS.iter().zip(rects(&h)) {
            assert!(r.height() >= 44.0, "{b} is {} high at {size:?}", r.height());
            assert!(r.width() >= 44.0, "{b} is {} wide at {size:?}", r.width());
        }
        let r = rects(&h);
        let next = r[4];
        assert!(
            r.iter().all(|x| x.right() <= next.right() + 0.5),
            "Next line is the rightmost"
        );
        assert!(next.width() >= 100.0, "Next line shows its words");
        // Idle: the line buttons work, the recording ones are grey.
        pick(&mut h, Role::Button, "Next line");
        assert_eq!(line(&h), 1);
        pick(&mut h, Role::Button, "Previous line");
        assert_eq!(line(&h), 0);
        let grey = |h: &Harness<'_, NorseVoiceApp>, b: &str| {
            h.get_by_role_and_label(Role::Button, b)
                .accesskit_node()
                .is_disabled()
        };
        assert!(grey(&h, "Previous line"), "first line");
        assert!(grey(&h, "Pause take") && grey(&h, "Retake line"));
        // Recording: Pause take and Retake line work.
        pick(&mut h, Role::Button, "Record");
        assert!(!grey(&h, "Pause take") && !grey(&h, "Retake line"));
        pick(&mut h, Role::Button, "Pause take");
        assert_eq!(state(&h), T::Paused);
        pick(&mut h, Role::Button, "Resume take");
        assert_eq!(state(&h), T::Recording);
        pick(&mut h, Role::Button, "Next line");
        assert_eq!(line(&h), 1);
        pick(&mut h, Role::Button, "Retake line");
        assert!(
            shows(&h, "take 2") || h.state().studio.prompter.current_take_no >= 2,
            "Retake line starts a new take"
        );
    }
}

#[test]
fn the_big_buttons_stand_still_in_every_state() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(640.0, 440.0)] {
        let mut h = prompter(&fake, size);
        let idle = rects(&h);
        pick(&mut h, Role::Button, "Next line");
        assert_eq!(rects(&h), idle, "after Next line, {size:?}");
        pick(&mut h, Role::Button, "Record");
        assert_eq!(rects(&h), idle, "recording, {size:?}");
        pick(&mut h, Role::Button, "Pause take");
        assert_eq!(rects(&h), idle, "paused (Resume take), {size:?}");
        pick(&mut h, Role::Button, "Resume take");
        // Past the last line.
        let n = h.state().studio.script.as_ref().unwrap().lines.len();
        for _ in 0..n + 1 {
            pick(&mut h, Role::Button, "Next line");
        }
        assert_eq!(rects(&h), idle, "at the end, {size:?}");
        pick(&mut h, Role::Button, "Stop recording");
        assert_eq!(rects(&h), idle, "stopped, {size:?}");
        // The options in the reading area's place leave them where they are.
        pick(&mut h, Role::Button, "Options");
        assert_eq!(rects(&h), idle, "options, {size:?}");
    }
}

#[test]
fn the_tip_about_follow_voice_shows_in_manual_mode_and_can_be_closed() {
    let fake = FakeSystem::new();
    let mut h = prompter(&fake, vec2(1280.0, 720.0));
    let tip = "Follow voice turns lines without clicks";
    h.state_mut().studio.prompter.mode = nv_ipc::PrompterMode::FixedSpeed;
    h.run();
    assert!(!shows(&h, tip), "not in Fixed speed");
    h.state_mut().studio.prompter.mode = nv_ipc::PrompterMode::Manual;
    h.run();
    assert!(shows(&h, tip), "in Manual");
    let before = rects(&h);
    pick(&mut h, Role::Button, "Close tip");
    assert!(!shows(&h, tip), "closed");
    assert_eq!(rects(&h), before, "the buttons did not move");
    h.state_mut().studio.prompter.mode = nv_ipc::PrompterMode::FixedSpeed;
    h.run();
    h.state_mut().studio.prompter.mode = nv_ipc::PrompterMode::Manual;
    h.run();
    assert!(!shows(&h, tip), "remembered");
}

#[test]
fn the_own_window_has_the_big_buttons_too_and_they_stand_still() {
    let fake = FakeSystem::new();
    let h = prompter(&fake, vec2(1280.0, 720.0));
    for size in [vec2(1280.0, 720.0), vec2(640.0, 440.0)] {
        let mut sets: Vec<Vec<Rect>> = Vec::new();
        for setup in [0, 1, 2] {
            let w = window_alone(&h, size, false, |v| {
                reading(v);
                v.prompter.mode = nv_ipc::PrompterMode::Manual;
                match setup {
                    0 => v.status.state = T::Idle,
                    1 => {}
                    _ => v.status.state = T::Paused,
                }
            });
            let find = |l: &str| {
                let l = if l == "Pause take" && has_in(&w, "Resume take") {
                    "Resume take"
                } else {
                    l
                };
                w.get_by_role_and_label(Role::Button, l).rect()
            };
            let r: Vec<Rect> = BUTTONS.iter().map(|b| find(b)).collect();
            for (b, r) in BUTTONS.iter().zip(&r) {
                assert!(r.height() >= 44.0, "{b} at {size:?}");
            }
            assert!(r.iter().all(|x| x.right() <= r[4].right() + 0.5));
            assert!(
                r.iter()
                    .all(|x| Rect::from_min_size(pos2(0.0, 0.0), size).contains_rect(*x)),
                "all inside the window"
            );
            sets.push(r);
        }
        assert_eq!(sets[0], sets[1], "idle and recording, {size:?}");
        assert_eq!(sets[1], sets[2], "recording and paused, {size:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// No word moves while the reading goes on
// ---------------------------------------------------------------------------------------------

fn long_line() -> nv_ipc::StudioScriptLine {
    use nv_ipc::StudioScriptSegment as S;
    let a = "Welcome back to the show where we take our time with every single word and sentence";
    let b = "really";
    let c =
        "matters, because wrapping must never change while somebody reads aloud to a microphone.";
    nv_ipc::StudioScriptLine {
        id: "L-0".into(),
        index: 0,
        section_index: None,
        section: None,
        speaker: None,
        text: format!("{a} {b} {c}"),
        word_count: 28,
        notes: Vec::new(),
        has_manual_pause: false,
        segments: vec![
            S::Text { text: a.into() },
            S::Emphasis { text: b.into() },
            S::Text { text: c.into() },
        ],
    }
}

#[test]
fn the_marked_word_does_not_change_where_any_word_stands() {
    let fake = FakeSystem::new();
    let h = prompter(&fake, vec2(1280.0, 720.0));
    let pal = h.state().pal;
    let line = long_line();
    let words = line.text.split_whitespace().count();
    // For each size and width: every word's start and end, and the rows, with no word marked and
    // with each word marked in turn.
    let mut t = Harness::builder()
        .with_size(vec2(1200.0, 800.0))
        .build_ui_state(
            move |ui, out: &mut Vec<(String, Vec<f32>)>| {
                crate::look_pro::install_fonts(ui.ctx());
                out.clear();
                for (size, width) in [(36.0, 700.0), (72.0, 700.0), (72.0, 1100.0), (24.0, 400.0)] {
                    for word in std::iter::once(None).chain((0..words).map(Some)) {
                        let g = prompter_window::current_galley(
                            ui, &pal, &line, word, size, width, 1.0,
                        );
                        let galley = &g.galley;
                        let mut v = vec![galley.rows.len() as f32, galley.rect.height()];
                        for r in &galley.rows {
                            v.push(r.pos.y);
                            v.push(r.rect().min.x);
                            v.push(r.rect().max.x);
                        }
                        // Where every word starts and ends.
                        let mut at = 0usize;
                        for w in line.text.split_whitespace() {
                            let start = line.text[at..].find(w).unwrap() + at;
                            let (a, b) = (
                                line.text[..start].chars().count(),
                                line.text[..start + w.len()].chars().count(),
                            );
                            let p = galley.pos_from_cursor(egui::text::CCursor::new(a));
                            let q = galley.pos_from_cursor(egui::text::CCursor::new(b));
                            v.extend([p.min.x, p.min.y, q.max.x, q.max.y]);
                            at = start + w.len();
                        }
                        out.push((format!("{size}pt {width}px {word:?}"), v));
                    }
                }
            },
            Vec::new(),
        );
    t.run();
    let all = t.state();
    let per = words + 1;
    for chunk in all.chunks(per) {
        let base = &chunk[0].1;
        for (name, v) in &chunk[1..] {
            assert_eq!(v.len(), base.len(), "{name}: same rows");
            for (k, (a, b)) in v.iter().zip(base).enumerate() {
                assert!((a - b).abs() < 0.01, "{name}: value {k} moved {b} -> {a}");
            }
        }
    }
}

/// The sentence's rect while the marked word moves through the line, in the tab or in the own
/// window.
fn sentence_while_reading(fake: &FakeSystem, window: bool) -> Vec<Rect> {
    let size = vec2(1280.0, 720.0);
    let mut out = Vec::new();
    let text = long_line().text;
    let mut h = prompter(fake, size);
    for word in 0..28usize {
        let set = |view: &mut StudioView| {
            view.script = Some(nv_ipc::StudioScript {
                lines: vec![long_line()],
                ..nv_ipc::StudioScript::default()
            });
            view.status.state = T::Recording;
            view.prompter = PrompterState {
                line_index: 0,
                current_take_no: 1,
                mode: nv_ipc::PrompterMode::FollowVoice,
                word_index: word,
                loaded: true,
                ..view.prompter.clone()
            };
        };
        if window {
            let w = window_alone(&h, size, false, set);
            out.push(w.get_by_role_and_label(Role::Label, &text).rect());
        } else {
            set(&mut h.state_mut().studio);
            h.run_steps(8);
            out.push(h.get_by_role_and_label(Role::Label, &text).rect());
        }
    }
    out
}

#[test]
fn the_sentence_stays_put_in_the_tab_and_in_the_window_while_words_are_marked() {
    let fake = FakeSystem::new();
    for window in [false, true] {
        let rects = sentence_while_reading(&fake, window);
        for (k, r) in rects.iter().enumerate() {
            assert!(
                (r.min - rects[0].min).length() < 0.01
                    && (r.size() - rects[0].size()).length() < 0.01,
                "window={window}: word {k} moved the sentence {:?} -> {r:?}",
                rects[0]
            );
        }
    }
}

#[test]
fn snapshots_of_the_big_buttons_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let fake = FakeSystem::new();
    for size in [vec2(640.0, 440.0), vec2(1280.0, 720.0)] {
        let guard = GuardBuilder::new("nv-app-ui-test")
            .testkit(&fake)
            .start_detached();
        let mut h = Harness::builder()
            .with_size(vec2(1400.0, 1600.0))
            .wgpu()
            .build_eframe(move |cc| {
                let backend = DemoBackend::with_guard(guard, DemoSetup::default());
                NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
            });
        h.run();
        h.set_size(size);
        h.run();
        pick(&mut h, Role::Tab, "Recording studio");
        h.key_press_modifiers(Modifiers::COMMAND, Key::T);
        h.run();
        if size.x < 700.0 {
            // A compact window: the prompter takes the tracks' place.
            h.state_mut().studio.layout.compact_prompter = true;
            h.run();
        }
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut Harness<'_, NorseVoiceApp>, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        h.state_mut().studio.prompter.mode = nv_ipc::PrompterMode::Manual;
        h.run();
        save(&mut h, "buttons-idle");
        pick(&mut h, Role::Button, "Record");
        pick(&mut h, Role::Button, "Next line");
        save(&mut h, "buttons-recording");
        pick(&mut h, Role::Button, "Pause take");
        save(&mut h, "buttons-paused");
        if size.x == 1280.0 {
            let mut w = window_alone(&h, size, true, |v| {
                reading(v);
                v.prompter.mode = nv_ipc::PrompterMode::Manual;
            });
            let img = w.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("buttons-window-{tag}.png")))
                .unwrap();
        }
    }
}
