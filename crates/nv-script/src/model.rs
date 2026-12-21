use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;

use crate::split::wrap_display_rows;

/// Default speaking rate in words per minute (research 05, §7.3).
pub const DEFAULT_WPM: u16 = 150;

/// Maximum words per teleprompter display row before wrapping (research 05, §7.1).
pub const DEFAULT_MAX_ROW_WORDS: usize = 30;

/// Duration of a `//` breath pause in Fixed speed mode (research 05, §7.1).
pub const BREATH_PAUSE_MS: u64 = 500;

/// Input script format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScriptFormat {
    /// Plain UTF-8 text (`.txt`). `#` headings and §7.1 script markers still apply.
    #[default]
    PlainText,
    /// Markdown UTF-8 text (`.md`), stripping inline/block formatting cleanly.
    Markdown,
}

impl ScriptFormat {
    /// Infers the format from a file extension (`.md` / `.markdown` -> Markdown, else PlainText).
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("md" | "markdown") => Self::Markdown,
            _ => Self::PlainText,
        }
    }
}

/// Options controlling script parsing and display row wrapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParseOptions {
    /// Source format (plain text or markdown).
    pub format: ScriptFormat,
    /// When `true`, each non-empty source row becomes one line without sentence splitting.
    pub one_line_per_row: bool,
    /// Word threshold for wrapping a single long sentence across display rows (default 30).
    pub max_row_words: usize,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            format: ScriptFormat::PlainText,
            one_line_per_row: false,
            max_row_words: DEFAULT_MAX_ROW_WORDS,
        }
    }
}

impl ParseOptions {
    /// Options for plain `.txt` scripts.
    pub fn plain_text() -> Self {
        Self::default()
    }

    /// Options for `.md` Markdown scripts.
    pub fn markdown() -> Self {
        Self {
            format: ScriptFormat::Markdown,
            ..Self::default()
        }
    }

    /// Enables or disables "One line per row" mode.
    pub fn with_one_line_per_row(mut self, enabled: bool) -> Self {
        self.one_line_per_row = enabled;
        self
    }

    /// Sets the word limit per display row (values below 1 are clamped to 1).
    pub fn with_max_row_words(mut self, max_words: usize) -> Self {
        self.max_row_words = max_words.max(1);
        self
    }
}

/// Deterministic, stable identifier for a script line derived from its text and occurrence index.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineId(pub String);

impl LineId {
    /// Wraps an explicit identifier string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Computes a deterministic ID from normalized spoken text and 0-based occurrence count.
    ///
    /// Using FNV-1a over normalized text + occurrence ensures that inserting or removing lines
    /// elsewhere in the script leaves existing lines' IDs unchanged, while repeated identical
    /// lines receive distinct IDs.
    pub fn from_text_and_occurrence(text: &str, occurrence: usize) -> Self {
        let normalized = normalize_for_id(text);
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0100_0000_01b3;
        for byte in normalized.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(PRIME);
        for byte in (occurrence as u64).to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
        let short = hash & 0x0000_ffff_ffff_ffff;
        Self(format!("L-{short:012x}"))
    }

    /// Returns the string slice of the identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for LineId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for LineId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<String> for LineId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Normalizes text for stable line ID hashing (lowercased, whitespace collapsed).
pub(crate) fn normalize_for_id(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        for ch in word.chars() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// Visual emphasis on a text segment (`*word*` in research 05, §7.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Emphasis {
    #[default]
    None,
    Italic,
    Bold,
    BoldItalic,
}

/// Kind of pause marker in a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PauseKind {
    /// `[pause]` — prompter waits for Space even in Follow voice mode.
    Manual,
    /// `[pause 2s]` / `[pause 500ms]` — timed wait in Fixed speed mode.
    Timed { duration_ms: u64 },
    /// `//` — short breath pause (500 ms in Fixed speed mode).
    Breath,
    /// `---` / `***` / `___` — scene or section beat break (manual wait).
    Break,
}

impl PauseKind {
    /// Returns the fixed duration in milliseconds if the pause is timed (`Timed` or `Breath`).
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            PauseKind::Timed { duration_ms } => Some(*duration_ms),
            PauseKind::Breath => Some(BREATH_PAUSE_MS),
            PauseKind::Manual | PauseKind::Break => None,
        }
    }

    /// Returns `true` when the prompter should wait for manual confirmation (`[pause]` / `---`).
    pub fn is_manual(&self) -> bool {
        matches!(self, PauseKind::Manual | PauseKind::Break)
    }
}

/// A standalone pause marker in the document flow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseMarker {
    pub kind: PauseKind,
    pub section_index: Option<usize>,
    pub after_line: Option<LineId>,
}

/// Inline piece inside a single [`ScriptLine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum LineSegment {
    /// Spoken text with optional emphasis.
    Text { text: String, emphasis: Emphasis },
    /// Inline pause marker (e.g. mid-sentence `//` or `[pause 2s]`).
    Pause(PauseKind),
    /// Inline cue/stage note (`[note: ...]`), displayed dimmed and not spoken.
    Note(String),
}

