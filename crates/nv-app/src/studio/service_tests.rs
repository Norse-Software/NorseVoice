//! The real studio view against the real service: what a person does, in the order they do it.
//!
//! The view's own tests hand it finished answers, and the service's tests never see the view, so a
//! view that is never told about a change passes both. Here [`StudioView`] talks to a
//! `norse-voiced` started for the test, with the fake audio engine: events go into
//! [`StudioView::on_event`], answers into [`StudioView::apply`], and whatever they ask for is sent,
//! as the app does. Nothing is drawn and no real audio device is touched.

use super::edit::{CHANGED, EditCmd};
use super::state::Selection;
use super::waveform::Axis;
use super::{StudioAction, StudioView};
use nv_ipc::{
    Client, Event, EventsStop, Request, Response, StudioCaller, StudioEditOp, StudioTransportState,
};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const RATE: u64 = 48_000;

/// A built program next to the test executable, or `None` after saying why the test is skipped
/// (`NV_IT_REQUIRE` makes that a failure, as in `nv-it`).
pub(crate) fn binary(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("NV_BIN_DIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Ok(exe) = std::env::current_exe() {
        for d in exe.ancestors().skip(1) {
            dirs.extend([d.to_path_buf(), d.join("debug"), d.join("release")]);
        }
    }
    let found = dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file());
    if found.is_none() {
        let msg = format!("{name} was not found; build it first: cargo build --workspace --bins");
        assert!(std::env::var_os("NV_IT_REQUIRE").is_none(), "{msg}");
        eprintln!("SKIPPED: {msg}");
    }
    found
}

pub(crate) struct Folder(pub(crate) PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A studio window without the window. Fields drop in order: the stream, the service, the folder.
struct Window {
    view: StudioView,
    client: Client,
    events: Receiver<Event>,
    _stop: EventsStop,
    _service: Service,
    _folder: Folder,
    began: Instant,
    /// What the service refused, in its words.
    refused: Vec<String>,
}

impl Window {
    fn open() -> Option<Window> {
        let (service, folder, socket) = serve()?;
        let mut stream = Client::connect_to(&socket, "window-events")
            .unwrap()
            .into_events()
            .unwrap();
        let stop = stream.stopper().unwrap();
        let (tx, events) = channel();
        std::thread::spawn(move || {
            while let Ok(Some(e)) = stream.next_event() {
                if tx.send(e).is_err() {
                    break;
                }
            }
        });
        let mut w = Window {
            view: StudioView::default(),
            client: Client::connect_to(&socket, "window").unwrap(),
            events,
            _stop: stop,
            _service: service,
            _folder: folder,
            began: Instant::now(),
            refused: Vec::new(),
        };
        w.act(StudioAction::Refresh);
        Some(w)
    }

    fn now(&self) -> f64 {
        self.began.elapsed().as_secs_f64()
    }

    /// Sends requests, and whatever their answers ask for.
    fn send(&mut self, first: Vec<Request>) {
        let mut queue = std::collections::VecDeque::from(first);
        while let Some(r) = queue.pop_front() {
            let answer = self.client.call(&r).unwrap();
            if let Response::Error { message } = &answer {
                self.refused.push(message.clone());
            }
            let now = self.now();
            queue.extend(self.view.apply(answer, now));
        }
    }

    /// The person presses something.
    fn act(&mut self, action: StudioAction) {
        let requests = self.view.requests_for(action);
        self.send(requests);
    }

    /// Takes in events until `done`, or panics with `what` after `limit` seconds.
    fn until(&mut self, what: &str, limit: u64, mut done: impl FnMut(&StudioView) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(limit);
        while !done(&self.view) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            if let Ok(e) = self.events.recv_timeout(Duration::from_millis(20)) {
                let now = self.now();
                let requests = self.view.on_event(e, now);
                self.send(requests);
            }
        }
    }

    /// Takes in what is already on its way: until it is quiet, or two seconds where the service
    /// keeps talking (a paused take still has a clock and meters).
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let Ok(e) = self.events.recv_timeout(Duration::from_millis(300)) else {
                return;
            };
            let now = self.now();
            let requests = self.view.on_event(e, now);
            self.send(requests);
        }
    }

    /// Records with a count-in until `secs` are on disk.
    fn record(&mut self, count_in: f32, secs: f64) {
        self.act(StudioAction::Record {
            name: None,
            count_in_secs: Some(count_in),
        });
        assert!(self.refused.is_empty(), "{:?}", self.refused);
        self.until("recording", 15, |v| {
            v.status.state == StudioTransportState::Recording
        });
        let from = Instant::now();
        while from.elapsed().as_secs_f64() < secs {
            if let Ok(e) = self.events.recv_timeout(Duration::from_millis(20)) {
                let now = self.now();
                let requests = self.view.on_event(e, now);
                self.send(requests);
            }
        }
    }

    /// The cuts the window knows of, checked against the service's own.
    fn cuts(&mut self) -> Vec<(u64, u64, String)> {
        let shown = self.view.take.clone().expect("a take is shown");
        let Response::StudioTake { take } = self
            .client
            .call(&Request::StudioGetTake {
                take: shown.summary.id.clone(),
            })
            .unwrap()
        else {
            panic!("the service has no such take");
        };
        assert_eq!(shown.edits.version, take.edits.version, "edit list version");
        assert_eq!(shown.edits.cuts, take.edits.cuts, "cuts");
        shown
            .edits
            .cuts
            .iter()
            .map(|c| (c.from, c.to, c.why.clone()))
            .collect()
    }
}

