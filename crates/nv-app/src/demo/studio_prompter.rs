//! Demo script and teleprompter: a short tutorial script is loaded and the prompter is hidden.
//! Text you load, pasted or from a `.txt` or `.md` file you pick (read here, nothing is written),
//! is split the simple way: `#` headings are sections, sentences are lines (or each row with
//! "One line per row"), `[note: …]` and `> note: …` are notes, `> …` are stage directions,
//! `[pause]` marks a pause after a line, and `//`, `[pause 2s]`, `<!-- … -->` and `*…*` become
//! inline script segments.
//!
//! Like the service, it takes a new mode or line when idle, stopped or paused, accepts speed
//! changes (`wpm`) while recording as well, moves on/back with Next/Prev line, and retakes a line
//! in an open take (with a retake marker).

use super::studio::{Handled, StudioDemo};
use nv_ipc::{
    Event, PrompterMode, PrompterState, Request, Response, StudioCaller, StudioMarker,
    StudioMarkerKind, StudioScript, StudioScriptLine, StudioScriptSection, StudioScriptSegment,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Speaking speed before the app has learned yours.
const WPM: u16 = 150;
/// The speeds the service takes (nv-script `MIN_WPM` and `MAX_WPM`).
const WPM_RANGE: (u16, u16) = (90, 220);
/// The largest script file the demo reads.
const MAX_FILE: u64 = 1024 * 1024;
/// Lead-in and tail padding used for demo FixedSpeed line timing (matches `prompter_window`).
const FIXED_PAD_SECS: f64 = 0.8;

const SCRIPT: &str = "\
# Intro
Plug the mic into a USB port.
Then open Voice and pick the Recording studio tab. [note: show the tray icon]
It shows the mixer at the top // and your takes below.
[pause]
# Setup
> Speak warmly and steadily
Press *Record*, or R, and start talking.
Pause with P when you need a break. Nothing is lost.
# First test
Listen back, mark a mistake with M, [pause 1.5s] and read the line again.
";

/// The demo's script and prompter.
pub(super) struct PrompterDemo {
    script: Option<StudioScript>,
    state: PrompterState,
    /// Active ordered line queue (`None`: all lines in order).
    queue: Option<Vec<usize>>,
    /// Markers this area made, for their ids.
    marks: usize,
    /// When the current line started in FixedSpeed while recording.
    fixed_started: Option<Instant>,
}

/// Short words that end in a full stop without ending the sentence.
const ABBREVIATIONS: &[&str] = &[
    "e.g.", "i.e.", "etc.", "mr.", "mrs.", "dr.", "vs.", "no.", "f.eks.", "bl.a.", "osv.", "nr.",
    "ca.",
];

/// The text without `<!-- … -->`.
fn strip_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(a) = rest.find("<!--") {
        out.push_str(&rest[..a]);
        match rest[a..].find("-->") {
            Some(b) => rest = &rest[a + b + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Inline token parsed from a script row before sentence splitting.
#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word {
        text: String,
        emphasis: bool,
        joined_to_prev: bool,
    },
    BreathPause,
    TimedPause(f32),
}

/// Parses `[pause 1.5s]` / `[pause 500ms]` duration into seconds.
fn parse_pause_secs(spec: &str) -> Option<f32> {
    let s = spec.trim().to_lowercase();
    if let Some(ms) = s.strip_suffix("ms") {
        let v: f32 = ms.trim().parse().ok()?;
        (v > 0.0).then_some(v / 1000.0)
    } else if let Some(secs) = s.strip_suffix('s') {
        let v: f32 = secs.trim().parse().ok()?;
        (v > 0.0).then_some(v)
    } else {
        None
    }
}

/// Pushes spoken `chunk` into `tokens`, preserving `*emphasis*` and `//` breath pauses.
fn push_spoken_chunk(chunk: &str, tokens: &mut Vec<Token>) {
    let mut emphasis = false;
    let mut joined_next = false;
    let mut word = String::new();
    let flush_word =
        |word: &mut String, emphasis: bool, joined_next: &mut bool, tokens: &mut Vec<Token>| {
            if word.is_empty() {
                return;
            }
            if word == "//" {
                tokens.push(Token::BreathPause);
                *joined_next = false;
            } else {
                tokens.push(Token::Word {
                    text: std::mem::take(word),
                    emphasis,
                    joined_to_prev: std::mem::take(joined_next),
                });
            }
            word.clear();
        };
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' {
            let had_word = !word.is_empty();
            flush_word(&mut word, emphasis, &mut joined_next, tokens);
            emphasis = !emphasis;
            if had_word
                && chars
                    .peek()
                    .is_some_and(|n| !n.is_whitespace() && *n != '*')
            {
                joined_next = true;
            }
        } else if c == '/' && chars.peek() == Some(&'/') && word.is_empty() {
            chars.next();
            joined_next = false;
            tokens.push(Token::BreathPause);
        } else if c.is_whitespace() {
            flush_word(&mut word, emphasis, &mut joined_next, tokens);
            joined_next = false;
        } else {
            word.push(c);
        }
    }
    flush_word(&mut word, emphasis, &mut joined_next, tokens);
}

