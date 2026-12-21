//! Headless tests of the lines panel (egui_kittest, the demo backend reading a 140-line script,
//! phase S14): each line says whether it is missing or how many takes it has and which is
//! chosen; the filter; Listen sends `StudioPlay` over the take in edited time and a cut take
//! cannot play; "Use this take" is one request and one step; "Show in timeline" moves the
//! timeline; "Record missing lines"; the empty state without a script; keyboard only; names
//! unique in the window; the takes are read again after a take; no repaints while idle; and
//! snapshots at three sizes when asked.

use super::ui_tests::pick;
use super::*;
use crate::backend::MeterStream;
use crate::demo::{DemoBackend, DemoSetup};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use norse_rustguard::GuardBuilder;
use norse_rustguard::testkit::FakeSystem;
use nv_ipc::{LineTakesGroup, StudioTransportState as T};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The demo's long take.
const EPISODE: &str = "2026-12-13_1004_episode-13";

/// The demo backend, writing down every request the window sends.
struct Logged {
    inner: DemoBackend,
    log: Log,
}

type Log = Arc<Mutex<Vec<Request>>>;

impl Backend for Logged {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        self.inner.connect()
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        self.log.lock().unwrap().push(req.clone());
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

type H = Harness<'static, NorseVoiceApp>;

/// The window on the studio tab at `size`, with the long read when `long`, the lines panel
/// open (the drawer opened in a narrow window), and its request log, emptied.
fn lines_at(fake: &FakeSystem, size: egui::Vec2, long: bool, wgpu: bool) -> (H, Log) {
    let guard = GuardBuilder::new("nv-app-ui-test")
        .testkit(fake)
        .start_detached();
    let log: Log = Arc::default();
    let l = log.clone();
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let demo = DemoBackend::with_guard(guard, DemoSetup::default());
        let demo = if long { demo.with_lines_demo() } else { demo };
        let backend = Logged {
            inner: demo,
            log: l,
        };
        NorseVoiceApp::new(&cc.egui_ctx, Box::new(backend), None)
    });
    h.run();
    pick(&mut h, Role::Tab, "Recording studio");
    settle(&mut h);
    if h.query_by_role_and_label(Role::Group, "Lines").is_none() {
        pick(&mut h, Role::Button, "Lines");
        settle(&mut h);
    }
    log.lock().unwrap().clear();
    (h, log)
}

fn lines(fake: &FakeSystem, size: egui::Vec2) -> (H, Log) {
    lines_at(fake, size, true, false)
}

/// Steps until the window stops asking to be drawn (the timeline asks once more for peaks it
/// asked for). While a take is live or something plays, the window redraws on a timer (the
/// playhead runs), so a few fixed steps are taken instead.
fn settle(h: &mut H) {
    if h.state().studio.is_live() || h.state().studio.edit.play.is_some() {
        h.run_steps(8);
        return;
    }
    for _ in 0..60 {
        h.step();
        if h.state().studio.edit.play.is_some() {
            h.run_steps(4);
            return;
        }
        if !h.ctx.has_requested_repaint() {
            return;
        }
    }
    panic!(
        "the window keeps asking to be drawn: {:?}",
        h.ctx.repaint_causes()
    );
}

fn click(h: &mut H, role: Role, label: &str) {
    h.get_by_role_and_label(role, label).click();
    settle(h);
}

/// The lines panel's rect.
fn panel(h: &H) -> egui::Rect {
    h.get_by_role_and_label(Role::Group, "Lines").rect()
}

/// Where a node is (scale 1), or `None` when it is clipped away.
fn bounds(n: &egui_kittest::Node<'_>) -> Option<egui::Rect> {
    n.accesskit_node().bounding_box().map(|r| {
        egui::Rect::from_min_max(
            egui::pos2(r.x0 as f32, r.y0 as f32),
            egui::pos2(r.x1 as f32, r.y1 as f32),
        )
    })
}

/// The labels of the rows the list shows now.
fn rows(h: &H) -> Vec<String> {
    let p = panel(h);
    h.query_all_by_role(Role::ListItem)
        .filter(|n| bounds(n).is_some_and(|r| p.contains_rect(r)))
        .filter_map(|n| n.accesskit_node().label())
        .collect()
}

