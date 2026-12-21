//! Everything that runs without a speech model: snapping, fillers, voiced gaps, the cut list,
//! `transcript.json`, audio reading and resampling, and the model catalogue (research 06, T2).

mod common;

use common::{RATE, TempDir, mix_at, noise, rms, vowel, word};
use nv_record::{Caller, CivilTime, EditList, Op};
use nv_speech::{
    CancelToken, Envelope, Gap, GapKind, Language, MAX_RANGES_PER_CALL, Machine, ModelRef,
    RawSegment, RawToken, Resampler, SNAP_WINDOW_S, Segment, Source, SpeechError,
    TRANSCRIPT_SCHEMA, Transcript, Word, WordCut, assemble, catalog, cut_gaps, cut_word_ranges,
    cut_words, find_voiced_gaps, group_ids, is_filler, mark_fillers, model_by_file, model_by_id,
    pick_follow_model, pick_model, read_mono_16k, restore_words, snap_words, wav_info, word_cuts,
    words_from_segments,
};
use std::f64::consts::PI;
use std::fs;
use std::path::Path;

const NOW: CivilTime = CivilTime {
    year: 2026,
    month: 12,
    day: 14,
    hour: 12,
    minute: 0,
    second: 0,
};

/// The quiet floor between words.
const FLOOR_RMS: f32 = 0.0003; // about -70 dBFS

/// Words as 300 ms vowels with the given gaps between them, over a -70 dB noise floor.
/// Returns the signal and the true (start, end) of every word.
fn speech(gaps: &[f64]) -> (Vec<f32>, Vec<(f64, f64)>) {
    let word_len = 0.300;
    let total = 0.5 + gaps.iter().sum::<f64>() + word_len * (gaps.len() + 1) as f64 + 0.5;
    let mut x = noise(total, FLOOR_RMS, 7);
    let mut spans = Vec::new();
    let mut t = 0.5;
    for i in 0..=gaps.len() {
        let v = vowel(110.0 + 15.0 * i as f64, word_len, 0.3);
        mix_at(&mut x, &v, t);
        spans.push((t, t + word_len));
        t += word_len;
        if let Some(g) = gaps.get(i) {
            t += g;
        }
    }
    (x, spans)
}

fn level_db(env: &Envelope, t: f64) -> f32 {
    env.db[env.index_of(t)]
}

#[test]
fn snapping_moves_boundaries_into_the_pause_within_80_ms() {
    // Short pauses share one boundary (< 160 ms), long ones get one boundary per side.
    let gaps = [0.100, 0.140, 0.300, 0.500, 0.200];
    let (x, spans) = speech(&gaps);
    let env = Envelope::from_samples(&x, RATE);
    // The recogniser's times: off by up to 70 ms, into the word or into the pause.
    let jitter = [
        (0.060, -0.050),
        (-0.070, 0.040),
        (0.050, 0.070),
        (-0.040, -0.060),
        (0.070, 0.030),
        (-0.030, -0.070),
    ];
    let mut words: Vec<Word> = spans
        .iter()
        .zip(jitter)
        .enumerate()
        .map(|(i, (&(s, e), (js, je)))| word(i as u32, "ord", s + js, e + je))
        .collect();
    snap_words(&mut words, &env);
    let floor = env.noise_floor_db();
    for (i, w) in words.iter().enumerate() {
        let (s, e) = spans[i];
        // In the pause (or the lead-in and tail), never inside the word.
        let gap_before = if i == 0 { 0.0 } else { spans[i - 1].1 };
        let gap_after = spans.get(i + 1).map_or(f64::INFINITY, |n| n.0);
        assert!(
            w.start >= gap_before && w.start <= s,
            "word {i}: start {} is not in the pause before {s}",
            w.start
        );
        assert!(
            w.end >= e && w.end <= gap_after,
            "word {i}: end {} is not in the pause after {e}",
            w.end
        );
        // At the quiet level of the pause.
        for t in [w.start, w.end] {
            assert!(
                level_db(&env, t) <= floor + 6.0,
                "word {i}: boundary {t} at {} dB, floor {floor} dB",
                level_db(&env, t)
            );
        }
        // Within the window of one of the recogniser's times for that boundary.
        let near = |t: f64, cands: &[f64]| {
            cands
                .iter()
                .any(|c| (t - c).abs() <= SNAP_WINDOW_S + 0.0011)
        };
        let mut start_c = vec![w.raw_start];
        if i > 0 {
            start_c.push(words[i - 1].raw_end);
        }
        let mut end_c = vec![w.raw_end];
        if let Some(n) = words.get(i + 1) {
            end_c.push(n.raw_start);
        }
        assert!(
            near(w.start, &start_c),
            "word {i}: start {} too far",
            w.start
        );
        assert!(near(w.end, &end_c), "word {i}: end {} too far", w.end);
        // On the 1 ms grid.
        assert_eq!((w.start * 1000.0).round() / 1000.0, w.start);
    }
    // Words closer than two windows share their boundary.
    assert_eq!(words[0].end, words[1].start);
    assert_eq!(words[1].end, words[2].start);
    assert!(words[2].end < words[3].start);
}

