//! Demo takes: the list, details, recovery, waveforms, markers on a take, the edit list with undo,
//! history and "revert the assistant's edits since", playback in edited time, and takes per
//! script line. Edits follow research 05, 6.3: refused while the take records, allowed while it is
//! paused and after Stop. Playback is a state with no sound; the window runs the playhead on its
//! clock.

use super::studio::{Handled, RATE, StudioDemo, frames};
use nv_ipc::{
    Event, LineTake, LineTakesGroup, PauseOrigin, PlaybackState, PlaybackStatus, Request, Response,
    StudioCaller, StudioCut, StudioEditApplied, StudioEditOp, StudioEditState, StudioEditStep,
    StudioMarker, StudioMarkerKind, StudioPart, StudioPause, StudioSilenceEntry,
    StudioSoundboardHit, StudioTakeDetail, StudioTakeState, StudioTakeSummary, StudioTrackInfo,
    StudioTrackShift, WaveformBin,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The most bins one waveform answer carries (the service caps it too).
const MAX_POINTS: u32 = 2000;

/// One take and its edit history.
pub(super) struct DemoTake {
    pub(super) detail: StudioTakeDetail,
    /// Steps, oldest first; `cursor` of them are applied.
    steps: Vec<StudioEditStep>,
    /// What each step did, so "revert the assistant's edits since" can do the person's again.
    ops: Vec<Vec<StudioEditOp>>,
    /// The assistant steps each step took back (a revert's).
    reverts: Vec<Vec<u64>>,
    /// The edit state after each step; `[0]` is before the first.
    states: Vec<StudioEditState>,
    /// The split points after each step (they are edit-list markers in the service, so undo
    /// takes them back); `[0]` is before the first.
    splits: Vec<Vec<StudioMarker>>,
    cursor: usize,
    /// The next step's id (ids are never used twice, as in the service).
    next_step: u64,
    /// --- soundboard --- Hits taken out of the mix (places from 0), and the sets before each
    /// change (undo).
    removed_hits: std::collections::BTreeSet<u32>,
    hit_undo: Vec<std::collections::BTreeSet<u32>>,
}

impl DemoTake {
    fn new(detail: StudioTakeDetail) -> Self {
        let states = vec![detail.edits.clone()];
        let splits = vec![split_markers(&detail)];
        DemoTake {
            detail,
            steps: Vec::new(),
            ops: Vec::new(),
            reverts: Vec::new(),
            states,
            splits,
            cursor: 0,
            next_step: 1,
            removed_hits: Default::default(),
            hit_undo: Vec::new(),
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.detail.summary.id
    }

    fn frames(&self) -> u64 {
        self.detail.summary.frames
    }

    /// Sets the edit state and keeps the summary in step.
    fn set_edits(&mut self, edits: StudioEditState) {
        let s = &mut self.detail.summary;
        s.edited_frames = edits.edited_frames;
        s.edited_duration_secs = edits.edited_frames as f64 / f64::from(RATE);
        s.has_edits = edits.version > 0;
        s.edits_version = Some(edits.version);
        self.detail.edits = edits;
    }

    /// One new step of `ops`.
    fn step(&mut self, label: &str, by: StudioCaller, ops: Vec<StudioEditOp>) -> StudioEditApplied {
        let mut next = self.detail.edits.clone();
        for op in &ops {
            apply(&mut next, op, by, self.next_step);
        }
        self.push(label, by, ops, next)
    }

    /// `next` becomes the state, as one new step (the undone steps after the cursor go).
    fn push(
        &mut self,
        label: &str,
        by: StudioCaller,
        ops: Vec<StudioEditOp>,
        mut next: StudioEditState,
    ) -> StudioEditApplied {
        self.steps.truncate(self.cursor);
        self.ops.truncate(self.cursor);
        self.reverts.truncate(self.cursor);
        self.states.truncate(self.cursor + 1);
        self.splits.truncate(self.cursor + 1);
        let id = self.next_step;
        self.next_step += 1;
        next.version = self.detail.edits.version + 1;
        next.edited_frames = self.frames().saturating_sub(cut_frames(&next.cuts));
        // A minute apart, from 11:21.
        let minute = 20 + id;
        self.steps.push(StudioEditStep {
            id,
            by,
            label: label.to_owned(),
            tool: None,
            time: format!("2026-12-13T{:02}:{:02}:00", 11 + minute / 60, minute % 60),
            change_count: ops.len().max(1),
            reverted: false,
        });
        self.ops.push(ops);
        self.reverts.push(Vec::new());
        self.states.push(next.clone());
        self.splits.push(split_markers(&self.detail));
        self.cursor += 1;
        self.set_edits(next);
        self.applied(id, by, label)
    }

    /// Takes back every applied assistant step from `since` on, as one new step: the state
    /// before the first of them, with the person's own steps since done again.
    fn revert_agent_since(&mut self, since: u64) -> Result<StudioEditApplied, String> {
        let applied = &self.steps[..self.cursor];
        let gone: Vec<u64> = self.reverts[..self.cursor].concat();
        let first = applied.iter().position(|s| s.id >= since);
        let undo: Vec<u64> = first.map_or_else(Vec::new, |k| {
            applied[k..]
                .iter()
                .filter(|s| s.by == StudioCaller::Agent && !gone.contains(&s.id))
                .map(|s| s.id)
                .collect()
        });
        let (Some(k), false) = (first, undo.is_empty()) else {
            return Err(format!(
                "The assistant made no edits on this take since step {since}, so there is \
                 nothing to undo."
            ));
        };
        let mut state = self.states[k].clone();
        for j in k..self.cursor {
            if self.steps[j].by == StudioCaller::User {
                for op in &self.ops[j] {
                    apply(&mut state, op, StudioCaller::User, self.steps[j].id);
                }
            }
        }
        let label = format!("Revert assistant since step {since}");
        let applied = self.push(&label, StudioCaller::User, Vec::new(), state);
        if let Some(r) = self.reverts.last_mut() {
            *r = undo;
        }
        self.sync_reverted();
        Ok(applied)
    }

    fn sync_reverted(&mut self) {
        let gone: Vec<u64> = self.reverts[..self.cursor].concat();
        for s in &mut self.steps {
            s.reverted = gone.contains(&s.id);
        }
    }

    fn applied(&self, step: u64, by: StudioCaller, label: &str) -> StudioEditApplied {
        StudioEditApplied {
            version: self.detail.edits.version,
            step,
            by,
            label: label.to_owned(),
            edited_frames: self.detail.edits.edited_frames,
        }
    }

    /// Moves the cursor (undo or redo) and gives the new state a new version.
    fn move_to(&mut self, cursor: usize) -> StudioEditApplied {
        let version = self.detail.edits.version + 1;
        let step = self.steps[cursor.max(self.cursor) - 1].clone();
        self.cursor = cursor;
        self.sync_reverted();
        let mut s = self.states[cursor].clone();
        s.version = version;
        self.set_edits(s);
        if let Some(splits) = self.splits.get(cursor) {
            self.detail
                .markers
                .retain(|m| m.kind != StudioMarkerKind::Split);
            self.detail.markers.extend(splits.iter().cloned());
            self.detail.markers.sort_by_key(|m| m.frame);
            self.detail.summary.marker_count = self.detail.markers.len();
        }
        self.applied(step.id, step.by, &step.label)
    }
}

/// The split points of a take (edit-list markers in the service).
fn split_markers(detail: &StudioTakeDetail) -> Vec<StudioMarker> {
    detail
        .markers
        .iter()
        .filter(|m| m.kind == StudioMarkerKind::Split)
        .cloned()
        .collect()
}

/// One step that adds markers (split points among them), so undo can take them back.
impl DemoTake {
    pub(super) fn marker_step(&mut self, label: &str, by: StudioCaller) -> StudioEditApplied {
        let state = self.detail.edits.clone();
        self.push(label, by, Vec::new(), state)
    }
}

/// The length of the union of `cuts`, in frames.
pub(super) fn cut_frames(cuts: &[StudioCut]) -> u64 {
    let mut spans: Vec<(u64, u64)> = cuts.iter().map(|c| (c.from, c.to.max(c.from))).collect();
    spans.sort_unstable();
    let mut total = 0;
    let mut open: Option<(u64, u64)> = None;
    for (a, b) in spans {
        open = match open {
            Some((s, e)) if a <= e => Some((s, e.max(b))),
            Some((s, e)) => {
                total += e - s;
                Some((a, b))
            }
            None => Some((a, b)),
        };
    }
    total + open.map_or(0, |(s, e)| e - s)
}

/// The demo's takes.
pub(super) struct TakesDemo {
    /// Newest first.
    pub(super) takes: Vec<DemoTake>,
    /// Trashed takes available for Undo (`(take, trash_entry)`).
    pub(super) trashed: Vec<(DemoTake, String)>,
    /// Take id currently playing back in demo, if any.
    pub(super) playing_take: Option<String>,
    /// Simulated Trash-unavailable reason (for tests).
    pub(super) trash_unavailable_reason: Option<String>,
    next: u32,
    /// Last active playback `(dir, frame, total_frames)` for `StudioPlayStop`.
    last_playback: Option<(PathBuf, u64, u64)>,
    /// Last `StudioPeaksGrew` emitted `(take, frames, instant)` for 1 Hz throttling.
    last_peaks_grew: Option<(String, u64, Instant)>,
}

/// Bytes per frame of a track: 24-bit for the sources, 32-bit float for the mix (D17.5).
fn bytes_per_frame(channels: u16, format: &str) -> u64 {
    u64::from(channels) * if format == "f32" { 4 } else { 3 }
}

fn track(name: &str, channels: u16, format: &str, frames: u64) -> StudioTrackInfo {
    StudioTrackInfo {
        name: name.into(),
        file: format!("{name}.wav"),
        channels,
        sample_format: format.into(),
        frames,
        size_bytes: frames * bytes_per_frame(channels, format),
        exists: true,
    }
}

fn summary(id: &str, name: &str, started: &str, stopped: &str, secs: f64) -> StudioTakeSummary {
    let n = frames(secs);
    let tracks = vec![
        track("PodMic USB", 1, "i24", n),
        track("TX1", 1, "i24", n),
        track("Mix", 2, "f32", n),
    ];
    let size = tracks.iter().map(|t| t.size_bytes).sum();
    StudioTakeSummary {
        id: id.into(),
        name: name.into(),
        path: PathBuf::from("Norse Voice").join(id),
        started_iso: started.into(),
        stopped_iso: Some(stopped.into()),
        rate: RATE,
        frames: n,
        duration_secs: secs,
        edited_frames: n,
        edited_duration_secs: secs,
        channels: 4,
        tracks,
        state: StudioTakeState::Complete,
        size_bytes: size,
        marker_count: 0,
        pause_count: 0,
        has_edits: false,
        edits_version: None,
    }
}

fn detail(summary: StudioTakeSummary) -> StudioTakeDetail {
    StudioTakeDetail {
        summary,
        markers: Vec::new(),
        pauses: Vec::new(),
        edits: StudioEditState {
            version: 0,
            edited_frames: 0,
            ..StudioEditState::default()
        },
        script_parts: Vec::new(),
        line_takes: Vec::new(),
        room_tone: None,
        early_speech: None,
    }
}

fn marker(id: &str, secs: f64, kind: StudioMarkerKind, label: &str) -> StudioMarker {
    StudioMarker {
        id: id.into(),
        frame: frames(secs),
        kind,
        label: label.into(),
        by: Some(StudioCaller::User),
    }
}

/// How long a sound lasts in the demo when nothing else says (the demo keeps no clip lengths).
const DEMO_HIT_SECS: f64 = 4.0;

/// The take's soundboard sounds, from its soundboard markers (the service keeps them as
/// `[[soundboard_hit]]` in `take.toml`): each from its marker to [`DEMO_HIT_SECS`] later, or to
/// the next soundboard marker or the end of the take when that comes first.
pub(super) fn soundboard_hits(take: &StudioTakeDetail) -> Vec<StudioSoundboardHit> {
    let marks: Vec<&StudioMarker> = take
        .markers
        .iter()
        .filter(|m| m.kind == StudioMarkerKind::Soundboard)
        .collect();
    let end = take.summary.frames;
    let rate = f64::from(take.summary.rate.max(1));
    marks
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let next = marks.get(i + 1).map_or(end, |n| n.frame);
            let to = (m.frame + (DEMO_HIT_SECS * rate) as u64).min(next).min(end);
            StudioSoundboardHit {
                pad: format!("demo-{}", slug(&m.label)),
                bank: None,
                label: m.label.clone(),
                from_frame: m.frame,
                to_frame: (to > m.frame).then_some(to),
                by: m.by.unwrap_or(StudioCaller::User),
                removed: false,
            }
        })
        .collect()
}

