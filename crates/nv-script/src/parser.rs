use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::error::Result;
use crate::model::{
    Emphasis, LineId, LineSegment, ParseOptions, PauseKind, PauseMarker, Script, ScriptFormat,
    ScriptItem, ScriptLine, ScriptNote, ScriptSection, normalize_for_id,
};
use crate::split::{split_sentences, word_count, wrap_display_rows};

/// Parses a script file from disk, inferring `.md` vs `.txt` from its extension.
pub fn parse_file(path: &Path) -> Result<Script> {
    parse_file_with(
        path,
        ParseOptions {
            format: ScriptFormat::from_path(path),
            ..ParseOptions::default()
        },
    )
}

/// Parses a script file from disk with explicit [`ParseOptions`].
pub fn parse_file_with(path: &Path, options: ParseOptions) -> Result<Script> {
    let raw = fs::read_to_string(path)?;
    Ok(parse(&raw, options))
}

/// Parses a script string with explicit [`ParseOptions`].
pub fn parse(input: &str, options: ParseOptions) -> Script {
    let normalized = normalize_newlines_and_strip_bom(input);
    let cleaned = strip_html_comments(&normalized);
    let raw_lines: Vec<&str> = cleaned.lines().collect();

    let start_idx = if options.format == ScriptFormat::Markdown {
        skip_yaml_frontmatter(&raw_lines)
    } else {
        0
    };

    let mut builder = ScriptBuilder::new(options);
    let mut in_fence: Option<char> = None;

    for &raw_line in &raw_lines[start_idx..] {
        let trimmed = raw_line.trim();

        if options.format == ScriptFormat::Markdown {
            if let Some(fence_ch) = in_fence {
                if is_fence_end(trimmed, fence_ch) {
                    in_fence = None;
                } else if trimmed.is_empty() {
                    builder.flush_paragraph();
                } else {
                    builder.push_paragraph_line(trimmed);
                }
                continue;
            }
            if let Some(fence_ch) = fence_start_char(trimmed) {
                builder.flush_paragraph();
                in_fence = Some(fence_ch);
                continue;
            }
        }

        if trimmed.is_empty() {
            builder.flush_paragraph();
            continue;
        }

        if let Some((level, title)) = parse_heading(trimmed, options.format) {
            builder.flush_paragraph();
            builder.push_section(level, title);
            continue;
        }

        if is_thematic_break(trimmed) {
            builder.flush_paragraph();
            builder.push_pause(PauseKind::Break);
            continue;
        }

        if let Some(note_text) = parse_blockquote_note(trimmed, options.format) {
            builder.flush_paragraph();
            if !note_text.is_empty() {
                builder.push_note(note_text);
            }
            continue;
        }

        if options.format == ScriptFormat::Markdown && is_link_reference_def(trimmed) {
            continue;
        }

        if let Some(standalone) = try_parse_marker_only_line(trimmed, options.format) {
            builder.flush_paragraph();
            for item in standalone {
                match item {
                    StandaloneMarker::Pause(kind) => builder.push_pause(kind),
                    StandaloneMarker::Note(text) => builder.push_note(text),
                }
            }
            continue;
        }

        if options.format == ScriptFormat::Markdown
            && let Some(stripped_item) = strip_markdown_list_prefix(trimmed)
        {
            builder.flush_paragraph();
            if !stripped_item.is_empty() {
                builder.push_paragraph_line(stripped_item);
            }
            continue;
        }

        builder.push_paragraph_line(trimmed);
    }

    builder.flush_paragraph();
    builder.finish()
}

enum StandaloneMarker {
    Pause(PauseKind),
    Note(String),
}

struct ScriptBuilder {
    options: ParseOptions,
    sections: Vec<ScriptSection>,
    lines: Vec<ScriptLine>,
    items: Vec<ScriptItem>,
    paragraph_lines: Vec<String>,
    paragraph_index: usize,
    current_section: Option<usize>,
    last_line_id: Option<LineId>,
    id_occurrences: HashMap<String, usize>,
    total_words: usize,
}

