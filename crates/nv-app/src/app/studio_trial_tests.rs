//! The whole window against the real service: what a person does in the studio, with the mouse and
//! the keys, while `norse-voiced` records the fake engine's tone and plays, cuts and exports it.
//!
//! The other window tests answer from the demo, and `studio/service_tests.rs` has the service but
//! no window. Between them lies what only a drawn frame does (the playhead that runs, a take that
//! starts over, a refusal that is said), so here both are real. Time is the wall's. No sound card
//! and no display is touched.

use super::*;
use crate::backend::{MeterStream, refused};
use crate::studio::edit::EditCmd;
use crate::studio::service_tests::{Folder, Service, binary, serve};
use crate::studio::state::Selection;
use crate::studio::waveform::Axis;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use nv_ipc::{
    Client, EventsStop, ExportFormatSpec, ExportJobState, ExportTrackSelection, ExportWhat,
    PlaybackState, PlaybackStatus, StudioCaller, StudioEditOp, StudioTakeDetail,
    StudioTransportState as T,
};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u64 = 48_000;
/// Frames on each side of a seam that the blend of a cut (10 ms) touches.
const BLEND: u64 = 480;

/// The service as the window has it, and what went over the line.
struct Line {
    socket: PathBuf,
    client: Option<Client>,
    events: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    stop: Option<EventsStop>,
    heard: Arc<Mutex<Heard>>,
}

#[derive(Default)]
struct Heard {
    /// What the service refused, in its words.
    refused: Vec<String>,
    /// The last thing it said about playback, and when.
    playback: Option<(PlaybackState, Instant)>,
    /// Events held back, to be late on purpose.
    hold: bool,
}

impl Backend for Line {
    fn mode(&self) -> Mode {
        Mode::Service
    }

    fn connect(&mut self) -> Result<(), BackendError> {
        let mut stream = Client::connect_to(&self.socket, "trial-events")
            .unwrap()
            .into_events()
            .unwrap();
        self.stop = Some(stream.stopper().unwrap());
        self.client = Some(Client::connect_to(&self.socket, "trial").unwrap());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            while let Ok(Some(e)) = stream.next_event() {
                if tx.send(e).is_err() {
                    break;
                }
            }
        });
        Ok(())
    }

    fn call(&mut self, req: Request) -> Result<Response, BackendError> {
        let answer = refused(self.client.as_mut().unwrap().call(&req).unwrap());
        let mut heard = self.heard.lock().unwrap();
        match &answer {
            Err(e) => heard.refused.push(format!("{req:?}: {e}")),
            Ok(Response::PlaybackState { state }) => {
                heard.playback = Some((state.clone(), Instant::now()));
            }
            Ok(_) => {}
        }
        answer
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        let mut heard = self.heard.lock().unwrap();
        if heard.hold {
            return Vec::new();
        }
        let new: Vec<Event> = self.events.try_iter().collect();
        for e in &new {
            if let Event::PlaybackState { state } = e {
                heard.playback = Some((PlaybackState::clone(state), Instant::now()));
            }
        }
        new.into_iter().map(Incoming::Event).collect()
    }

    fn meters(&mut self, _stream: Option<MeterStream>) {}
}

/// A person at the window. Fields drop in order: the window, the service, the folder.
struct Person {
    h: Harness<'static, NorseVoiceApp>,
    heard: Arc<Mutex<Heard>>,
    /// Another program at the same service (the assistant, the command line).
    other: Client,
    _service: Service,
    _folder: Folder,
    began: Instant,
}

impl Person {
    /// The studio tab, as it opens; `None` when the programs are not built.
    fn sits_down() -> Option<Person> {
        Person::at(vec2(1280.0, 720.0))
    }

    fn at(size: egui::Vec2) -> Option<Person> {
        let (service, folder, socket) = serve()?;
        let other = Client::connect_to(&socket, "other").unwrap();
        let heard: Arc<Mutex<Heard>> = Arc::default();
        let (tx, events) = mpsc::channel();
        let line = Line {
            socket,
            client: None,
            events,
            tx,
            stop: None,
            heard: heard.clone(),
        };
        let b = Harness::builder().with_size(size);
        let b = if std::env::var_os("NV_SNAPSHOT_DIR").is_some() {
            b.wgpu()
        } else {
            b
        };
        let h = b.build_eframe(move |cc| NorseVoiceApp::new(&cc.egui_ctx, Box::new(line), None));
        let mut p = Person {
            h,
            heard,
            other,
            _service: service,
            _folder: folder,
            began: Instant::now(),
        };
        p.frames(2);
        p.press_role(Role::Tab, "Recording studio");
        Some(p)
    }

    fn studio(&self) -> &StudioView {
        &self.h.state().studio
    }

    fn take(&self) -> &StudioTakeDetail {
        self.studio().take.as_ref().expect("a take is shown")
    }