/// A row's inline tokens (spoken words with emphasis + inline pauses) and its `[note: …]`s.
fn tokenize_row(row: &str) -> (Vec<Token>, Vec<String>) {
    let mut tokens = Vec::new();
    let mut notes = Vec::new();
    let mut rest = row;
    while let Some(a) = rest.find('[') {
        push_spoken_chunk(&rest[..a], &mut tokens);
        let Some(b) = rest[a..].find(']') else {
            push_spoken_chunk(&rest[a..], &mut tokens);
            rest = "";
            break;
        };
        let inner = rest[a + 1..a + b].trim();
        let lower = inner.to_lowercase();
        if let Some(n) = lower.strip_prefix("note:") {
            notes.push(inner[inner.len() - n.len()..].trim().to_owned());
        } else if lower == "breath" {
            tokens.push(Token::BreathPause);
        } else if let Some(spec) = lower.strip_prefix("pause") {
            if let Some(secs) = parse_pause_secs(spec) {
                tokens.push(Token::TimedPause(secs));
            }
        } else {
            push_spoken_chunk(&rest[a..=a + b], &mut tokens);
        }
        rest = &rest[a + b + 1..];
    }
    push_spoken_chunk(rest, &mut tokens);
    (tokens, notes)
}

/// Merges a slice of [`Token`]s into spoken text + [`StudioScriptSegment`]s.
fn build_segments(tokens: &[Token]) -> (String, Vec<StudioScriptSegment>) {
    let mut text_out = String::new();
    let mut segments: Vec<StudioScriptSegment> = Vec::new();
    for tok in tokens {
        match tok {
            Token::Word {
                text,
                emphasis: false,
                joined_to_prev,
            } => {
                if !text_out.is_empty() && !joined_to_prev {
                    text_out.push(' ');
                }
                text_out.push_str(text);
                if let Some(StudioScriptSegment::Text { text: prev }) = segments.last_mut() {
                    if !joined_to_prev {
                        prev.push(' ');
                    }
                    prev.push_str(text);
                } else {
                    segments.push(StudioScriptSegment::Text { text: text.clone() });
                }
            }
            Token::Word {
                text,
                emphasis: true,
                joined_to_prev,
            } => {
                if !text_out.is_empty() && !joined_to_prev {
                    text_out.push(' ');
                }
                text_out.push_str(text);
                if let Some(StudioScriptSegment::Emphasis { text: prev }) = segments.last_mut() {
                    if !joined_to_prev {
                        prev.push(' ');
                    }
                    prev.push_str(text);
                } else {
                    segments.push(StudioScriptSegment::Emphasis { text: text.clone() });
                }
            }
            Token::BreathPause => segments.push(StudioScriptSegment::BreathPause),
            Token::TimedPause(secs) => {
                segments.push(StudioScriptSegment::TimedPause { secs: *secs });
            }
        }
    }
    (text_out, segments)
}