impl ScriptBuilder {
    fn new(options: ParseOptions) -> Self {
        Self {
            options,
            sections: Vec::new(),
            lines: Vec::new(),
            items: Vec::new(),
            paragraph_lines: Vec::new(),
            paragraph_index: 0,
            current_section: None,
            last_line_id: None,
            id_occurrences: HashMap::new(),
            total_words: 0,
        }
    }

    fn push_section(&mut self, level: u8, title: String) {
        let index = self.sections.len();
        self.sections.push(ScriptSection {
            index,
            level,
            title,
            first_line: None,
        });
        self.current_section = Some(index);
        self.items.push(ScriptItem::Section { index });
    }

    fn push_pause(&mut self, kind: PauseKind) {
        self.items.push(ScriptItem::Pause(PauseMarker {
            kind,
            section_index: self.current_section,
            after_line: self.last_line_id.clone(),
        }));
    }

    fn push_note(&mut self, text: String) {
        self.items.push(ScriptItem::Note(ScriptNote {
            text,
            section_index: self.current_section,
        }));
    }

    fn push_paragraph_line(&mut self, line: &str) {
        self.paragraph_lines.push(line.to_owned());
    }

    fn flush_paragraph(&mut self) {
        if self.paragraph_lines.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.paragraph_lines);

        if self.options.one_line_per_row {
            for row in lines {
                self.emit_block(&row, true);
            }
        } else {
            let joined = lines.join(" ");
            self.emit_block(&joined, false);
        }

        self.paragraph_index += 1;
    }

    fn emit_block(&mut self, block: &str, single_row: bool) {
        let tokens = tokenize_inline(block, self.options.format);
        let built = build_plain_paragraph(&tokens);

        if built.plain.is_empty() {
            for ev in built.events {
                match ev.kind {
                    EventKind::Pause(kind) => self.push_pause(kind),
                    EventKind::Note(text) => self.push_note(text),
                    EventKind::Speaker(_) => {}
                }
            }
            return;
        }

        let sentence_ranges = if single_row {
            vec![std::ops::Range {
                start: 0,
                end: built.plain.len(),
            }]
        } else {
            split_sentences(&built.plain)
        };

        if sentence_ranges.is_empty() {
            return;
        }

        let mut next_event = 0usize;
        let events = &built.events;
        let mut active_speaker: Option<String> = None;

        for (sent_pos, range) in sentence_ranges.iter().enumerate() {
            // Emit events located before this sentence starts.
            while next_event < events.len() && events[next_event].offset <= range.start {
                match &events[next_event].kind {
                    EventKind::Pause(kind) => self.push_pause(*kind),
                    EventKind::Note(text) => self.push_note(text.clone()),
                    EventKind::Speaker(name) => active_speaker = Some(name.clone()),
                }
                next_event += 1;
            }

            let mut line_speaker = active_speaker.take();
            let mut inline_notes = Vec::new();
            let mut inline_events_in_sentence = Vec::new();

            while next_event < events.len() && events[next_event].offset < range.end {
                let ev = &events[next_event];
                match &ev.kind {
                    EventKind::Pause(kind) => {
                        inline_events_in_sentence.push((ev.offset, InlineEvent::Pause(*kind)));
                    }
                    EventKind::Note(text) => {
                        inline_notes.push(text.clone());
                        inline_events_in_sentence
                            .push((ev.offset, InlineEvent::Note(text.clone())));
                    }
                    EventKind::Speaker(name) => {
                        line_speaker = Some(name.clone());
                    }
                }
                next_event += 1;
            }

            let sentence_text = built.plain[range.clone()].to_owned();
            let segments = build_line_segments(
                &built.plain,
                range.clone(),
                &built.emphasis_spans,
                &inline_events_in_sentence,
            );

            self.push_line(sentence_text, segments, inline_notes, line_speaker);

            // If this is the last sentence, leave trailing events at `>= range.end` to emit after.
            if sent_pos + 1 < sentence_ranges.len() {
                let next_start = sentence_ranges[sent_pos + 1].start;
                while next_event < events.len() && events[next_event].offset <= next_start {
                    match &events[next_event].kind {
                        EventKind::Pause(kind) => self.push_pause(*kind),
                        EventKind::Note(text) => self.push_note(text.clone()),
                        EventKind::Speaker(name) => active_speaker = Some(name.clone()),
                    }
                    next_event += 1;
                }
            }
        }

        while next_event < events.len() {
            match &events[next_event].kind {
                EventKind::Pause(kind) => self.push_pause(*kind),
                EventKind::Note(text) => self.push_note(text.clone()),
                EventKind::Speaker(_) => {}
            }
            next_event += 1;
        }
    }

    fn push_line(
        &mut self,
        text: String,
        segments: Vec<LineSegment>,
        notes: Vec<String>,
        speaker: Option<String>,
    ) {
        let index = self.lines.len();
        let norm = normalize_for_id(&text);
        let occ = {
            let entry = self.id_occurrences.entry(norm.clone()).or_insert(0);
            let current = *entry;
            *entry += 1;
            current
        };
        let id = LineId::from_text_and_occurrence(&norm, occ);
        let wc = word_count(&text);
        let display_rows = wrap_display_rows(&text, self.options.max_row_words);

        let section_title = self
            .current_section
            .map(|idx| self.sections[idx].title.clone());
        if let Some(sec_idx) = self.current_section
            && self.sections[sec_idx].first_line.is_none()
        {
            self.sections[sec_idx].first_line = Some(index);
        }

        self.total_words += wc;
        self.last_line_id = Some(id.clone());

        self.lines.push(ScriptLine {
            id,
            index,
            section_index: self.current_section,
            section: section_title,
            speaker,
            text,
            segments,
            notes,
            word_count: wc,
            paragraph_index: self.paragraph_index,
            display_rows,
        });
        self.items.push(ScriptItem::Line { index });
    }

    fn finish(self) -> Script {
        Script {
            sections: self.sections,
            lines: self.lines,
            items: self.items,
            total_words: self.total_words,
        }
    }
}