    /// One frame, at the wall's time.
    fn frame(&mut self) {
        self.h.input_mut().time = Some(self.began.elapsed().as_secs_f64());
        self.h.step();
    }

    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.frame();
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    /// Draws until `done`, or panics with `what` after `limit` seconds.
    fn until(&mut self, what: &str, limit: u64, mut done: impl FnMut(&mut Person) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(limit);
        loop {
            self.frames(1);
            if done(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {what}; refused {:?}; {:?}",
                self.heard.lock().unwrap().refused,
                self.studio().status
            );
        }
    }

    fn press_role(&mut self, role: Role, label: &str) {
        self.h.get_by_role_and_label(role, label).click();
        self.frames(3);
    }

    fn press(&mut self, label: &str) {
        self.press_role(Role::Button, label);
    }

    fn key(&mut self, mods: Modifiers, key: Key) {
        self.h.key_press_modifiers(mods, key);
        self.frames(2);
    }

    /// What is on its way arrives: until the window's edits are the service's.
    fn in_step(&mut self) {
        let id = self.take().summary.id.clone();
        let theirs = self.service_take(&id);
        self.until("the window to know the edits", 5, |p| {
            p.take().edits == theirs.edits
        });
        self.said_nothing_wrong();
    }

    fn said_nothing_wrong(&self) {
        let refused = &self.heard.lock().unwrap().refused;
        assert!(refused.is_empty(), "{refused:?}");
    }

    fn ask(&mut self, r: Request) -> Response {
        self.other.call(&r).unwrap()
    }

    fn service_take(&mut self, id: &str) -> StudioTakeDetail {
        match self.ask(Request::StudioGetTake { take: id.into() }) {
            Response::StudioTake { take } => take,
            other => panic!("no take: {other:?}"),
        }
    }

    /// Records with the Record button until `frames` are there, and stops.
    fn records(&mut self, count_in: bool, frames: u64) {
        self.starts(count_in, frames);
        self.press("Stop recording");
        self.until("the take to stop", 10, |p| {
            p.studio().status.state == T::Stopped && p.take().summary.frames > 0
        });
        self.in_step();
    }

    /// Presses Record, and waits until `frames` are there.
    fn starts(&mut self, count_in: bool, frames: u64) {
        self.h.state_mut().studio.transport.count_in_off = !count_in;
        self.press("Record");
        self.until("the recording", 15, |p| {
            p.studio().status.state == T::Recording && p.studio().status.position_frames >= frames
        });
    }

    /// The axis the tracks are drawn on.
    fn axis(&self) -> Axis {
        let t = self.take();
        Axis::new(
            &t.edits.cuts,
            t.summary.frames,
            self.studio().timeline.edited,
        )
    }

    /// Drags across the first track from `from` to `to` (raw frames), without snapping.
    fn drags(&mut self, from: u64, to: u64) {
        let axis = self.axis();
        let tl = &self.studio().timeline;
        let at = |f: u64| egui::pos2(tl.x_of(axis.to_axis(f as f64)), tl.drawn[0].lane.center().y);
        let (a, b) = (at(from), at(to));
        let alt = Modifiers::ALT;
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: alt,
        };
        for e in [
            egui::Event::ModifiersChanged(alt),
            egui::Event::PointerMoved(a),
            button(a, true),
            egui::Event::PointerMoved(a.lerp(b, 0.5)),
            egui::Event::PointerMoved(b),
            button(b, false),
            egui::Event::ModifiersChanged(Modifiers::NONE),
        ] {
            self.h.event(e);
        }
        self.frames(1);
        assert!(self.studio().selection.is_some(), "nothing was selected");
    }

    /// Selects exactly `from..to` and presses Delete.
    fn cuts(&mut self, from: u64, to: u64) {
        self.h.state_mut().studio.selection = Selection::span(from, to, None);
        self.key(Modifiers::NONE, Key::Delete);
    }

    /// Exports and reads the take back: `(frames, channels, samples)`.
    fn exports(&mut self, tracks: Option<ExportTrackSelection>, what: ExportWhat) -> Vec<Wav> {
        let take = self.take().summary.id.clone();
        let Response::StudioExportJob { job } = self.ask(Request::StudioExportStart {
            take,
            preset: None,
            format: Some(ExportFormatSpec::Wav { bits: 32 }),
            what,
            target_dir: None,
            edited: true,
            by: StudioCaller::User,
            base_name: None,
            conflict: None,
            tracks,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("the export did not start");
        };
        let mut files = Vec::new();
        self.until("the export", 30, |p| {
            let Response::StudioExportJob { job } = p.ask(Request::StudioExportStatus {
                job_id: job.job_id.clone(),
            }) else {
                panic!("no such job");
            };
            assert_ne!(job.state, ExportJobState::Failed, "{:?}", job.error);
            files = job.files;
            job.state == ExportJobState::Done
        });
        files.iter().map(|f| Wav::read(&f.path)).collect()
    }
}

/// A WAV file's samples, interleaved.
struct Wav {
    path: PathBuf,
    channels: usize,
    float: bool,
    bytes: usize,
    /// Where the samples are in the file.
    data: std::ops::Range<usize>,
    samples: Vec<f32>,
}

