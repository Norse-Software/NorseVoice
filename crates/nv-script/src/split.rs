use std::ops::Range;

/// English and Norwegian abbreviations that must not trigger a sentence split (research 05, §7.1).
///
/// Stored lowercase including the trailing dot.
const ABBREVIATIONS: &[&str] = &[
    // Listed in research 05 §7.1
    "e.g.", "i.e.", "etc.", "mr.", "mrs.", "dr.", "vs.", "no.", "f.eks.", "bl.a.", "osv.", "nr.",
    "ca.", // Additional common English abbreviations
    "ms.", "prof.", "sr.", "jr.", "st.", "fig.", "vol.", "ch.", "p.", "pp.", "approx.", "inc.",
    "ltd.", "co.", "a.m.", "p.m.", // Additional common Norwegian abbreviations
    "dvs.", "mht.", "evt.", "pga.", "jf.", "kl.", "tlf.", "eks.", "div.", "hr.", "fr.", "m.a.o.",
    "o.l.", "f.o.m.", "t.o.m.", "s.k.", "m.m.", "m.fl.",
    // Month abbreviations (English and Norwegian)
    "jan.", "feb.", "mar.", "apr.", "aug.", "sep.", "sept.", "okt.", "oct.", "nov.", "dec.", "des.",
];

/// Full and short month names (English and Norwegian) used to keep ordinal dates like `14. dec`
/// or `14. Desember` together.
const MONTH_NAMES: &[&str] = &[
    "jan",
    "januar",
    "january",
    "feb",
    "februar",
    "february",
    "mar",
    "mars",
    "march",
    "apr",
    "april",
    "mai",
    "may",
    "jun",
    "juni",
    "june",
    "jul",
    "juli",
    "july",
    "aug",
    "august",
    "sep",
    "sept",
    "september",
    "okt",
    "oct",
    "oktober",
    "october",
    "nov",
    "november",
    "des",
    "dec",
    "desember",
    "december",
];