/// `Drum roll` → `drum-roll`.
fn slug(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    s.trim_matches('-').to_owned()
}

/// "Episode 12": a plain take with a Soundboard track and the sounds played into it, so the
/// blocks on the Soundboard track show in the demo.
fn episode_12() -> DemoTake {
    let mut s = summary(
        "2026-12-12_2011_episode-12",
        "Episode 12",
        "2026-12-12T20:11:00",
        "2026-12-12T20:49:40",
        2320.0,
    );
    let mix = s.tracks.len() - 1;
    s.tracks
        .insert(mix, track("Soundboard", 2, "i24", s.frames));
    s.channels = s.tracks.iter().map(|t| t.channels).sum();
    s.size_bytes = s.tracks.iter().map(|t| t.size_bytes).sum();
    let mut d = detail(s);
    let sound = |id: &str, secs: f64, label: &str, by: StudioCaller| StudioMarker {
        by: Some(by),
        ..marker(id, secs, StudioMarkerKind::Soundboard, label)
    };
    d.markers = vec![
        sound("m1", 4.0, "Intro theme", StudioCaller::User),
        sound("m2", 610.0, "Applause", StudioCaller::User),
        sound("m3", 1402.0, "Drum roll", StudioCaller::Agent),
        sound("m4", 2290.0, "Outro", StudioCaller::User),
    ];
    d.summary.marker_count = d.markers.len();
    d.edits.edited_frames = d.summary.frames;
    DemoTake::new(d)
}