impl Wav {
    fn read(path: &Path) -> Wav {
        let b = std::fs::read(path).unwrap();
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let (mut at, mut fmt, mut data) = (12, 0, 0..0);
        while at + 8 <= b.len() {
            let n = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
            match &b[at..at + 4] {
                b"fmt " => fmt = at + 8,
                b"data" => {
                    data = at + 8..(at + 8 + n).min(b.len());
                    break;
                }
                _ => {}
            }
            at += 8 + n + n % 2;
        }
        let tag = match u16_at(fmt) {
            0xFFFE => u16_at(fmt + 24),
            t => t,
        };
        let bytes = usize::from(u16_at(fmt + 14) / 8);
        let samples = b[data.clone()]
            .chunks_exact(bytes)
            .map(|s| match (tag, bytes) {
                (3, 4) => f32::from_le_bytes(s.try_into().unwrap()),
                (1, 3) => i32::from_le_bytes([0, s[0], s[1], s[2]]) as f32 / 2_147_483_648.0,
                other => panic!("{}: format {other:?}", path.display()),
            })
            .collect();
        Wav {
            path: path.to_owned(),
            channels: usize::from(u16_at(fmt + 2)),
            float: tag == 3,
            bytes,
            data,
            samples,
        }
    }

    fn frames(&self) -> u64 {
        (self.samples.len() / self.channels) as u64
    }

    fn at(&self, frame: u64) -> f32 {
        self.samples[frame as usize * self.channels]
    }

    /// The same file, with `f(frame)` on every channel.
    fn rewrite(&self, f: impl Fn(u64) -> f32) {
        let mut b = std::fs::read(&self.path).unwrap();
        for (i, s) in b[self.data.clone()]
            .chunks_exact_mut(self.bytes)
            .enumerate()
        {
            let v = f((i / self.channels) as u64);
            if self.float {
                s.copy_from_slice(&v.to_le_bytes());
            } else {
                s.copy_from_slice(&((v * 8_388_608.0) as i32).to_le_bytes()[..3]);
            }
        }
        std::fs::write(&self.path, b).unwrap();
    }
}

/// A sound that says where it is: the level of `frame` in a take of any length under 20 s.
fn mark(frame: u64) -> f32 {
    0.1 + frame as f32 / 1_200_000.0
}

/// The frame a level came from.
fn frame_of(level: f32) -> f64 {
    (f64::from(level) - 0.1) * 1_200_000.0
}

impl Person {
    /// Puts a sound that says where it is ([`mark`]) in every track of the shown take.
    fn mark_the_sound(&mut self) {
        let t = self.take().summary.clone();
        for track in &t.tracks {
            Wav::read(&t.path.join(&track.file)).rewrite(mark);
        }
    }

    /// The sound in `out` is the take's without its cuts, frame by frame (but for the blend at a
    /// seam and the last bits of the level).
    fn is_the_take_without_its_cuts(&self, out: &Wav) {
        let t = self.take();
        let axis = Axis::new(&t.edits.cuts, t.summary.frames, true);
        assert_eq!(out.frames(), axis.len(), "the length");
        assert_eq!(out.frames(), t.edits.edited_frames, "the service's length");
        let seams = axis.seams();
        for at in 0..out.frames() {
            let near = |s: f64| (at as f64 - s).abs() <= BLEND as f64;
            if seams.iter().any(|s| near(*s)) || near(0.0) || near(axis.len() as f64) {
                continue;
            }
            let (got, want) = (frame_of(out.at(at)), axis.frame_at(at as f64));
            assert!(
                (got - want as f64).abs() < 1.0,
                "at {at} the sound of frame {got}, not {want}"
            );
        }
    }
}

/// Where the first listener would point at the tracks: the playhead on the Edited axis.
fn shown_edited(p: &Person) -> f64 {
    let t = p.take();
    Axis::new(&t.edits.cuts, t.summary.frames, true).to_axis(p.studio().timeline.playhead as f64)
}

/// Plays to the end, and checks in every frame that the playhead is where the engine says it is.
fn plays_to_the_end(p: &mut Person) {
    let mut frames = 0;
    let mut last = Instant::now();
    p.until("the end of the playback", 30, |p| {
        // What a busy machine took for this frame is not the playhead's fault.
        let took = last.elapsed().as_secs_f64();
        last = Instant::now();
        if p.studio().edit.play.is_none() {
            return true;
        }
        let (state, at) = p.heard.lock().unwrap().playback.clone().unwrap();
        if state.state == PlaybackStatus::Playing && state.frame > 0 {
            let due = state.frame as f64 + at.elapsed().as_secs_f64() * RATE as f64;
            let off = (shown_edited(p) - due) / RATE as f64;
            assert!(
                off.abs() < 0.15 + took,
                "the playhead is {off:.2} s off after a frame of {took:.2} s"
            );
            frames += 1;
        }
        false
    });
    assert!(frames > 10, "only {frames} frames were drawn while playing");
    let t = p.take();
    let len = t.edits.edited_frames as f64;
    assert!(
        (shown_edited(p) - len).abs() < RATE as f64 * 0.15,
        "stopped at {} of {len}",
        shown_edited(p)
    );
}