#[test]
fn snapping_finds_a_dip_between_words_that_touch() {
    // Two words with no pause, but a 20 ms dip of -40 dB at 1.000 s.
    let mut x = vowel(120.0, 2.0, 0.3);
    for (i, v) in x.iter_mut().enumerate() {
        let t = i as f64 / f64::from(RATE);
        if (t - 1.0).abs() < 0.010 {
            *v *= 0.01;
        }
    }
    let env = Envelope::from_samples(&x, RATE);
    let mut words = vec![word(0, "to", 0.2, 1.05), word(1, "ord", 1.05, 1.8)];
    snap_words(&mut words, &env);
    assert_eq!(words[0].end, words[1].start);
    // Every point whose 10 ms window lies inside the 20 ms dip is equally quiet; the one nearest
    // the recogniser's 1.050 wins.
    assert!(
        (words[0].end - 1.0).abs() <= 0.005,
        "boundary at {} instead of in the dip at 1.000",
        words[0].end
    );
}

#[test]
fn snapped_boundaries_stay_in_order_and_cuts_never_split_a_word() {
    let (x, spans) = speech(&[0.05, 0.12, 0.25, 0.08, 0.4, 0.15, 0.1]);
    let env = Envelope::from_samples(&x, RATE);
    let mut rng = common::Rng(99);
    for _ in 0..50 {
        let mut words: Vec<Word> = spans
            .iter()
            .enumerate()
            .map(|(i, &(s, e))| {
                let js = f64::from(rng.next()) * 0.1;
                let je = f64::from(rng.next()) * 0.1;
                word(i as u32, "w", s + js, (e + je).max(s + js))
            })
            .collect();
        // Keep the recogniser's words in order, as words_from_segments does.
        for i in 1..words.len() {
            if words[i].raw_start < words[i - 1].raw_end {
                words[i].raw_start = words[i - 1].raw_end;
                words[i].raw_end = words[i].raw_end.max(words[i].raw_start);
            }
        }
        snap_words(&mut words, &env);
        for i in 0..words.len() {
            assert!(words[i].start <= words[i].end, "{words:?}");
            if i > 0 {
                assert!(words[i - 1].end <= words[i].start, "{words:?}");
            }
        }
        let t = transcript_of(words.clone(), Vec::new());
        let ops = cut_words(&t, &[2, 3, 5], "test").unwrap();
        for op in &ops {
            let Op::Cut { from, to, .. } = op else {
                panic!("not a cut")
            };
            for (i, w) in t.words.iter().enumerate() {
                if [2, 3, 5].contains(&i) {
                    continue;
                }
                let (a, b) = (t.frame_of(w.start), t.frame_of(w.end));
                assert!(*to <= a || *from >= b, "cut {from}..{to} splits word {i}");
            }
        }
    }
}