/// Splits a token stream into sentence token slices: after `.`, `?`, `!` or `…` when a capital,
/// a digit or a quote follows, but not after a known abbreviation or a single capital (an initial).
fn split_sentence_tokens(tokens: &[Token]) -> Vec<Vec<Token>> {
    let word_positions: Vec<(usize, &str)> = tokens
        .iter()
        .enumerate()
        .filter_map(|(idx, t)| match t {
            Token::Word { text, .. } => Some((idx, text.as_str())),
            _ => None,
        })
        .collect();
    if word_positions.is_empty() {
        return if tokens.is_empty() {
            Vec::new()
        } else {
            vec![tokens.to_vec()]
        };
    }
    let mut split_after_tok = vec![false; tokens.len()];
    for (wi, &(tok_idx, w)) in word_positions.iter().enumerate() {
        let ends = w.ends_with(['.', '?', '!', '\u{2026}']);
        let next = word_positions
            .get(wi + 1)
            .and_then(|(_, nw)| nw.chars().next());
        let starts = next.is_none_or(|c| c.is_uppercase() || c.is_ascii_digit() || c == '"');
        let abbreviation = ABBREVIATIONS.contains(&w.to_lowercase().as_str());
        let initial = w.len() == 2 && w.starts_with(|c: char| c.is_uppercase());
        if ends && starts && !abbreviation && !initial {
            split_after_tok[tok_idx] = true;
        }
    }
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for (idx, tok) in tokens.iter().cloned().enumerate() {
        cur.push(tok);
        if split_after_tok[idx] {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        // Attach trailing pause tokens (e.g. after the final sentence's `.`) to the last sentence.
        let has_word = cur.iter().any(|t| matches!(t, Token::Word { .. }));
        if !has_word && let Some(prev) = out.last_mut() {
            prev.extend(cur);
        } else {
            out.push(cur);
        }
    }
    out
}

/// Splits a script into sections and spoken lines.
fn parse(text: &str, title: Option<String>, one_line_per_row: bool) -> StudioScript {
    let mut sections: Vec<StudioScriptSection> = Vec::new();
    let mut lines: Vec<StudioScriptLine> = Vec::new();
    let mut paragraph: Vec<(Vec<Token>, Vec<String>)> = Vec::new();
    let mut pending_directions: Vec<StudioScriptSegment> = Vec::new();

    fn push(
        lines: &mut Vec<StudioScriptLine>,
        sections: &mut [StudioScriptSection],
        text: String,
        mut segments: Vec<StudioScriptSegment>,
        notes: Vec<String>,
        pending_directions: &mut Vec<StudioScriptSegment>,
    ) {
        if text.is_empty() {
            if let Some(l) = lines.last_mut() {
                l.notes.extend(notes);
                l.segments.extend(segments);
            }
            return;
        }
        if !pending_directions.is_empty() {
            let mut combined = std::mem::take(pending_directions);
            combined.append(&mut segments);
            segments = combined;
        }
        let index = lines.len();
        let (section_index, section) = match sections.last_mut() {
            Some(s) => {
                s.first_line.get_or_insert(index);
                (Some(s.index), Some(s.title.clone()))
            }
            None => (None, None),
        };
        lines.push(StudioScriptLine {
            id: format!("L-{index:03}"),
            index,
            section_index,
            section,
            speaker: None,
            word_count: text.split_whitespace().count(),
            text,
            notes,
            has_manual_pause: false,
            segments,
        });
    }
    let flush = |paragraph: &mut Vec<(Vec<Token>, Vec<String>)>,
                 lines: &mut Vec<StudioScriptLine>,
                 sections: &mut [StudioScriptSection],
                 pending_directions: &mut Vec<StudioScriptSegment>| {
        if paragraph.is_empty() {
            return;
        }
        let all_tokens: Vec<Token> = paragraph
            .iter()
            .flat_map(|(t, _)| t.iter().cloned())
            .collect();
        let sentence_tokens = split_sentence_tokens(&all_tokens);
        // A row's notes go with the sentence its last word is in.
        let mut ends = Vec::new();
        let mut words = 0;
        for (t, _) in paragraph.iter() {
            words += t
                .iter()
                .filter(|tok| matches!(tok, Token::Word { .. }))
                .count();
            ends.push(words.max(1) - 1);
        }
        let mut first = 0;
        let mut spans = Vec::new();
        for st in &sentence_tokens {
            let n = st
                .iter()
                .filter(|tok| matches!(tok, Token::Word { .. }))
                .count();
            spans.push(first..first + n);
            first += n;
        }
        let mut notes: Vec<Vec<String>> = vec![Vec::new(); sentence_tokens.len().max(1)];
        for ((_, n), end) in paragraph.iter().zip(&ends) {
            let at = spans
                .iter()
                .position(|r| r.contains(end))
                .unwrap_or(notes.len() - 1);
            notes[at].extend(n.iter().cloned());
        }
        if sentence_tokens.is_empty() {
            push(
                lines,
                sections,
                String::new(),
                Vec::new(),
                notes.remove(0),
                pending_directions,
            );
        }
        for (st, n) in sentence_tokens.into_iter().zip(notes) {
            let (s, segs) = build_segments(&st);
            push(lines, sections, s, segs, n, pending_directions);
        }
        paragraph.clear();
    };

    for raw in strip_comments(text).lines().map(str::trim) {
        if raw.is_empty() {
            flush(
                &mut paragraph,
                &mut lines,
                &mut sections,
                &mut pending_directions,
            );
            continue;
        }
        if let Some(h) = raw.strip_prefix('#') {
            flush(
                &mut paragraph,
                &mut lines,
                &mut sections,
                &mut pending_directions,
            );
            let level = 1 + h.chars().take_while(|c| *c == '#').count() as u8;
            sections.push(StudioScriptSection {
                index: sections.len(),
                level,
                title: h.trim_start_matches('#').trim().to_owned(),
                first_line: None,
            });
            continue;
        }
        if let Some(n) = raw.strip_prefix('>') {
            flush(
                &mut paragraph,
                &mut lines,
                &mut sections,
                &mut pending_directions,
            );
            let trimmed = n.trim();
            if let Some(note) = trimmed
                .strip_prefix("note:")
                .or_else(|| trimmed.strip_prefix("Note:"))
            {
                push(
                    &mut lines,
                    &mut sections,
                    String::new(),
                    Vec::new(),
                    vec![note.trim().to_owned()],
                    &mut pending_directions,
                );
            } else if !trimmed.is_empty() {
                pending_directions.push(StudioScriptSegment::Direction {
                    text: trimmed.to_owned(),
                });
            }
            continue;
        }
        let lower = raw.to_lowercase();
        if lower == "[pause]" || lower == "---" {
            flush(
                &mut paragraph,
                &mut lines,
                &mut sections,
                &mut pending_directions,
            );
            if let Some(l) = lines.last_mut() {
                l.has_manual_pause = true;
            }
            continue;
        }
        let row = tokenize_row(raw);
        if one_line_per_row {
            let (s, segs) = build_segments(&row.0);
            push(
                &mut lines,
                &mut sections,
                s,
                segs,
                row.1,
                &mut pending_directions,
            );
        } else {
            paragraph.push(row);
        }
    }
    flush(
        &mut paragraph,
        &mut lines,
        &mut sections,
        &mut pending_directions,
    );
    if !pending_directions.is_empty()
        && let Some(l) = lines.last_mut()
    {
        l.segments.extend(pending_directions);
    }
    let total_words = lines.iter().map(|l| l.word_count).sum();
    StudioScript {
        title,
        path: None,
        sections,
        lines,
        total_words,
        estimated_secs: total_words as f64 * 60.0 / f64::from(WPM),
    }
}

/// Reads a script file the way the service would take it: `.txt` or `.md`, UTF-8, not huge.
fn read(path: &Path) -> Result<String, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    if !matches!(ext.as_deref(), Some("txt" | "md")) {
        return Err(format!(
            "{} is not a .txt or .md file. Pick a text or Markdown script.",
            path.display()
        ));
    }
    let meta =
        std::fs::metadata(path).map_err(|e| format!("Couldn't read {}: {e}.", path.display()))?;
    if meta.len() > MAX_FILE {
        return Err(format!(
            "{} is larger than 1 MB. Pick a shorter script.",
            path.display()
        ));
    }
    std::fs::read_to_string(path).map_err(|e| {
        format!(
            "Couldn't read {} as UTF-8 text: {e}. Save it as UTF-8 and try again.",
            path.display()
        )
    })
}