#[test]
fn record_with_a_count_in_stop_play_pause_and_cut() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.press("Record");
    p.until("the count-in", 10, |p| {
        p.studio().status.state == T::CountIn
    });
    assert!(
        p.h.query_all_by_label_contains("Starting in")
            .next()
            .is_some(),
        "the count is over the tracks"
    );
    p.until("the recording", 15, |p| {
        p.studio().status.state == T::Recording && p.studio().status.position_frames >= 6 * RATE
    });
    // The clock counts from the end of the count-in, and a pause moves neither it nor the ruler.
    let off = |p: &Person| {
        let s = p.studio();
        s.status.position_secs - s.recording_secs(s.status_at)
    };
    assert!((off(&p) - 3.0).abs() < 0.11, "recording: {}", off(&p));
    p.press("Pause recording");
    p.until("the pause", 5, |p| p.studio().status.state == T::Paused);
    p.in_step();
    assert!((off(&p) - 3.0).abs() < 0.001, "paused: {}", off(&p));
    p.press("Stop recording");
    p.until("the take to stop", 10, |p| {
        p.studio().status.state == T::Stopped
    });
    p.in_step();
    let cuts = &p.take().edits.cuts;
    assert_eq!((cuts[0].from, cuts[0].to), (0, 3 * RATE));
    let secs = |frames: u64| crate::look_pro::format_time(frames as f64 / RATE as f64, 1);
    let heard = secs(p.take().summary.frames - 3 * RATE);
    assert_eq!(
        crate::look_pro::format_time(p.studio().last_take_secs(), 1),
        heard,
        "the length after Stop is the length that plays"
    );
    // All of it is in view, with the count-in in Original too.
    for view in ["Original view", "Edited view"] {
        p.press_role(Role::RadioButton, view);
        let tl = &p.studio().timeline;
        let across = tl.axis_at(tl.lane.right()) - tl.axis_at(tl.lane.left());
        let len = p.axis().len() as f64;
        assert!((across - len).abs() < 2.0, "{view}: {across} of {len}");
    }

    p.h.state_mut().studio.timeline.playhead = 0;
    p.press("Play take");
    plays_to_the_end(&mut p);

    // Pause in the middle, and on from there.
    p.h.state_mut().studio.timeline.playhead = 0;
    p.press("Play take");
    p.until("a second played", 10, |p| shown_edited(p) > RATE as f64);
    p.press("Pause playback");
    p.frames(20);
    let paused = shown_edited(&p);
    p.frames(20);
    assert_eq!(shown_edited(&p), paused, "it stands still");
    p.press("Play take");
    p.frames(3);
    assert!(shown_edited(&p) >= paused, "on from where it was");
    plays_to_the_end(&mut p);

    // The first cut, by mouse and key.
    p.mark_the_sound();
    let whole = p.axis().len();
    p.drags(4 * RATE, 4 * RATE + RATE / 2);
    p.key(Modifiers::NONE, Key::Delete);
    p.in_step();
    assert!(p.axis().len().abs_diff(whole - RATE / 2) < RATE / 50);
    let mix = p.exports(None, ExportWhat::Mix);
    p.is_the_take_without_its_cuts(&mix[0]);
}

/// Cuts everywhere a person cuts: at the start, in the middle, over a seam, at the end, quickly
/// one after another, and while it plays. Then undo, redo, a seam brought back, chapters and
/// markers. After each step what is exported is exactly what is shown.
#[test]
fn every_cut_takes_exactly_its_sound_out_of_the_export() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(false, 6 * RATE);
    assert!(p.take().edits.cuts.is_empty());
    p.mark_the_sound();
    let end = p.take().summary.frames;

    // Four cuts with no time between them: the window has heard of none when the next is made.
    p.heard.lock().unwrap().hold = true;
    p.cuts(0, RATE / 2);
    p.cuts(2 * RATE, 2 * RATE + 12_345);
    p.cuts(RATE, RATE + 4_801);
    p.cuts(end - RATE / 2, end);
    p.heard.lock().unwrap().hold = false;
    p.in_step();
    assert_eq!(p.take().edits.cuts.len(), 4);
    let mix = p.exports(None, ExportWhat::Mix);
    p.is_the_take_without_its_cuts(&mix[0]);
    let names = p.take().summary.tracks.iter().map(|t| t.name.clone());
    let each = ExportTrackSelection::PerTrack(names.collect());
    for track in p.exports(Some(each), ExportWhat::Tracks) {
        p.is_the_take_without_its_cuts(&track);
    }

    // Over the seam at 2 s: from 1.8 s to 2.5 s.
    let before = p.axis().len();
    p.cuts(2 * RATE - 9_600, 2 * RATE + 24_000);
    p.in_step();
    assert_eq!(p.axis().len(), before - (9_600 + 24_000 - 12_345));
    let mix = p.exports(None, ExportWhat::Mix);
    p.is_the_take_without_its_cuts(&mix[0]);

    // Undo all of them, and redo all of them.
    let all = p.take().edits.cuts.clone();
    for _ in 0..5 {
        p.key(Modifiers::COMMAND, Key::Z);
    }
    p.in_step();
    assert!(p.take().edits.cuts.is_empty());
    assert_eq!(p.axis().len(), end);
    for _ in 0..5 {
        p.key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    }
    p.in_step();
    assert_eq!(p.take().edits.cuts, all);

    // The cut at the start comes back at its seam.
    let first = all.iter().find(|c| c.from == 0).unwrap().id.clone();
    let before = p.axis().len();
    p.h.state_mut()
        .studio_act(StudioAction::EditCmd(EditCmd::Restore(vec![first])));
    p.in_step();
    assert_eq!(p.axis().len(), before + RATE / 2);

    // Chapters on both sides of a cut, one file each.
    for at in [RATE / 2, 3 * RATE] {
        p.h.state_mut().studio.timeline.playhead = at;
        p.key(Modifiers::NONE, Key::C);
    }
    p.key(Modifiers::NONE, Key::M);
    p.in_step();
    assert_eq!(p.take().markers.last().unwrap().frame, 3 * RATE);
    let names: Vec<String> = crate::studio::chapters::items(p.take(), p.take().summary.frames)
        .into_iter()
        .map(|c| c.display_name)
        .collect();
    assert_eq!(names, ["Chapter 1", "Chapter 2", "Chapter 3"]);
    let parts = p.exports(None, ExportWhat::Parts);
    assert_eq!(
        parts.iter().map(Wav::frames).sum::<u64>(),
        p.axis().len(),
        "the chapters are the whole take"
    );

    // Cut while it plays: it stops, and the next play is the new sound.
    p.h.state_mut().studio.timeline.playhead = 0;
    p.press("Play take");
    p.until("a bit played", 10, |p| shown_edited(p) > 24_000.0);
    p.cuts(4 * RATE, 4 * RATE + RATE / 2);
    p.in_step();
    p.until("it stopped", 5, |p| p.studio().edit.play.is_none());
    p.h.state_mut().studio.timeline.playhead = 3 * RATE + RATE / 2;
    p.press("Play take");
    plays_to_the_end(&mut p);
    let mix = p.exports(None, ExportWhat::Mix);
    p.is_the_take_without_its_cuts(&mix[0]);
}

