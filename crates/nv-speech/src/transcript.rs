//! `transcript.json`, one per take, next to `take.toml` (research 06, 4.5). Never in the raw files.
//!
//! Times are seconds on the raw take's time axis (not the edited one), rounded to the
//! millisecond. The cut list (`edits.toml`) decides what is shown as struck through
//! ([`crate::word_cuts`]). Word ids are `0..n` in order, so an id is also the index.
//!
//! Writing is atomic (temporary file, `fdatasync`, `rename`). The text form is stable:
//! `Transcript::from_json(t.to_json())` gives `t` back, and writing that again gives the same
//! bytes.

use crate::error::{Result, SpeechError};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// File name inside the take folder.
pub const TRANSCRIPT_FILE: &str = "transcript.json";
/// Temporary name used while writing.
const TRANSCRIPT_TMP: &str = "transcript.json.tmp";
/// Value of `schema`.
pub const TRANSCRIPT_SCHEMA: u32 = 1;
/// Words with a probability below this are shown with a dotted underline (research 06, 4.5).
pub const LOW_P: f32 = 0.5;

/// Which model made the transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    /// Catalogue id (`nb-whisper-small`), or the file stem for an imported file.
    pub id: String,
    /// SHA-256 of the model file, lower-case hex.
    pub sha256: String,
}

/// One recognised word.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Word {
    /// `0..n`, equal to the index in [`Transcript::words`].
    pub id: u32,
    /// As written by the recogniser, with punctuation attached ("altså,").
    pub text: String,
    /// Snapped start in seconds: the cut boundary in front of the word.
    pub start: f64,
    /// Snapped end in seconds: the cut boundary after the word.
    pub end: f64,
    /// The recogniser's own start, before snapping.
    pub raw_start: f64,
    /// The recogniser's own end, before snapping.
    pub raw_end: f64,
    /// Probability 0..=1 (mean over the word's tokens).
    pub p: f32,
    /// The segment it belongs to.
    pub segment: u32,
    /// A hesitation word from the lists in [`crate::filler`].
    pub filler: bool,
    /// `p` < [`LOW_P`].
    pub low: bool,
}

/// One recogniser segment (a phrase or sentence).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    /// `0..n`.
    pub id: u32,
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// The segment text.
    pub text: String,
}

/// What a gap is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GapKind {
    /// At least [`crate::MIN_GAP_S`] of voice between two words with no word in it: probably a
    /// hesitation the recogniser dropped ("Possible filler").
    PossibleFiller,
}

/// A stretch between two words that is not silent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gap {
    /// `0..n`.
    pub id: u32,
    /// Start in seconds (on the 1 ms grid).
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// The word before the gap.
    pub after: u32,
    /// What it is.
    pub kind: GapKind,
}

/// The whole transcript of one track of a take.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    /// [`TRANSCRIPT_SCHEMA`].
    pub schema: u32,
    /// The take (folder name); may be empty.
    pub take: String,
    /// The file that was transcribed (`Mix.wav`, `02 TX1.wav`).
    pub track: String,
    /// ISO 639-1 code: `nb`, `en`, ... (Whisper's `no` is written as `nb`).
    pub language: String,
    /// The model.
    pub model: ModelRef,
    /// Where it ran: `cpu` (later `vulkan`, `cuda`).
    pub device: String,
    /// Sample rate of the track file, so seconds can become cut-list frames.
    pub rate: u32,
    /// Length of the track in seconds.
    pub duration: f64,
    /// The words in time order.
    pub words: Vec<Word>,
    /// The segments in time order.
    pub segments: Vec<Segment>,
    /// Voiced gaps between words.
    pub gaps: Vec<Gap>,
}

/// Rounds seconds to the millisecond.
pub(crate) fn round_ms(t: f64) -> f64 {
    (t * 1000.0).round() / 1000.0
}

/// Rounds a probability to three decimals.
pub(crate) fn round_p(p: f32) -> f32 {
    ((p.clamp(0.0, 1.0) * 1000.0).round() / 1000.0).clamp(0.0, 1.0)
}

impl Transcript {
    /// The path of `transcript.json` in a take folder.
    pub fn path(take_dir: &Path) -> PathBuf {
        take_dir.join(TRANSCRIPT_FILE)
    }

    /// The text form: pretty JSON with a final newline.
    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).unwrap_or_default();
        s.push('\n');
        s
    }

    /// Parses and checks the text form.
    pub fn from_json(text: &str) -> Result<Transcript> {
        let t: Transcript =
            serde_json::from_str(text).map_err(|e| SpeechError::Transcript(e.to_string()))?;
        if t.schema != TRANSCRIPT_SCHEMA {
            return Err(SpeechError::Transcript(format!(
                "{TRANSCRIPT_FILE} has schema {}, this version reads {TRANSCRIPT_SCHEMA}",
                t.schema
            )));
        }
        t.validate()?;
        Ok(t)
    }

    /// Checks that ids are `0..n` and that times are ordered.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(SpeechError::Transcript(m));
        let mut prev_end = f64::NEG_INFINITY;
        for (i, w) in self.words.iter().enumerate() {
            if w.id as usize != i {
                return bad(format!("word {i} has id {}", w.id));
            }
            if !(w.start.is_finite() && w.end.is_finite()) || w.end < w.start {
                return bad(format!("word {i} ends before it starts"));
            }
            if w.start < prev_end {
                return bad(format!("word {i} starts inside the word before"));
            }
            prev_end = w.end;
        }
        for (i, s) in self.segments.iter().enumerate() {
            if s.id as usize != i {
                return bad(format!("segment {i} has id {}", s.id));
            }
        }
        for (i, g) in self.gaps.iter().enumerate() {
            if g.id as usize != i {
                return bad(format!("gap {i} has id {}", g.id));
            }
        }
        Ok(())
    }

    /// Writes `transcript.json` into `take_dir` atomically and returns its path.
    pub fn save(&self, take_dir: &Path) -> Result<PathBuf> {
        let tmp = take_dir.join(TRANSCRIPT_TMP);
        let path = Self::path(take_dir);
        let res = (|| -> Result<()> {
            let mut f = File::create(&tmp)?;
            f.write_all(self.to_json().as_bytes())?;
            f.sync_data()?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &path)?;
        Ok(path)
    }

    /// Reads `transcript.json` from `take_dir`; `None` when the take has none.
    pub fn load(take_dir: &Path) -> Result<Option<Transcript>> {
        let path = Self::path(take_dir);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(Self::from_json(&fs::read_to_string(path)?)?))
    }

    /// The word with `id`.
    pub fn word(&self, id: u32) -> Option<&Word> {
        self.words.get(id as usize)
    }

    /// The gap with `id`.
    pub fn gap(&self, id: u32) -> Option<&Gap> {
        self.gaps.get(id as usize)
    }

    /// Seconds to a frame of the track (and of the cut list).
    pub fn frame_of(&self, t: f64) -> u64 {
        (t.max(0.0) * f64::from(self.rate)).round() as u64
    }

    /// The words joined with spaces.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for w in &self.words {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(&w.text);
        }
        s
    }

    /// Ids of the filler words.
    pub fn filler_ids(&self) -> Vec<u32> {
        self.words
            .iter()
            .filter(|w| w.filler)
            .map(|w| w.id)
            .collect()
    }
}