fn normalize_newlines_and_strip_bom(input: &str) -> String {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    stripped.replace("\r\n", "\n").replace('\r', "\n")
}

/// Strips `<!-- ... -->` comments without introducing spurious paragraph-breaking blank lines
/// when a non-empty line contained only a comment.
fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        if let Some(rel_start) = input[i..].find("<!--") {
            let start = i + rel_start;
            let before = &input[i..start];

            let end = match input[start + 4..].find("-->") {
                Some(rel_end) => start + 4 + rel_end + 3,
                None => input.len(),
            };

            // Determine whether the comment occupied its own line(s) with no non-whitespace
            // text before `<!--` on its opening line and none after `-->` on its closing line.
            let line_before = before.rsplit('\n').next().unwrap_or("");
            let after_slice = &input[end..];
            let line_after_len = after_slice.find('\n').unwrap_or(after_slice.len());
            let line_after = &after_slice[..line_after_len];

            if line_before.trim().is_empty() && line_after.trim().is_empty() {
                // Keep everything before the opening comment's line.
                let keep_len = before.len() - line_before.len();
                out.push_str(&before[..keep_len]);
                // Skip past the closing line's trailing newline as well, if present.
                i = end + line_after_len;
                if i < input.len() && input.as_bytes()[i] == b'\n' {
                    i += 1;
                }
            } else {
                out.push_str(before);
                // Avoid gluing adjacent words across an inline comment (e.g. `a<!--x-->b` vs
                // `a <!--x--> b`).
                let prev_ws = before.chars().next_back().is_some_and(char::is_whitespace);
                let next_ws = after_slice.chars().next().is_some_and(char::is_whitespace);
                if prev_ws && next_ws {
                    // Trim one extra space after the comment.
                    let ws_len = after_slice.chars().next().map_or(0, char::len_utf8);
                    i = end + ws_len;
                } else {
                    i = end;
                }
            }
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }

    out
}

fn skip_yaml_frontmatter(lines: &[&str]) -> usize {
    if lines.first().map(|l| l.trim()) != Some("---") {
        return 0;
    }
    for (idx, line) in lines.iter().enumerate().skip(1).take(50) {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            // Confirm at least one YAML key: value line existed inside.
            let has_key = lines[1..idx].iter().any(|inner| {
                let t = inner.trim();
                !t.is_empty() && !t.starts_with('#') && t.contains(':')
            });
            if has_key {
                return idx + 1;
            }
            return 0;
        }
    }
    0
}

