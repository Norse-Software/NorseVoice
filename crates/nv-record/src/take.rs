//! One take: a folder with one file per track and the journal.

use crate::error::{Error, Result};
use crate::journal::{
    JOURNAL_FILE, Journal, JournalTrack, Marker, MarkerKind, Pause, PauseBy, TakeState,
};
use crate::time::CivilTime;
use crate::wav::{BextInfo, DEFAULT_RF64_LIMIT, Format, SampleFormat, WavWriter};
use std::fs;
use std::path::{Path, PathBuf};

/// Standard file name for the isolated stereo soundboard recording track (D17.33).
pub const SOUNDBOARD_TRACK_FILE: &str = "Soundboard.wav";

/// One track (one file).
#[derive(Clone, Debug)]
pub struct TrackSpec {
    /// Display name, e.g. "TX2".
    pub name: String,
    /// File name inside the take folder, e.g. `03 TX2.wav` (see [`crate::naming`]).
    pub file_name: String,
    pub sample_format: SampleFormat,
    pub channels: u16,
}

#[derive(Clone, Debug)]
pub struct TakeOptions {
    /// The take folder. Created if missing; it must not hold a journal already.
    pub dir: PathBuf,
    /// The take name (BWF description and journal).
    pub name: String,
    pub rate: u32,
    pub start: CivilTime,
    /// Sample number of the first frame, equal for all tracks.
    pub time_reference: u64,
    pub tracks: Vec<TrackSpec>,
    /// Audio bytes per file after which it becomes RF64.
    pub rf64_limit: u64,
}

impl TakeOptions {
    pub fn new(
        dir: PathBuf,
        name: &str,
        rate: u32,
        start: CivilTime,
        tracks: Vec<TrackSpec>,
    ) -> Self {
        TakeOptions {
            dir,
            name: name.to_owned(),
            rate,
            start,
            time_reference: 0,
            tracks,
            rf64_limit: DEFAULT_RF64_LIMIT,
        }
    }
}

/// A take being recorded. Keeps all tracks and the journal.
pub struct Take {
    dir: PathBuf,
    journal: Journal,
    writers: Vec<WavWriter>,
}

impl Take {
    /// Creates the folder, the files (header written) and the journal (`state = "recording"`).
    pub fn create(opts: TakeOptions) -> Result<Take> {
        if opts.tracks.is_empty() {
            return Err(Error::Invalid("a take needs at least one track".into()));
        }
        for t in &opts.tracks {
            let f = &t.file_name;
            if f.is_empty() || f.contains(['/', '\\', '\0']) || f == "." || f == ".." {
                return Err(Error::Invalid(format!("bad track file name: {f:?}")));
            }
            if f == JOURNAL_FILE {
                return Err(Error::Invalid(
                    "a track cannot be named like the journal".into(),
                ));
            }
        }
        fs::create_dir_all(&opts.dir)?;
        if opts.dir.join(JOURNAL_FILE).exists() {
            return Err(Error::Invalid("this folder already holds a take".into()));
        }
        let bext = BextInfo {
            description: opts.name.clone(),
            start: opts.start,
            time_reference: opts.time_reference,
        };
        let mut writers = Vec::new();
        let mut tracks = Vec::new();
        for t in &opts.tracks {
            let fmt = Format {
                sample_format: t.sample_format,
                channels: t.channels,
                rate: opts.rate,
            };
            writers.push(WavWriter::create(
                &opts.dir.join(&t.file_name),
                fmt,
                bext.clone(),
                opts.rf64_limit,
            )?);
            tracks.push(JournalTrack {
                name: t.name.clone(),
                file: t.file_name.clone(),
                channels: t.channels,
                sample_format: t.sample_format,
                frames_written: 0,
                frames_flushed: 0,
                frames_synced: 0,
                final_frames: None,
            });
        }
        let journal = Journal {
            version: 1,
            name: opts.name,
            state: TakeState::Recording,
            rate: opts.rate,
            started: opts.start.to_iso(),
            time_reference: opts.time_reference,
            recovery: None,
            stopped: None,
            edits_version: None,
            tracks,
            markers: Vec::new(),
            pauses: Vec::new(),
        };
        journal.write(&opts.dir)?;
        Ok(Take {
            dir: opts.dir,
            journal,
            writers,
        })
    }