fn assistant_cut(take: &str, from: u64, to: u64) -> Request {
    Request::StudioEditApply {
        take: take.into(),
        ops: vec![StudioEditOp::Cut {
            from,
            to,
            why: "pause".into(),
        }],
        by: StudioCaller::Agent,
        label: "Cut a pause".into(),
        expect_version: None,
    }
}

/// The assistant cuts while the person listens: what is heard goes on by the old edits, and the
/// playhead with it. A cut on edits the window has not heard of is said, and works the next time.
#[test]
fn the_assistant_edits_the_same_take_while_the_person_does() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(false, 7 * RATE);
    let id = p.take().summary.id.clone();
    p.press("Play take");
    p.until("a second played", 10, |p| shown_edited(p) > RATE as f64);
    let r = p.ask(assistant_cut(&id, RATE / 4, RATE));
    assert!(matches!(r, Response::StudioEditApplied { .. }), "{r:?}");
    p.until("the window to hear of it", 5, |p| {
        !p.take().edits.cuts.is_empty()
    });
    // No cut is ahead of the playhead, so raw time is still the engine's time.
    for _ in 0..60 {
        p.frames(1);
        let (state, at) = p.heard.lock().unwrap().playback.clone().unwrap();
        assert_eq!(state.state, PlaybackStatus::Playing);
        let due = state.frame as f64 + at.elapsed().as_secs_f64() * RATE as f64;
        let off = (p.studio().timeline.playhead as f64 - due) / RATE as f64;
        assert!(off.abs() < 0.15, "the playhead is {off:.2} s off");
    }
    // Paused, cut again before the playhead, and on: from the same sound.
    p.press("Pause playback");
    p.frames(10);
    let at = p.studio().timeline.playhead;
    p.ask(assistant_cut(&id, RATE + 4_800, RATE + 14_400));
    p.until("the window to hear of it", 5, |p| {
        p.take().edits.cuts.len() == 2
    });
    assert_eq!(p.studio().timeline.playhead, at, "it stands still");
    p.press("Play take");
    p.frames(2);
    let now = p.studio().timeline.playhead;
    assert!(now >= at && now < at + RATE / 2, "on from {at}, not {now}");
    plays_to_the_end(&mut p);
    p.in_step();

    // Both at once, again and again: never stuck, never lost.
    for i in 0..5u64 {
        p.heard.lock().unwrap().hold = true;
        let at = 2 * RATE + i * 24_000;
        let n = p.take().edits.cuts.len();
        p.ask(assistant_cut(&id, at, at + 2_400));
        p.cuts(at + 9_600, at + 12_000);
        assert!(p.studio().edit.note_warn, "it is said");
        assert!(p.studio().selection.is_some(), "and can be tried again");
        p.key(Modifiers::NONE, Key::Delete);
        p.heard.lock().unwrap().hold = false;
        assert_eq!(p.heard.lock().unwrap().refused.len(), 1);
        p.heard.lock().unwrap().refused.clear();
        p.in_step();
        assert_eq!(p.take().edits.cuts.len(), n + 2);
    }
}