/// Counts spoken words in `text` per §7.1 rule 5 (whitespace-delimited; hyphens stay one word).
pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Splits a single paragraph into sentence byte ranges `[start..end)` within `paragraph`.
///
/// Implements research 05 §7.1 rules 1–3:
/// - Splits after `.`, `?`, `!`, or `…` (plus closing quotes/parentheses) when followed by
///   whitespace and an uppercase letter, digit, opening quote/bracket, or end of paragraph.
/// - Does not split after English/Norwegian abbreviations (`Dr.`, `Mr.`, `e.g.`, `i.e.`, `osv.`,
///   `f.eks.`, `ca.`, etc.), single-letter / dotted initials (`J. R. R.`, `J.R.R.`), decimals or
///   version numbers (`3.14`), or ordinal dates (`14. dec`).
/// - Ellipses (`...` / `…`) only split when followed by whitespace and uppercase, digit, opening
///   quote/bracket, or end of paragraph.
pub fn split_sentences(paragraph: &str) -> Vec<Range<usize>> {
    let trimmed_start = paragraph
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map(|(idx, _)| idx);
    let Some(mut sentence_start) = trimmed_start else {
        return Vec::new();
    };
    let mut ranges = Vec::new();

    let mut idx = sentence_start;
    while idx < paragraph.len() {
        let ch = paragraph[idx..].chars().next().expect("idx < len");
        if !matches!(ch, '.' | '?' | '!' | '…') {
            idx += ch.len_utf8();
            continue;
        }

        let punct_start = idx;
        let mut is_ellipsis = ch == '…';
        let mut punct_end = idx + ch.len_utf8();

        if ch == '.' {
            // Check decimal / version dot between ASCII digits (e.g. 3.14).
            let prev_digit = paragraph[..punct_start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_digit());
            let next_digit = paragraph[punct_end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit());
            if prev_digit && next_digit {
                idx = punct_end;
                continue;
            }

            // Consume ellipsis `...` (3+ dots).
            let mut dot_count = 1usize;
            let mut scan = punct_end;
            while let Some(next_ch) = paragraph[scan..].chars().next() {
                if next_ch == '.' {
                    dot_count += 1;
                    scan += 1;
                } else {
                    break;
                }
            }
            if dot_count >= 3 {
                is_ellipsis = true;
                punct_end = scan;
            }
        }

        // Consume any chained sentence punctuation (e.g. `?!`, `!!`) and closing quotes/brackets.
        let mut after_close = punct_end;
        while let Some(next_ch) = paragraph[after_close..].chars().next() {
            if is_closing_or_punct(next_ch) {
                after_close += next_ch.len_utf8();
            } else {
                break;
            }
        }

        // Must be at end of paragraph or followed by whitespace.
        let at_end = after_close == paragraph.len();
        let followed_by_ws = paragraph[after_close..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);

        if !at_end && !followed_by_ws {
            idx = after_close;
            continue;
        }

        if at_end {
            push_trimmed_range(paragraph, sentence_start, after_close, &mut ranges);
            sentence_start = paragraph.len();
            break;
        }

        // Skip whitespace to inspect start of potential next sentence.
        let next_non_ws = paragraph[after_close..]
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map(|(rel, _)| after_close + rel);

        let Some(next_start) = next_non_ws else {
            push_trimmed_range(paragraph, sentence_start, after_close, &mut ranges);
            sentence_start = paragraph.len();
            break;
        };

        let next_ch = paragraph[next_start..]
            .chars()
            .next()
            .expect("next_start < len");
        if !is_sentence_starter(next_ch) {
            idx = after_close;
            continue;
        }

        // When ending with a single period (not ellipsis), guard against abbreviations, initials,
        // and ordinal dates (`14. dec`).
        if ch == '.' && !is_ellipsis {
            let token = preceding_token(&paragraph[sentence_start..punct_start + 1]);
            if is_non_splitting_period(token, &paragraph[next_start..]) {
                idx = after_close;
                continue;
            }
        }

        push_trimmed_range(paragraph, sentence_start, after_close, &mut ranges);
        sentence_start = next_start;
        idx = next_start;
    }

    if sentence_start < paragraph.len() {
        push_trimmed_range(paragraph, sentence_start, paragraph.len(), &mut ranges);
    }

    ranges
}

/// Convenience helper returning owned sentence strings for a paragraph.
pub fn split_sentence_strings(paragraph: &str) -> Vec<String> {
    split_sentences(paragraph)
        .into_iter()
        .map(|range| paragraph[range].to_owned())
        .collect()
}

/// Wraps a long sentence into display rows per §7.1 rule 4.
///
/// Sentences with at most `max_words` words stay on a single row. Longer sentences split
/// preferentially at `;`, `:`, or dashes (`—`, `–`, `-`), or otherwise at the comma closest to
/// the midpoint. Falls back to the midpoint word when no punctuation is available.
pub fn wrap_display_rows(text: &str, max_words: usize) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let limit = max_words.max(1);
    let mut rows = Vec::new();
    wrap_words_recursive(&words, limit, &mut rows);
    rows
}

fn wrap_words_recursive(words: &[&str], max_words: usize, out: &mut Vec<String>) {
    if words.len() <= max_words {
        out.push(words.join(" "));
        return;
    }

    let mid = words.len() / 2;
    let split_at = find_best_split(words, mid)
        .unwrap_or(mid)
        .clamp(1, words.len() - 1);

    wrap_words_recursive(&words[..split_at], max_words, out);
    wrap_words_recursive(&words[split_at..], max_words, out);
}