#[test]
fn filler_lists_per_language() {
    for w in [
        "eh", "Eh,", "ehm", "Ehhhm...", "øh", "Øhm", "hmm", "Mm.", "æh",
    ] {
        assert!(is_filler(w, "nb"), "{w} should be a Norwegian filler");
    }
    for w in ["uh", "Um,", "umm", "uhm", "er", "erm", "Hmm?"] {
        assert!(is_filler(w, "en"), "{w} should be an English filler");
    }
    // Real words stay words.
    for w in ["er", "å", "og", "en", "hei", "ja", "nei", "men"] {
        assert!(!is_filler(w, "nb"), "{w} is a Norwegian word");
    }
    for w in ["a", "I", "umbrella", "her", "hum", "the"] {
        assert!(!is_filler(w, "en"), "{w} is an English word");
    }
    // Unknown language: both lists, but not "er".
    assert!(is_filler("øh", ""));
    assert!(is_filler("um", "de"));
    assert!(!is_filler("er", ""));

    let mut words = vec![
        word(0, "Eh,", 0.0, 0.2),
        word(1, "jeg", 0.2, 0.4),
        word(2, "er", 0.4, 0.5),
    ];
    mark_fillers(&mut words, "nb");
    assert_eq!(
        words.iter().map(|w| w.filler).collect::<Vec<_>>(),
        [true, false, false]
    );
}

fn tok(text: &[u8], t0: f64, t1: f64, p: f32) -> RawToken {
    RawToken {
        bytes: text.to_vec(),
        t0,
        t1,
        p,
    }
}

#[test]
fn tokens_become_words_with_split_letters_and_punctuation() {
    // "ø" is 0xC3 0xB8 and arrives split over two tokens.
    let raw = vec![
        RawSegment {
            start: 0.0,
            end: 2.0,
            text: " Eh, jeg hører deg ...".into(),
            tokens: vec![
                tok(b" Eh", 0.10, 0.30, 0.8),
                tok(b",", 0.30, 0.31, 0.9),
                tok(b" jeg", 0.40, 0.60, 0.95),
                tok(b" h", 0.70, 0.75, 0.9),
                tok(&[0xC3], 0.75, 0.80, 0.5),
                tok(&[0xB8, b'r', b'e', b'r'], 0.80, 1.00, 0.4),
                tok(b" deg", 1.10, 1.30, 0.3),
                tok(b" ...", 1.30, 1.40, 0.9),
            ],
        },
        RawSegment {
            start: 2.0,
            end: 3.0,
            text: "Ja.".into(),
            tokens: vec![tok(b"Ja", 2.1, 2.4, 0.99), tok(b".", 2.4, 2.45, 0.99)],
        },
    ];
    let (words, segments) = words_from_segments(&raw);
    let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
    assert_eq!(texts, ["Eh,", "jeg", "hører", "deg...", "Ja."]);
    assert_eq!(words[2].raw_start, 0.7);
    assert_eq!(words[2].raw_end, 1.0);
    assert_eq!(words[2].p, 0.6);
    assert!(!words[2].low);
    assert!(words[3].low, "p {} is below 0.5", words[3].p);
    assert_eq!(words[4].segment, 1);
    assert_eq!(
        words.iter().map(|w| w.id).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4]
    );
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].text, "Eh, jeg hører deg ...");
}

/// Two words with `gap_signal` between 0.8 and 1.2 s (silence elsewhere between them).
fn gap_case(gap_signal: Option<Vec<f32>>) -> Vec<Gap> {
    let mut x = noise(2.2, FLOOR_RMS, 3);
    mix_at(&mut x, &vowel(130.0, 0.4, 0.3), 0.2);
    mix_at(&mut x, &vowel(140.0, 0.4, 0.3), 1.4);
    if let Some(g) = gap_signal {
        mix_at(&mut x, &g, 0.8);
    }
    let env = Envelope::from_samples(&x, RATE);
    let words = vec![word(0, "først", 0.2, 0.6), word(1, "så", 1.4, 1.8)];
    find_voiced_gaps(&words, &x, RATE, &env)
}

#[test]
fn a_voiced_sound_between_two_words_is_a_possible_filler() {
    // A formant-like "ehh" at 115 Hz, 400 ms, a bit quieter than the words.
    let gaps = gap_case(Some(vowel(115.0, 0.4, 0.12)));
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    let g = &gaps[0];
    assert_eq!(g.after, 0);
    assert_eq!(g.kind, GapKind::PossibleFiller);
    assert!((g.start - 0.8).abs() <= 0.03, "{g:?}");
    assert!((g.end - 1.2).abs() <= 0.03, "{g:?}");
}

