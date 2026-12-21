//! The transport state machine: idle, recording, paused, stopped (research 05, 4.4 to 4.7, S3).
//!
//! `Transport` owns the [`Take`] (and the take's [`EditList`]) and decides what is allowed, so
//! the rules live in one tested place:
//!
//! * **Pause** stops writing to all tracks at the same frame, syncs at once and puts a
//!   `[[pause]]` and a seam marker in the journal. While paused, nothing is written: [`Transport::write`]
//!   refuses (D17.20).
//! * **Resume** has three forms ([`ResumeOptions`]): *Resume here*, *Pick up* (the attempt since
//!   the line start becomes a restorable cut, `why = "retake"`) and *Resume with pre-roll* (the
//!   seconds recorded while the pre-roll plays become a restorable cut, `why = "handle"`).
//! * **Stop** closes the files; [`Transport::continue_take`] opens them again, also days later or
//!   after a restart, and turns the stop into a pause with `reason = "continued"`.
//! * **Auto-pause** ([`AutoPauseEvent`]) only ever pauses. Nothing here resumes by itself.
//! * **The agent** ([`Caller::Agent`]) may pause and stop. Start, resume, pick-up and continue
//!   return [`Error::NeedsConfirmation`].
//!
//! Time comes from an injectable [`Clock`]; [`ManualClock`] is for tests.

use crate::caller::Caller;
use crate::edits::{EditList, Op};
use crate::error::{Error, Result};
use crate::journal::{Journal, Marker, MarkerKind, Pause, PauseBy};
use crate::take::{Take, TakeOptions};
use crate::time::{CivilTime, clock_text};
use crate::wav::DEFAULT_RF64_LIMIT;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// Wall-clock source. Injectable so tests can pause for "three days" without waiting.
pub trait Clock {
    fn now(&self) -> CivilTime;
}

/// The system clock, as UTC calendar time. Use [`LocalClock`] for local time.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> CivilTime {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        CivilTime::from_unix_utc(secs)
    }
}

/// The system clock, as local calendar time.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalClock;

impl Clock for LocalClock {
    fn now(&self) -> CivilTime {
        CivilTime::now_local()
    }
}

/// A clock that only moves when told to. Clones share the same time.
#[derive(Clone, Debug)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    pub fn new(start: CivilTime) -> ManualClock {
        ManualClock(Arc::new(AtomicI64::new(start.to_unix_secs())))
    }
    pub fn advance_secs(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> CivilTime {
        CivilTime::from_unix_utc(self.0.load(Ordering::SeqCst))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportState {
    Idle,
    Recording,
    Paused,
    Stopped,
}

/// The four automatic-pause choices (research 05, 4.7, D17.29).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoPauseConfig {
    /// Pause when a transmitter drops out.
    pub tx_dropout: bool,
    /// Pause after this many seconds of silence (10 to 300). `None` is off.
    pub silence_secs: Option<u32>,
    /// Pause at the end of the script.
    pub script_end: bool,
    // "Pause before the computer sleeps" is always on, so it is not a field.
}

impl AutoPauseConfig {
    /// The D17.29 defaults: transmitter dropout on with exactly one wireless source, silence off,
    /// script end on when the prompter is in use.
    pub fn defaults(wireless_sources: usize, script_in_use: bool) -> AutoPauseConfig {
        AutoPauseConfig {
            tx_dropout: wireless_sources == 1,
            silence_secs: None,
            script_end: script_in_use,
        }
    }
}

impl Default for AutoPauseConfig {
    fn default() -> Self {
        AutoPauseConfig::defaults(0, false)
    }
}

/// Something the engine noticed. [`Transport::auto_pause`] decides whether it pauses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoPauseEvent {
    TransmitterDropout {
        tx: String,
    },
    /// The mix has been silent for this long.
    Silence {
        silent_secs: u32,
    },
    ScriptEnd,
    /// logind's `PrepareForSleep`.
    BeforeSleep,
}

/// Why the take is paused automatically, for the line under the time field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoPauseNote {
    /// The journal `reason`.
    pub reason: &'static str,
    /// "TX1 dropped out at 00:12:31. Press P to resume."
    pub message: String,
}