/// The row of line `n` (1-based), by the start of its name.
fn row_label(h: &H, n: usize) -> String {
    let start = format!("Line {n},");
    rows(h)
        .into_iter()
        .find(|l| l.starts_with(&start))
        .unwrap_or_else(|| panic!("line {n} is not in the list: {:?}", rows(h)))
}

/// The first line in view that was read more than once.
fn several_in_view(h: &H) -> usize {
    (1..=rows(h).len())
        .find(|&n| group(h, n).takes.len() >= 2)
        .expect("a line read again in view")
}

fn open_line(h: &mut H, n: usize) {
    let label = row_label(h, n);
    click(h, Role::ListItem, &label);
}

/// Line `n`'s takes as the view holds them.
fn group(h: &H, n: usize) -> LineTakesGroup {
    h.state().studio.take.as_ref().unwrap().line_takes[n - 1].clone()
}

/// What line `n`'s row should say, from the take.
fn status(g: &LineTakesGroup) -> String {
    match g.takes.len() {
        0 => "missing".into(),
        1 => "1 take".into(),
        n => format!(
            "{n} takes, take {} chosen",
            g.takes.iter().find(|t| t.chosen).unwrap().take_no
        ),
    }
}

/// Raw frame `f` in edited time of the shown take.
fn edited(h: &H, f: u64) -> u64 {
    let cuts = &h.state().studio.take.as_ref().unwrap().edits.cuts;
    let mut spans: Vec<(u64, u64)> = cuts.iter().map(|c| (c.from, c.to)).collect();
    spans.sort_unstable();
    let mut cut = 0;
    let mut end = 0;
    for (a, b) in spans {
        let (a, b) = (a.max(end), b.max(end));
        if a >= f {
            break;
        }
        cut += b.min(f) - a;
        end = b;
    }
    f - cut
}

fn sent(log: &Log) -> Vec<Request> {
    log.lock().unwrap().clone()
}

fn repaint_delay(h: &H) -> Duration {
    h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

fn enabled(h: &H, label: &str) -> bool {
    !h.get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .is_disabled()
}

#[test]
fn each_line_says_missing_or_how_many_takes_and_which_is_chosen() {
    let fake = FakeSystem::new();
    let (h, _) = lines(&fake, vec2(1920.0, 1080.0));
    let s = &h.state().studio;
    assert_eq!(s.script.as_ref().unwrap().lines.len(), 140);
    assert!(
        s.layout.lines,
        "a wide window shows the panel beside the tracks"
    );
    let shown = rows(&h);
    assert!(shown.len() >= 12, "{shown:?}");
    let mut kinds = [false; 4];
    for n in 1..=12 {
        let g = group(&h, n);
        let label = row_label(&h, n);
        let want = format!("Line {n}, {}", status(&g));
        assert!(label.starts_with(&want), "{label} / {want}");
        assert!(label.ends_with(&g.text), "{label}");
        let chosen_first = g.takes.len() >= 2 && g.takes[0].chosen;
        kinds[match g.takes.len() {
            0 => 0,
            1 => 1,
            _ if chosen_first => 3,
            _ => 2,
        }] = true;
    }
    assert_eq!(
        kinds, [true; 4],
        "missing, one take, several, and a chosen earlier take"
    );
    // The prompter's line is marked.
    assert!(row_label(&h, 1).contains(", in the prompter"));
}

#[test]
fn the_filter_shows_the_missing_lines_or_the_lines_read_again() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    let all = h.state().studio.take.as_ref().unwrap().line_takes.clone();
    let missing = all.iter().filter(|g| g.takes.is_empty()).count();
    let several = all.iter().filter(|g| g.takes.len() >= 2).count();
    let radio = |h: &H, name: &str| {
        h.get_by_role_and_label(Role::RadioButton, name)
            .accesskit_node()
            .numeric_value()
    };
    assert_eq!(radio(&h, "All lines"), Some(140.0));
    assert_eq!(radio(&h, "Missing lines"), Some(missing as f64));
    assert_eq!(radio(&h, "Lines with several takes"), Some(several as f64));

    click(&mut h, Role::RadioButton, "Missing lines");
    let shown = rows(&h);
    assert_eq!(shown.len(), missing.min(shown.len()));
    assert!(
        !shown.is_empty() && shown.iter().all(|l| l.contains(", missing.")),
        "{shown:?}"
    );

    click(&mut h, Role::RadioButton, "Lines with several takes");
    let shown = rows(&h);
    assert!(
        !shown.is_empty() && shown.iter().all(|l| l.contains(" takes, take ")),
        "{shown:?}"
    );

    click(&mut h, Role::RadioButton, "All lines");
    assert!(rows(&h)[0].starts_with("Line 1,"));
    assert!(sent(&log).is_empty(), "filtering asks the service nothing");
}