    /// Opens a finished (or recovered) take again so recording can go on after its last frame:
    /// "Continue this take" (research 05, 4.6). The tail chunks are cut off, the journal says
    /// `recording` again and the audio goes on edge to edge. All files get the length of the
    /// shortest track, as in recovery.
    pub fn reopen(dir: &Path, rf64_limit: u64) -> Result<Take> {
        let mut journal = Journal::read(dir)?;
        if !matches!(journal.state, TakeState::Complete | TakeState::Recovered) {
            return Err(Error::Invalid(
                "only a stopped take can be continued".into(),
            ));
        }
        let frames = journal
            .tracks
            .iter()
            .map(|t| t.final_frames.unwrap_or(t.frames_flushed))
            .min()
            .unwrap_or(0);
        let start = CivilTime::parse_iso(&journal.started).unwrap_or(CivilTime {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        });
        let bext = BextInfo {
            description: journal.name.clone(),
            start,
            time_reference: journal.time_reference,
        };
        let mut writers = Vec::new();
        for t in &journal.tracks {
            let fmt = Format {
                sample_format: t.sample_format,
                channels: t.channels,
                rate: journal.rate,
            };
            writers.push(WavWriter::reopen(
                &dir.join(&t.file),
                fmt,
                bext.clone(),
                rf64_limit,
                frames,
            )?);
        }
        journal.state = TakeState::Recording;
        for t in &mut journal.tracks {
            t.final_frames = None;
            t.frames_written = frames;
            t.frames_flushed = frames;
            t.frames_synced = frames;
        }
        journal.write(dir)?;
        Ok(Take {
            dir: dir.to_path_buf(),
            journal,
            writers,
        })
    }

    /// Starts a pause at the current position: header update and `fdatasync` at once, then the
    /// journal with the `[[pause]]` entry and a seam marker (research 05, 4.4). Nothing is
    /// written to the files while the take stays paused.
    pub fn begin_pause(&mut self, wall_start: &str, by: PauseBy, reason: &str) -> Result<()> {
        let at = self.position();
        self.journal.pauses.push(Pause {
            at,
            wall_start: wall_start.to_owned(),
            wall_end: None,
            seconds: None,
            by,
            reason: reason.to_owned(),
        });
        let n = self.journal.pauses.len();
        self.journal.markers.push(Marker {
            frame: at,
            kind: MarkerKind::Pause,
            label: format!("Pause {n}"),
        });
        self.sync()
    }

    /// Adds a pause that is already over: "Continue this take" turns the stop into a pause.
    pub(crate) fn add_closed_pause(&mut self, pause: Pause) -> Result<()> {
        let at = pause.at;
        let secs = pause.seconds.unwrap_or(0);
        self.journal.pauses.push(pause);
        let n = self.journal.pauses.len();
        self.journal.markers.push(Marker {
            frame: at,
            kind: MarkerKind::Pause,
            label: format!("Pause {n}, {}", crate::time::clock_text(secs)),
        });
        self.save_journal()
    }

    /// Closes the open pause: end time, length, and the seam label "Pause 1, 0:42".
    pub fn end_pause(&mut self, wall_end: &str, seconds: u64) -> Result<()> {
        let n = self.journal.pauses.len();
        let Some(p) = self
            .journal
            .pauses
            .last_mut()
            .filter(|p| p.wall_end.is_none())
        else {
            return Err(Error::Invalid("no open pause".into()));
        };
        p.wall_end = Some(wall_end.to_owned());
        p.seconds = Some(seconds);
        let at = p.at;
        let label = format!("Pause {n}, {}", crate::time::clock_text(seconds));
        if let Some(m) = self
            .journal
            .markers
            .iter_mut()
            .rev()
            .find(|m| m.kind == MarkerKind::Pause && m.frame == at)
        {
            m.label = label;
        }
        self.save_journal()
    }

    /// Drops the open pause and its seam marker: the take is stopped while paused, and a seam
    /// at the very end carries no information.
    pub(crate) fn discard_open_pause(&mut self) -> Option<Pause> {
        if self
            .journal
            .pauses
            .last()
            .is_some_and(|p| p.wall_end.is_none())
        {
            let p = self.journal.pauses.pop()?;
            if let Some(i) = self
                .journal
                .markers
                .iter()
                .rposition(|m| m.kind == MarkerKind::Pause && m.frame == p.at)
            {
                self.journal.markers.remove(i);
            }
            return Some(p);
        }
        None
    }

