//! The take journal, `take.toml`, written atomically (temporary file and `rename`).

use crate::caller::Caller;
use crate::error::{Error, Result};
use crate::wav::SampleFormat;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// File name of the journal inside a take folder.
pub const JOURNAL_FILE: &str = "take.toml";
/// Temporary file used during atomic journal writes.
pub(crate) const JOURNAL_TMP_FILE: &str = "take.toml.tmp";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeState {
    /// Being written, or the writer died.
    Recording,
    /// Stopped cleanly.
    Complete,
    /// Repaired by [`crate::recover_take`].
    Recovered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    /// "Add marker".
    User,
    /// A transmitter dropped out (written as silence from here).
    TxDropped,
    /// The transmitter came back.
    TxBack,
    /// An audio-graph gap (xrun).
    Dropout,
    /// A seam: recording was paused here and went on (research 05, 4.5).
    Pause,
    /// A soundboard pad was triggered during recording (D17.33).
    Soundboard,
    /// A split point set after recording ("Split at playhead", like a blade in a video editor):
    /// it divides the take into pieces that can be picked and deleted. Only in the edit list,
    /// never written while recording.
    Split,
}

/// Who paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseBy {
    /// The person (key, button, tray).
    You,
    /// An automatic rule (transmitter dropout, silence, script end, before sleep).
    Auto,
    /// The agent over MCP.
    Assistant,
}

/// One `[[pause]]` in the journal. Nothing is written while paused, so `at` is also the
/// position where the audio goes on (research 05, 4.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// Frame in the files where the seam is.
    pub at: u64,
    /// Wall clock when the pause began, `YYYY-MM-DDTHH:MM:SS`.
    pub wall_start: String,
    /// Wall clock when recording went on. Missing while the pause is still open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_end: Option<String>,
    /// Pause length in seconds (also days, for "Continue this take").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
    pub by: PauseBy,
    /// `user`, `agent`, `transmitter_dropout`, `silence`, `script_end`, `before_sleep` or
    /// `continued`.
    pub reason: String,
}

/// A marker at a frame position. The same markers go into every file's `cue ` list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    pub frame: u64,
    pub kind: MarkerKind,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalTrack {
    /// Display name, e.g. "TX2".
    pub name: String,
    /// File name inside the take folder.
    pub file: String,
    pub channels: u16,
    pub sample_format: SampleFormat,
    /// Frames handed to the writer.
    pub frames_written: u64,
    /// Frames on disk with the header updated.
    pub frames_flushed: u64,
    /// Frames known to be `fdatasync`ed.
    pub frames_synced: u64,
    /// Set just before the files are finalised, so recovery knows where the audio ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_frames: Option<u64>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Per-track recovery details stored under `[recovery]` in `take.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryTrackInfo {
    pub name: String,
    pub file: String,
    pub frames: u64,
    #[serde(default)]
    pub missing: bool,
    #[serde(default)]
    pub truncated_bytes: u64,
    #[serde(default)]
    pub header_rewritten: bool,
}

/// What recovery did, kept in the journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryInfo {
    /// Common/effective frame count across all existing recovered tracks (shortest
    /// existing track, or 0 when no track files exist).
    pub frames: u64,
    pub truncated_bytes: u64,
    /// Shortest recovered track length in frames (among existing tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_frames: Option<u64>,
    /// Longest recovered track length in frames (among existing tracks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frames: Option<u64>,
    /// True when recovered tracks ended up with different valid frame counts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub track_length_mismatch: bool,
    /// Human-readable summary of track length differences or missing files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Per-track recovered frame counts and truncation details.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<RecoveryTrackInfo>,
}