#[test]
fn listen_plays_the_take_in_edited_time_and_stop_ends_it() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    // Line 12 comes after retakes that are cut, so its edited time is earlier than its raw time.
    open_line(&mut h, 12);
    h.get_by_role_and_label(Role::Group, "Takes of line 12");
    let t = group(&h, 12).takes[0].clone();
    let (from, to) = (edited(&h, t.from_frame), edited(&h, t.to_frame));
    assert!(from < t.from_frame, "cuts before it");
    log.lock().unwrap().clear();
    click(&mut h, Role::Button, "Listen to line 12, take 1");
    assert_eq!(
        sent(&log),
        vec![Request::StudioPlay {
            take: EPISODE.into(),
            from_frame: Some(from),
            to_frame: Some(to),
            speed: None,
            raw: false,
        }]
    );
    assert!(h.state().studio.lines_ui.playing.is_some());
    log.lock().unwrap().clear();
    click(&mut h, Role::Button, "Stop line 12, take 1");
    assert_eq!(sent(&log), vec![Request::StudioPlayStop]);
    assert!(h.state().studio.lines_ui.playing.is_none());
    assert!(enabled(&h, "Listen to line 12, take 1"));

    // A take that is not chosen is cut, and Listen plays it in raw recording time.
    let n = (1..=20).find(|&n| group(&h, n).takes.len() >= 2).unwrap();
    open_line(&mut h, n);
    let g = group(&h, n);
    let cut_take = g.takes.iter().find(|t| !t.chosen).unwrap().clone();
    let kept = g.takes.iter().find(|t| t.chosen).unwrap().take_no;
    assert!(enabled(
        &h,
        &format!("Listen to line {n}, take {}", cut_take.take_no)
    ));
    assert!(enabled(&h, &format!("Listen to line {n}, take {kept}")));
    log.lock().unwrap().clear();
    click(
        &mut h,
        Role::Button,
        &format!("Listen to line {n}, take {}", cut_take.take_no),
    );
    assert_eq!(
        sent(&log),
        vec![Request::StudioPlay {
            take: EPISODE.into(),
            from_frame: Some(cut_take.from_frame),
            to_frame: Some(cut_take.to_frame),
            speed: None,
            raw: true,
        }]
    );
    click(
        &mut h,
        Role::Button,
        &format!("Stop line {n}, take {}", cut_take.take_no),
    );
}

#[test]
fn use_this_take_is_one_request_and_one_step() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    let n = (1..=40).find(|&n| group(&h, n).takes.len() == 3).unwrap();
    open_line(&mut h, n);
    let g = group(&h, n);
    assert!(g.takes[2].chosen, "the last is chosen by default");
    assert!(
        !enabled(&h, &format!("Use take 3 for line {n}")),
        "it is in use"
    );
    assert!(
        enabled(&h, &format!("Listen to line {n}, take 1")),
        "cut take 1 can be auditioned in raw time"
    );
    let version = h.state().studio.take.as_ref().unwrap().edits.version;
    log.lock().unwrap().clear();

    click(&mut h, Role::Button, &format!("Use take 1 for line {n}"));
    let asked: Vec<Request> = sent(&log)
        .into_iter()
        .filter(|r| matches!(r, Request::StudioSelectLineTake { .. }))
        .collect();
    assert_eq!(
        asked,
        vec![Request::StudioSelectLineTake {
            take: EPISODE.into(),
            line: g.line_id.clone(),
            take_no: 1,
            by: nv_ipc::StudioCaller::User,
            expect_version: Some(version),
        }],
        "one request"
    );
    assert!(
        matches!(sent(&log)[0], Request::StudioSelectLineTake { .. }),
        "and first"
    );
    let s = &h.state().studio;
    assert_eq!(
        s.take.as_ref().unwrap().edits.version,
        version + 1,
        "one step"
    );
    assert!(group(&h, n).takes[0].chosen);
    assert!(row_label(&h, n).starts_with(&format!("Line {n}, 3 takes, take 1 chosen")));
    assert!(!enabled(&h, &format!("Use take 1 for line {n}")));
    assert!(
        enabled(&h, &format!("Listen to line {n}, take 1")),
        "take 1 is back"
    );
    assert!(
        enabled(&h, &format!("Listen to line {n}, take 3")),
        "take 3 is cut now and still playable in raw time"
    );
    // And it can be undone like any edit.
    h.state_mut().studio_act(StudioAction::Undo);
    settle(&mut h);
    assert_eq!(
        h.state().studio.take.as_ref().unwrap().edits.version,
        version + 2
    );
}