/// A section / part heading (`# Intro`, `## Setup`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptSection {
    /// 0-based section index.
    pub index: usize,
    /// Heading level (1..=6).
    pub level: u8,
    /// Heading text with markdown stripped.
    pub title: String,
    /// 0-based index of the first [`ScriptLine`] inside this section, if any.
    pub first_line: Option<usize>,
}

/// A standalone note (`> note: ...` or standalone `[note: ...]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptNote {
    pub text: String,
    pub section_index: Option<usize>,
}

/// A single spoken line (sentence, or raw row in `one_line_per_row` mode).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptLine {
    /// Deterministic stable line identifier.
    pub id: LineId,
    /// 0-based index in [`Script::lines`].
    pub index: usize,
    /// 0-based index of the enclosing [`ScriptSection`], if any.
    pub section_index: Option<usize>,
    /// Title of the enclosing section, if any.
    pub section: Option<String>,
    /// Optional speaker cue if explicitly tagged (`[speaker: Name]`).
    pub speaker: Option<String>,
    /// Clean spoken text with markdown and non-spoken markers stripped.
    pub text: String,
    /// Ordered inline segments (emphasis, inline breath pauses, inline notes).
    pub segments: Vec<LineSegment>,
    /// Inline notes attached to this line.
    pub notes: Vec<String>,
    /// Spoken word count (§7.1 rule 5: whitespace-delimited, hyphenated = 1 word).
    pub word_count: usize,
    /// 0-based paragraph index (increments on blank lines for UI spacing).
    pub paragraph_index: usize,
    /// Display rows wrapped for long lines (> 30 words by default).
    pub display_rows: Vec<String>,
}

impl ScriptLine {
    /// 1-based line number for UI display (`"Line 12 of 48"`).
    pub fn number(&self) -> usize {
        self.index + 1
    }

    /// Iterates over spoken words in this line.
    pub fn words(&self) -> impl Iterator<Item = &str> {
        self.text.split_whitespace()
    }

    /// Wraps this line's spoken text into display rows using `max_words` per row.
    pub fn wrap_rows(&self, max_words: usize) -> Vec<String> {
        wrap_display_rows(&self.text, max_words)
    }
}

/// An element in document order, preserving sections, lines, pauses, and notes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "item", rename_all = "kebab-case")]
pub enum ScriptItem {
    /// Heading at `Script::sections[index]`.
    Section { index: usize },
    /// Spoken line at `Script::lines[index]`.
    Line { index: usize },
    /// Standalone pause marker (`[pause]`, `[pause 2s]`, `//`, `---`).
    Pause(PauseMarker),
    /// Standalone stage/cue note (`> ...` or `[note: ...]`).
    Note(ScriptNote),
}

/// Parsed teleprompter script.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    /// Sections / parts (`#`, `##`, ...), used as part names for export.
    pub sections: Vec<ScriptSection>,
    /// Spoken lines in reading order.
    pub lines: Vec<ScriptLine>,
    /// Full sequence of sections, lines, pauses, and notes in document order.
    pub items: Vec<ScriptItem>,
    /// Total spoken word count across all lines (excluding markers and notes).
    pub total_words: usize,
}

impl Script {
    /// Returns `true` when the script contains no spoken lines.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Looks up a line by its stable [`LineId`].
    pub fn line_by_id(&self, id: &LineId) -> Option<&ScriptLine> {
        self.lines.iter().find(|line| &line.id == id)
    }

    /// Returns the 0-based index of the line with `id`, if present.
    pub fn line_index(&self, id: &LineId) -> Option<usize> {
        self.lines.iter().position(|line| &line.id == id)
    }

    /// Estimated spoken reading time in seconds at `wpm` words per minute (markers excluded).
    pub fn spoken_duration_secs(&self, wpm: u16) -> f64 {
        let wpm = f64::from(wpm.max(1));
        (self.total_words as f64 / wpm) * 60.0
    }

    /// Total duration in seconds of all timed pause markers (`[pause Ns]` and `//`).
    pub fn timed_pause_secs(&self) -> f64 {
        let mut ms: u64 = 0;
        for item in &self.items {
            if let ScriptItem::Pause(p) = item
                && let Some(d) = p.kind.duration_ms()
            {
                ms = ms.saturating_add(d);
            }
        }
        for line in &self.lines {
            for seg in &line.segments {
                if let LineSegment::Pause(kind) = seg
                    && let Some(d) = kind.duration_ms()
                {
                    ms = ms.saturating_add(d);
                }
            }
        }
        ms as f64 / 1000.0
    }

    /// Total estimated duration in seconds (spoken words at `wpm` plus timed pauses).
    pub fn estimated_duration_secs(&self, wpm: u16) -> f64 {
        self.spoken_duration_secs(wpm) + self.timed_pause_secs()
    }

    /// Returns section titles in order (used as export part names).
    pub fn part_names(&self) -> Vec<&str> {
        self.sections.iter().map(|s| s.title.as_str()).collect()
    }
}