fn fence_start_char(trimmed: &str) -> Option<char> {
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn is_fence_end(trimmed: &str, ch: char) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= 3 && trimmed[count * ch.len_utf8()..].trim().is_empty()
}

fn parse_heading(trimmed: &str, format: ScriptFormat) -> Option<(u8, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut title = rest.trim();
    if format == ScriptFormat::Markdown {
        // Strip optional ATX closing hashes preceded by whitespace.
        let without_trailing = title.trim_end_matches('#');
        if without_trailing.len() < title.len()
            && (without_trailing.is_empty() || without_trailing.ends_with(char::is_whitespace))
        {
            title = without_trailing.trim();
        }
    }
    let plain = strip_inline_to_plain(title, format);
    if plain.is_empty() {
        return None;
    }
    Some((hashes as u8, plain))
}

fn is_thematic_break(trimmed: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            match marker {
                None => {
                    marker = Some(ch);
                    count += 1;
                }
                Some(m) if m == ch => count += 1,
                Some(_) => return false,
            }
        } else {
            return false;
        }
    }
    count >= 3
}

fn parse_blockquote_note(trimmed: &str, format: ScriptFormat) -> Option<String> {
    let rest = trimmed.strip_prefix('>')?.trim_start();
    let rest = strip_case_insensitive_prefix(rest, "note:")
        .unwrap_or(rest)
        .trim();
    Some(strip_inline_to_plain(rest, format))
}

fn is_link_reference_def(trimmed: &str) -> bool {
    if !trimmed.starts_with('[') {
        return false;
    }
    if let Some(close) = trimmed.find("]:") {
        let label = &trimmed[1..close];
        !label.is_empty() && !label.contains('\n')
    } else {
        false
    }
}

fn strip_markdown_list_prefix(trimmed: &str) -> Option<&str> {
    // Unordered: `- item`, `* item`, `+ item`
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest.trim_start());
        }
    }
    // Ordered: `1. item` or `1) item` (avoid stripping ordinal dates like `14. dec`)
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0 && digits_len <= 4 {
        let after_digits = &trimmed[digits_len..];
        if let Some(rest) = after_digits
            .strip_prefix(". ")
            .or_else(|| after_digits.strip_prefix(") "))
        {
            if after_digits.starts_with(". ") && starts_with_month_name(rest) {
                return None;
            }
            return Some(rest.trim_start());
        }
    }
    None
}

fn starts_with_month_name(text: &str) -> bool {
    let first = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphabetic())
        .to_lowercase();
    matches!(
        first.as_str(),
        "jan"
            | "januar"
            | "january"
            | "feb"
            | "februar"
            | "february"
            | "mar"
            | "mars"
            | "march"
            | "apr"
            | "april"
            | "mai"
            | "may"
            | "jun"
            | "juni"
            | "june"
            | "jul"
            | "juli"
            | "july"
            | "aug"
            | "august"
            | "sep"
            | "sept"
            | "september"
            | "okt"
            | "oct"
            | "oktober"
            | "october"
            | "nov"
            | "november"
            | "des"
            | "dec"
            | "desember"
            | "december"
    )
}