#[test]
fn show_in_timeline_moves_the_playhead_and_zooms_to_the_take() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    let whole = h.state().studio.timeline.window();
    open_line(&mut h, 6);
    let t = group(&h, 6).takes[1].clone();
    click(&mut h, Role::Button, "Show line 6, take 2 in the timeline");
    let tl = &h.state().studio.timeline;
    assert_eq!(tl.playhead, t.from_frame);
    assert!(!tl.edited, "this take is cut away: Original has it");
    let (a, b) = (t.from_frame as f64, t.to_frame as f64);
    assert!(
        tl.start <= a && b <= tl.start + tl.window(),
        "the take is in view"
    );
    assert!(
        tl.window() < whole / 100.0,
        "zoomed to it: {} of {whole}",
        tl.window()
    );
    assert!(
        sent(&log)
            .iter()
            .all(|r| matches!(r, Request::StudioGetWaveform { .. })),
        "only the peaks the timeline wants: {:?}",
        sent(&log)
    );
}

#[test]
fn record_missing_lines_puts_the_prompter_on_the_first_one() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    let first = h
        .state()
        .studio
        .take
        .as_ref()
        .unwrap()
        .line_takes
        .iter()
        .position(|g| g.takes.is_empty())
        .unwrap();
    click(&mut h, Role::Button, "Record missing lines");
    let s = &h.state().studio;
    assert_eq!(s.prompter.line_index, first);
    assert!(s.layout.prompter, "the prompter shows");
    let asked = sent(&log);
    assert!(
        matches!(
            asked[0],
            Request::StudioPrompterSet {
                line: Some(l),
                missing_only: Some(true),
                ..
            } if l == first
        ),
        "{asked:?}"
    );
    assert!(s.prompter.missing_only);
    assert!(
        h.query_all_by_label_contains(&format!(
            "skips recorded lines, starting at line {}",
            first + 1
        ))
        .next()
        .is_none(),
        "the note is painted, not a second name"
    );
    assert!(row_label(&h, first + 1).contains(", in the prompter"));

    // While a take is open the prompter keeps its line: the button says so.
    pick(&mut h, Role::Button, "Record");
    assert_eq!(h.state().studio.status.state, T::Recording);
    assert!(!enabled(&h, "Show all lines"));
}

#[test]
fn without_a_script_the_panel_says_how_to_load_one() {
    let fake = FakeSystem::new();
    let (mut h, _) = lines_at(&fake, vec2(1280.0, 720.0), false, false);
    {
        let s = &mut h.state_mut().studio;
        s.script = None;
        s.take.as_mut().unwrap().line_takes.clear();
    }
    settle(&mut h);
    let p = panel(&h);
    assert!(
        h.get_by_label("Load a script to see takes per line")
            .rect()
            .intersects(p)
    );
    click(&mut h, Role::Button, "Load a script\u{2026}");
    h.run_steps(12);
    assert!(h.state().studio.layout.prompter, "the prompter shows");
    assert!(
        h.state().studio.prompter_ui.browsing(),
        "with its Load script"
    );
    h.state_mut().studio.prompter_ui.close_browser(None);
    h.run_steps(12);

    // A wide window keeps the room for the tracks.
    h.set_size(vec2(1920.0, 1080.0));
    h.run_steps(4);
    assert!(h.query_by_role_and_label(Role::Group, "Lines").is_none());

    // Takes per line without a script: listed by their own text.
    let g = LineTakesGroup {
        line_id: "L-003".into(),
        line_index: 3,
        text: "An old line read once.".into(),
        takes: vec![nv_ipc::LineTake {
            take_no: 1,
            from_frame: 48_000,
            to_frame: 96_000,
            duration_secs: 1.0,
            chosen: true,
        }],
    };
    h.state_mut().studio.take.as_mut().unwrap().line_takes = vec![g];
    h.run_steps(4);
    assert_eq!(
        rows(&h),
        vec!["Line 4, 1 take. An old line read once.".to_owned()]
    );
}