fn find_best_split(words: &[&str], mid: usize) -> Option<usize> {
    // 1. Prefer `;`, `:`, or dash nearest the midpoint.
    let mut best_preferred: Option<(usize, usize)> = None;
    for i in 1..words.len() {
        let prev = words[i - 1];
        let curr = words[i];
        let is_preferred = prev.ends_with(';')
            || prev.ends_with(':')
            || prev.ends_with('—')
            || prev.ends_with('–')
            || matches!(curr, "—" | "–" | "-" | "--");
        if is_preferred {
            // If `curr` is a standalone dash token and there is a word after it, break after the
            // dash so it stays at the end of the left row.
            let split_idx = if matches!(curr, "—" | "–" | "-" | "--") && i + 1 < words.len() {
                i + 1
            } else {
                i
            };
            let dist = split_idx.abs_diff(mid);
            if best_preferred.is_none_or(|(_, best_dist)| dist < best_dist) {
                best_preferred = Some((split_idx, dist));
            }
        }
    }
    if let Some((idx, _)) = best_preferred {
        return Some(idx);
    }

    // 2. Otherwise pick the comma closest to the midpoint.
    let mut best_comma: Option<(usize, usize)> = None;
    for i in 1..words.len() {
        if words[i - 1].ends_with(',') {
            let dist = i.abs_diff(mid);
            if best_comma.is_none_or(|(_, best_dist)| dist < best_dist) {
                best_comma = Some((i, dist));
            }
        }
    }
    best_comma.map(|(idx, _)| idx)
}

fn is_closing_or_punct(ch: char) -> bool {
    matches!(
        ch,
        '.' | '?' | '!' | '…' | '"' | '\'' | '”' | '’' | '»' | ')' | ']'
    )
}

fn is_sentence_starter(ch: char) -> bool {
    ch.is_uppercase()
        || ch.is_ascii_digit()
        || matches!(ch, '"' | '\'' | '“' | '‘' | '«' | '(' | '[')
}

fn preceding_token(prefix_ending_with_dot: &str) -> &str {
    let start = prefix_ending_with_dot
        .char_indices()
        .rev()
        .find(|(_, c)| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '“' | '‘' | '«' | '(' | '[' | '—' | '–' | '/'
                )
        })
        .map_or(0, |(idx, c)| idx + c.len_utf8());
    &prefix_ending_with_dot[start..]
}

fn is_non_splitting_period(token_with_dot: &str, rest: &str) -> bool {
    let lower = token_with_dot.to_lowercase();
    if ABBREVIATIONS.contains(&lower.as_str()) {
        return true;
    }

    let without_dot = token_with_dot.strip_suffix('.').unwrap_or(token_with_dot);

    // Single uppercase letter initial (`J.`, `R.`, `Ø.`, `Å.`).
    let mut chars = without_dot.chars();
    if let (Some(first), None) = (chars.next(), chars.next())
        && first.is_uppercase()
    {
        return true;
    }

    // Compact dotted initials (`J.R.R.`, `A.B.`).
    if without_dot.contains('.') && is_dotted_initials(token_with_dot) {
        return true;
    }

    // Ordinal date before a month name (`14. dec`, `14. Desember`, `17. Mai`).
    if !without_dot.is_empty() && without_dot.chars().all(|c| c.is_ascii_digit()) {
        let next_word = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(|c: char| !c.is_alphabetic())
            .to_lowercase();
        if MONTH_NAMES.contains(&next_word.as_str()) {
            return true;
        }
    }

    false
}

fn is_dotted_initials(token: &str) -> bool {
    let Some(trimmed) = token.strip_suffix('.') else {
        return false;
    };
    let parts: Vec<&str> = trimmed.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| {
            let mut chars = p.chars();
            matches!((chars.next(), chars.next()), (Some(c), None) if c.is_uppercase())
        })
}

fn push_trimmed_range(text: &str, start: usize, end: usize, out: &mut Vec<Range<usize>>) {
    let slice = &text[start..end];
    let trim_left = slice
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(rel, _)| rel);
    let Some(rel_start) = trim_left else {
        return;
    };
    let trim_right = slice
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(rel, c)| rel + c.len_utf8())
        .unwrap_or(slice.len());
    if rel_start < trim_right {
        out.push((start + rel_start)..(start + trim_right));
    }
}