/// "Episode 13": 41:07, a pause, markers, two cuts, three parts and takes per line.
fn episode_13() -> DemoTake {
    let s = summary(
        "2026-12-13_1004_episode-13",
        "Episode 13",
        "2026-12-13T10:04:00",
        "2026-12-13T10:46:02",
        2467.0,
    );
    let n = s.frames;
    let mut d = detail(s);
    d.markers = vec![
        marker("m1", 300.0, StudioMarkerKind::User, "Setup"),
        marker("m2", 731.0, StudioMarkerKind::Mistake, ""),
        marker("m3", 1680.0, StudioMarkerKind::Pause, "Paused 0:42"),
        marker("m4", 2112.0, StudioMarkerKind::User, "Good take"),
    ];
    d.pauses = vec![StudioPause {
        at_frame: frames(1680.0),
        wall_start: "2026-12-13T10:32:00".into(),
        wall_end: Some("2026-12-13T10:32:42".into()),
        seconds: Some(42),
        by: PauseOrigin::You,
        reason: "user".into(),
    }];
    d.summary.marker_count = d.markers.len();
    d.summary.pause_count = d.pauses.len();
    d.line_takes = vec![
        line(0, "Plug the mic into a USB port.", &[(20.0, 23.5)], 0),
        line(
            1,
            "Then open Voice and pick the Recording studio tab.",
            &[(24.0, 28.0), (29.5, 33.4)],
            1,
        ),
        line(
            2,
            "It shows the mixer at the top and your takes below.",
            &[(34.0, 37.9)],
            0,
        ),
    ];
    d.edits.edited_frames = n;
    let mut take = DemoTake::new(d);
    let you = StudioCaller::User;
    take.step(
        "Cut 12:20.0\u{2013}12:31.2",
        you,
        vec![StudioEditOp::Cut {
            from: frames(740.0),
            to: frames(751.2),
            why: "you".into(),
        }],
    );
    let split = |at: f64, name: &str| StudioEditOp::Split {
        at: frames(at),
        name: name.into(),
    };
    take.step(
        "Split into parts",
        you,
        vec![
            split(0.0, "Intro"),
            split(300.0, "Setup"),
            split(1110.0, "First test"),
        ],
    );
    take.step(
        "Retake line 2",
        you,
        vec![StudioEditOp::Cut {
            from: frames(24.0),
            to: frames(29.5),
            why: "retake".into(),
        }],
    );
    take
}

fn line(index: usize, text: &str, spans: &[(f64, f64)], chosen: usize) -> LineTakesGroup {
    LineTakesGroup {
        line_id: format!("L-{index:03}"),
        line_index: index,
        text: text.into(),
        takes: spans
            .iter()
            .enumerate()
            .map(|(i, (a, b))| LineTake {
                take_no: i as u32 + 1,
                from_frame: frames(*a),
                to_frame: frames(*b),
                duration_secs: b - a,
                chosen: i == chosen,
            })
            .collect(),
    }
}

impl TakesDemo {
    pub(super) fn new() -> Self {
        let plain = |s: StudioTakeSummary| {
            let mut d = detail(s);
            d.edits.edited_frames = d.summary.frames;
            DemoTake::new(d)
        };
        TakesDemo {
            takes: vec![
                episode_13(),
                episode_12(),
                plain(summary(
                    "2026-12-12_1930_voice-test",
                    "Voice test",
                    "2026-12-12T19:30:00",
                    "2026-12-12T19:30:52",
                    52.0,
                )),
            ],
            trashed: Vec::new(),
            playing_take: None,
            trash_unavailable_reason: None,
            next: 1,
            last_playback: None,
            last_peaks_grew: None,
        }
    }

    pub(super) fn get(&self, id: &str) -> Option<&DemoTake> {
        self.takes.iter().find(|t| t.id() == id)
    }

    pub(super) fn get_mut(&mut self, id: &str) -> Result<&mut DemoTake, String> {
        self.takes.iter_mut().find(|t| t.id() == id).ok_or_else(|| {
            format!("There is no take called {id}. It may have been moved to the trash. Pick another take.")
        })
    }

    /// A new, empty take that is being recorded. Returns its summary.
    pub(super) fn start(&mut self, name: Option<String>) -> StudioTakeSummary {
        let n = self.next;
        self.next += 1;
        let name = name.unwrap_or_else(|| format!("Take {n}"));
        let id = format!("2026-12-13_1100_demo-take-{n}");
        let mut s = summary(&id, &name, "2026-12-13T11:00:00", "", 0.0);
        s.stopped_iso = None;
        s.state = StudioTakeState::Recording;
        let take = DemoTake::new(detail(s.clone()));
        self.takes.insert(0, take);
        s
    }

    /// The take grew to `secs` (while recording, and when it stops).
    pub(super) fn grow(&mut self, id: &str, secs: f64, done: bool) -> Option<StudioTakeSummary> {
        let t = self.takes.iter_mut().find(|t| t.id() == id)?;
        let n = frames(secs);
        let s = &mut t.detail.summary;
        s.frames = n;
        s.duration_secs = secs;
        for tr in &mut s.tracks {
            tr.frames = n;
            tr.size_bytes = n * bytes_per_frame(tr.channels, &tr.sample_format);
        }
        s.size_bytes = s.tracks.iter().map(|t| t.size_bytes).sum();
        if done {
            s.state = StudioTakeState::Complete;
            s.stopped_iso = Some("2026-12-13T11:30:00".into());
        } else {
            s.state = StudioTakeState::Recording;
        }
        let edits = StudioEditState {
            edited_frames: n.saturating_sub(cut_frames(&t.detail.edits.cuts)),
            ..t.detail.edits.clone()
        };
        t.set_edits(edits);
        Some(t.detail.summary.clone())
    }

    /// Gives the take a Soundboard track (before Mix) when it has none.
    pub(super) fn ensure_soundboard_track(&mut self, id: &str) {
        let Ok(t) = self.get_mut(id) else {
            return;
        };
        let s = &mut t.detail.summary;
        if s.tracks.iter().any(|tr| tr.name == "Soundboard") {
            return;
        }
        let at = s
            .tracks
            .iter()
            .position(|tr| tr.name == "Mix")
            .unwrap_or(s.tracks.len());
        s.tracks.insert(at, track("Soundboard", 2, "i24", s.frames));
        s.channels = s.tracks.iter().map(|tr| tr.channels).sum();
        s.size_bytes = s.tracks.iter().map(|tr| tr.size_bytes).sum();
    }

    /// Adds a marker to a take; returns it with its id.
    pub(super) fn add_marker(
        &mut self,
        id: &str,
        frame: u64,
        kind: StudioMarkerKind,
        label: Option<String>,
        by: StudioCaller,
    ) -> Result<StudioMarker, String> {
        let t = self.get_mut(id)?;
        let marker = StudioMarker {
            id: format!("m{}", t.detail.markers.len() + 1),
            frame,
            kind,
            label: label.unwrap_or_default(),
            by: Some(by),
        };
        t.detail.markers.push(marker.clone());
        t.detail.markers.sort_by_key(|m| m.frame);
        t.detail.summary.marker_count = t.detail.markers.len();
        Ok(marker)
    }