#[test]
fn the_lines_work_with_the_keyboard_alone() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    let row = row_label(&h, 1);
    h.get_by_role_and_label(Role::ListItem, &row).focus();
    settle(&mut h);
    for _ in 0..2 {
        h.key_press(Key::ArrowDown);
        settle(&mut h);
    }
    let s = &h.state().studio;
    assert_eq!(
        s.lines_ui.selected.as_deref(),
        Some("L-002"),
        "down twice: line 3"
    );
    assert!(
        h.get_by_role_and_label(Role::ListItem, &row_label(&h, 3))
            .is_focused()
    );
    h.key_press(Key::ArrowUp);
    settle(&mut h);
    assert_eq!(h.state().studio.lines_ui.selected.as_deref(), Some("L-001"));
    // Down through the whole list scrolls it along.
    for _ in 0..30 {
        h.key_press(Key::ArrowDown);
        h.step();
    }
    settle(&mut h);
    assert_eq!(h.state().studio.lines_ui.selected.as_deref(), Some("L-031"));
    assert!(
        h.get_by_role_and_label(Role::ListItem, &row_label(&h, 32))
            .is_focused()
    );

    // Enter opens the line and puts the keyboard on its chosen take.
    h.key_press(Key::Enter);
    settle(&mut h);
    let g = group(&h, 32);
    let chosen = g.takes.iter().find(|t| t.chosen).unwrap().take_no;
    let listen = format!("Listen to line 32, take {chosen}");
    assert!(h.get_by_role_and_label(Role::Button, &listen).is_focused());
    log.lock().unwrap().clear();
    h.key_press(Key::Enter);
    settle(&mut h);
    assert!(
        matches!(sent(&log).first(), Some(Request::StudioPlay { .. })),
        "Enter listens: {:?}",
        sent(&log)
    );
    // Esc goes back to the line.
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(
        h.get_by_role_and_label(Role::ListItem, &row_label(&h, 32))
            .is_focused()
    );

    // A short panel shows the takes in the list's place, with the way back.
    let (mut h, _) = lines(&fake, vec2(1280.0, 720.0));
    h.get_by_role_and_label(Role::ListItem, &row_label(&h, 1))
        .focus();
    settle(&mut h);
    h.key_press(Key::Enter);
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Back to all lines");
    assert!(rows(&h).is_empty(), "the takes in the list's place");
    h.key_press(Key::Escape);
    settle(&mut h);
    assert!(
        h.get_by_role_and_label(Role::ListItem, &row_label(&h, 1))
            .is_focused()
    );
}

#[test]
fn every_name_in_the_panel_is_unique_in_the_window() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let (mut h, _) = lines(&fake, size);
        let n = several_in_view(&h);
        open_line(&mut h, n);
        let p = panel(&h);
        let mut checked = 0;
        for node in h
            .get_by_role_and_label(Role::Group, "Lines")
            .children_recursive()
        {
            let a = node.accesskit_node();
            let Some(label) = a.label() else { continue };
            if !bounds(&node).is_some_and(|r| p.contains_rect(r)) || label == "Close" {
                continue;
            }
            let same = h.query_all_by_role_and_label(a.role(), &label).count();
            assert_eq!(
                same,
                1,
                "{size:?}: {:?} {label:?} is there {same} times",
                a.role()
            );
            checked += 1;
        }
        assert!(checked >= 5, "{size:?}: only {checked} names");
    }
}

#[test]
fn the_takes_are_read_again_after_a_take() {
    let fake = FakeSystem::new();
    let (mut h, log) = lines(&fake, vec2(1920.0, 1080.0));
    pick(&mut h, Role::Button, "Record");
    settle(&mut h);
    assert_eq!(h.state().studio.status.state, T::Recording);
    log.lock().unwrap().clear();
    pick(&mut h, Role::Button, "Stop recording");
    settle(&mut h);
    let take = h.state().studio.shown_take().unwrap().to_owned();
    assert!(
        sent(&log).contains(&Request::StudioListLineTakes { take }),
        "{:?}",
        sent(&log)
    );
}