fn try_parse_marker_only_line(
    trimmed: &str,
    format: ScriptFormat,
) -> Option<Vec<StandaloneMarker>> {
    let tokens = tokenize_inline(trimmed, format);
    if tokens.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for tok in tokens {
        match tok {
            InlineToken::Text { text, .. } if text.trim().is_empty() => {}
            InlineToken::Pause(kind) => out.push(StandaloneMarker::Pause(kind)),
            InlineToken::Note(text) if !text.is_empty() => out.push(StandaloneMarker::Note(text)),
            _ => return None,
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

#[derive(Clone, Debug)]
enum InlineToken {
    Text { text: String, emphasis: Emphasis },
    Pause(PauseKind),
    Note(String),
    Speaker(String),
    Stripped,
}

fn tokenize_inline(input: &str, format: ScriptFormat) -> Vec<InlineToken> {
    let mut tokens = Vec::new();
    tokenize_inline_with_emphasis(input, format, Emphasis::None, &mut tokens);
    tokens
}

fn tokenize_inline_with_emphasis(
    input: &str,
    format: ScriptFormat,
    base_emph: Emphasis,
    out: &mut Vec<InlineToken>,
) {
    let mut buf = String::new();
    let mut i = 0usize;

    let flush_buf = |buf: &mut String, out: &mut Vec<InlineToken>| {
        if !buf.is_empty() {
            out.push(InlineToken::Text {
                text: std::mem::take(buf),
                emphasis: base_emph,
            });
        }
    };

    while i < input.len() {
        let rest = &input[i..];

        // Markdown backslash escapes (`\*`, `\[`, `\\`, ...).
        if format == ScriptFormat::Markdown
            && rest.starts_with('\\')
            && let Some(escaped) = rest[1..].chars().next()
            && escaped.is_ascii_punctuation()
        {
            buf.push(escaped);
            i += 1 + escaped.len_utf8();
            continue;
        }

        // Script markers `[pause]`, `[pause 2s]`, `[note: ...]`, `[speaker: ...]`.
        if rest.starts_with('[')
            && let Some((consumed, token)) = parse_bracket_marker(rest)
        {
            flush_buf(&mut buf, out);
            out.push(token);
            i += consumed;
            continue;
        }

        // Breath pause marker `//` surrounded by whitespace or boundaries (not `https://`).
        if let Some(after) = rest.strip_prefix("//") {
            let prev_ok = i == 0
                || input[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            let next_ok = after.is_empty() || after.chars().next().is_some_and(char::is_whitespace);
            if prev_ok && next_ok {
                flush_buf(&mut buf, out);
                out.push(InlineToken::Pause(PauseKind::Breath));
                i += 2;
                continue;
            }
        }

        // Markdown images `![alt](url)` -> strip cleanly.
        if format == ScriptFormat::Markdown
            && rest.starts_with("![")
            && let Some(consumed) = parse_markdown_link_span(rest, true).map(|(c, _)| c)
        {
            flush_buf(&mut buf, out);
            out.push(InlineToken::Stripped);
            i += consumed;
            continue;
        }

        // Markdown links `[label](url)` -> keep spoken label.
        if format == ScriptFormat::Markdown
            && rest.starts_with('[')
            && let Some((consumed, label)) = parse_markdown_link_span(rest, false)
        {
            flush_buf(&mut buf, out);
            tokenize_inline_with_emphasis(&label, format, base_emph, out);
            i += consumed;
            continue;
        }

        // Markdown inline code `` `code` `` -> strip backticks.
        if format == ScriptFormat::Markdown
            && rest.starts_with('`')
            && let Some((consumed, code)) = parse_backtick_span(rest)
        {
            buf.push_str(&code);
            i += consumed;
            continue;
        }

        // Markdown strikethrough `~~text~~` -> strip `~~`.
        if format == ScriptFormat::Markdown
            && rest.starts_with("~~")
            && let Some(close) = rest[2..].find("~~")
        {
            let inner = &rest[2..2 + close];
            if !inner.trim().is_empty() {
                flush_buf(&mut buf, out);
                tokenize_inline_with_emphasis(inner, format, base_emph, out);
                i += 2 + close + 2;
                continue;
            }
        }

        // Emphasis delimiters `*` (both formats, per §7.1) and `_` (Markdown only).
        if rest.starts_with('*') || (format == ScriptFormat::Markdown && rest.starts_with('_')) {
            let delim_ch = rest.chars().next().expect("non-empty");
            if let Some((consumed, inner, added_emph)) = parse_emphasis_span(input, i, delim_ch) {
                flush_buf(&mut buf, out);
                let combined = combine_emphasis(base_emph, added_emph);
                tokenize_inline_with_emphasis(&inner, format, combined, out);
                i += consumed;
                continue;
            }
        }

        let ch = rest.chars().next().expect("i < input.len()");
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_buf(&mut buf, out);
}

fn parse_bracket_marker(rest: &str) -> Option<(usize, InlineToken)> {
    let close_rel = rest.find(']')?;
    let inner = &rest[1..close_rel];
    // Do not treat `[label](url)` markdown links as script markers.
    if rest[close_rel + 1..].starts_with('(') {
        return None;
    }
    let trimmed = inner.trim();

    if trimmed.eq_ignore_ascii_case("pause") {
        return Some((close_rel + 1, InlineToken::Pause(PauseKind::Manual)));
    }

    if let Some(arg) = strip_case_insensitive_prefix(trimmed, "pause") {
        let arg = arg.trim_start_matches(':').trim();
        if let Some(ms) = parse_duration_ms(arg) {
            return Some((
                close_rel + 1,
                InlineToken::Pause(PauseKind::Timed { duration_ms: ms }),
            ));
        }
    }

    if let Some(note) = strip_case_insensitive_prefix(trimmed, "note:") {
        return Some((close_rel + 1, InlineToken::Note(note.trim().to_owned())));
    }

    if let Some(speaker) = strip_case_insensitive_prefix(trimmed, "speaker:") {
        let name = speaker.trim();
        if !name.is_empty() {
            return Some((close_rel + 1, InlineToken::Speaker(name.to_owned())));
        }
    }

    None
}

fn parse_duration_ms(arg: &str) -> Option<u64> {
    if arg.is_empty() {
        return None;
    }
    let lower = arg.to_ascii_lowercase();
    let (num_str, scale) = if let Some(s) = lower.strip_suffix("ms") {
        (s.trim(), 1.0_f64)
    } else if let Some(s) = lower.strip_suffix('s') {
        (s.trim(), 1000.0_f64)
    } else {
        (lower.as_str(), 1000.0_f64)
    };
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * scale).round() as u64)
}

fn parse_markdown_link_span(rest: &str, is_image: bool) -> Option<(usize, String)> {
    let bracket_start = if is_image { 1 } else { 0 };
    if !rest[bracket_start..].starts_with('[') {
        return None;
    }
    let close_bracket = find_matching_bracket(&rest[bracket_start..])?;
    let after_bracket = &rest[bracket_start + close_bracket + 1..];

    if after_bracket.starts_with('(') {
        let close_paren = find_matching_paren(after_bracket)?;
        let label = rest[bracket_start + 1..bracket_start + close_bracket].to_owned();
        let consumed = bracket_start + close_bracket + 1 + close_paren + 1;
        return Some((consumed, label));
    }

    if after_bracket.starts_with('[') {
        let close_ref = after_bracket.find(']')?;
        let label = rest[bracket_start + 1..bracket_start + close_bracket].to_owned();
        let consumed = bracket_start + close_bracket + 1 + close_ref + 1;
        return Some((consumed, label));
    }

    None
}

fn find_matching_bracket(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_backtick_span(rest: &str) -> Option<(usize, String)> {
    let tick_count = rest.bytes().take_while(|&b| b == b'`').count();
    let delim = &rest[..tick_count];
    let after = &rest[tick_count..];
    let close_rel = after.find(delim)?;
    // Ensure exact match of tick run length.
    let end_ticks = &after[close_rel + tick_count..];
    if end_ticks.starts_with('`') {
        return None;
    }
    let content = after[..close_rel].trim().to_owned();
    Some((tick_count + close_rel + tick_count, content))
}

fn parse_emphasis_span(
    full: &str,
    start: usize,
    delim_ch: char,
) -> Option<(usize, String, Emphasis)> {
    let rest = &full[start..];
    let count = rest.chars().take_while(|&c| c == delim_ch).count().min(3);
    if count == 0 {
        return None;
    }

    // CommonMark intraword guard for `_`: ignore `norse_voice_ctl`.
    if delim_ch == '_' {
        let prev_alnum = full[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if prev_alnum {
            return None;
        }
    }

    let delim_bytes = count * delim_ch.len_utf8();
    let after_open = &rest[delim_bytes..];
    // Opening delimiter must not be followed by whitespace or the same delimiter.
    let first_inner = after_open.chars().next()?;
    if first_inner.is_whitespace() || first_inner == delim_ch {
        return None;
    }

    let delim_str: String = std::iter::repeat_n(delim_ch, count).collect();
    let mut search_from = 0usize;
    while let Some(rel) = after_open[search_from..].find(&delim_str) {
        let close_pos = search_from + rel;
        let inner = &after_open[..close_pos];
        let prev_inner = inner.chars().next_back();
        let after_close = &after_open[close_pos + delim_bytes..];

        let next_outside_ok = if delim_ch == '_' {
            !after_close
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
        } else {
            true
        };

        // Ensure we didn't match part of a longer run of the same delimiter.
        let exact_run = !after_close.starts_with(delim_ch);

        if prev_inner.is_some_and(|c| !c.is_whitespace()) && next_outside_ok && exact_run {
            let emph = match count {
                1 => Emphasis::Italic,
                2 => Emphasis::Bold,
                _ => Emphasis::BoldItalic,
            };
            return Some((
                delim_bytes + close_pos + delim_bytes,
                inner.to_owned(),
                emph,
            ));
        }
        search_from = close_pos + delim_ch.len_utf8();
    }

    None
}

fn combine_emphasis(a: Emphasis, b: Emphasis) -> Emphasis {
    match (a, b) {
        (Emphasis::None, x) | (x, Emphasis::None) => x,
        (Emphasis::Italic, Emphasis::Bold)
        | (Emphasis::Bold, Emphasis::Italic)
        | (Emphasis::BoldItalic, _)
        | (_, Emphasis::BoldItalic) => Emphasis::BoldItalic,
        (Emphasis::Italic, Emphasis::Italic) => Emphasis::Italic,
        (Emphasis::Bold, Emphasis::Bold) => Emphasis::Bold,
    }
}

fn strip_inline_to_plain(text: &str, format: ScriptFormat) -> String {
    let tokens = tokenize_inline(text, format);
    build_plain_paragraph(&tokens).plain
}

fn strip_case_insensitive_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s.is_char_boundary(prefix.len()) {
        return None;
    }
    let head = &s[..prefix.len()];
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[derive(Clone, Debug)]
struct EmphasisSpan {
    start: usize,
    end: usize,
    emphasis: Emphasis,
}

#[derive(Clone, Debug)]
enum EventKind {
    Pause(PauseKind),
    Note(String),
    Speaker(String),
}

#[derive(Clone, Debug)]
struct MarkerEvent {
    offset: usize,
    kind: EventKind,
}

struct BuiltParagraph {
    plain: String,
    emphasis_spans: Vec<EmphasisSpan>,
    events: Vec<MarkerEvent>,
}

fn build_plain_paragraph(tokens: &[InlineToken]) -> BuiltParagraph {
    let mut plain = String::new();
    let mut emphasis_spans: Vec<EmphasisSpan> = Vec::new();
    let mut events: Vec<MarkerEvent> = Vec::new();
    let mut pending_space = false;
    let mut after_stripped_marker = false;

    for token in tokens {
        match token {
            InlineToken::Text { text, emphasis } => {
                // Normalize internal whitespace runs into single ASCII spaces while keeping
                // track of leading/trailing spacing across adjacent tokens.
                let mut had_content = false;
                let starts_ws = text.chars().next().is_some_and(char::is_whitespace);
                let ends_ws = text.chars().next_back().is_some_and(char::is_whitespace);

                if starts_ws && !plain.is_empty() {
                    pending_space = true;
                } else if after_stripped_marker
                    && !starts_ws
                    && text.chars().next().is_some_and(is_attaching_punctuation)
                {
                    // Avoid leaving a dangling space before `.` / `,` when a marker like
                    // `word [note: ...] .` or `word [note: ...].` had a space only before the marker.
                    pending_space = false;
                }
                after_stripped_marker = false;

                for word in text.split_whitespace() {
                    if !plain.is_empty() && (pending_space || had_content) {
                        let space_emph = if had_content {
                            *emphasis
                        } else {
                            Emphasis::None
                        };
                        push_with_emphasis(&mut plain, &mut emphasis_spans, " ", space_emph);
                    }
                    pending_space = false;
                    push_with_emphasis(&mut plain, &mut emphasis_spans, word, *emphasis);
                    had_content = true;
                }

                if ends_ws && !plain.is_empty() {
                    pending_space = true;
                }
            }
            InlineToken::Pause(kind) => {
                after_stripped_marker = true;
                events.push(MarkerEvent {
                    offset: plain.len(),
                    kind: EventKind::Pause(*kind),
                });
            }
            InlineToken::Note(text) => {
                after_stripped_marker = true;
                if !text.is_empty() {
                    events.push(MarkerEvent {
                        offset: plain.len(),
                        kind: EventKind::Note(text.clone()),
                    });
                }
            }
            InlineToken::Speaker(name) => {
                after_stripped_marker = true;
                events.push(MarkerEvent {
                    offset: plain.len(),
                    kind: EventKind::Speaker(name.clone()),
                });
            }
            InlineToken::Stripped => {
                after_stripped_marker = true;
            }
        }
    }

    BuiltParagraph {
        plain,
        emphasis_spans,
        events,
    }
}

fn is_attaching_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | ';' | ':' | '?' | '!' | '…' | ')' | ']' | '”' | '’' | '»'
    )
}

fn push_with_emphasis(
    plain: &mut String,
    spans: &mut Vec<EmphasisSpan>,
    s: &str,
    emphasis: Emphasis,
) {
    let start = plain.len();
    plain.push_str(s);
    let end = plain.len();
    if let Some(last) = spans.last_mut()
        && last.emphasis == emphasis
        && last.end == start
    {
        last.end = end;
    } else {
        spans.push(EmphasisSpan {
            start,
            end,
            emphasis,
        });
    }
}

#[derive(Clone, Debug)]
enum InlineEvent {
    Pause(PauseKind),
    Note(String),
}

fn build_line_segments(
    plain: &str,
    range: std::ops::Range<usize>,
    emphasis_spans: &[EmphasisSpan],
    inline_events: &[(usize, InlineEvent)],
) -> Vec<LineSegment> {
    let mut segments = Vec::new();
    let mut cursor = range.start;

    for (ev_offset, ev) in inline_events {
        let split_at = (*ev_offset).clamp(cursor, range.end);
        if cursor < split_at {
            push_text_segments(plain, cursor..split_at, emphasis_spans, &mut segments);
        }
        match ev {
            InlineEvent::Pause(kind) => segments.push(LineSegment::Pause(*kind)),
            InlineEvent::Note(text) => segments.push(LineSegment::Note(text.clone())),
        }
        cursor = split_at;
    }

    if cursor < range.end {
        push_text_segments(plain, cursor..range.end, emphasis_spans, &mut segments);
    }

    segments
}

fn push_text_segments(
    plain: &str,
    range: std::ops::Range<usize>,
    emphasis_spans: &[EmphasisSpan],
    out: &mut Vec<LineSegment>,
) {
    let mut pos = range.start;
    for span in emphasis_spans {
        if span.end <= pos || span.start >= range.end {
            continue;
        }
        let seg_start = pos.max(span.start);
        let seg_end = range.end.min(span.end);
        if seg_start > pos {
            push_merged_text_segment(out, &plain[pos..seg_start], Emphasis::None);
        }
        if seg_end > seg_start {
            push_merged_text_segment(out, &plain[seg_start..seg_end], span.emphasis);
        }
        pos = seg_end;
    }
    if pos < range.end {
        push_merged_text_segment(out, &plain[pos..range.end], Emphasis::None);
    }
}

fn push_merged_text_segment(out: &mut Vec<LineSegment>, text: &str, emphasis: Emphasis) {
    if text.is_empty() {
        return;
    }
    if let Some(LineSegment::Text {
        text: prev,
        emphasis: prev_emph,
    }) = out.last_mut()
        && *prev_emph == emphasis
    {
        prev.push_str(text);
        return;
    }
    out.push(LineSegment::Text {
        text: text.to_owned(),
        emphasis,
    });
}