/// The real command line and the real assistant's server edit the take that is open in the window,
/// which follows; an edit with an old version is refused, and the window can still edit.
#[test]
fn the_real_programs_edit_the_take_that_is_open() {
    let (Some(ctl), Some(mcp)) = (binary("norse-voice-ctl"), binary("norse-voice-mcp")) else {
        return;
    };
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(false, 4 * RATE);
    let id = p.take().summary.id.clone();
    let old = p.take().edits.version;
    let socket = p._folder.0.join("run/daemon.sock");

    let cut = Command::new(ctl)
        .arg("--socket")
        .arg(&socket)
        .args(["studio", "cut", &id, "1.0", "1.5"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(cut.status.success(), "{cut:?}");
    p.until("the cut in the window", 5, |p| {
        p.take().edits.cuts.len() == 1
    });
    let c = &p.take().edits.cuts[0];
    assert_eq!((c.from, c.to), (RATE, RATE + RATE / 2));

    let chapter = serde_json::json!({ "take": id, "at_frame": 2 * RATE });
    let said = assistant_calls(&mcp, &socket, "add_chapter", chapter);
    assert_ne!(said["result"]["isError"], true, "{said}");
    p.until("the chapter in the window", 5, |p| {
        !p.take().edits.parts.is_empty()
    });
    let names: Vec<String> = crate::studio::chapters::items(p.take(), p.take().summary.frames)
        .into_iter()
        .map(|c| c.display_name)
        .collect();
    assert_eq!(names, ["Chapter 1", "Chapter 2"]);

    let late = serde_json::json!({ "take": id, "at_frame": 3 * RATE, "expect_version": old });
    let said = assistant_calls(&mcp, &socket, "add_chapter", late);
    assert_eq!(said["result"]["isError"], true, "{said}");

    p.cuts(2 * RATE + 4_800, 2 * RATE + 9_600);
    p.until("the window's own cut", 5, |p| {
        p.take().edits.cuts.len() == 2
    });
    assert_eq!(
        p.take().edits.parts.len(),
        1,
        "the late one changed nothing"
    );
    p.said_nothing_wrong();
    p.in_step();
}

/// One tool call to a `norse-voice-mcp` of its own, and the answer.
fn assistant_calls(
    mcp: &Path,
    socket: &Path,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let mut child = Command::new(mcp)
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    for m in [
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "trial", "version": "0" },
        }}),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": tool, "arguments": args,
        }}),
    ] {
        writeln!(to, "{m}").unwrap();
    }
    let out = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let answer = out
            .lines()
            .map_while(Result::ok)
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
            .find(|v| v["id"] == 2);
        let _ = tx.send(answer);
    });
    let answer = rx.recv_timeout(Duration::from_secs(20));
    let _ = child.kill();
    let _ = child.wait();
    answer.expect("norse-voice-mcp hangs").expect("no answer")
}

/// Paused: cut, go on, take back a mistake with the key, a pre-roll, stop, and go on later. All
/// cuts are still there, and the export has the length of what is left.
#[test]
fn cuts_made_while_paused_are_kept_by_what_is_recorded_after() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.starts(true, 5 * RATE);
    p.key(Modifiers::NONE, Key::M);
    p.until("the marker", 5, |p| {
        p.take().markers.iter().any(|m| m.frame >= 5 * RATE)
    });
    let marker = p.take().markers.iter().map(|m| m.frame).max().unwrap();
    p.until("a second more", 10, |p| {
        p.studio().status.position_frames >= marker + RATE
    });
    p.press("Pause recording");
    p.until("the pause", 5, |p| p.studio().status.state == T::Paused);
    p.in_step();
    p.cuts(4 * RATE, 4 * RATE + 4_800);
    p.in_step();
    assert_eq!(p.take().edits.cuts.len(), 2, "{:?}", p.take().edits.cuts);

    // Backspace while paused: the attempt since the marker is cut, and it records again.
    p.key(Modifiers::NONE, Key::Backspace);
    p.said_nothing_wrong();
    p.until("recording again", 5, |p| {
        p.studio().status.state == T::Recording
    });
    let from = p.studio().status.position_frames;
    p.until("a second more", 10, |p| {
        p.studio().status.position_frames >= from + RATE
    });
    p.press("Pause recording");
    p.until("the pause", 5, |p| p.studio().status.state == T::Paused);
    p.in_step();
    let cuts = p.take().edits.cuts.clone();
    assert!(
        cuts.iter().any(|c| c.why == "retake" && c.from == marker),
        "{cuts:?}"
    );
    assert!(cuts.iter().any(|c| c.from == 4 * RATE), "{cuts:?}");

    p.press("Resume with pre-roll");
    p.until("recording again", 5, |p| {
        p.studio().status.state == T::Recording
    });
    let from = p.studio().status.position_frames;
    p.until("three seconds more", 10, |p| {
        p.studio().status.position_frames >= from + 3 * RATE
    });
    p.press("Stop recording");
    p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
    p.in_step();
    assert_eq!(p.take().edits.cuts.len(), 4, "{:?}", p.take().edits.cuts);

    let before = p.take().summary.frames;
    p.press("Continue this take");
    p.until("recording again", 10, |p| {
        p.studio().status.state == T::Recording
            && p.studio().status.position_frames >= before + RATE
    });
    p.press("Stop recording");
    p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
    p.in_step();
    assert_eq!(p.take().edits.cuts.len(), 4, "nothing more is cut");
    assert!(p.take().summary.frames >= before + RATE);
    p.mark_the_sound();
    let mix = p.exports(None, ExportWhat::Mix);
    p.is_the_take_without_its_cuts(&mix[0]);
}