    /// One edit step on a take that is not being recorded (Clean up: not while paused either).
    pub(super) fn edit(
        &mut self,
        id: &str,
        label: &str,
        by: StudioCaller,
        expect: Option<u64>,
        ops: &[StudioEditOp],
    ) -> Result<StudioEditApplied, String> {
        self.edit_when(id, label, by, expect, ops, None)
    }

    /// One edit step; `paused` is the frames recorded so far when the take is open and paused,
    /// which research 05, 6.3 allows (only what is recorded so far can be cut).
    pub(super) fn edit_when(
        &mut self,
        id: &str,
        label: &str,
        by: StudioCaller,
        expect: Option<u64>,
        ops: &[StudioEditOp],
        paused: Option<u64>,
    ) -> Result<StudioEditApplied, String> {
        let t = self.get_mut(id)?;
        check_version(t, expect)?;
        if t.detail.summary.state == StudioTakeState::Recording && paused.is_none() {
            return Err("Editing works when you pause or stop the recording.".into());
        }
        if ops.is_empty() {
            return Err("There was nothing to change. Nothing was saved.".into());
        }
        let frames = t.frames().max(paused.unwrap_or(0));
        for op in ops {
            if let StudioEditOp::Cut { from, to, .. } | StudioEditOp::Silence { from, to, .. } = op
                && (from >= to || *to > frames)
            {
                return Err(format!(
                    "The range {from} to {to} is not inside the take (0 to {frames} frames). \
                     Nothing was changed."
                ));
            }
        }
        Ok(t.step(label, by, ops.to_vec()))
    }

    #[cfg(test)]
    pub(super) fn set_tracks(&mut self, count: usize) {
        let Some(t) = self.takes.first_mut() else {
            return;
        };
        let n = t.detail.summary.frames;
        let all = [
            ("PodMic USB", 1, "i24"),
            ("TX1", 1, "i24"),
            ("TX2", 1, "i24"),
            ("Guest", 1, "i24"),
            ("Soundboard", 2, "i24"),
        ];
        let count = count.clamp(1, 6);
        let mut tracks: Vec<StudioTrackInfo> = all
            .iter()
            .take(count - 1)
            .map(|(name, ch, fmt)| track(name, *ch, fmt, n))
            .collect();
        tracks.push(track("Mix", 2, "f32", n));
        t.detail.summary.channels = tracks.iter().map(|tr| tr.channels).sum();
        t.detail.summary.size_bytes = tracks.iter().map(|tr| tr.size_bytes).sum();
        t.detail.summary.tracks = tracks;
    }
}

fn check_version(t: &DemoTake, expect: Option<u64>) -> Result<(), String> {
    match expect {
        Some(v) if v != t.detail.edits.version => Err(format!(
            "The take was changed in the meantime (version {} now, not {v}). Look at it again, \
             then try again.",
            t.detail.edits.version
        )),
        _ => Ok(()),
    }
}

/// An id for the `n`-th thing a step made: `c7`, then `c7-1`.
fn id_of(prefix: char, step: u64, n: usize) -> String {
    if n == 0 {
        format!("{prefix}{step}")
    } else {
        format!("{prefix}{step}-{n}")
    }
}

/// One operation on an edit state.
fn apply(e: &mut StudioEditState, op: &StudioEditOp, by: StudioCaller, step: u64) {
    match op.clone() {
        StudioEditOp::Cut { from, to, why } => {
            let id = id_of('c', step, e.cuts.iter().filter(|c| c.step == step).count());
            e.cuts.push(StudioCut {
                id,
                from,
                to,
                why: if why.is_empty() { "you".into() } else { why },
                by,
                step,
            });
        }
        StudioEditOp::Restore { id } => e.cuts.retain(|c| c.id != id),
        StudioEditOp::RestoreRange { from, to } => e.cuts.retain(|c| c.to <= from || c.from >= to),
        StudioEditOp::Split { at, name } => {
            e.parts.retain(|p| p.at != at);
            e.parts.push(StudioPart {
                at,
                name,
                plays_at: None,
            });
            e.parts.sort_by_key(|p| p.at);
        }
        StudioEditOp::RemovePart { at } => e.parts.retain(|p| p.at != at),
        StudioEditOp::RenamePart { at, name } => {
            if let Some(p) = e.parts.iter_mut().find(|p| p.at == at) {
                p.name = name;
            } else if at == 0 {
                e.parts.push(StudioPart {
                    at: 0,
                    name,
                    plays_at: None,
                });
                e.parts.sort_by_key(|p| p.at);
            }
        }
        StudioEditOp::Silence {
            track,
            from,
            to,
            fill,
        } => {
            let mine = e
                .silences
                .iter()
                .filter(|s| s.id == id_of('s', step, 0) || s.id.starts_with(&format!("s{step}-")))
                .count();
            let id = id_of('s', step, mine);
            e.silences.push(StudioSilenceEntry {
                id,
                track,
                from,
                to,
                fill,
            });
        }
        StudioEditOp::RemoveSilence { id } => e.silences.retain(|s| s.id != id),
        StudioEditOp::Shift { track, samples } => {
            e.shifts.retain(|s| s.track != track);
            if samples != 0 {
                e.shifts.push(StudioTrackShift { track, samples });
            }
        }
    }
}

/// A made-up voice: phrases of 3 to 4 s with short gaps, syllables inside.
fn level(frame: u64, seed: u64) -> f32 {
    let t = frame as f64 / f64::from(RATE);
    let phrase = (t / 4.5).floor();
    let within = t - phrase * 4.5;
    let h = (phrase as u64 ^ seed)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .rotate_left(17);
    let len = 3.0 + (h % 1000) as f64 / 1000.0 * 1.2;
    if within > len {
        return 0.006;
    }
    let syllable = (within * 5.3 * std::f64::consts::PI).sin().abs();
    let loud = 0.25 + 0.45 * ((h >> 12) % 100) as f64 / 100.0;
    (loud * (0.3 + 0.7 * syllable)) as f32
}

/// One sample of the made-up voice: the level above on a voiced tone (a low fundamental and two
/// harmonics), so the timeline has a real wave to show when zoomed in to milliseconds.
fn sample(frame: u64, seed: u64) -> f32 {
    let t = frame as f64 / f64::from(RATE);
    let f0 = 110.0 + (seed % 5) as f64 * 12.0;
    let w = std::f64::consts::TAU * f0 * t;
    let tone = 0.62 * w.sin() + 0.28 * (2.0 * w + 0.7).sin() + 0.10 * (3.0 * w + 1.9).sin();
    level(frame, seed) * tone as f32
}

/// Bins of at most this many frames are made from the samples themselves.
const SAMPLE_BINS_UP_TO: u64 = 64;