impl PrompterDemo {
    pub(super) fn new() -> Self {
        let script = parse(SCRIPT, Some("Getting started".into()), false);
        let state = PrompterState {
            loaded: true,
            mode: PrompterMode::Manual,
            wpm: WPM,
            learned_wpm: None,
            line_index: 0,
            line_id: script.lines.first().map(|l| l.id.clone()),
            word_index: 0,
            current_take_no: 1,
            waiting_for_manual_pause: false,
            voice_active: false,
            follow_state: nv_ipc::FollowState::VoiceOnly,
            follow_on_cpu: false,
            visible: false,
            missing_only: false,
            retake_chapter: None,
        };
        PrompterDemo {
            script: Some(script),
            state,
            queue: None,
            marks: 0,
            fixed_started: None,
        }
    }

    fn lines(&self) -> usize {
        self.script.as_ref().map_or(0, |s| s.lines.len())
    }

    fn next_in_queue(&self, from: usize) -> usize {
        let n = self.lines();
        match &self.queue {
            Some(q) => q.iter().copied().find(|&idx| idx > from).unwrap_or(n),
            None => (from + 1).min(n),
        }
    }

    fn prev_in_queue(&self, from: usize) -> usize {
        match &self.queue {
            Some(q) => q
                .iter()
                .copied()
                .rfind(|&idx| idx < from)
                .unwrap_or_else(|| q.first().copied().unwrap_or(0)),
            None => from.saturating_sub(1),
        }
    }