/// A soundboard pad played during recording: one `[[soundboard_hit]]` in `take.toml`
/// (soundboard.md F2 step 1). The service adds them when the take stops; every later write of
/// the journal keeps them (see [`Journal::write`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardHit {
    /// Pad id.
    pub pad: String,
    /// Bank id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bank: Option<String>,
    /// The pad's label when it was played (the soundboard marker's label).
    #[serde(default)]
    pub label: String,
    /// Frame where it started (the soundboard marker's frame).
    pub frame: u64,
    /// Frame where it stopped (stopped, ended, or the take ended), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_frame: Option<u64>,
    /// Who played it: `you` or `assistant`.
    pub by: Caller,
    /// Taken out of the mix after the recording ("Remove from mix"). The hit stays listed and
    /// `Mix.wav` and `Soundboard.wav` stay as recorded; the service makes a new version of the
    /// mix without it (non-destructive, D17.28).
    #[serde(default, skip_serializing_if = "is_false")]
    pub removed: bool,
}

/// The `[[soundboard_hit]]` tables of a journal file, read apart from [`Journal`] so the
/// journal type stays as it is for every writer.
#[derive(Default, Serialize, Deserialize)]
struct HitTables {
    #[serde(default, rename = "soundboard_hit")]
    hits: Vec<SoundboardHit>,
}

/// A voice effect that was on during the take (D17.56): one `[[voice_fx]]` table per channel
/// and stretch of time. The service adds them when the take stops; every later write of the
/// journal keeps them (see [`Journal::write`]).
///
/// The raw tracks never have the effect. The processed tracks, `Mix.wav` (and "Norse Voice
/// Mix") have it, `latency_frames` later than the raw tracks while it was on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceFxUse {
    /// The mixer channel (a device id, `"<device>/tx1"`, or `"pw:<node.name>"`).
    pub channel: String,
    /// The effect's id (`"robot"`, or `"custom"`).
    pub effect: String,
    /// The saved effect it came from, for `"custom"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    /// What the menu showed for it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// The Simple view's slider, 0 to 100.
    pub amount: u8,
    /// Frame where it was switched on (or the take started with it on).
    pub frame: u64,
    /// Frame where it was switched off or changed (or the take ended), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_frame: Option<u64>,
    /// How much later the processed tracks and the mix are than the raw tracks meanwhile.
    pub latency_frames: u64,
    /// Who switched it on: `you` or `assistant`.
    pub by: Caller,
}

#[derive(Default, Serialize, Deserialize)]
struct VoiceFxTables {
    #[serde(default, rename = "voice_fx")]
    uses: Vec<VoiceFxUse>,
}

fn voice_fx_in(text: &str) -> Vec<VoiceFxUse> {
    if !text.contains("voice_fx") {
        return Vec::new();
    }
    toml::from_str::<VoiceFxTables>(text)
        .map(|t| t.uses)
        .unwrap_or_default()
}

/// The voice effects written in the take's `take.toml` (none if there are none or the file
/// cannot be read).
pub fn read_voice_fx_uses(dir: &Path) -> Vec<VoiceFxUse> {
    fs::read_to_string(dir.join(JOURNAL_FILE))
        .map(|t| voice_fx_in(&t))
        .unwrap_or_default()
}

/// Adds `uses` to the take's `take.toml`, after the ones already there. Atomic like every
/// journal write. Call it only when no recorder holds the take open.
pub fn add_voice_fx_uses(dir: &Path, uses: &[VoiceFxUse]) -> Result<()> {
    if uses.is_empty() {
        return Ok(());
    }
    let journal = Journal::read(dir)?;
    let mut all = read_voice_fx_uses(dir);
    all.extend_from_slice(uses);
    journal.write_extras(dir, &read_soundboard_hits(dir), &all)
}

fn hits_in(text: &str) -> Vec<SoundboardHit> {
    if !text.contains("soundboard_hit") {
        return Vec::new();
    }
    toml::from_str::<HitTables>(text)
        .map(|t| t.hits)
        .unwrap_or_default()
}

/// The soundboard hits written in the take's `take.toml` (none if there are none or the file
/// cannot be read).
pub fn read_soundboard_hits(dir: &Path) -> Vec<SoundboardHit> {
    fs::read_to_string(dir.join(JOURNAL_FILE))
        .map(|t| hits_in(&t))
        .unwrap_or_default()
}