fn waveform(from: u64, to: u64, points: u32, seed: u64) -> Vec<WaveformBin> {
    let points = points.clamp(1, MAX_POINTS) as u64;
    let span = to.saturating_sub(from);
    if span.div_ceil(points) <= SAMPLE_BINS_UP_TO {
        return (0..points)
            .map(|i| {
                let a = from + span * i / points;
                let b = (from + span * (i + 1) / points).max(a + 1);
                let (mut min, mut max, mut sq) = (f32::MAX, f32::MIN, 0.0f64);
                for f in a..b {
                    let v = sample(f, seed);
                    min = min.min(v);
                    max = max.max(v);
                    sq += f64::from(v) * f64::from(v);
                }
                WaveformBin {
                    min,
                    max,
                    rms: (sq / (b - a) as f64).sqrt() as f32,
                }
            })
            .collect();
    }
    (0..points)
        .map(|i| {
            let mid = from + span * (2 * i + 1) / (2 * points);
            let a = level(mid, seed);
            WaveformBin {
                min: -a,
                max: a * 0.96,
                rms: a * 0.38,
            }
        })
        .collect()
}

/// Emits `Event::StudioPeaksGrew` at most once per second while a demo recording grows.
fn maybe_emit_peaks_grew(s: &mut StudioDemo) {
    if !s.transport.is_recording() {
        return;
    }
    let Some(id) = s.transport.take_id().map(str::to_owned) else {
        return;
    };
    let status = s.transport.status();
    let pos_frames = status.position_frames;
    if pos_frames == 0 {
        return;
    }
    let now = Instant::now();
    if let Some((prev_id, prev_frames, prev_at)) = &s.takes.last_peaks_grew
        && prev_id == &id
        && (pos_frames <= *prev_frames || now.duration_since(*prev_at) < Duration::from_secs(1))
    {
        return;
    }
    s.takes.last_peaks_grew = Some((id.clone(), pos_frames, now));
    s.takes.grow(&id, status.position_secs, false);
    s.emit(Event::StudioPeaksGrew {
        take: id,
        frames: pos_frames,
    });
}

/// Answers the takes' requests.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    maybe_emit_peaks_grew(s);
    Handled::Done(match req {
        Request::StudioListTakes => Ok(Response::StudioTakes {
            takes: s
                .takes
                .takes
                .iter()
                .map(|t| t.detail.summary.clone())
                .collect(),
        }),
        Request::StudioGetTake { take } => s.takes.get_mut(&take).map(|t| Response::StudioTake {
            take: t.detail.clone(),
        }),
        Request::StudioRecoverTake { take } => recover(s, &take),
        Request::StudioRenameTake { take, name } => rename(s, &take, &name),
        Request::StudioListSoundboardHits { take } => {
            s.takes
                .get_mut(&take)
                .map(|t| Response::StudioSoundboardHits {
                    take: take.clone(),
                    rate: t.detail.summary.rate,
                    hits: soundboard_hits(&t.detail)
                        .into_iter()
                        .enumerate()
                        .map(|(i, mut h)| {
                            h.removed = t.removed_hits.contains(&(i as u32));
                            h
                        })
                        .collect(),
                    can_undo: !t.hit_undo.is_empty(),
                })
        }
        Request::StudioSoundboardHitsEdit {
            take,
            remove,
            restore,
            undo,
            ..
        } => edit_hits(s, &take, &remove, &restore, undo),
        Request::StudioTrashTake { take, permanent } => trash_take(s, &take, permanent),
        Request::StudioRestoreTake { take, trash_entry } => {
            restore_take(s, &take, trash_entry.as_deref())
        }
        Request::StudioGetWaveform {
            take,
            track,
            from_frame,
            to_frame,
            points,
        } => match s.takes.get(&take) {
            None => Err(format!("There is no take called {take}.")),
            Some(t) if !t.detail.summary.tracks.iter().any(|x| x.name == track) => Err(format!(
                "The take has no track called {track}. Pick one of its tracks."
            )),
            Some(t) => {
                let total = t.frames();
                let end = to_frame.min(total);
                let from = from_frame.min(end);
                let bins = if from >= end {
                    Vec::new()
                } else {
                    let seed = track.bytes().map(u64::from).sum::<u64>();
                    waveform(from, end, points, seed)
                };
                Ok(Response::StudioWaveform {
                    bins,
                    take,
                    track,
                    from_frame: from,
                    to_frame: end,
                })
            }
        },
        Request::StudioAddTakeMarker {
            take,
            at_frame,
            label,
            kind,
            by,
        } => s
            .takes
            .add_marker(&take, at_frame, kind, label, by)
            .map(|marker| {
                s.emit(Event::StudioMarkerAdded {
                    take,
                    marker: Box::new(marker.clone()),
                });
                Response::StudioMarkerAdded { marker }
            }),
        Request::StudioRemoveTakeMarker { take, id, by: _ } => {
            s.takes.get_mut(&take).and_then(|t| {
                let before = t.detail.markers.len();
                t.detail.markers.retain(|m| m.id != id);
                if t.detail.markers.len() == before {
                    return Err(format!("The take has no marker {id}. Nothing was removed."));
                }
                t.detail.summary.marker_count = t.detail.markers.len();
                Ok(Response::StudioTake {
                    take: t.detail.clone(),
                })
            })
        }
        Request::StudioEditApply {
            take,
            ops,
            by,
            label,
            expect_version,
        } => {
            let paused = paused_here(s, &take);
            s.takes
                .edit_when(&take, &label, by, expect_version, &ops, paused)
                .map(|applied| edited(s, take, applied))
        }
        req @ (Request::StudioEditUndo { .. }
        | Request::StudioEditRedo { .. }
        | Request::StudioEditRevertAgentSince { .. })
            if recording_here(s, edit_take(&req)) =>
        {
            Err("Editing works when you pause or stop the recording.".into())
        }
        Request::StudioEditUndo {
            take,
            by,
            expect_version,
        } => s
            .takes
            .get_mut(&take)
            .and_then(|t| {
                check_version(t, expect_version)?;
                if t.cursor == 0 {
                    return Err("There is nothing to undo on this take.".into());
                }
                let top = &t.steps[t.cursor - 1];
                if by == Some(StudioCaller::Agent) && top.by != StudioCaller::Agent {
                    return Err(
                        "The last edit is yours, not the assistant's, so it was left alone.".into(),
                    );
                }
                Ok(t.move_to(t.cursor - 1))
            })
            .map(|applied| edited(s, take, applied)),
        Request::StudioEditRedo {
            take,
            expect_version,
        } => s
            .takes
            .get_mut(&take)
            .and_then(|t| {
                check_version(t, expect_version)?;
                if t.cursor >= t.steps.len() {
                    return Err("There is nothing to redo on this take.".into());
                }
                Ok(t.move_to(t.cursor + 1))
            })
            .map(|applied| edited(s, take, applied)),
        Request::StudioEditHistory { take } => {
            s.takes.get_mut(&take).map(|t| Response::StudioEditHistory {
                take: take.clone(),
                version: t.detail.edits.version,
                cursor: t.cursor,
                steps: t.steps.clone(),
                state: t.detail.edits.clone(),
            })
        }
        Request::StudioEditRevertAgentSince {
            take,
            since_step,
            expect_version,
        } => s
            .takes
            .get_mut(&take)
            .and_then(|t| {
                check_version(t, expect_version)?;
                t.revert_agent_since(since_step)
            })
            .map(|applied| edited(s, take, applied)),
        Request::StudioPlay {
            take,
            from_frame,
            to_frame,
            speed,
            raw,
        } => play(s, &take, from_frame, to_frame, speed, raw),
        Request::StudioScrub { take, frame, speed } => scrub(s, &take, frame, speed),
        Request::StudioPlayStop => stop_playback(s),
        Request::StudioListLineTakes { take } => {
            s.takes.get_mut(&take).map(|t| Response::StudioLineTakes {
                take: take.clone(),
                lines: t.detail.line_takes.clone(),
            })
        }
        Request::StudioSelectLineTake {
            take,
            line,
            take_no,
            by,
            expect_version,
        } => select_line_take(s, &take, &line, take_no, by, expect_version)
            .map(|applied| edited(s, take, applied)),
        other => return Handled::Pass(other),
    })
}