#[test]
fn noise_silence_and_short_sounds_are_not_fillers() {
    // Unvoiced noise as loud as the "ehh" (a breath, a rustle).
    let loud = rms(&vowel(115.0, 0.4, 0.12));
    assert!(gap_case(Some(noise(0.4, loud, 11))).is_empty());
    // Silence.
    assert!(gap_case(None).is_empty());
    // A voiced sound shorter than 150 ms.
    assert!(gap_case(Some(vowel(115.0, 0.1, 0.12))).is_empty());
}

fn transcript_of(words: Vec<Word>, gaps: Vec<Gap>) -> Transcript {
    let duration = words.last().map_or(0.0, |w| w.end + 0.5);
    Transcript {
        schema: TRANSCRIPT_SCHEMA,
        take: "2026-12-14 12-00-00 Test".into(),
        track: "Mix.wav".into(),
        language: "nb".into(),
        model: ModelRef {
            id: "nb-whisper-small".into(),
            sha256: "0".repeat(64),
        },
        device: "cpu".into(),
        rate: 48_000,
        duration,
        segments: vec![Segment {
            id: 0,
            start: 0.0,
            end: duration,
            text: words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        }],
        words,
        gaps,
    }
}

/// Ten words of 300 ms with 200 ms pauses, already snapped.
fn ten_words() -> Transcript {
    let texts = [
        "Dette", "er", "eh", "en", "test", "av", "klipping", "med", "ord", "nå",
    ];
    let mut words: Vec<Word> = texts
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let s = 0.5 + 0.5 * i as f64;
            let mut w = word(i as u32, t, s - 0.1, s + 0.4);
            w.raw_start = s;
            w.raw_end = s + 0.3;
            w
        })
        .collect();
    mark_fillers(&mut words, "nb");
    transcript_of(words, Vec::new())
}

#[test]
fn transcript_json_round_trip_is_byte_stable() {
    let mut t = ten_words();
    t.gaps.push(Gap {
        id: 0,
        start: 1.912,
        end: 2.105,
        after: 2,
        kind: GapKind::PossibleFiller,
    });
    t.words[3].p = 0.437;
    t.words[3].low = true;
    let json = t.to_json();
    let back = Transcript::from_json(&json).unwrap();
    assert_eq!(back, t);
    assert_eq!(back.to_json(), json);
    assert!(json.ends_with("}\n"));
    assert!(json.contains("\"schema\": 1"));
    assert!(json.contains("\"kind\": \"possible-filler\""));

    let dir = TempDir::new("json");
    let path = t.save(&dir.path).unwrap();
    assert_eq!(path, dir.path.join("transcript.json"));
    assert_eq!(fs::read_to_string(&path).unwrap(), json);
    assert_eq!(Transcript::load(&dir.path).unwrap(), Some(t));
    assert!(!dir.path.join("transcript.json.tmp").exists());

    let empty = TempDir::new("json-none");
    assert_eq!(Transcript::load(&empty.path).unwrap(), None);
}

#[test]
fn transcript_json_rejects_other_schemas_and_broken_ids() {
    let t = ten_words();
    let other = t.to_json().replace("\"schema\": 1", "\"schema\": 2");
    assert!(matches!(
        Transcript::from_json(&other),
        Err(SpeechError::Transcript(_))
    ));
    let mut broken = t.clone();
    broken.words[4].id = 9;
    assert!(Transcript::from_json(&broken.to_json()).is_err());
    let mut overlap = t;
    overlap.words[5].start = overlap.words[4].start;
    assert!(Transcript::from_json(&overlap.to_json()).is_err());
}

fn struck(t: &Transcript, list: &EditList) -> Vec<u32> {
    word_cuts(t, list.state())
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == WordCut::Cut)
        .map(|(i, _)| i as u32)
        .collect()
}