/// Backspace while recording, with a marker and without one.
#[test]
fn backspace_while_recording_takes_the_attempt_back() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.starts(false, RATE);
    p.key(Modifiers::NONE, Key::Backspace);
    p.said_nothing_wrong();
    p.frames(10);
    assert_eq!(
        p.studio().status.state,
        T::Recording,
        "nothing to go back to"
    );
    p.key(Modifiers::NONE, Key::M);
    p.until("the marker", 5, |p| p.take().markers.len() >= 2);
    let marker = p.take().markers.iter().map(|m| m.frame).max().unwrap();
    p.until("a second more", 10, |p| {
        p.studio().status.position_frames >= marker + RATE
    });
    p.key(Modifiers::NONE, Key::Backspace);
    p.said_nothing_wrong();
    p.until("recording again", 5, |p| {
        p.studio().status.state == T::Recording
    });
    // A marker the window has no newer position for yet is the last one all the same.
    let told = p.studio().status.position_frames;
    p.key(Modifiers::NONE, Key::M);
    p.until("the marker", 5, |p| {
        p.take().markers.iter().any(|m| m.frame > marker)
    });
    p.h.state_mut().studio.status.position_frames = told.min(marker);
    let last = p.take().markers.iter().map(|m| m.frame).max();
    assert_eq!(p.studio().pick_up_point().map(|(f, _)| f), last);
    p.press("Stop recording");
    p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
    p.in_step();
    let cuts = &p.take().edits.cuts;
    assert!(
        cuts.iter().any(|c| c.why == "retake" && c.from == marker),
        "{cuts:?}"
    );
}

/// The take one opens stays open, whatever the service says about the last recording; nothing of
/// one take follows to the other; the Trash gives a take back with its edits.
#[test]
fn going_between_takes_keeps_each_ones_edits_and_the_one_that_is_open() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(false, 3 * RATE);
    let first = p.take().summary.id.clone();
    p.cuts(RATE, 2 * RATE);
    p.in_step();
    p.records(false, 2 * RATE);
    let second = p.take().summary.id.clone();
    assert_ne!(first, second);
    assert!(p.take().edits.cuts.is_empty());

    let open = |p: &mut Person, id: &str| {
        p.h.state_mut()
            .studio_act(StudioAction::OpenTake(id.to_owned()));
        p.frames(3);
        assert_eq!(p.take().summary.id, id);
    };
    // Selected and playing in the second, then off to the first.
    p.h.state_mut().studio.selection = Selection::span(4_800, RATE, None);
    p.press("Play take");
    p.until("a bit played", 10, |p| p.studio().timeline.playhead > 9_600);
    open(&mut p, &first);
    assert!(p.studio().selection.is_none(), "the selection stays behind");
    p.frames(40);
    assert_eq!(p.studio().timeline.playhead, 0, "so does the playhead");
    assert_eq!(p.take().edits.cuts.len(), 1);

    // Anything that makes the service say its status again.
    p.h.state_mut().studio_act(StudioAction::Refresh);
    p.frames(20);
    assert_eq!(p.take().summary.id, first, "still the one that was opened");

    // An edit, and away before its answer is drawn.
    p.cuts(2 * RATE, 2 * RATE + 4_800);
    open(&mut p, &second);
    open(&mut p, &first);
    p.in_step();
    assert_eq!(p.take().edits.cuts.len(), 2);

    let edits = p.take().edits.clone();
    p.h.state_mut()
        .studio_act(StudioAction::TrashTake(first.clone()));
    p.until("the other take", 5, |p| p.take().summary.id == second);
    p.press("Undo move to Trash");
    p.until("the take is back", 5, |p| p.take().summary.id == first);
    p.frames(20);
    assert_eq!(p.take().summary.id, first);
    assert_eq!(p.take().edits, edits);
    p.said_nothing_wrong();
}

/// Every track and the mix of one recording tell the same time, as the engine wrote them.
#[test]
fn the_tracks_and_the_mix_of_a_recording_are_in_step() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(false, 2 * RATE);
    let t = p.take().summary.clone();
    let wavs: Vec<Wav> = t
        .tracks
        .iter()
        .map(|x| Wav::read(&t.path.join(&x.file)))
        .collect();
    assert!(wavs.len() >= 2, "a raw track and the mix");
    let starts: Vec<u64> = wavs
        .iter()
        .map(|w| {
            assert_eq!(w.frames(), t.frames);
            (0..w.frames()).find(|f| w.at(*f).abs() > 0.001).unwrap()
        })
        .collect();
    let apart = starts.iter().max().unwrap() - starts.iter().min().unwrap();
    eprintln!("the tracks start at {starts:?}");
    assert!(apart <= 72, "{apart} frames apart");
}