/// How to resume (research 05, 4.4).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ResumeOptions {
    /// *Pick up*: go on from here (a line start or the last marker). Everything from here to the
    /// pause becomes a cut with `why = "retake"`.
    pub pick_up_from: Option<u64>,
    /// *Resume with pre-roll*: seconds (0 to 10) played in the headphones before the point.
    /// Recording starts at once; the same number of seconds becomes a cut with `why = "handle"`.
    pub preroll_secs: f32,
}

impl ResumeOptions {
    /// *Resume here*.
    pub fn here() -> ResumeOptions {
        ResumeOptions::default()
    }
    /// *Pick up* from `frame`.
    pub fn pick_up(frame: u64) -> ResumeOptions {
        ResumeOptions {
            pick_up_from: Some(frame),
            preroll_secs: 0.0,
        }
    }
    pub fn with_preroll(mut self, secs: f32) -> ResumeOptions {
        self.preroll_secs = secs;
        self
    }
}

/// What the engine should play in the headphones before the new audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreRoll {
    /// First frame to play.
    pub from: u64,
    /// Number of frames to play (shorter than asked if there is not that much audio).
    pub frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resumed {
    /// Where the new audio starts.
    pub at: u64,
    /// Pause length in seconds.
    pub paused_secs: u64,
    pub preroll: Option<PreRoll>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stopped {
    pub dir: PathBuf,
    pub frames: u64,
}

/// What [`Transport::continue_take`] checks.
#[derive(Clone, Debug)]
pub struct ContinueOptions {
    /// Audio bytes per file after which it is RF64.
    pub rf64_limit: u64,
    /// The track names of the current setup; the take is only continued when they are the same.
    pub expect_tracks: Option<Vec<String>>,
    /// Continue even though the take was edited after it was stopped.
    pub allow_edited: bool,
}

impl Default for ContinueOptions {
    fn default() -> Self {
        ContinueOptions {
            rf64_limit: DEFAULT_RF64_LIMIT,
            expect_tracks: None,
            allow_edited: false,
        }
    }
}

/// A snapshot for the UI. No timers here: the UI asks when it draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: TransportState,
    /// The write position (shortest track), in frames.
    pub position: u64,
    /// While paused: seconds since the pause began ("Paused 0:42 (nothing is written)").
    pub paused_secs: Option<u64>,
    /// Set when the pause was automatic.
    pub auto_pause: Option<AutoPauseNote>,
    pub pause_count: usize,
}