#[test]
fn struck_words_follow_the_cut_list_through_undo_and_redo() {
    let t = ten_words();
    let dir = TempDir::new("edits");
    let mut list = EditList::new(&dir.path, 48_000);
    let ops = cut_words(&t, &[7, 2, 3, 4], "repeated phrase").unwrap();
    assert_eq!(ops.len(), 2);
    // On the snapped boundaries: first word's start to last word's end, in 48 kHz frames.
    assert_eq!(
        ops[0],
        Op::Cut {
            from: t.frame_of(t.words[2].start),
            to: t.frame_of(t.words[4].end),
            why: "repeated phrase".into()
        }
    );
    assert_eq!(t.frame_of(t.words[2].start), 67_200);
    list.apply(Caller::Agent, "Cut words", &ops, None, NOW)
        .unwrap();
    assert_eq!(list.history().len(), 1, "one call is one undo step");
    assert_eq!(struck(&t, &list), [2, 3, 4, 7]);
    // Kept words are untouched by any cut.
    for (i, c) in word_cuts(&t, list.state()).iter().enumerate() {
        if ![2, 3, 4, 7].contains(&i) {
            assert_eq!(*c, WordCut::Kept, "word {i}");
        }
    }

    list.undo(None).unwrap();
    assert!(struck(&t, &list).is_empty());
    list.redo(None).unwrap();
    assert_eq!(struck(&t, &list), [2, 3, 4, 7]);

    // Restore the middle word: the cut list splits the cut, the neighbours stay struck.
    let restore = restore_words(&t, list.state(), &[3]).unwrap();
    list.apply(Caller::User, "Restore", &restore, None, NOW)
        .unwrap();
    assert_eq!(struck(&t, &list), [2, 4, 7]);
    list.undo(None).unwrap();
    assert_eq!(struck(&t, &list), [2, 3, 4, 7]);

    // A timeline cut that ends inside a word strikes it partly.
    let mid = t.frame_of((t.words[0].start + t.words[0].end) / 2.0);
    list.cut(Caller::User, 0, mid, "you", NOW).unwrap();
    assert_eq!(word_cuts(&t, list.state())[0], WordCut::Partly);

    // The file on disk gives the same answer.
    let reopened = EditList::open(&dir.path, 48_000).unwrap();
    assert_eq!(struck(&t, &reopened), [2, 3, 4, 7]);

    // Nothing to restore where nothing is cut.
    assert!(restore_words(&t, reopened.state(), &[9]).is_err());
}

#[test]
fn cut_words_limits_and_errors() {
    // 101 words, every other one struck: 50 ranges is the limit.
    let mut words = Vec::new();
    for i in 0..101u32 {
        let s = 0.5 * f64::from(i);
        words.push(word(i, "w", s, s + 0.4));
    }
    let t = transcript_of(words, Vec::new());
    let fifty: Vec<u32> = (0..50).map(|i| i * 2).collect();
    let ops = cut_words(&t, &fifty, "test").unwrap();
    assert_eq!(ops.len(), MAX_RANGES_PER_CALL);
    let dir = TempDir::new("limits");
    let mut list = EditList::new(&dir.path, 48_000);
    list.apply(Caller::Agent, "Cut words", &ops, None, NOW)
        .unwrap();
    assert_eq!(list.history().len(), 1);

    let fifty_one: Vec<u32> = (0..51).map(|i| i * 2).collect();
    match cut_words(&t, &fifty_one, "test") {
        Err(SpeechError::TooManyRanges { got: 51, max: 50 }) => {}
        other => panic!("expected TooManyRanges, got {other:?}"),
    }
    // Neighbouring and overlapping ranges are joined before counting.
    let joined = cut_word_ranges(&t, &[0..=2, 3..=5, 4..=8], "test").unwrap();
    assert_eq!(joined.len(), 1);
    assert_eq!(group_ids(&[9, 3, 4, 5, 3, 7]), vec![3..=5, 7..=7, 9..=9]);
    assert!(matches!(
        cut_words(&t, &[500], "test"),
        Err(SpeechError::UnknownId(500))
    ));
    assert!(cut_words(&t, &[], "test").is_err());
    #[allow(clippy::reversed_empty_ranges, clippy::single_range_in_vec_init)]
    let backwards = cut_word_ranges(&t, &[5..=2], "test");
    assert!(backwards.is_err());
}

