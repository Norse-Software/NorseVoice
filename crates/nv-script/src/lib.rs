//! Norse Voice: teleprompter script parser, sentence splitter and stable line IDs (S12).
//!
//! Pure data model and parser per our design notes §7.1:
//! - Parses `.txt` and `.md` UTF-8 scripts, stripping Markdown formatting cleanly when `.md`.
//! - Recognizes `#`..`######` section headings as exportable parts, even in `.txt`.
//! - Splits paragraphs into single-sentence lines while guarding against English and Norwegian
//!   abbreviations (`Dr.`, `Mr.`, `e.g.`, `i.e.`, `osv.`, `f.eks.`, `ca.`, etc.), initials
//!   (`J. R. R.`), decimals (`3.14`), ordinal dates (`14. dec`), ellipses (`...` / `…`), and
//!   quotes/parentheses.
//! - Wraps sentences longer than 30 words across display rows at `;`, `:`, dashes, or commas.
//! - Parses pause markers (`[pause]`, `[pause 2s]`, `//`, `---`), cue notes (`[note: ...]`,
//!   `> ...`), emphasis (`*word*`), and HTML comments (`<!-- ... -->`).
//! - Assigns deterministic [`LineId`]s derived from normalized spoken text and occurrence count.
//! - Aligns recognised words with the script for Follow voice ([`follow`], phase T5).

mod error;
pub mod follow;
mod journal;
mod model;
mod parser;
mod prompter;
mod sidecar;
mod split;
mod takes;

pub use error::{Result, ScriptError};
pub use follow::{
    DEFAULT_MAX_LAG_MS, DEFAULT_PROMPT_WORDS, DEFAULT_RECOVER_LAG_MS, DEFAULT_STALE_VOICED_MS,
    FOLLOW_CPU_NOTE, FeedOutcome, FollowAligner, FollowConfig, FollowCursor, FollowState,
    FollowStatus, FollowUpdate, RecognizedWindow, RecognizedWord, initial_prompt, is_filler_word,
    normalize_word, word_similarity,
};
pub use journal::{
    LINE_START_MARKER_PREFIX, LineMarker, LineMarkerKind, RETAKE_LINE_MARKER_PREFIX,
    extract_line_markers, extract_line_markers_from_slice, journal_total_frames, push_line_marker,
    reconstruct_take_store, reconstruct_take_store_from_markers, record_line_marker,
    record_line_start, record_retake_marker,
};
pub use model::{
    BREATH_PAUSE_MS, DEFAULT_MAX_ROW_WORDS, DEFAULT_WPM, Emphasis, LineId, LineSegment,
    ParseOptions, PauseKind, PauseMarker, Script, ScriptFormat, ScriptItem, ScriptLine, ScriptNote,
    ScriptSection,
};
pub use parser::{parse, parse_file, parse_file_with};
pub use prompter::{
    AdvanceReason, DEFAULT_ADVANCE_WORD_FRACTION, DEFAULT_LEVEL_ABOVE_FLOOR_DB,
    DEFAULT_LONG_SILENCE_HINT_MS, DEFAULT_NEXT_LINE_SILENCE_MS, DEFAULT_NOISE_FLOOR_DB,
    DEFAULT_SPEAKING_OVERRUN_ADVANCE_MS, DEFAULT_SPEECH_PROB_THRESHOLD, DEFAULT_VAD_HANGOVER_MS,
    DEFAULT_VAD_ONSET_MS, DEFAULT_WPM_EMA_ALPHA, MAX_NEXT_LINE_SILENCE_MS, MAX_WPM,
    MIN_NEXT_LINE_SILENCE_MS, MIN_WPM, Prompter, PrompterConfig, PrompterEvent, PrompterMode,
    PrompterSnapshot, PrompterWaitState, SpeechEnvelopeSample, VAD_STEP_MS, VadConfig, WPM_STEP,
};
pub use sidecar::{
    ChosenLine, SCRIPT_MARKDOWN_FILE, SCRIPT_SIDECAR_FILE, SCRIPT_SIDECAR_SCHEMA, SCRIPT_TEXT_FILE,
    ScriptSidecar, has_script_sidecar, remove_script_sidecar, sidecar_script_file_name,
};
pub use split::{split_sentence_strings, split_sentences, word_count, wrap_display_rows};
pub use takes::{
    DEFAULT_RELINK_THRESHOLD, LineTake, LineTakeStatus, LineTakes, MIN_READING_FRAMES, MissingLine,
    MissingLinesQueue, MissingReason, OrphanedLineTakes, RETAKE_CUT_WHY, RelinkKind, RelinkMatch,
    RelinkReport, TakeSelectionPlan, TakeStore, text_similarity,
};

/// Parses a plain text (`.txt`) script with default options.
pub fn parse_text(input: &str) -> Script {
    parse(input, ParseOptions::plain_text())
}

/// Parses a Markdown (`.md`) script with default options.
pub fn parse_markdown(input: &str) -> Script {
    parse(input, ParseOptions::markdown())
}
