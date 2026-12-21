//! From recogniser tokens to words.
//!
//! Whisper's tokens are byte pieces. A token that starts with a space begins a new word; the rest
//! continue the word before. Letters such as æ, ø and å can be split over two tokens, so the bytes
//! of a word are joined before they become text. Punctuation-only words ("—", "...") are glued to
//! the word before.

use crate::transcript::{Segment, Word, round_ms, round_p};

/// One text token with its time and probability (special tokens are left out).
#[derive(Clone, Debug, PartialEq)]
pub struct RawToken {
    /// The token's bytes (UTF-8, possibly a partial character).
    pub bytes: Vec<u8>,
    /// Start in seconds.
    pub t0: f64,
    /// End in seconds.
    pub t1: f64,
    /// Probability 0..=1.
    pub p: f32,
}

/// One recogniser segment.
#[derive(Clone, Debug, PartialEq)]
pub struct RawSegment {
    /// Start in seconds.
    pub start: f64,
    /// End in seconds.
    pub end: f64,
    /// The segment text.
    pub text: String,
    /// The text tokens in order.
    pub tokens: Vec<RawToken>,
}

/// True when `text` holds a letter or a digit.
pub(crate) fn has_word_char(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

struct Building {
    bytes: Vec<u8>,
    t0: f64,
    t1: f64,
    p_sum: f32,
    n: u32,
    segment: u32,
}

impl Building {
    fn finish(self, id: u32) -> Word {
        let text = String::from_utf8_lossy(&self.bytes).trim().to_owned();
        let p = round_p(if self.n > 0 {
            self.p_sum / self.n as f32
        } else {
            0.0
        });
        let (s, e) = (round_ms(self.t0), round_ms(self.t1.max(self.t0)));
        Word {
            id,
            text,
            start: s,
            end: e,
            raw_start: s,
            raw_end: e,
            p,
            segment: self.segment,
            filler: false,
            low: p < crate::LOW_P,
        }
    }
}

/// Builds words and segments. Words get ids `0..n` and their raw times also as `start`/`end`
/// (snapping comes later, [`crate::snap_words`]). Words are kept in time order: a word that starts
/// before the end of the one before is moved to start there.
pub fn words_from_segments(raw: &[RawSegment]) -> (Vec<Word>, Vec<Segment>) {
    let mut words: Vec<Word> = Vec::new();
    let mut segments = Vec::with_capacity(raw.len());
    for (si, seg) in raw.iter().enumerate() {
        let si = si as u32;
        segments.push(Segment {
            id: si,
            start: round_ms(seg.start),
            end: round_ms(seg.end.max(seg.start)),
            text: seg.text.trim().to_owned(),
        });
        let mut cur: Option<Building> = None;
        let flush = |cur: &mut Option<Building>, words: &mut Vec<Word>| {
            if let Some(b) = cur.take() {
                let w = b.finish(words.len() as u32);
                if w.text.is_empty() {
                    return;
                }
                if !has_word_char(&w.text)
                    && let Some(prev) = words.last_mut()
                {
                    prev.text.push_str(&w.text);
                    return;
                }
                words.push(w);
            }
        };
        for tok in &seg.tokens {
            let starts_word = tok.bytes.first() == Some(&b' ');
            if starts_word || cur.is_none() {
                flush(&mut cur, &mut words);
                cur = Some(Building {
                    bytes: Vec::new(),
                    t0: tok.t0,
                    t1: tok.t1,
                    p_sum: 0.0,
                    n: 0,
                    segment: si,
                });
            }
            if let Some(b) = cur.as_mut() {
                b.bytes.extend_from_slice(&tok.bytes);
                b.t1 = b.t1.max(tok.t1);
                b.p_sum += tok.p;
                b.n += 1;
            }
        }
        flush(&mut cur, &mut words);
    }
    // Keep the words in order and not overlapping.
    let mut prev_end = 0.0f64;
    for (i, w) in words.iter_mut().enumerate() {
        w.id = i as u32;
        if w.raw_start < prev_end {
            w.raw_start = prev_end;
        }
        if w.raw_end < w.raw_start {
            w.raw_end = w.raw_start;
        }
        w.start = w.raw_start;
        w.end = w.raw_end;
        prev_end = w.raw_end;
    }
    (words, segments)
}