#[test]
fn voiced_gaps_can_be_cut() {
    let mut t = ten_words();
    t.gaps.push(Gap {
        id: 0,
        start: 1.95,
        end: 2.15,
        after: 2,
        kind: GapKind::PossibleFiller,
    });
    let ops = cut_gaps(&t, &[0], "filler").unwrap();
    assert_eq!(
        ops,
        vec![Op::Cut {
            from: 93_600,
            to: 103_200,
            why: "filler".into()
        }]
    );
    assert!(matches!(
        cut_gaps(&t, &[1], "x"),
        Err(SpeechError::UnknownId(1))
    ));
}

#[test]
fn assemble_snaps_flags_and_finds_gaps_from_a_fake_word_stream() {
    // "Hei eh [ehh] verden": three vowels for words, a voiced hesitation the recogniser missed.
    let mut x = noise(3.0, FLOOR_RMS, 5);
    mix_at(&mut x, &vowel(120.0, 0.3, 0.3), 0.30); // Hei     0.30-0.60
    mix_at(&mut x, &vowel(125.0, 0.25, 0.2), 0.75); // eh      0.75-1.00
    mix_at(&mut x, &vowel(118.0, 0.4, 0.12), 1.30); // (ehh)   1.30-1.70
    mix_at(&mut x, &vowel(130.0, 0.4, 0.3), 2.00); // verden  2.00-2.40
    let raw = vec![RawSegment {
        start: 0.0,
        end: 3.0,
        text: " Hei, eh verden.".into(),
        tokens: vec![
            tok(b" Hei", 0.35, 0.62, 0.95),
            tok(b",", 0.62, 0.64, 0.9),
            tok(b" eh", 0.70, 1.05, 0.45),
            tok(b" ver", 1.95, 2.20, 0.9),
            tok(b"den", 2.20, 2.45, 0.9),
            tok(b".", 2.45, 2.46, 0.9),
        ],
    }];
    let source = Source {
        take: "take".into(),
        track: "Mix.wav".into(),
        rate: 48_000,
        duration: 3.0,
    };
    let model = ModelRef {
        id: "nb-whisper-small".into(),
        sha256: "ab".repeat(32),
    };
    let t = assemble(&raw, &x, &source, "nb", &model);
    t.validate().unwrap();
    let texts: Vec<&str> = t.words.iter().map(|w| w.text.as_str()).collect();
    assert_eq!(texts, ["Hei,", "eh", "verden."]);
    assert_eq!(t.filler_ids(), [1]);
    assert!(t.words[1].low);
    // Snapped into the pauses.
    assert!(t.words[0].start <= 0.30 && t.words[0].start >= 0.27);
    assert!(t.words[1].end >= 1.0 && t.words[1].end <= 1.085);
    assert!(t.words[2].start <= 2.0 && t.words[2].start >= 1.87);
    // The hesitation between "eh" and "verden".
    assert_eq!(t.gaps.len(), 1, "{:?}", t.gaps);
    assert_eq!(t.gaps[0].after, 1);
    assert!((t.gaps[0].start - 1.3).abs() < 0.03 && (t.gaps[0].end - 1.7).abs() < 0.03);
    // And it survives the file.
    assert_eq!(Transcript::from_json(&t.to_json()).unwrap(), t);
}

fn sine(freq: f64, rate: u32, seconds: f64, amp: f32) -> Vec<f32> {
    let n = (seconds * f64::from(rate)) as usize;
    (0..n)
        .map(|i| (2.0 * PI * freq * i as f64 / f64::from(rate)).sin() as f32 * amp)
        .collect()
}