/// The take an undo, redo or revert is for.
fn edit_take(req: &Request) -> &str {
    match req {
        Request::StudioEditUndo { take, .. }
        | Request::StudioEditRedo { take, .. }
        | Request::StudioEditRevertAgentSince { take, .. } => take,
        _ => "",
    }
}

/// `take` is being recorded right now (not paused).
fn recording_here(s: &StudioDemo, take: &str) -> bool {
    s.transport.is_recording() && s.transport.take_id() == Some(take)
}

/// The frames recorded so far when `take` is open and paused.
fn paused_here(s: &StudioDemo, take: &str) -> Option<u64> {
    (s.transport.is_open() && !s.transport.is_recording() && s.transport.take_id() == Some(take))
        .then(|| s.transport.status().position_frames)
}

fn playback(
    state: PlaybackStatus,
    dir: Option<PathBuf>,
    frame: u64,
    total: u64,
    range_from: Option<u64>,
    range_to: Option<u64>,
    raw: bool,
) -> PlaybackState {
    PlaybackState {
        state,
        dir,
        frame,
        total_frames: total,
        rate: RATE,
        range_from,
        range_to,
        raw,
        error: None,
        warnings: Vec::new(),
    }
}

fn stop_playback(s: &mut StudioDemo) -> Result<Response, String> {
    s.takes.playing_take = None;
    let (dir, frame, total) = match s.takes.last_playback.take() {
        Some((d, f, t)) => (Some(d), f, t),
        None => (None, 0, 0),
    };
    let state = playback(
        PlaybackStatus::Stopped,
        dir,
        frame,
        total,
        None,
        None,
        false,
    );
    s.emit(Event::PlaybackState {
        state: Box::new(state.clone()),
    });
    Ok(Response::PlaybackState { state })
}

/// Edited-time or raw-time playback: refused while recording, as the service does; no sound in the demo.
fn play(
    s: &mut StudioDemo,
    take: &str,
    from: Option<u64>,
    to: Option<u64>,
    speed: Option<f32>,
    raw: bool,
) -> Result<Response, String> {
    let speed = match speed {
        Some(sp) if !sp.is_finite() => {
            return Err("Playback speed must be a finite number.".into());
        }
        Some(sp) => sp.clamp(-4.0, 4.0),
        None => 1.0,
    };
    if speed.abs() < 1e-4 {
        return stop_playback(s);
    }
    if s.transport.is_recording() {
        return Err("Cannot play take while recording is active.".into());
    }
    let from_raw = from.unwrap_or(0);
    if let Some(t_to) = to
        && t_to <= from_raw
    {
        return Err(format!(
            "Invalid playback range: to_frame ({t_to}) must be greater than from_frame ({from_raw})."
        ));
    }
    let t = s.takes.get_mut(take)?;
    let dir = t.detail.summary.path.clone();
    let len = if raw {
        t.frames().max(1)
    } else {
        t.detail.edits.edited_frames.max(1)
    };
    let (status, head, range_from, range_to) = if speed < 0.0 && to.is_none() {
        let end = from.unwrap_or(len).min(len);
        if end == 0 {
            s.takes.last_playback = None;
            (PlaybackStatus::Stopped, 0, Some(0), Some(0))
        } else {
            s.takes.last_playback = Some((dir.clone(), end, len));
            (PlaybackStatus::Playing, end, Some(0), Some(end))
        }
    } else {
        let end = to.unwrap_or(len).min(len);
        if end <= from_raw {
            return Err(format!(
                "Invalid playback range: to_frame ({end}) must be greater than from_frame ({from_raw})."
            ));
        }
        s.takes.last_playback = Some((dir.clone(), from_raw, len));
        (PlaybackStatus::Playing, from_raw, Some(from_raw), Some(end))
    };
    let state = playback(status, Some(dir), head, len, range_from, range_to, raw);
    s.takes.playing_take = (status == PlaybackStatus::Playing).then(|| take.to_owned());
    s.emit(Event::PlaybackState {
        state: Box::new(state.clone()),
    });
    Ok(Response::PlaybackState { state })
}

/// 40 ms crossfaded varispeed scrub slice (no sound in the demo).
fn scrub(s: &mut StudioDemo, take: &str, frame: u64, speed: f32) -> Result<Response, String> {
    if !speed.is_finite() {
        return Err("Scrub speed must be a finite number.".into());
    }
    if s.transport.is_recording() {
        return Err("Cannot play take while recording is active.".into());
    }
    let t = s.takes.get_mut(take)?;
    let dir = t.detail.summary.path.clone();
    let len = t.detail.edits.edited_frames;
    let head = frame.min(len);
    let speed = speed.clamp(-4.0, 4.0);
    let status = if speed.abs() < 1e-4 {
        s.takes.last_playback = None;
        PlaybackStatus::Stopped
    } else {
        s.takes.last_playback = Some((dir.clone(), head, len));
        PlaybackStatus::Playing
    };
    let state = playback(status, Some(dir), head, len, None, None, false);
    s.emit(Event::PlaybackState {
        state: Box::new(state.clone()),
    });
    Ok(Response::PlaybackState { state })
}

/// Announces an edit step and gives the answer.
pub(super) fn edited(s: &mut StudioDemo, take: String, applied: StudioEditApplied) -> Response {
    s.emit(Event::StudioTakeEdited {
        take: take.clone(),
        version: applied.version,
        step: Box::new(StudioEditStep {
            id: applied.step,
            by: applied.by,
            label: applied.label.clone(),
            tool: None,
            time: "2026-12-13T11:20:00".into(),
            change_count: 1,
            reverted: false,
        }),
        edited_frames: applied.edited_frames,
    });
    Response::StudioEditApplied { take, applied }
}

fn recover(s: &mut StudioDemo, take: &str) -> Result<Response, String> {
    let live = s.transport.take_id().is_some_and(|id| id == take) && s.transport.is_open();
    let t = s.takes.get_mut(take)?;
    if live {
        return Err("This take is being recorded now. Stop it first.".into());
    }
    if t.detail.summary.state != StudioTakeState::Recording {
        return Err(format!(
            "\"{}\" was stopped cleanly, so there is nothing to repair.",
            t.detail.summary.name
        ));
    }
    t.detail.summary.state = StudioTakeState::Recovered;
    let detail = t.detail.clone();
    s.emit(Event::StudioTakeChanged {
        take: Box::new(detail.summary.clone()),
    });
    Ok(Response::StudioTake { take: detail })
}