    /// Notes when the audio ended and which edit-list version the take had, before
    /// [`Take::finish`] (used by "Continue this take").
    pub fn set_stopped(&mut self, wall: &str, edits_version: Option<u64>) {
        self.journal.stopped = Some(wall.to_owned());
        self.journal.edits_version = edits_version;
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    pub fn track_count(&self) -> usize {
        self.writers.len()
    }

    /// Frames written to one track (including buffered ones).
    pub fn frames(&self, track: usize) -> u64 {
        self.writers[track].frames()
    }

    /// The shortest track length. Use it as the frame position for a marker.
    pub fn position(&self) -> u64 {
        self.writers
            .iter()
            .map(WavWriter::frames)
            .min()
            .unwrap_or(0)
    }

    /// Appends interleaved samples to a track.
    pub fn write(&mut self, track: usize, samples: &[f32]) -> Result<()> {
        self.writer(track)?.write_f32(samples)
    }

    /// Appends silence to a track: a transmitter that is away, or a dropout. Keeps all tracks
    /// the same length.
    pub fn write_silence(&mut self, track: usize, frames: u64) -> Result<()> {
        self.writer(track)?.write_silence(frames)
    }

    fn writer(&mut self, track: usize) -> Result<&mut WavWriter> {
        self.writers
            .get_mut(track)
            .ok_or_else(|| Error::Invalid(format!("no track {track}")))
    }

    /// Adds a marker and saves the journal at once.
    pub fn add_marker(&mut self, frame: u64, kind: MarkerKind, label: &str) -> Result<()> {
        self.journal.markers.push(Marker {
            frame,
            kind,
            label: label.to_owned(),
        });
        self.save_journal()
    }

    /// "TX2 dropped" at `frame`.
    pub fn tx_dropped(&mut self, frame: u64, tx: &str) -> Result<()> {
        self.add_marker(frame, MarkerKind::TxDropped, &format!("{tx} dropped"))
    }

    /// "TX2 back" at `frame`.
    pub fn tx_back(&mut self, frame: u64, tx: &str) -> Result<()> {
        self.add_marker(frame, MarkerKind::TxBack, &format!("{tx} back"))
    }

    /// Records a soundboard pad trigger marker at `frame` (D17.33).
    pub fn soundboard_marker(&mut self, frame: u64, label: &str) -> Result<()> {
        self.add_marker(frame, MarkerKind::Soundboard, label)
    }

    fn refresh_counts(&mut self, synced: bool) {
        for (j, w) in self.journal.tracks.iter_mut().zip(&self.writers) {
            j.frames_written = w.frames();
            j.frames_flushed = w.frames_on_disk();
            if synced {
                j.frames_synced = w.frames_on_disk();
            }
        }
    }

    fn save_journal(&mut self) -> Result<()> {
        self.refresh_counts(false);
        self.journal.write(&self.dir)
    }

    /// Writes buffered audio and updates the file headers (about once a second).
    pub fn flush(&mut self) -> Result<()> {
        for w in &mut self.writers {
            w.flush()?;
        }
        Ok(())
    }

    /// [`Take::flush`], `fdatasync` on every file, then the journal (every 2 s, D17.13).
    pub fn sync(&mut self) -> Result<()> {
        for w in &mut self.writers {
            w.sync()?;
        }
        self.refresh_counts(true);
        self.journal.write(&self.dir)
    }

    /// Stops cleanly: marker chunks, final headers, `fdatasync`, journal `complete`.
    /// All tracks are cut to the shortest one (normally they are equal).
    pub fn finish(mut self) -> Result<()> {
        for w in &mut self.writers {
            w.flush()?;
        }
        let frames = self
            .writers
            .iter()
            .map(WavWriter::frames_on_disk)
            .min()
            .unwrap_or(0);
        // Tell the journal where the audio ends before the tails go on: a crash in between must
        // not make recovery read a tail as audio.
        self.refresh_counts(false);
        for j in &mut self.journal.tracks {
            j.final_frames = Some(frames);
        }
        self.journal.write(&self.dir)?;
        let markers = self.journal.markers.clone();
        for w in self.writers.drain(..) {
            w.finish_to(frames, &markers)?;
        }
        self.journal.state = TakeState::Complete;
        for j in &mut self.journal.tracks {
            j.frames_written = frames;
            j.frames_flushed = frames;
            j.frames_synced = frames;
        }
        self.journal.write(&self.dir)
    }
}