#[test]
fn resampler_keeps_speech_band_and_removes_what_would_alias() {
    let x = sine(1000.0, 48_000, 1.0, 0.5);
    let y = Resampler::convert(&x, 48_000, 16_000);
    assert_eq!(y.len(), 16_000);
    let mid = &y[2000..14_000];
    let r = rms(mid);
    assert!(
        (r - 0.5 / 2.0f32.sqrt()).abs() < 0.005,
        "1 kHz rms {r} after resampling"
    );
    // Zero crossings: 2 per period, 1000 periods per second.
    let zc = mid
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    assert!((zc as i64 - 1500).abs() <= 2, "{zc} zero crossings");

    // 10 kHz is above the new Nyquist: it must be gone, not folded to 6 kHz.
    let hi = Resampler::convert(&sine(10_000.0, 48_000, 1.0, 0.5), 48_000, 16_000);
    let r_hi = rms(&hi[2000..14_000]);
    assert!(
        20.0 * (r_hi / 0.354).log10() < -50.0,
        "10 kHz left at {r_hi}"
    );

    // Odd rates and streaming in blocks give the same as one go.
    let z = sine(440.0, 44_100, 0.5, 0.3);
    let whole = Resampler::convert(&z, 44_100, 16_000);
    assert_eq!(whole.len(), (z.len() * 16_000).div_ceil(44_100));
    let mut rs = Resampler::new(44_100, 16_000);
    let mut parts = Vec::new();
    for chunk in z.chunks(997) {
        rs.process(chunk, &mut parts);
    }
    rs.finish(&mut parts);
    assert_eq!(parts, whole);
    // Equal rates pass through untouched.
    assert_eq!(Resampler::convert(&z, 16_000, 16_000), z);
}

fn write_wav(path: &Path, rate: u32, channels: u16, float: bool, frames: &[Vec<f32>]) {
    let bits: u16 = if float { 32 } else { 24 };
    let bps = usize::from(bits / 8);
    let mut data = Vec::new();
    for f in frames {
        for &s in f {
            if float {
                data.extend_from_slice(&s.to_le_bytes());
            } else {
                let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                data.extend_from_slice(&v.to_le_bytes()[..3]);
            }
        }
    }
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data.len() as u32 + 12).to_le_bytes());
    b.extend_from_slice(b"WAVE");
    // An unknown chunk before fmt, as BWF files have (bext).
    b.extend_from_slice(b"junk");
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(b"fmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&(if float { 3u16 } else { 1u16 }).to_le_bytes());
    b.extend_from_slice(&channels.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * u32::from(channels) * bps as u32).to_le_bytes());
    b.extend_from_slice(&(channels * bps as u16).to_le_bytes());
    b.extend_from_slice(&bits.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(data.len() as u32).to_le_bytes());
    b.extend_from_slice(&data);
    fs::write(path, b).unwrap();
}

#[test]
fn wav_files_are_read_as_16k_mono() {
    let dir = TempDir::new("wav");
    let tone = sine(440.0, 48_000, 2.0, 0.5);
    // 24-bit stereo, tone on the left only: mono is half the level.
    let p24 = dir.path.join("01 TX1.wav");
    let frames: Vec<Vec<f32>> = tone.iter().map(|&s| vec![s, 0.0]).collect();
    write_wav(&p24, 48_000, 2, false, &frames);
    let info = wav_info(&p24).unwrap();
    assert_eq!(
        (info.sample_rate, info.channels, info.frames),
        (48_000, 2, 96_000)
    );
    let mut last = 0.0;
    let (y, _) = read_mono_16k(&p24, &mut |f| last = f, &CancelToken::new()).unwrap();
    assert_eq!(last, 1.0);
    assert_eq!(y.len(), 32_000);
    let r = rms(&y[4000..28_000]);
    assert!((r - 0.25 / 2.0f32.sqrt()).abs() < 0.003, "rms {r}");

    // 32-bit float mono.
    let pf = dir.path.join("Mix.wav");
    let frames: Vec<Vec<f32>> = tone.iter().map(|&s| vec![s]).collect();
    write_wav(&pf, 48_000, 1, true, &frames);
    let (y, info) = read_mono_16k(&pf, &mut |_| {}, &CancelToken::new()).unwrap();
    assert_eq!(info.format_tag, 3);
    assert_eq!(y.len(), 32_000);
    assert!((rms(&y[4000..28_000]) - 0.5 / 2.0f32.sqrt()).abs() < 0.003);

    // Cancelled before the first block.
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        read_mono_16k(&pf, &mut |_| {}, &cancel),
        Err(SpeechError::Cancelled)
    ));
    // Not a WAV file.
    let junk = dir.path.join("notes.txt");
    fs::write(&junk, b"hello there, not audio").unwrap();
    assert!(matches!(wav_info(&junk), Err(SpeechError::InvalidInput(_))));
}