/// Gives a stopped take a new display name (the service changes only `take.toml`).
/// "Remove from mix" in the demo: only the marks change (there is no audio to rebuild).
fn edit_hits(
    s: &mut StudioDemo,
    take: &str,
    remove: &[u32],
    restore: &[u32],
    undo: bool,
) -> Result<Response, String> {
    let live = s.transport.take_id().is_some_and(|id| id == take) && s.transport.is_open();
    if live {
        return Err(
            "Stop the recording before changing this take's mix. Nothing was changed.".into(),
        );
    }
    let t = s.takes.get_mut(take)?;
    let count = soundboard_hits(&t.detail).len() as u32;
    if let Some(i) = remove.iter().chain(restore).find(|&&i| i >= count) {
        return Err(format!(
            "There is no soundboard hit {} in this take (it has {count}). Nothing was changed.",
            i + 1
        ));
    }
    if undo {
        t.removed_hits = t
            .hit_undo
            .pop()
            .ok_or("There is no earlier version of the mix to go back to.")?;
    } else {
        t.hit_undo.push(t.removed_hits.clone());
        t.removed_hits.extend(remove);
        for i in restore {
            t.removed_hits.remove(i);
        }
    }
    let job_id = format!("hits-demo-{}", t.hit_undo.len());
    s.emit(Event::StudioSoundboardHitsProgress {
        job_id: job_id.clone(),
        take: take.to_owned(),
        fraction: 1.0,
    });
    s.emit(Event::StudioSoundboardHitsDone {
        job_id: job_id.clone(),
        take: take.to_owned(),
        error: None,
        note: Some(
            "The demo marks the change; the service makes the new version of the mix.".into(),
        ),
    });
    Ok(Response::StudioSoundboardHitsJob {
        job_id,
        take: take.to_owned(),
        done: false,
        note: None,
    })
}

fn rename(s: &mut StudioDemo, take: &str, name: &str) -> Result<Response, String> {
    let live = s.transport.take_id().is_some_and(|id| id == take) && s.transport.is_open();
    if live {
        return Err("Stop the recording before renaming this take.".into());
    }
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(format!(
            "Could not rename take {take:?}: give 1 to 120 characters."
        ));
    }
    let t = s.takes.get_mut(take)?;
    t.detail.summary.name = name.to_owned();
    let detail = t.detail.clone();
    s.emit(Event::StudioTakeChanged {
        take: Box::new(detail.summary.clone()),
    });
    Ok(Response::StudioTake { take: detail })
}

fn select_line_take(
    s: &mut StudioDemo,
    take: &str,
    line: &str,
    take_no: u32,
    by: StudioCaller,
    expect: Option<u64>,
) -> Result<StudioEditApplied, String> {
    let t = s.takes.get_mut(take)?;
    check_version(t, expect)?;
    let group = t
        .detail
        .line_takes
        .iter_mut()
        .find(|g| g.line_id == line)
        .ok_or_else(|| format!("The take has no line {line}."))?;
    if !group.takes.iter().any(|x| x.take_no == take_no) {
        return Err(format!(
            "Line {} has no take {take_no}. It has {}.",
            group.line_index + 1,
            group.takes.len()
        ));
    }
    for x in &mut group.takes {
        x.chosen = x.take_no == take_no;
    }
    let label = format!("Choose take {take_no} of line {}", group.line_index + 1);
    Ok(t.step(&label, by, Vec::new()))
}

fn trash_take(s: &mut StudioDemo, take: &str, permanent: bool) -> Result<Response, String> {
    if s.transport.is_open() {
        return Err("Stop recording first before moving a take to Trash.".into());
    }
    if s.takes.playing_take.as_deref() == Some(take) {
        return Err("Stop playback first before moving this take to Trash.".into());
    }
    let Some(pos) = s.takes.takes.iter().position(|t| t.id() == take) else {
        return Err(format!(
            "There is no take called {take}. It may have been moved to the trash."
        ));
    };
    if let Some(reason) = s.takes.trash_unavailable_reason.clone()
        && !permanent
    {
        return Ok(Response::StudioTrashUnavailable {
            take: take.to_owned(),
            reason,
        });
    }
    if permanent && s.takes.trash_unavailable_reason.is_none() {
        return Err(
            "Trash is available on this filesystem; move the take to Trash instead of deleting permanently."
                .into(),
        );
    }

    let removed = s.takes.takes.remove(pos);
    let take_name = removed.detail.summary.name.clone();
    if permanent {
        s.transport.on_take_trashed(take, None);
        s.emit(Event::StudioTakeRemoved {
            take: take.to_owned(),
        });
        s.emit(Event::StudioTransportChanged {
            status: Box::new(s.transport.status()),
        });
        return Ok(Response::StudioTakeRemoved {
            take: take.to_owned(),
            trash_path: None,
            trash_entry: None,
            permanent: true,
        });
    }

    let mut entry = take.to_owned();
    let mut seq = 2u32;
    while s.takes.trashed.iter().any(|(_, e)| e == &entry) {
        entry = format!("{take}.{seq}");
        seq += 1;
    }
    let trash_path = PathBuf::from("/tmp/norse-voice-demo/Trash/files").join(&entry);
    s.takes.trashed.push((removed, entry.clone()));
    s.transport.on_take_trashed(
        take,
        Some(nv_ipc::TrashedTakeSummary {
            id: take.to_owned(),
            name: take_name,
            trash_path: trash_path.clone(),
            trash_entry: entry.clone(),
            deleted_at: "2026-12-14T12:00:00".into(),
        }),
    );
    s.emit(Event::StudioTakeRemoved {
        take: take.to_owned(),
    });
    s.emit(Event::StudioTransportChanged {
        status: Box::new(s.transport.status()),
    });
    Ok(Response::StudioTakeRemoved {
        take: take.to_owned(),
        trash_path: Some(trash_path),
        trash_entry: Some(entry),
        permanent: false,
    })
}