/// Someone spoke before the count was over: the window asks, Keep brings it back.
#[test]
fn an_early_start_is_asked_about_and_kept() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.records(true, 5 * RATE);
    let whole = p.take().summary.frames;
    assert!(
        p.take().early_speech.is_none(),
        "a steady tone is not speech"
    );
    // A voice (150 Hz and its overtones) from 2 s, one second before the count is over.
    let t = p.take().summary.clone();
    for track in &t.tracks {
        Wav::read(&t.path.join(&track.file)).rewrite(|f| {
            if f < 2 * RATE {
                return 0.0;
            }
            let at = f as f32 / RATE as f32 * 150.0 * std::f32::consts::TAU;
            0.1 * (at.sin() + 0.5 * (2.0 * at).sin() + 0.3 * (3.0 * at).sin())
        });
    }
    p.h.state_mut()
        .studio_act(StudioAction::OpenTake(t.id.clone()));
    p.frames(3);
    assert!(p.h.query_by_label("You started early. Keep it?").is_some());
    p.press("Keep early start");
    p.in_step();
    assert!(p.take().edits.cuts.is_empty());
    assert_eq!(p.axis().len(), whole);
    assert!(p.h.query_by_label("You started early. Keep it?").is_none());
    let mix = p.exports(None, ExportWhat::Mix);
    assert_eq!(mix[0].frames(), whole);
}

/// Stopped while it counts: nothing is heard of it, that is said, and it can go on.
#[test]
fn a_take_stopped_while_counting_can_be_continued_or_brought_back() {
    let Some(mut p) = Person::sits_down() else {
        return;
    };
    p.press("Record");
    p.until("a second of the count", 10, |p| {
        p.studio().status.state == T::CountIn && p.studio().status.position_frames > RATE
    });
    p.press("Stop recording");
    p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
    p.in_step();
    let counted = p.take().summary.frames;
    assert_eq!(p.axis().len(), 0);
    p.press("Play take");
    assert!(p.studio().edit.note_warn, "there is nothing to play");
    p.said_nothing_wrong();

    p.press("Continue this take");
    p.until("two seconds more", 10, |p| {
        p.studio().status.state == T::Recording
            && p.studio().status.position_frames > counted + 2 * RATE
    });
    p.press("Stop recording");
    p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
    p.in_step();
    assert_eq!(p.axis().len(), p.take().summary.frames - counted);
    p.press("Play take");
    plays_to_the_end(&mut p);
    p.key(Modifiers::COMMAND, Key::Z);
    p.in_step();
    assert_eq!(p.axis().len(), p.take().summary.frames);
    p.said_nothing_wrong();
}

/// Pictures of a real session for a person to look at, when `NV_SNAPSHOT_DIR` is set.
#[test]
fn snapshots_of_a_session_when_asked() {
    let Some(dir) = std::env::var_os("NV_SNAPSHOT_DIR").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for size in [vec2(1280.0, 720.0), vec2(1920.0, 1080.0)] {
        let Some(mut p) = Person::at(size) else {
            return;
        };
        let shot = |p: &mut Person, name: &str| {
            p.frames(12);
            let img = p.h.render().expect("render with wgpu");
            let file = format!("session-{name}-{}x{}.png", size.x, size.y);
            super::design_review_tests::on_canvas(&img)
                .save(dir.join(file))
                .unwrap();
        };
        shot(&mut p, "0-empty");
        p.press("Record");
        p.until("the count-in", 10, |p| {
            p.studio().status.state == T::CountIn && p.studio().status.position_frames > 0
        });
        shot(&mut p, "1-count-in");
        p.until("the recording", 15, |p| {
            p.studio().status.position_frames >= 5 * RATE
        });
        shot(&mut p, "2-recording");
        p.press("Add marker");
        p.press("Pause recording");
        p.until("the pause", 5, |p| p.studio().status.state == T::Paused);
        shot(&mut p, "3-paused");
        p.press("Resume here");
        p.until("more", 10, |p| {
            p.studio().status.position_frames >= 8 * RATE
        });
        p.press("Stop recording");
        p.until("the stop", 10, |p| p.studio().status.state == T::Stopped);
        shot(&mut p, "4-stopped");
        p.h.state_mut().studio.selection = Selection::span(5 * RATE, 6 * RATE, None);
        shot(&mut p, "5-selected");
        p.key(Modifiers::NONE, Key::Delete);
        shot(&mut p, "6-cut");
        p.key(Modifiers::NONE, Key::C);
        p.press_role(Role::RadioButton, "Original view");
        shot(&mut p, "7-original");
        p.press_role(Role::RadioButton, "Edited view");
        p.h.state_mut().studio.timeline.playhead = 0;
        p.press("Play take");
        shot(&mut p, "8-playing");
        p.press("Pause playback");
        shot(&mut p, "9-paused");
        let id = p.take().summary.id.clone();
        p.h.state_mut().studio_act(StudioAction::TrashTake(id));
        shot(&mut p, "10-trashed");
    }
}