#[test]
fn catalogue_is_consistent() {
    let all = catalog();
    for (i, m) in all.iter().enumerate() {
        for n in &all[i + 1..] {
            assert_ne!(m.id, n.id);
            assert_ne!(m.file_name, n.file_name);
        }
        assert!(m.file_name.ends_with(".bin"));
        assert!(m.bytes > 10_000_000);
        if let Some(s) = m.sha256 {
            assert!(s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        assert_eq!(model_by_id(m.id), Some(m));
        assert_eq!(model_by_file(m.file_name), Some(m));
    }
    for id in [
        "nb-whisper-tiny",
        "nb-whisper-base",
        "nb-whisper-small",
        "nb-whisper-medium",
        "nb-whisper-large",
        "whisper-tiny",
        "whisper-base",
        "whisper-small",
        "whisper-large-v3-turbo",
        "whisper-large-v3-turbo-q5_0",
    ] {
        assert!(model_by_id(id).is_some(), "{id} missing");
    }
    assert_eq!(
        model_by_id("nb-whisper-small").unwrap().url(),
        "https://huggingface.co/NbAiLab/nb-whisper-small/resolve/main/ggml-model.bin"
    );
    assert_eq!(
        model_by_id("whisper-large-v3-turbo-q5_0").unwrap().url(),
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"
    );
    assert_eq!(model_by_id("nb-whisper-small").unwrap().size_mb(), 488);
    if let Some(d) = nv_speech::models_dir() {
        assert!(d.ends_with("norse-voice/models"));
    }
}

fn cpu(cores: u32, ram_mb: u32) -> Machine {
    Machine {
        gpu: false,
        vram_mb: 0,
        ram_mb,
        cores,
    }
}

fn gpu(vram_mb: u32) -> Machine {
    Machine {
        gpu: true,
        vram_mb,
        ram_mb: 16_384,
        cores: 16,
    }
}

#[test]
fn model_choice_follows_the_machine() {
    let pick = |m: Machine, l: Language| {
        let c = pick_model(&m, l);
        (c.model.id, c.gpu, c.threads)
    };
    // CPU: small, cores - 2 threads.
    assert_eq!(
        pick(cpu(8, 16_384), Language::Nb),
        ("nb-whisper-small", false, 6)
    );
    assert_eq!(
        pick(cpu(8, 16_384), Language::En),
        ("whisper-small", false, 6)
    );
    assert_eq!(
        pick(cpu(8, 16_384), Language::Auto),
        ("whisper-small", false, 6)
    );
    assert_eq!(
        pick(cpu(2, 3_000), Language::Nb),
        ("nb-whisper-base", false, 1)
    );
    assert_eq!(
        pick(cpu(4, 1_500), Language::En),
        ("whisper-tiny", false, 2)
    );
    // GPU: large with room, q5 with less, small with little, CPU without.
    assert_eq!(pick(gpu(12_288), Language::Nb).0, "nb-whisper-large");
    assert_eq!(pick(gpu(12_288), Language::En).0, "whisper-large-v3-turbo");
    assert_eq!(pick(gpu(8_192), Language::Nb).0, "nb-whisper-large-q5_0");
    assert_eq!(
        pick(gpu(8_192), Language::En).0,
        "whisper-large-v3-turbo-q5_0"
    );
    assert_eq!(pick(gpu(3_072), Language::En), ("whisper-small", true, 4));
    assert_eq!(
        pick(gpu(2_048), Language::Nb),
        ("nb-whisper-small", false, 14)
    );

    // Follow voice: small on a GPU, base/tiny on a CPU with 2 threads, nothing below 6 threads.
    let f =
        |m: Machine| pick_follow_model(&m, Language::Nb).map(|c| (c.model.id, c.gpu, c.threads));
    assert_eq!(f(gpu(8_192)), Some(("nb-whisper-small", true, 2)));
    assert_eq!(f(cpu(16, 16_384)), Some(("nb-whisper-base", false, 2)));
    assert_eq!(f(cpu(6, 8_192)), Some(("nb-whisper-tiny", false, 2)));
    assert_eq!(f(cpu(4, 8_192)), None);
    assert_eq!(
        pick_follow_model(&cpu(8, 8_192), Language::En).map(|c| c.model.id),
        Some("whisper-base")
    );
}