fn restore_take(
    s: &mut StudioDemo,
    take: &str,
    trash_entry: Option<&str>,
) -> Result<Response, String> {
    let pos =
        s.takes.trashed.iter().rposition(|(t, entry)| {
            t.id() == take && trash_entry.is_none_or(|wanted| entry == wanted)
        });
    let Some(idx) = pos else {
        return Err(format!("No trashed take {take:?} was found to restore."));
    };
    if s.takes.takes.iter().any(|t| t.id() == take) {
        return Err(format!("Cannot restore take {take:?}: it already exists."));
    }
    let (restored, entry) = s.takes.trashed.remove(idx);
    let detail = restored.detail.clone();
    s.takes.takes.push(restored);
    s.takes.takes.sort_by(|a, b| {
        b.detail
            .summary
            .started_iso
            .cmp(&a.detail.summary.started_iso)
            .then_with(|| b.id().cmp(a.id()))
    });
    s.transport.on_take_restored(&entry);
    s.emit(Event::StudioTakeAdded {
        take: Box::new(detail.summary.clone()),
    });
    s.emit(Event::StudioTransportChanged {
        status: Box::new(s.transport.status()),
    });
    Ok(Response::StudioTake { take: detail })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(from: u64, to: u64) -> StudioCut {
        StudioCut {
            id: String::new(),
            from,
            to,
            why: String::new(),
            by: StudioCaller::User,
            step: 0,
        }
    }

    #[test]
    fn overlapping_cuts_count_once() {
        assert_eq!(cut_frames(&[]), 0);
        assert_eq!(cut_frames(&[cut(0, 10), cut(5, 15), cut(20, 30)]), 25);
        assert_eq!(cut_frames(&[cut(20, 30), cut(0, 10)]), 20);
    }

    #[test]
    fn the_seeded_take_has_its_edits_and_they_undo_and_redo() {
        let mut d = TakesDemo::new();
        let id = d.takes[0].id().to_owned();
        let t = d.get_mut(&id).unwrap();
        assert_eq!(t.detail.edits.cuts.len(), 2);
        assert_eq!(t.detail.edits.parts.len(), 3);
        let full = t.frames();
        let edited = t.detail.summary.edited_frames;
        assert_eq!(edited, full - frames(11.2) - frames(5.5));
        let v = t.detail.edits.version;
        t.move_to(t.cursor - 1);
        assert_eq!(t.detail.edits.cuts.len(), 1, "undo takes the last cut back");
        assert!(t.detail.edits.version > v, "every change has a new version");
        t.move_to(t.cursor + 1);
        assert_eq!(t.detail.edits.cuts.len(), 2);
        // A wrong version is refused.
        assert!(
            d.edit(&id, "Cut", StudioCaller::User, Some(0), &[])
                .is_err()
        );
    }

    #[test]
    fn reverting_the_assistant_keeps_the_persons_steps() {
        let mut d = TakesDemo::new();
        let id = d.takes[0].id().to_owned();
        let cut = |a: f64, b: f64| StudioEditOp::Cut {
            from: frames(a),
            to: frames(b),
            why: "you".into(),
        };
        let agent = StudioCaller::Agent;
        let a1 = d
            .edit(&id, "Tighten pauses", agent, None, &[cut(100.0, 101.0)])
            .unwrap();
        d.edit(&id, "Cut", StudioCaller::User, None, &[cut(200.0, 201.0)])
            .unwrap();
        d.edit(&id, "Cut more", agent, None, &[cut(300.0, 301.0)])
            .unwrap();
        let t = d.get_mut(&id).unwrap();
        assert_eq!(t.detail.edits.cuts.len(), 5);
        let r = t.revert_agent_since(a1.step).unwrap();
        assert_eq!(r.by, StudioCaller::User);
        let froms: Vec<u64> = t.detail.edits.cuts.iter().map(|c| c.from).collect();
        assert!(froms.contains(&frames(200.0)), "the person's cut stays");
        assert!(!froms.contains(&frames(100.0)) && !froms.contains(&frames(300.0)));
        assert_eq!(t.detail.edits.cuts.len(), 3);
        // Once more: nothing of the assistant's is left.
        assert!(t.revert_agent_since(a1.step).is_err());
        // Step ids are never used twice, even after an undo.
        let last = t.steps.last().unwrap().id;
        t.move_to(t.cursor - 1);
        let again = t.step("Again", StudioCaller::User, vec![cut(400.0, 401.0)]);
        assert!(again.step > last);
    }

    #[test]
    fn a_waveform_has_the_bins_asked_for_and_stays_in_range() {
        let bins = waveform(0, frames(60.0), 500, 7);
        assert_eq!(bins.len(), 500);
        assert!(
            bins.iter()
                .all(|b| b.min <= b.max && b.max <= 1.0 && b.min >= -1.0)
        );
        assert!(bins.iter().any(|b| b.max > 0.2), "there is a voice");
        assert!(bins.iter().any(|b| b.max < 0.01), "and pauses");
        assert_eq!(waveform(0, 10, 99_999, 1).len(), MAX_POINTS as usize);
    }

    #[test]
    fn a_close_waveform_is_made_of_samples() {
        // One frame per bin: each bin is one sample (min equals max), and the tone swings both
        // ways inside a phrase.
        let from = frames(1.0);
        let bins = waveform(from, from + 480, 480, 7);
        assert!(bins.iter().all(|b| (b.min - b.max).abs() < 1e-6));
        assert!(bins.iter().any(|b| b.max > 0.05) && bins.iter().any(|b| b.min < -0.05));
        // A few frames per bin keep their extremes.
        let b = waveform(from, from + 4800, 600, 7);
        assert!(
            b.iter()
                .all(|b| b.min <= b.max && b.rms <= b.max.abs().max(b.min.abs()))
        );
    }

    #[test]
    fn scrub_varispeed_play_and_clamped_waveform_match_daemon_contracts() {
        let mut s = StudioDemo::new();
        let id = s.takes.takes[0].id().to_owned();
        let len = s.takes.takes[0].detail.edits.edited_frames;
        let total = s.takes.takes[0].frames();

        // StudioGetWaveform clamps to_frame past EOF cleanly.
        let Response::StudioWaveform {
            from_frame,
            to_frame,
            bins,
            ..
        } = s
            .handle(Request::StudioGetWaveform {
                take: id.clone(),
                track: "Mix".into(),
                from_frame: total - 100,
                to_frame: total + 5_000,
                points: 100,
            })
            .unwrap()
        else {
            panic!("expected StudioWaveform");
        };
        assert_eq!((from_frame, to_frame), (total - 100, total));
        assert!(!bins.is_empty());

        // StudioScrub updates head position, clamps past edited length, and stops at speed 0.
        let Response::PlaybackState { state } = s
            .handle(Request::StudioScrub {
                take: id.clone(),
                frame: len + 500,
                speed: 2.0,
            })
            .unwrap()
        else {
            panic!("expected PlaybackState");
        };
        assert_eq!(state.state, PlaybackStatus::Playing);
        assert_eq!(state.frame, len);
        let Response::PlaybackState { state } = s
            .handle(Request::StudioScrub {
                take: id.clone(),
                frame: 12_000,
                speed: 0.0,
            })
            .unwrap()
        else {
            panic!("expected PlaybackState");
        };
        assert_eq!(state.state, PlaybackStatus::Stopped);
        assert_eq!(state.frame, 12_000);

        // Reverse StudioPlay starts at from_frame when to_frame is None, and stops at 0.
        let Response::PlaybackState { state } = s
            .handle(Request::StudioPlay {
                take: id.clone(),
                from_frame: Some(48_000),
                to_frame: None,
                speed: Some(-2.0),
                raw: false,
            })
            .unwrap()
        else {
            panic!("expected PlaybackState");
        };
        assert_eq!(state.state, PlaybackStatus::Playing);
        assert_eq!(state.frame, 48_000);

        let Response::PlaybackState { state } = s
            .handle(Request::StudioPlay {
                take: id,
                from_frame: Some(0),
                to_frame: None,
                speed: Some(-1.0),
                raw: false,
            })
            .unwrap()
        else {
            panic!("expected PlaybackState");
        };
        assert_eq!(state.state, PlaybackStatus::Stopped);
        assert_eq!(state.frame, 0);
    }
}