/// `00:12:31`
fn hms(frames: u64, rate: u32) -> String {
    let s = frames / u64::from(rate.max(1));
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

pub struct Transport<C: Clock> {
    clock: C,
    config: AutoPauseConfig,
    state: TransportState,
    take: Option<Take>,
    edits: Option<EditList>,
    dir: Option<PathBuf>,
    rate: u32,
    pause_started: Option<CivilTime>,
    note: Option<AutoPauseNote>,
    /// Frames `[from, to)` recorded while a count-in or a pre-roll plays; they become a `handle`
    /// cut once they are on disk.
    handle: Option<(u64, u64)>,
}

impl<C: Clock> Transport<C> {
    pub fn new(clock: C, config: AutoPauseConfig) -> Transport<C> {
        Transport {
            clock,
            config,
            state: TransportState::Idle,
            take: None,
            edits: None,
            dir: None,
            rate: 0,
            pause_started: None,
            note: None,
            handle: None,
        }
    }

    pub fn state(&self) -> TransportState {
        self.state
    }

    pub fn config(&self) -> AutoPauseConfig {
        self.config
    }

    pub fn set_config(&mut self, config: AutoPauseConfig) {
        self.config = config;
    }

    /// The take folder of the current or last take.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The journal while a take is open (recording or paused).
    pub fn journal(&self) -> Option<&Journal> {
        self.take.as_ref().map(Take::journal)
    }

    /// The take's cut list (the cuts made by pick-up and pre-roll go in here).
    pub fn edits(&self) -> Option<&EditList> {
        self.edits.as_ref()
    }

    /// The write position in frames (0 when no take is open).
    pub fn position(&self) -> u64 {
        self.take.as_ref().map_or(0, Take::position)
    }

    pub fn status(&self) -> Status {
        let now = self.clock.now();
        Status {
            state: self.state,
            position: self.position(),
            paused_secs: self
                .pause_started
                .map(|s| (now.to_unix_secs() - s.to_unix_secs()).max(0) as u64),
            auto_pause: self.note.clone(),
            pause_count: self.take.as_ref().map_or(0, |t| t.journal().pauses.len()),
        }
    }

    fn need(&mut self, what: &str, ok: &[TransportState]) -> Result<&mut Take> {
        if !ok.contains(&self.state) {
            return Err(Error::Invalid(format!("cannot {what}: {}", self.why_not())));
        }
        self.take
            .as_mut()
            .ok_or_else(|| Error::Invalid("no take is open".into()))
    }

    fn why_not(&self) -> &'static str {
        match self.state {
            TransportState::Idle => "nothing is recording",
            TransportState::Recording => "already recording",
            TransportState::Paused => "paused (nothing is written)",
            TransportState::Stopped => "the take is stopped",
        }
    }

    fn open(&mut self, take: Take, edits: EditList, handle: Option<(u64, u64)>) {
        self.rate = take.journal().rate;
        self.dir = Some(take.dir().to_path_buf());
        self.take = Some(take);
        self.edits = Some(edits);
        self.state = TransportState::Recording;
        self.pause_started = None;
        self.note = None;
        self.handle = handle;
    }

    /// Starts a new take. The agent cannot start: it must ask the person ("needs confirmation
    /// in the app"). `count_in_secs` of the first seconds are recorded as a `handle` cut.
    pub fn start(&mut self, caller: Caller, opts: TakeOptions, count_in_secs: f32) -> Result<()> {
        if caller == Caller::Agent {
            return Err(Error::NeedsConfirmation("start recording".into()));
        }
        if !matches!(self.state, TransportState::Idle | TransportState::Stopped) {
            return Err(Error::Invalid(format!("cannot start: {}", self.why_not())));
        }
        let rate = opts.rate;
        let take = Take::create(opts)?;
        let edits = EditList::open(take.dir(), rate)?;
        let frames = (f64::from(count_in_secs.clamp(0.0, 10.0)) * f64::from(rate)) as u64;
        self.open(take, edits, (frames > 0).then_some((0, frames)));
        Ok(())
    }

    /// Appends interleaved samples to a track. Refused unless recording: while paused nothing is
    /// written.
    pub fn write(&mut self, track: usize, samples: &[f32]) -> Result<()> {
        self.need("write", &[TransportState::Recording])?
            .write(track, samples)?;
        self.settle_handle(false)
    }

    /// Appends silence to a track (a transmitter that is away). Refused unless recording.
    pub fn write_silence(&mut self, track: usize, frames: u64) -> Result<()> {
        self.need("write", &[TransportState::Recording])?
            .write_silence(track, frames)?;
        self.settle_handle(false)
    }

    /// Header update (about every second). Does nothing while paused: the timer stops.
    pub fn flush(&mut self) -> Result<()> {
        if self.state == TransportState::Recording {
            self.need("flush", &[TransportState::Recording])?.flush()?;
        }
        Ok(())
    }

    /// `fdatasync` and journal (every 2 s). Does nothing while paused.
    pub fn sync(&mut self) -> Result<()> {
        if self.state == TransportState::Recording {
            self.need("sync", &[TransportState::Recording])?.sync()?;
        }
        Ok(())
    }

    /// A "user" marker at the current position (allowed while recording or paused).
    pub fn add_marker(&mut self, label: &str) -> Result<()> {
        self.add_marker_with_kind(MarkerKind::User, label)
    }

    /// A marker of `kind` at the current position (allowed while recording or paused).
    pub fn add_marker_with_kind(&mut self, kind: MarkerKind, label: &str) -> Result<()> {
        let take = self.need(
            "add a marker",
            &[TransportState::Recording, TransportState::Paused],
        )?;
        let at = take.position();
        take.add_marker(at, kind, label)
    }

    /// A marker of `kind` at `frame`, for what is only known after it happened (allowed while
    /// recording or paused).
    pub fn add_marker_at(&mut self, frame: u64, kind: MarkerKind, label: &str) -> Result<()> {
        let take = self.need(
            "add a marker",
            &[TransportState::Recording, TransportState::Paused],
        )?;
        take.add_marker(frame, kind, label)
    }

    /// Turns the recorded count-in or pre-roll frames into a `handle` cut once they exist.
    /// With `force`, whatever was recorded so far is cut and the rest is dropped.
    fn settle_handle(&mut self, force: bool) -> Result<()> {
        let Some((from, to)) = self.handle else {
            return Ok(());
        };
        let pos = self.position();
        let end = if pos >= to {
            to
        } else if force {
            pos
        } else {
            return Ok(());
        };
        self.handle = None;
        if end > from {
            let now = self.clock.now();
            if let Some(e) = self.edits.as_mut() {
                e.cut(Caller::User, from, end, "handle", now)?;
            }
        }
        Ok(())
    }

    fn do_pause(&mut self, by: PauseBy, reason: &str) -> Result<()> {
        self.need("pause", &[TransportState::Recording])?;
        self.settle_handle(true)?;
        let now = self.clock.now();
        let take = self.take.as_mut().expect("checked by need");
        take.begin_pause(&now.to_iso(), by, reason)?;
        self.state = TransportState::Paused;
        self.pause_started = Some(now);
        Ok(())
    }

    /// Pauses. Allowed for the agent.
    pub fn pause(&mut self, caller: Caller) -> Result<()> {
        match caller {
            Caller::User => self.do_pause(PauseBy::You, "user"),
            Caller::Agent => self.do_pause(PauseBy::Assistant, "agent"),
        }
    }

    /// An automatic pause. `Ok(Some(..))` when it paused, `Ok(None)` when the rule is off or
    /// nothing is recording (a transmitter that drops out with the rule off is written as
    /// silence by the engine instead, research 04, 5.1).
    pub fn auto_pause(&mut self, event: AutoPauseEvent) -> Result<Option<AutoPauseNote>> {
        if self.state != TransportState::Recording {
            return Ok(None);
        }
        let at = hms(self.position(), self.rate);
        let note = match event {
            AutoPauseEvent::TransmitterDropout { tx } if self.config.tx_dropout => AutoPauseNote {
                reason: "transmitter_dropout",
                message: format!("{tx} dropped out at {at}. Press P to resume."),
            },
            AutoPauseEvent::Silence { silent_secs } => match self.config.silence_secs {
                Some(limit) if silent_secs >= limit.clamp(10, 300) => AutoPauseNote {
                    reason: "silence",
                    message: format!("No sound for {silent_secs} s at {at}. Press P to resume."),
                },
                _ => return Ok(None),
            },
            AutoPauseEvent::ScriptEnd if self.config.script_end => AutoPauseNote {
                reason: "script_end",
                message: format!("The script ended at {at}. Press P to resume."),
            },
            AutoPauseEvent::BeforeSleep => AutoPauseNote {
                reason: "before_sleep",
                message: format!(
                    "The computer is going to sleep. Paused at {at}. Press P to resume."
                ),
            },
            _ => return Ok(None),
        };
        self.do_pause(PauseBy::Auto, note.reason)?;
        self.note = Some(note.clone());
        Ok(Some(note))
    }

    /// Resumes (Resume here, Pick up, with or without pre-roll). The agent cannot resume.
    pub fn resume(&mut self, caller: Caller, opts: ResumeOptions) -> Result<Resumed> {
        if caller == Caller::Agent {
            return Err(Error::NeedsConfirmation("resume recording".into()));
        }
        if !(0.0..=10.0).contains(&opts.preroll_secs) {
            return Err(Error::Invalid("pre-roll is 0 to 10 seconds".into()));
        }
        let take = self.need("resume", &[TransportState::Paused])?;
        let at = take.position();
        let started = self.pause_started.expect("paused has a start time");
        if let Some(from) = opts.pick_up_from
            && from > at
        {
            return Err(Error::Invalid(
                "pick up from a position after the pause".into(),
            ));
        }
        let now = self.clock.now();
        let rate = self.rate;
        // Reload from disk so any edits applied while Paused are preserved before resume writes.
        if let Some(dir) = self.dir.as_deref() {
            self.edits = Some(EditList::open(dir, rate)?);
        }
        // The cut first: if the edit list cannot be written, the take stays paused.
        if let Some(from) = opts.pick_up_from.filter(|f| *f < at) {
            let label = format!(
                "Pick up: cut {}-{}",
                clock_text(from / u64::from(rate)),
                clock_text(at / u64::from(rate))
            );
            self.edits
                .as_mut()
                .expect("a take has an edit list")
                .apply(
                    Caller::User,
                    &label,
                    &[Op::Cut {
                        from,
                        to: at,
                        why: "retake".into(),
                    }],
                    None,
                    now,
                )?;
        }
        let paused_secs = (now.to_unix_secs() - started.to_unix_secs()).max(0) as u64;
        self.take
            .as_mut()
            .expect("checked by need")
            .end_pause(&now.to_iso(), paused_secs)?;
        self.state = TransportState::Recording;
        self.pause_started = None;
        self.note = None;
        let mut preroll = None;
        if opts.preroll_secs > 0.0 {
            let n = (f64::from(opts.preroll_secs) * f64::from(rate)) as u64;
            let base = opts.pick_up_from.unwrap_or(at);
            let frames = n.min(base);
            preroll = Some(PreRoll {
                from: base - frames,
                frames,
            });
            // Recording runs while the pre-roll plays: those frames can be restored.
            self.handle = Some((at, at + n));
        }
        Ok(Resumed {
            at,
            paused_secs,
            preroll,
        })
    }

    /// Stops and closes the files. Allowed for the agent. Stopping while paused ends the take
    /// where the audio ended; the open pause is not kept.
    pub fn stop(&mut self, _caller: Caller) -> Result<Stopped> {
        self.need("stop", &[TransportState::Recording, TransportState::Paused])?;
        if let Some(dir) = self.dir.as_deref()
            && let Ok(reloaded) = EditList::open(dir, self.rate)
        {
            self.edits = Some(reloaded);
        }
        self.settle_handle(true)?;
        let now = self.clock.now();
        let version = self.edits.as_ref().map(EditList::version);
        let mut take = self.take.take().expect("checked by need");
        let wall = match take.discard_open_pause() {
            Some(p) => p.wall_start,
            None => now.to_iso(),
        };
        take.set_stopped(&wall, version);
        let frames = take.position();
        let dir = take.dir().to_path_buf();
        take.finish()?;
        self.state = TransportState::Stopped;
        self.pause_started = None;
        self.note = None;
        Ok(Stopped { dir, frames })
    }

    /// "Continue this take": opens a stopped take again (after seconds or days, in this run or
    /// after a restart) and turns the stop into a pause with `reason = "continued"`. The agent
    /// cannot do this. Fails when the setup is not the same or the take was edited after the
    /// stop (unless `allow_edited`).
    pub fn continue_take(
        &mut self,
        caller: Caller,
        dir: &Path,
        opts: &ContinueOptions,
    ) -> Result<()> {
        if caller == Caller::Agent {
            return Err(Error::NeedsConfirmation("continue this take".into()));
        }
        if !matches!(self.state, TransportState::Idle | TransportState::Stopped) {
            return Err(Error::Invalid(format!(
                "cannot continue: {}",
                self.why_not()
            )));
        }
        let journal = Journal::read(dir)?;
        if let Some(expect) = &opts.expect_tracks {
            let have: Vec<&str> = journal.tracks.iter().map(|t| t.name.as_str()).collect();
            if have != expect.iter().map(String::as_str).collect::<Vec<_>>() {
                return Err(Error::Invalid(
                    "the setup is not the same as when the take was recorded (other sources or tracks)"
                        .into(),
                ));
            }
        }
        let edits = EditList::open(dir, journal.rate)?;
        if !opts.allow_edited
            && let Some(v) = journal.edits_version
            && edits.version() != v
        {
            return Err(Error::Invalid(
                "the take was edited after it was stopped".into(),
            ));
        }
        let mut take = Take::reopen(dir, opts.rf64_limit)?;
        let now = self.clock.now();
        let stopped = journal
            .stopped
            .as_deref()
            .and_then(CivilTime::parse_iso)
            .unwrap_or(now);
        let secs = (now.to_unix_secs() - stopped.to_unix_secs()).max(0) as u64;
        let at = take.position();
        take.add_closed_pause(Pause {
            at,
            wall_start: stopped.to_iso(),
            wall_end: Some(now.to_iso()),
            seconds: Some(secs),
            by: PauseBy::You,
            reason: "continued".into(),
        })?;
        self.open(take, edits, None);
        Ok(())
    }

    /// The seam markers of the open take (for the timeline).
    pub fn seams(&self) -> Vec<Marker> {
        self.journal()
            .map(|j| {
                j.markers
                    .iter()
                    .filter(|m| m.kind == MarkerKind::Pause)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
}