    /// Goes to `line`; past the last line is the end of the script (no line, as the service).
    fn go_to(&mut self, line: usize) {
        let n = self.lines();
        self.state.line_index = line.min(n);
        self.state.line_id = self
            .script
            .as_ref()
            .and_then(|s| s.lines.get(self.state.line_index))
            .map(|l| l.id.clone());
        self.state.word_index = 0;
        self.state.current_take_no = u32::from(line < n);
        self.state.waiting_for_manual_pause = false;
        self.fixed_started = None;
    }

    fn load(&mut self, script: StudioScript) {
        self.script = Some(script);
        self.state.loaded = true;
        self.state.missing_only = false;
        self.queue = None;
        self.go_to(0);
    }
}

/// Simulates FixedSpeed line progression and FollowVoice activity while recording in Demo mode.
fn sync_demo_state(s: &mut StudioDemo) -> bool {
    let mut changed = false;
    let recording = s.transport.is_recording();
    if !recording {
        s.prompter.fixed_started = None;
        if s.prompter.state.voice_active
            || s.prompter.state.follow_state != nv_ipc::FollowState::VoiceOnly
        {
            s.prompter.state.voice_active = false;
            s.prompter.state.follow_state = nv_ipc::FollowState::VoiceOnly;
            changed = true;
        }
        return changed;
    }
    if s.prompter.state.mode == PrompterMode::FollowVoice {
        if !s.prompter.state.voice_active {
            s.prompter.state.voice_active = true;
            changed = true;
        }
        if !s.prompter.state.follow_on_cpu {
            s.prompter.state.follow_on_cpu = true;
            changed = true;
        }
        if s.prompter.state.follow_state != nv_ipc::FollowState::Following {
            s.prompter.state.follow_state = nv_ipc::FollowState::Following;
            changed = true;
        }
        if !s.prompter.state.waiting_for_manual_pause
            && let Some(line) = s
                .prompter
                .script
                .as_ref()
                .and_then(|sc| sc.lines.get(s.prompter.state.line_index))
        {
            let started = *s.prompter.fixed_started.get_or_insert_with(Instant::now);
            let wpm = f64::from(
                s.prompter
                    .state
                    .learned_wpm
                    .unwrap_or(s.prompter.state.wpm)
                    .max(1),
            );
            let words_per_sec = wpm / 60.0;
            let idx = ((started.elapsed().as_secs_f64() * words_per_sec) as usize)
                .min(line.word_count.saturating_sub(1));
            if idx != s.prompter.state.word_index {
                s.prompter.state.word_index = idx;
                changed = true;
            }
        }
    }
    if s.prompter.state.mode == PrompterMode::FixedSpeed
        && !s.prompter.state.waiting_for_manual_pause
        && let Some(line) = s
            .prompter
            .script
            .as_ref()
            .and_then(|sc| sc.lines.get(s.prompter.state.line_index))
            .cloned()
    {
        let now = Instant::now();
        let started = *s.prompter.fixed_started.get_or_insert(now);
        let wpm = f64::from(s.prompter.state.wpm.max(1));
        let due = line.word_count as f64 * 60.0 / wpm + FIXED_PAD_SECS;
        if now.duration_since(started).as_secs_f64() >= due {
            if line.has_manual_pause {
                s.prompter.state.waiting_for_manual_pause = true;
                s.prompter.fixed_started = None;
            } else {
                let next = s.prompter.next_in_queue(s.prompter.state.line_index);
                s.prompter.go_to(next);
                s.prompter.fixed_started = Some(now);
            }
            changed = true;
        }
    }
    changed
}

/// Announces the prompter and gives its state.
fn changed(s: &mut StudioDemo) -> Response {
    let state = s.prompter.state.clone();
    s.emit(Event::StudioPrompterChanged {
        state: Box::new(state.clone()),
    });
    Response::StudioPrompter { state }
}

fn need_script(s: &StudioDemo) -> Result<(), String> {
    if s.prompter.script.is_none() {
        return Err("No script is loaded. Load a text or Markdown file first.".into());
    }
    Ok(())
}