/// Adds `hits` to the take's `take.toml`, after the ones already there. Atomic like every
/// journal write. Call it only when no recorder holds the take open.
pub fn add_soundboard_hits(dir: &Path, hits: &[SoundboardHit]) -> Result<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let journal = Journal::read(dir)?;
    let mut all = read_soundboard_hits(dir);
    all.extend_from_slice(hits);
    journal.write_with_hits(dir, &all)
}

/// Marks which hits are taken out of the mix: hit `i` (its place in `take.toml`, from 0) is
/// removed when `removed` holds `i`, and kept otherwise. Atomic like every journal write. Call
/// it only when no recorder holds the take open.
pub fn set_soundboard_hits_removed(
    dir: &Path,
    removed: &std::collections::BTreeSet<usize>,
) -> Result<Vec<SoundboardHit>> {
    let journal = Journal::read(dir)?;
    let mut all = read_soundboard_hits(dir);
    if let Some(&last) = removed.iter().next_back()
        && last >= all.len()
    {
        return Err(Error::Invalid(format!(
            "the take has {} soundboard hit(s); there is no hit {}",
            all.len(),
            last + 1
        )));
    }
    for (i, h) in all.iter_mut().enumerate() {
        h.removed = removed.contains(&i);
    }
    journal.write_with_hits(dir, &all)?;
    Ok(all)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub version: u32,
    pub name: String,
    pub state: TakeState,
    pub rate: u32,
    /// `YYYY-MM-DDTHH:MM:SS`, local time as given by the caller.
    pub started: String,
    /// Sample number of the first frame, the same for every track (BWF `TimeReference`).
    pub time_reference: u64,
    /// Wall clock of the last audio when the take was stopped. Read by "Continue this take".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// Version of `edits.toml` when the take was stopped (none if there was no edit list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryInfo>,
    #[serde(default, rename = "track")]
    pub tracks: Vec<JournalTrack>,
    #[serde(default, rename = "marker")]
    pub markers: Vec<Marker>,
    #[serde(default, rename = "pause")]
    pub pauses: Vec<Pause>,
}

impl Journal {
    pub fn read(dir: &Path) -> Result<Journal> {
        Self::read_path(&dir.join(JOURNAL_FILE))
    }

    pub(crate) fn read_path(path: &Path) -> Result<Journal> {
        let text = fs::read_to_string(path)?;
        toml::from_str(&text).map_err(|e| Error::Journal(e.to_string()))
    }

    /// Reads an unfinished (`Recording`) journal from `take.toml`, or falls back to
    /// `take.toml.tmp` if `take.toml` is missing, unreadable, or stale after a crash during
    /// `Take::reopen`.
    pub(crate) fn read_unfinished(dir: &Path) -> Option<Journal> {
        if let Ok(j) = Self::read(dir)
            && j.state == TakeState::Recording
        {
            return Some(j);
        }
        let tmp = dir.join(JOURNAL_TMP_FILE);
        if tmp.is_file()
            && let Ok(j) = Self::read_path(&tmp)
            && j.state == TakeState::Recording
        {
            return Some(j);
        }
        None
    }

    /// Reads the journal for a take directory, preferring an unfinished `take.toml.tmp`
    /// fallback when `take.toml` is missing or stale.
    pub(crate) fn read_for_inspect(dir: &Path) -> Result<Journal> {
        if let Some(j) = Self::read_unfinished(dir) {
            return Ok(j);
        }
        Self::read(dir)
    }

    /// Writes the journal atomically: temporary file, `fdatasync`, `rename`. The
    /// `[[soundboard_hit]]` tables already in the file are kept.
    pub fn write(&self, dir: &Path) -> Result<()> {
        let hits = read_soundboard_hits(dir);
        self.write_with_hits(dir, &hits)
    }