#[test]
fn nothing_draws_while_idle_with_the_lines_open() {
    let fake = FakeSystem::new();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let (mut h, _) = lines(&fake, size);
        open_line(&mut h, 2);
        click(&mut h, Role::Button, "Listen to line 2, take 1");
        // While it plays the playhead runs; idle starts when it stops.
        click(&mut h, Role::Button, "Stop line 2, take 1");
        click(&mut h, Role::Button, "Show line 2, take 1 in the timeline");
        h.run();
        h.step();
        assert_eq!(repaint_delay(&h), Duration::MAX, "{size:?}");
        assert!(!h.ctx.has_requested_repaint(), "{size:?}");
    }
}

#[test]
fn the_panel_stays_inside_its_region() {
    let fake = FakeSystem::new();
    for size in [
        vec2(640.0, 440.0),
        vec2(1280.0, 720.0),
        vec2(1920.0, 1080.0),
    ] {
        let (mut h, _) = lines(&fake, size);
        let n = several_in_view(&h);
        open_line(&mut h, n);
        let p = panel(&h);
        for node in h
            .get_by_role_and_label(Role::Group, "Lines")
            .children_recursive()
        {
            let Some(r) = bounds(&node) else { continue };
            // Rows and cards scrolled out of the list are clipped, not drawn outside.
            if r.is_positive() && node.accesskit_node().role() == Role::Button {
                assert!(
                    p.expand(0.5).contains_rect(r) || !p.intersects(r),
                    "{size:?}: {:?} at {r:?} leaves {p:?}",
                    node.accesskit_node().label()
                );
            }
        }
    }
}

#[test]
fn snapshots_of_the_lines_when_asked() {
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
        let tag = format!("{}x{}", size.x, size.y);
        let save = |h: &mut H, name: &str| {
            let img = h.render().expect("render with wgpu");
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(format!("{name}-{tag}.png")))
                .unwrap();
        };
        let (mut h, _) = lines_at(&fake, size, true, true);
        save(&mut h, "lines");
        let n = several_in_view(&h);
        open_line(&mut h, n);
        let chosen = group(&h, n)
            .takes
            .iter()
            .find(|t| t.chosen)
            .unwrap()
            .take_no;
        click(
            &mut h,
            Role::Button,
            &format!("Show line {n}, take {chosen} in the timeline"),
        );
        settle(&mut h);
        click(
            &mut h,
            Role::Button,
            &format!("Listen to line {n}, take {chosen}"),
        );
        save(&mut h, "lines-takes");
        if h.query_by_role_and_label(Role::Button, "Back to all lines")
            .is_some()
        {
            click(&mut h, Role::Button, "Back to all lines");
        }
        click(&mut h, Role::RadioButton, "Missing lines");
        save(&mut h, "lines-missing");

        let (mut h, _) = lines_at(&fake, size, false, true);
        {
            let s = &mut h.state_mut().studio;
            s.script = None;
            s.take.as_mut().unwrap().line_takes.clear();
        }
        settle(&mut h);
        if h.query_by_role_and_label(Role::Group, "Lines").is_some() {
            save(&mut h, "lines-empty");
        }
    }
}

/// The takes left after a line was read again go in one step, from the panel or the export dialog,
/// and then neither offers it.
#[test]
fn the_unused_takes_are_cut_in_one_step() {
    for from_export in [false, true] {
        let fake = FakeSystem::new();
        let (mut h, log) = lines(&fake, vec2(1280.0, 900.0));
        let take = h.state_mut().studio.take.as_mut().unwrap();
        take.edits.cuts.retain(|c| c.why != "retake");
        let unused = nv_ipc::UnusedTakes::of(take);
        assert!(unused.takes > 5);
        settle(&mut h);
        if from_export {
            // The drawer lies over the button.
            h.state_mut().studio.layout.lines_drawer = false;
            h.run();
            pick(&mut h, Role::Button, "Export\u{2026}");
            // The dialog grows to its height over the first frames.
            h.run_steps(20);
        }
        pick(&mut h, Role::Button, &unused.label());
        settle(&mut h);
        let sent = sent(&log);
        let mut steps = sent.iter().filter_map(|r| match r {
            Request::StudioEditApply { ops, label, .. } => Some((ops.clone(), label.clone())),
            _ => None,
        });
        assert_eq!(steps.next(), Some((unused.ops(), unused.label())));
        assert_eq!(steps.next(), None);
        let take = h.state().studio.take.as_ref().unwrap();
        assert_eq!(nv_ipc::UnusedTakes::of(take).takes, 0);
        assert_eq!(h.query_all_by_label(&unused.label()).count(), 0);
    }
}