/// Loads `text` (read from `path` when given) as the script.
fn load(
    s: &mut StudioDemo,
    text: &str,
    path: Option<PathBuf>,
    one_line_per_row: bool,
) -> Result<Response, String> {
    let title = path
        .as_deref()
        .and_then(Path::file_stem)
        .map(|t| t.to_string_lossy().into_owned());
    let mut script = parse(text, title, one_line_per_row);
    if script.lines.is_empty() {
        return Err("The text has no lines to read. Nothing was loaded.".into());
    }
    script.path = path;
    script.estimated_secs =
        script.total_words as f64 * 60.0 / f64::from(s.prompter.state.wpm.max(1));
    s.prompter.load(script.clone());
    s.emit(Event::StudioScriptLoaded {
        script: Box::new(script.clone()),
    });
    Ok(Response::StudioScript {
        script: Some(script),
        prompter: s.prompter.state.clone(),
    })
}

/// A retake marker at the recording position, as the service writes it.
fn retake_marker(s: &mut StudioDemo, by: StudioCaller) {
    let Some(take) = s.transport.take_id().map(str::to_owned) else {
        return;
    };
    let p = &mut s.prompter;
    p.marks += 1;
    let marker = StudioMarker {
        id: format!("p{}", p.marks),
        frame: s.transport.status().position_frames,
        kind: StudioMarkerKind::User,
        label: format!(
            "script:retake take={} line={} id={}",
            p.state.current_take_no,
            p.state.line_index + 1,
            p.state.line_id.as_deref().unwrap_or("L-unknown")
        ),
        by: Some(by),
    };
    s.emit(Event::StudioMarkerAdded {
        take,
        marker: Box::new(marker),
    });
}