/// A `norse-voiced` of its own with the fake audio engine, its folder and its socket. `None` when the
/// programs are not built.
pub(crate) fn serve() -> Option<(Service, Folder, PathBuf)> {
    serve_with("")
}

/// [`serve`] with `config` as the service's `config.toml`.
pub(crate) fn serve_with(config: &str) -> Option<(Service, Folder, PathBuf)> {
    static N: AtomicU32 = AtomicU32::new(0);
    let (daemon, engine) = (binary("norse-voiced")?, binary("norse-voice-engine")?);
    let dir = std::env::temp_dir().join(format!(
        "nv-win-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let folder = Folder(dir.clone());
    for sub in ["run", "config", "state", "cache", "data", "music", "usb"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
    if !config.is_empty() {
        fs::create_dir_all(dir.join("config/norse-voice")).unwrap();
        fs::write(dir.join("config/norse-voice/config.toml"), config).unwrap();
    }
    let socket = dir.join("run/daemon.sock");
    let mut service = Service(start(&daemon, &engine, &dir, &socket));
    let deadline = Instant::now() + Duration::from_secs(20);
    while Client::connect_to(&socket, "probe").is_err() {
        if let Some(status) = service.0.try_wait().unwrap() {
            panic!("norse-voiced exited early: {status}");
        }
        assert!(Instant::now() < deadline, "norse-voiced did not answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    Some((service, folder, socket))
}

fn start(daemon: &Path, engine: &Path, dir: &Path, socket: &Path) -> Child {
    Command::new(daemon)
        .args(["--sim", "podmic-usb", "--no-hardware", "--socket"])
        .arg(socket)
        .arg("--usb-root")
        .arg(dir.join("usb"))
        .arg("--engine")
        .arg(engine)
        .args(
            [
                "--audio-fake",
                "signal=sine,level=-20,channels=2,layout=merged",
            ]
            .map(OsStr::new),
        )
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_MUSIC_DIR", dir.join("music"))
        .env("HOME", dir)
        .env("NV_TRASH_NO_MOUNT", "1")
        .env("NV_LOGIND_BUS", "off")
        .env_remove("RUSTGUARD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start norse-voiced")
}

/// A case from real use, 14 Dec 2026: record with a count-in, stop, play, cut. The window never learned of
/// the count-in's cut, so the playhead ran short by its length and the first cut was refused.
#[test]
fn after_a_count_in_the_playhead_reaches_the_end_and_the_first_cut_works() {
    let Some(mut w) = Window::open() else { return };
    w.record(1.0, 2.0);
    w.act(StudioAction::Stop);
    w.settle();
    assert_eq!(w.cuts(), [(0, RATE, "handle".to_owned())]);

    let end = w.view.take.as_ref().unwrap().summary.frames;
    w.view.timeline.playhead = 0;
    w.act(StudioAction::EditCmd(EditCmd::PlayStop));
    let mut furthest = 0;
    w.until("playback to end", 15, |v| {
        furthest = furthest.max(v.timeline.playhead);
        v.edit.play.is_none()
    });
    furthest = furthest.max(w.view.timeline.playhead);
    assert!(
        furthest + RATE / 4 >= end,
        "the playhead stopped at {furthest} of {end}"
    );

    w.view.selection = Some(Selection {
        from: RATE + RATE / 2,
        to: 2 * RATE,
        track: None,
        anchor: RATE + RATE / 2,
    });
    w.act(StudioAction::EditCmd(EditCmd::Cut));
    w.settle();
    assert!(w.refused.is_empty(), "{:?}", w.refused);
    assert_eq!(w.cuts().len(), 2);
}

/// A recording started somewhere else (the command line, a script) with microphones the window has
/// not used: their strips are in the mixer at once, without leaving the tab and coming back.
#[test]
fn a_recording_started_elsewhere_shows_the_strips_of_its_microphones() {
    let Some(mut w) = Window::open() else { return };
    w.settle();
    let strips = |v: &StudioView| -> Vec<String> {
        let all = v.mixer.channels.iter();
        all.map(|c| c.channel.clone()).collect()
    };
    assert!(!strips(&w.view).iter().any(|c| c.starts_with("pw:")));

    // Straight to the service, past the view: this is what the command line does.
    // `fake-mic` is the one source the fake engine has.
    let sources = vec!["pw:fake-mic".to_owned()];
    let answer = w.client.call(&Request::StudioStart {
        name: None,
        sources: sources.clone(),
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    });
    assert!(
        matches!(answer, Ok(Response::StudioTransport { .. })),
        "{answer:?}"
    );
    w.until("the strip of the microphone", 10, |v| {
        let strips = strips(v);
        sources.iter().all(|s| strips.contains(s))
    });

    // The news that comes while it records asks for nothing more.
    let status = w.view.status.clone();
    let now = w.now();
    let again = w.view.on_event(
        Event::StudioTransportChanged {
            status: Box::new(status),
        },
        now,
    );
    assert!(!again.contains(&Request::StudioMixerGet), "{again:?}");
    w.act(StudioAction::Stop);
}

/// A pause settles the count-in too, and editing is allowed while paused.
#[test]
fn a_pause_shows_the_count_in_cut_and_the_first_cut_works() {
    let Some(mut w) = Window::open() else { return };
    w.record(1.0, 2.0);
    w.act(StudioAction::Pause);
    w.settle();
    assert_eq!(w.cuts(), [(0, RATE, "handle".to_owned())]);
    w.view.selection = Some(Selection {
        from: RATE + RATE / 2,
        to: 2 * RATE,
        track: None,
        anchor: RATE + RATE / 2,
    });
    w.act(StudioAction::EditCmd(EditCmd::Cut));
    w.settle();
    assert!(w.refused.is_empty(), "{:?}", w.refused);
    assert_eq!(w.cuts().len(), 2);
}

/// What the Edited view draws of the shown take, as far as it is one axis.
fn heard(w: &Window) -> Axis {
    let take = w.view.take.as_ref().expect("a take is shown");
    assert!(w.view.timeline.edited, "Edited is how a take opens");
    Axis::for_take(&take.edits, take.summary.frames, true)
}

/// A cut takes the sound out of the drawing at once, the playhead is at the seam, and what is
/// played across the seam is the sound on both sides of it. Undo brings it back.
#[test]
fn a_cut_is_gone_in_the_view_and_in_what_plays_until_it_is_undone() {
    let Some(mut w) = Window::open() else { return };
    w.record(1.0, 2.0);
    w.act(StudioAction::Stop);
    w.settle();
    let whole = heard(&w).len();
    assert_eq!(whole, w.view.take.as_ref().unwrap().summary.frames - RATE);

    w.view.selection = Selection::span(RATE + RATE / 2, 2 * RATE, None);
    w.act(StudioAction::EditCmd(EditCmd::Cut));
    w.settle();
    let axis = heard(&w);
    assert_eq!(axis.len(), whole - RATE / 2);
    assert_eq!(axis.seams(), [0.0, (RATE / 2) as f64]);
    assert_eq!(
        axis.to_axis(w.view.timeline.playhead as f64),
        (RATE / 2) as f64
    );
    assert_eq!(w.view.edit.note.as_deref(), Some("Cut 0.50 s"));
    let take = w.view.take.clone().unwrap();
    assert_eq!(take.edits.edited_frames, axis.len(), "the service agrees");

    // From the start over the seam: never a frame of the cut.
    w.view.timeline.playhead = 0;
    w.act(StudioAction::EditCmd(EditCmd::PlayStop));
    let cuts: Vec<(u64, u64)> = take.edits.cuts.iter().map(|c| (c.from, c.to)).collect();
    let mut past = false;
    w.until("playback past the seam", 15, |v| {
        let at = v.timeline.playhead;
        past |= at >= 2 * RATE;
        let moved = v.edit.play.is_some() && at > 0;
        assert!(
            !moved || cuts.iter().all(|&(a, b)| at < a || at >= b),
            "{at} is cut"
        );
        past || v.edit.play.is_none()
    });

    w.act(StudioAction::EditCmd(EditCmd::Stop));
    w.act(StudioAction::EditCmd(EditCmd::Undo));
    w.settle();
    assert!(w.refused.is_empty(), "{:?}", w.refused);
    assert_eq!(heard(&w).len(), whole);
}

/// A cut the service refuses is said as a warning, and the selection is still there.
#[test]
fn a_cut_the_service_refuses_is_said_and_can_be_tried_again() {
    let Some(mut w) = Window::open() else { return };
    w.record(1.0, 2.0);
    w.act(StudioAction::Stop);
    w.settle();
    // Someone else edits, and this window has not heard of it yet.
    let id = w.view.take.as_ref().unwrap().summary.id.clone();
    let other = Request::StudioEditApply {
        take: id,
        ops: vec![StudioEditOp::Split {
            at: 2 * RATE,
            name: "Part 2".into(),
        }],
        by: StudioCaller::User,
        label: "Split".into(),
        expect_version: None,
    };
    assert!(matches!(
        w.client.call(&other).unwrap(),
        Response::StudioEditApplied { .. }
    ));
    let sel = Selection::span(RATE + RATE / 2, 2 * RATE, None);
    w.view.selection = sel.clone();
    w.act(StudioAction::EditCmd(EditCmd::Cut));
    assert_eq!(w.refused.len(), 1);
    assert!(w.view.edit.note_warn, "said, and as a warning");
    assert_eq!(w.view.edit.note.as_deref(), Some(CHANGED));
    assert_eq!(w.view.selection, sel);
    w.settle();
    w.act(StudioAction::EditCmd(EditCmd::Cut));
    w.settle();
    assert_eq!(w.refused.len(), 1, "the second try works");
    assert_eq!(w.cuts().len(), 2);
}

/// Stop during the count-in: what the transport says about it is true.
#[test]
fn a_take_stopped_in_the_count_in_is_kept_and_all_of_it_is_cut() {
    let Some(mut w) = Window::open() else { return };
    w.act(StudioAction::Record {
        name: None,
        count_in_secs: Some(5.0),
    });
    w.until("the count-in", 15, |v| {
        v.status.state == StudioTransportState::CountIn && v.status.position_frames > 0
    });
    assert!(w.view.status.count_in_left_secs.is_some());
    w.act(StudioAction::Stop);
    w.settle();
    assert!(w.refused.is_empty(), "{:?}", w.refused);
    let take = w.view.take.as_ref().expect("the take is shown");
    assert!(take.summary.frames > 0);
    assert_eq!(take.early_speech, None, "a steady tone is not speech");
    assert_eq!(heard(&w).len(), 0);
}