    /// Changes the take's display name in `take.toml` (non-destructive: the folder, the files
    /// and the edits stay). The name is trimmed; it must hold 1 to 120 characters and no
    /// control characters. Call it only when no recorder holds the take open.
    pub fn rename(dir: &Path, name: &str) -> Result<Journal> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("a take name must not be empty".into()));
        }
        if name.chars().count() > 120 {
            return Err(Error::Invalid(
                "a take name can be at most 120 characters".into(),
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "a take name must not hold control characters".into(),
            ));
        }
        let mut journal = Journal::read(dir)?;
        journal.name = name.to_owned();
        journal.write(dir)?;
        Ok(journal)
    }

    fn write_with_hits(&self, dir: &Path, hits: &[SoundboardHit]) -> Result<()> {
        self.write_extras(dir, hits, &read_voice_fx_uses(dir))
    }

    /// Writes the journal with the `[[soundboard_hit]]` and `[[voice_fx]]` tables after it.
    fn write_extras(&self, dir: &Path, hits: &[SoundboardHit], fx: &[VoiceFxUse]) -> Result<()> {
        let mut text = toml::to_string_pretty(self).map_err(|e| Error::Journal(e.to_string()))?;
        if !fx.is_empty() {
            let tables = VoiceFxTables { uses: fx.to_vec() };
            let more =
                toml::to_string_pretty(&tables).map_err(|e| Error::Journal(e.to_string()))?;
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
            text.push_str(&more);
        }
        if !hits.is_empty() {
            let tables = HitTables {
                hits: hits.to_vec(),
            };
            let more =
                toml::to_string_pretty(&tables).map_err(|e| Error::Journal(e.to_string()))?;
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
            text.push_str(&more);
        }
        let tmp = dir.join(JOURNAL_TMP_FILE);
        let mut f = File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_data()?;
        drop(f);
        fs::rename(&tmp, dir.join(JOURNAL_FILE))?;
        Ok(())
    }

    /// Frame count recorded for `track` (`final_frames` or `frames_flushed`), or `0` if
    /// recovery marked the track missing.
    pub fn track_frames(&self, track: &JournalTrack) -> u64 {
        if let Some(rec) = &self.recovery
            && let Some(rt) = rec.tracks.iter().find(|r| r.file == track.file)
        {
            return if rt.missing { 0 } else { rt.frames };
        }
        track.final_frames.unwrap_or(track.frames_flushed)
    }

    fn present_track_frames(&self) -> impl Iterator<Item = u64> + '_ {
        self.tracks.iter().filter_map(|t| {
            if let Some(rec) = &self.recovery
                && let Some(rt) = rec.tracks.iter().find(|r| r.file == t.file)
            {
                return (!rt.missing).then_some(rt.frames);
            }
            Some(t.final_frames.unwrap_or(t.frames_flushed))
        })
    }

    /// Shortest frame count among present tracks in the journal (`0` if empty or all missing).
    pub fn min_frames(&self) -> u64 {
        self.present_track_frames().min().unwrap_or(0)
    }

    /// Longest frame count among present tracks in the journal (`0` if empty or all missing).
    pub fn max_frames(&self) -> u64 {
        self.present_track_frames().max().unwrap_or(0)
    }

    /// Effective common frame count across present tracks (shortest present track, or the
    /// recovery summary frame count when all track files were missing).
    pub fn frames(&self) -> u64 {
        self.present_track_frames()
            .min()
            .or_else(|| self.recovery.as_ref().map(|r| r.frames))
            .unwrap_or(0)
    }

    /// True when recovery noted a track length mismatch, or present tracks differ in length.
    pub fn has_track_length_mismatch(&self) -> bool {
        if self
            .recovery
            .as_ref()
            .is_some_and(|r| r.track_length_mismatch)
        {
            return true;
        }
        let mut iter = self.present_track_frames();
        let Some(first) = iter.next() else {
            return false;
        };
        iter.any(|f| f != first)
    }
}