/// Answers script and prompter requests.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    Handled::Done(match req {
        Request::StudioLoadScript {
            text,
            path,
            one_line_per_row,
            ..
        } => match (text, path) {
            (Some(text), _) if !text.trim().is_empty() => load(s, &text, None, one_line_per_row),
            (_, Some(path)) => {
                read(&path).and_then(|text| load(s, &text, Some(path), one_line_per_row))
            }
            _ => Err("Give the script as text or a file.".into()),
        },
        Request::StudioGetScript => Ok(Response::StudioScript {
            script: s.prompter.script.clone(),
            prompter: s.prompter.state.clone(),
        }),
        Request::StudioPrompterStatus => {
            if sync_demo_state(s) {
                Ok(changed(s))
            } else {
                Ok(Response::StudioPrompter {
                    state: s.prompter.state.clone(),
                })
            }
        }
        Request::StudioPrompterSet {
            mode,
            wpm,
            line,
            visible,
            missing_only,
            take,
            ..
        } => {
            if s.transport.is_recording()
                && (mode.is_some() || line.is_some() || missing_only.is_some())
            {
                return Handled::Done(Err(
                    "Pause or stop the recording before changing teleprompter mode, \
                     missing-lines queue, or line position."
                        .into(),
                ));
            }
            if (line.is_some() || missing_only.is_some()) && s.prompter.script.is_none() {
                return Handled::Done(Err("No script is loaded.".into()));
            }
            if let Some(l) = line {
                let n = s.prompter.lines();
                if l >= n {
                    return Handled::Done(Err(format!(
                        "Could not jump to line {}: the script has {n} lines.",
                        l + 1
                    )));
                }
            }
            if let Some(only_missing) = missing_only {
                if only_missing {
                    let groups = take
                        .as_deref()
                        .and_then(|id| s.takes.takes.iter().find(|t| t.id() == id))
                        .or_else(|| s.takes.takes.first())
                        .map(|t| &t.detail.line_takes);
                    let missing: Vec<usize> = s
                        .prompter
                        .script
                        .as_ref()
                        .map(|sc| {
                            sc.lines
                                .iter()
                                .filter(|sc_line| {
                                    groups
                                        .and_then(|gs| gs.iter().find(|g| g.line_id == sc_line.id))
                                        .is_none_or(|g| g.takes.is_empty())
                                })
                                .map(|sc_line| sc_line.index)
                                .collect()
                        })
                        .unwrap_or_default();
                    if missing.is_empty() {
                        return Handled::Done(Err(
                            "Every script line already has a usable take.".into()
                        ));
                    }
                    let first_missing = missing[0];
                    s.prompter.queue = Some(missing);
                    s.prompter.state.missing_only = true;
                    if line.is_none() {
                        s.prompter.go_to(first_missing);
                    }
                } else {
                    s.prompter.queue = None;
                    s.prompter.state.missing_only = false;
                }
            }
            let recording = s.transport.is_recording();
            let p = &mut s.prompter;
            if let Some(m) = mode {
                p.state.mode = m;
                p.state.learned_wpm = (m == PrompterMode::FollowVoice).then_some(158);
                p.state.follow_on_cpu = m == PrompterMode::FollowVoice;
                p.state.follow_state = if m == PrompterMode::FollowVoice && recording {
                    nv_ipc::FollowState::Following
                } else {
                    nv_ipc::FollowState::VoiceOnly
                };
                p.state.voice_active = m == PrompterMode::FollowVoice && recording;
                p.fixed_started = recording.then(Instant::now);
            }
            if let Some(w) = wpm {
                p.state.wpm = w.clamp(WPM_RANGE.0, WPM_RANGE.1);
            }
            if let Some(l) = line {
                p.go_to(l);
            }
            if let Some(v) = visible {
                p.state.visible = v;
            }
            Ok(changed(s))
        }
        Request::StudioNextLine { .. } => need_script(s).map(|()| {
            let next = s.prompter.next_in_queue(s.prompter.state.line_index);
            let recording = s.transport.is_recording();
            s.prompter.go_to(next);
            s.prompter.fixed_started = recording.then(Instant::now);
            changed(s)
        }),
        Request::StudioPrevLine { .. } => need_script(s).map(|()| {
            let recording = s.transport.is_recording();
            let p = &mut s.prompter;
            if p.state.waiting_for_manual_pause {
                p.state.waiting_for_manual_pause = false;
                p.state.word_index = 0;
            } else {
                let prev = p.prev_in_queue(p.state.line_index);
                p.go_to(prev);
            }
            p.fixed_started = recording.then(Instant::now);
            changed(s)
        }),
        Request::StudioRetakeLine { by } => need_script(s)
            .and_then(|()| {
                if s.transport.is_open() {
                    Ok(())
                } else {
                    Err("Cannot retake line: no recording is active or paused.".into())
                }
            })
            .map(|()| {
                let recording = s.transport.is_recording();
                let p = &mut s.prompter;
                if p.state.line_index >= p.lines() {
                    let last = p.lines().saturating_sub(1);
                    p.go_to(last);
                }
                p.state.current_take_no += 1;
                p.state.word_index = 0;
                p.state.waiting_for_manual_pause = false;
                p.fixed_started = recording.then(Instant::now);
                retake_marker(s, by);
                changed(s)
            }),
        other => return Handled::Pass(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_is_split_into_sections_lines_notes_and_pauses() {
        let s = parse(SCRIPT, None, false);
        assert_eq!(s.sections.len(), 3);
        assert_eq!(s.lines.len(), 7);
        assert_eq!(s.sections[1].title, "Setup");
        assert_eq!(s.sections[1].first_line, Some(3));
        assert_eq!(s.lines[3].section.as_deref(), Some("Setup"));
        assert_eq!(s.lines[1].notes, vec!["show the tray icon".to_owned()]);
        assert!(!s.lines[1].text.contains("note"), "notes are not read");
        assert!(s.lines[2].has_manual_pause, "[pause] after the line");
        assert!(
            s.lines[2]
                .segments
                .contains(&StudioScriptSegment::BreathPause),
            "line 2 has // breath pause: {:?}",
            s.lines[2].segments
        );
        assert!(
            s.lines[3].segments.iter().any(
                |seg| matches!(seg, StudioScriptSegment::Direction { text } if text == "Speak warmly and steadily")
            ),
            "line 3 has > stage direction: {:?}",
            s.lines[3].segments
        );
        assert!(
            s.lines[3].segments.iter().any(
                |seg| matches!(seg, StudioScriptSegment::Emphasis { text } if text == "Record")
            ),
            "line 3 has *Record* emphasis: {:?}",
            s.lines[3].segments
        );
        assert!(
            s.lines[6].segments.iter().any(
                |seg| matches!(seg, StudioScriptSegment::TimedPause { secs } if (*secs - 1.5).abs() < 0.01)
            ),
            "line 6 has 1.5s timed pause: {:?}",
            s.lines[6].segments
        );
        assert_eq!(s.lines[4].text, "Pause with P when you need a break.");
        assert_eq!(s.lines[5].text, "Nothing is lost.");
        assert!(s.estimated_secs > 0.0);
    }

    #[test]
    fn markers_are_left_out_and_abbreviations_do_not_split() {
        let s = parse(
            "We test it, e.g. on Linux. // Then *really* go.\n> note: smile\n<!-- hidden -->Dr. Who reads [pause 2s] on.",
            None,
            false,
        );
        let texts: Vec<&str> = s.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "We test it, e.g. on Linux.",
                "Then really go.",
                "Dr. Who reads on."
            ]
        );
        assert_eq!(s.lines[1].notes, vec!["smile".to_owned()]);
        assert!(
            s.lines[1].segments.iter().any(
                |seg| matches!(seg, StudioScriptSegment::Emphasis { text } if text == "really")
            )
        );
        assert!(
            s.lines[2].segments.iter().any(
                |seg| matches!(seg, StudioScriptSegment::TimedPause { secs } if (*secs - 2.0).abs() < 0.01)
            )
        );
        let rows = parse("One. Two.\nThree", None, true);
        assert_eq!(rows.lines.len(), 2, "one line per row");
    }

    #[test]
    fn next_line_ends_the_script_and_retake_needs_an_open_take() {
        let mut d = StudioDemo::new();
        let by = StudioCaller::User;
        assert!(
            d.handle(Request::StudioRetakeLine { by }).is_err(),
            "no take is open"
        );
        for _ in 0..10 {
            d.handle(Request::StudioNextLine { by }).unwrap();
        }
        assert_eq!(d.prompter.state.line_index, 7, "the end of the script");
        assert_eq!(d.prompter.state.line_id, None);
        // StudioPrevLine steps back from the end of the script.
        d.handle(Request::StudioPrevLine { by }).unwrap();
        assert_eq!(d.prompter.state.line_index, 6);
        d.handle(Request::StudioPrompterSet {
            mode: None,
            wpm: Some(400),
            line: Some(0),
            visible: None,
            missing_only: None,
            take: None,
            by,
        })
        .unwrap();
        assert_eq!(d.prompter.state.wpm, 220, "held to the service's range");
        assert_eq!(d.prompter.state.line_index, 0);
    }

    #[test]
    fn prev_line_and_paused_or_recording_prompter_rules_match_service() {
        let mut d = StudioDemo::new();
        let by = StudioCaller::User;
        d.handle(Request::StudioStart {
            name: None,
            sources: Vec::new(),
            count_in_secs: None,
            by,
            confirm_token: None,
        })
        .unwrap();
        // While recording: wpm is allowed, mode & line are refused.
        assert!(
            d.handle(Request::StudioPrompterSet {
                mode: None,
                wpm: Some(180),
                line: None,
                visible: None,
                missing_only: None,
                take: None,
                by,
            })
            .is_ok()
        );
        assert_eq!(d.prompter.state.wpm, 180);
        assert!(
            d.handle(Request::StudioPrompterSet {
                mode: Some(PrompterMode::FixedSpeed),
                wpm: None,
                line: None,
                visible: None,
                missing_only: None,
                take: None,
                by,
            })
            .is_err()
        );
        assert!(
            d.handle(Request::StudioPrompterSet {
                mode: None,
                wpm: None,
                line: Some(2),
                visible: None,
                missing_only: None,
                take: None,
                by,
            })
            .is_err()
        );

        // Pause: mode, line, wpm, and StudioPrevLine are all allowed.
        d.handle(Request::StudioPause { by, reason: None }).unwrap();
        d.handle(Request::StudioPrompterSet {
            mode: Some(PrompterMode::FixedSpeed),
            wpm: Some(160),
            line: Some(3),
            visible: None,
            missing_only: None,
            take: None,
            by,
        })
        .unwrap();
        assert_eq!(d.prompter.state.mode, PrompterMode::FixedSpeed);
        assert_eq!(d.prompter.state.wpm, 160);
        assert_eq!(d.prompter.state.line_index, 3);

        d.prompter.state.waiting_for_manual_pause = true;
        d.handle(Request::StudioPrevLine { by }).unwrap();
        assert!(!d.prompter.state.waiting_for_manual_pause);
        assert_eq!(
            d.prompter.state.line_index, 3,
            "first PrevLine exits waiting_for_manual_pause onto the same line"
        );
        d.handle(Request::StudioPrevLine { by }).unwrap();
        assert_eq!(d.prompter.state.line_index, 2);
    }
}
