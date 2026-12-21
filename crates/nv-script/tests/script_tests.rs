use std::path::Path;
use std::path::PathBuf;

use nv_script::{
    BREATH_PAUSE_MS, DEFAULT_WPM, Emphasis, LineId, LineSegment, ParseOptions, PauseKind, Script,
    ScriptFormat, ScriptItem, parse, parse_file, parse_markdown, parse_text,
    split_sentence_strings, word_count, wrap_display_rows,
};

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn parses_research_05_example_fixture() {
    let script = parse_file(&fixture_path("research_05_example.md")).expect("read fixture");

    assert_eq!(script.part_names(), vec!["Intro", "Setup"]);
    assert_eq!(script.sections[0].first_line, Some(0));
    assert_eq!(script.sections[1].first_line, Some(2));

    let texts: Vec<&str> = script.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "Welcome back.",
            "Today we test the PodMic USB on Linux.",
            "Plug the mic into a USB port.",
            "Then open Norse Voice.",
        ]
    );

    // Check document item order: Section(Intro), Line0, Line1, Pause(Manual), Section(Setup),
    // Line2, Pause(Breath), Line3, Note.
    assert_eq!(script.items.len(), 9);
    assert!(matches!(script.items[0], ScriptItem::Section { index: 0 }));
    assert!(matches!(script.items[1], ScriptItem::Line { index: 0 }));
    assert!(matches!(script.items[2], ScriptItem::Line { index: 1 }));
    assert!(matches!(
        &script.items[3],
        ScriptItem::Pause(p) if p.kind == PauseKind::Manual && p.after_line.as_ref() == Some(&script.lines[1].id)
    ));
    assert!(matches!(script.items[4], ScriptItem::Section { index: 1 }));
    assert!(matches!(script.items[5], ScriptItem::Line { index: 2 }));
    assert!(matches!(
        &script.items[6],
        ScriptItem::Pause(p) if p.kind == PauseKind::Breath && p.kind.duration_ms() == Some(BREATH_PAUSE_MS)
    ));
    assert!(matches!(script.items[7], ScriptItem::Line { index: 3 }));
    assert!(matches!(
        &script.items[8],
        ScriptItem::Note(n) if n.text == "show the tray icon here"
    ));

    // Markers and notes do not add to word count.
    assert_eq!(script.total_words, 2 + 8 + 7 + 4);
}

#[test]
fn parses_english_edge_cases_fixture() {
    let script = parse_file(&fixture_path("english_edge_cases.md")).expect("read fixture");

    assert_eq!(
        script.part_names(),
        vec!["Intro", "Technical Details", "Long Sentence & Markers"]
    );
    assert_eq!(script.sections[0].level, 1);
    assert_eq!(script.sections[1].level, 2);
    assert_eq!(script.sections[2].level, 1);

    let texts: Vec<&str> = script.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "Welcome back.",
            "Today we test the PodMic USB on Linux with Norse Voice.",
            "Dr. Smith and Mr. and Mrs. Jones met at 3.14 p.m. to compare e.g. gain staging vs. software EQ, i.e. low-latency DSP, etc. Check No. 42 on the list, because J. R. R. Tolkien and J.R.R. Martin never wrote about microphones.",
            "Wait... what was that?",
            "I wasn't sure...",
            "Then I saw it!",
            "Wait… really?",
            "Let's test norse_voice_ctl and the manual.",
            "He said, \"First sentence.\"",
            "Second sentence.",
            "He asked, \"Are you ready?\"",
            "Yes, I am.",
            "(See section 2.)",
            "Next, check *escaped* text.",
            "First bullet point.",
            "Second bullet point.",
            "Ordered item one.",
            "Ordered item two.",
            "This sentence is intentionally quite long so we can verify that the teleprompter wraps it cleanly into multiple display rows; it contains a semicolon here, a colon there: and plenty of words to exceed thirty words in total without splitting its stable line ID.",
            "Plug the mic into a USB port.",
            "Then press Record and watch the meter.",
        ]
    );

    // Verify emphasis preserved on *PodMic USB* and **Norse Voice**.
    let line1 = &script.lines[1];
    assert!(line1.segments.iter().any(|seg| matches!(
        seg,
        LineSegment::Text { text, emphasis: Emphasis::Italic } if text == "PodMic USB"
    )));
    assert!(line1.segments.iter().any(|seg| matches!(
        seg,
        LineSegment::Text { text, emphasis: Emphasis::Bold } if text == "Norse Voice"
    )));

    // Verify long line wraps into > 1 display rows while remaining one line with one ID.
    let long_line = &script.lines[18];
    assert!(long_line.word_count > 30);
    assert!(long_line.display_rows.len() >= 2);

    // Verify inline note and inline [pause 500ms] on the last two lines.
    let plug_line = &script.lines[19];
    assert_eq!(plug_line.notes, vec!["smile here"]);
    assert!(
        plug_line
            .segments
            .iter()
            .any(|s| matches!(s, LineSegment::Note(n) if n == "smile here"))
    );

    let rec_line = &script.lines[20];
    assert!(
        rec_line
            .segments
            .iter()
            .any(|s| matches!(s, LineSegment::Pause(PauseKind::Timed { duration_ms: 500 })))
    );

    // Standalone pauses: [pause], [pause 2s], ---, and // between lines.
    let pauses: Vec<PauseKind> = script
        .items
        .iter()
        .filter_map(|item| match item {
            ScriptItem::Pause(p) => Some(p.kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        pauses,
        vec![
            PauseKind::Manual,
            PauseKind::Timed { duration_ms: 2000 },
            PauseKind::Break,
            PauseKind::Breath,
        ]
    );
}

#[test]
fn parses_norwegian_edge_cases_fixture() {
    let script = parse_file(&fixture_path("norwegian_edge_cases.txt")).expect("read fixture");

    assert_eq!(
        script.part_names(),
        vec!["Innledning", "Lydoppsett", "Avslutning"]
    );

    let texts: Vec<&str> = script.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "Velkommen tilbake.",
            "I dag tester vi PodMic-mikrofonen den 14. dec i studioet, bl.a. med f.eks. støy-port, kompressor osv. for ca. 200 kr.",
            "Se nr. 5 kl. 12 og merk at Ø. Å. Hansen møtte oss den 17. mai i fjor.",
            "«Første setning.»",
            "Andre setning.",
            "Vent litt... hva skjedde?",
            "Vent litt...",
            "Nå skjer det!",
            "Åpne https://example.com/lyd for mer info.",
            "Trykk deretter på opptaksknappen.",
            "Takk for at du så på.",
        ]
    );

    // Hyphenated words count as 1 word (§7.1 rule 5).
    assert_eq!(word_count("PodMic-mikrofonen"), 1);
    assert_eq!(word_count("støy-port,"), 1);

    // Inline note on the last line + standalone `>` note after it.
    assert_eq!(script.lines.last().unwrap().notes, vec!["smil til kamera"]);
    assert!(script.items.iter().any(|item| matches!(
        item,
        ScriptItem::Note(n) if n.text == "husk å sjekke nivåene før eksport"
    )));

    // Pause markers in Norwegian fixture: `//`, `[pause]`, `[pause 1.5s]`, `---`.
    let pauses: Vec<PauseKind> = script
        .items
        .iter()
        .filter_map(|item| match item {
            ScriptItem::Pause(p) => Some(p.kind),
            _ => None,
        })
        .collect();
    assert_eq!(
        pauses,
        vec![
            PauseKind::Breath,
            PauseKind::Manual,
            PauseKind::Timed { duration_ms: 1500 },
            PauseKind::Break,
        ]
    );
}

#[test]
fn sentence_splitting_edge_cases() {
    assert_eq!(
        split_sentence_strings("Dr. Hansen spoke. Mr. Smith listened."),
        vec!["Dr. Hansen spoke.", "Mr. Smith listened."]
    );
    assert_eq!(
        split_sentence_strings("Use e.g. PodMic USB, i.e. dynamic mics, etc. Next step."),
        vec!["Use e.g. PodMic USB, i.e. dynamic mics, etc. Next step."]
    );
    assert_eq!(
        split_sentence_strings(
            "Bruk f.eks. PodMic, bl.a. med filter osv. for ca. 100 kr. Neste punkt."
        ),
        vec![
            "Bruk f.eks. PodMic, bl.a. med filter osv. for ca. 100 kr.",
            "Neste punkt.",
        ]
    );
    assert_eq!(
        split_sentence_strings("Vi bruker kompressor, støyport osv. Hele dagen. Neste steg."),
        vec![
            "Vi bruker kompressor, støyport osv. Hele dagen.",
            "Neste steg.",
        ]
    );
    assert_eq!(
        split_sentence_strings("J. R. R. Tolkien wrote it. And J.R.R. Martin agreed."),
        vec!["J. R. R. Tolkien wrote it.", "And J.R.R. Martin agreed."]
    );
    assert_eq!(
        split_sentence_strings("Pi is 3.14 today. Den 14. dec var kald. Den 14. Desember også."),
        vec![
            "Pi is 3.14 today.",
            "Den 14. dec var kald.",
            "Den 14. Desember også."
        ]
    );
    assert_eq!(
        split_sentence_strings("Wait... what?! Really?! Yes!"),
        vec!["Wait... what?!", "Really?!", "Yes!"]
    );
    assert_eq!(
        split_sentence_strings("Wait… what? Wait… Then stop."),
        vec!["Wait… what?", "Wait…", "Then stop."]
    );
    assert_eq!(
        split_sentence_strings("He asked \"why?\" and left. \"Stop.\" She smiled."),
        vec!["He asked \"why?\" and left.", "\"Stop.\"", "She smiled.",]
    );
}

#[test]
fn markdown_stripping_removes_formatting_cleanly() {
    let md = "\
# *Main* Title ##
Look at **this** and _that_ and `inline_code` with `snake_case_name` and ~~old~~ [link](https://example.org).
![ignored](pic.png)
";
    let script = parse_markdown(md);
    assert_eq!(script.sections[0].title, "Main Title");
    assert_eq!(
        script.lines[0].text,
        "Look at this and that and inline_code with snake_case_name and old link."
    );
}

#[test]
fn one_line_per_row_preserves_unsplit_rows() {
    let input = "First sentence. Second sentence.\nThird sentence. Fourth sentence.\n";
    let script = parse(
        input,
        ParseOptions::plain_text().with_one_line_per_row(true),
    );
    let texts: Vec<&str> = script.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "First sentence. Second sentence.",
            "Third sentence. Fourth sentence.",
        ]
    );
}

#[test]
fn wraps_long_sentences_at_preferred_punctuation() {
    // 34 words with semicolon near midpoint.
    let s = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen; eighteen nineteen twenty twenty-one twenty-two twenty-three twenty-four twenty-five twenty-six twenty-seven twenty-eight twenty-nine thirty thirty-one thirty-two thirty-three thirty-four.";
    let rows = wrap_display_rows(s, 30);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].ends_with(';'));
    assert!(word_count(&rows[0]) <= 30);
    assert!(word_count(&rows[1]) <= 30);

    // 32 words with only commas -> split at comma nearest midpoint.
    let commas = "alpha, beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi, rho sigma tau upsilon phi chi psi omega alpha beta gamma delta epsilon zeta eta theta.";
    let comma_rows = wrap_display_rows(commas, 30);
    assert_eq!(comma_rows.len(), 2);
    assert!(comma_rows[0].ends_with("pi,"));

    // 34 words with no punctuation -> midpoint fallback keeps each row <= 30 words.
    let plain = (1..=34)
        .map(|n| format!("w{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let plain_rows = wrap_display_rows(&plain, 30);
    assert_eq!(plain_rows.len(), 2);
    assert_eq!(word_count(&plain_rows[0]), 17);
    assert_eq!(word_count(&plain_rows[1]), 17);
}

#[test]
fn line_ids_are_stable_across_insertions_and_unique_for_duplicates() {
    let original = "Welcome back.\nToday we test.\nWelcome back.\n";
    let edited = "New intro line.\nWelcome back.\nToday we test.\nWelcome back.\n";

    let s1 = parse_text(original);
    let s2 = parse_text(edited);

    // First "Welcome back." and "Today we test." keep their exact IDs after inserting above.
    assert_eq!(s1.lines[0].id, s2.lines[1].id);
    assert_eq!(s1.lines[1].id, s2.lines[2].id);
    // Repeated "Welcome back." keeps its distinct second-occurrence ID.
    assert_eq!(s1.lines[2].id, s2.lines[3].id);
    assert_ne!(s1.lines[0].id, s1.lines[2].id);

    // Lookup by ID works.
    let target_id: LineId = s1.lines[1].id.clone();
    assert_eq!(
        s2.line_by_id(&target_id).map(|l| l.text.as_str()),
        Some("Today we test.")
    );
    assert_eq!(s2.line_index(&target_id), Some(2));
}

#[test]
fn duration_and_serde_roundtrip() {
    let input = "One two three. [pause 2s] Four five six. // Seven eight nine.\n";
    let script = parse_text(input);
    assert_eq!(script.total_words, 9);
    // 9 words at 150 WPM = 3.6 s spoken; + 2.0 s + 0.5 s = 6.1 s total.
    assert!((script.spoken_duration_secs(DEFAULT_WPM) - 3.6).abs() < 1e-6);
    assert!((script.timed_pause_secs() - 2.5).abs() < 1e-6);
    assert!((script.estimated_duration_secs(DEFAULT_WPM) - 6.1).abs() < 1e-6);

    let json = serde_json::to_string(&script).expect("serialize");
    let decoded: Script = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(script, decoded);
}

#[test]
fn format_from_path_detects_markdown_and_text() {
    assert_eq!(
        ScriptFormat::from_path(Path::new("episode.MD")),
        ScriptFormat::Markdown
    );
    assert_eq!(
        ScriptFormat::from_path(Path::new("episode.markdown")),
        ScriptFormat::Markdown
    );
    assert_eq!(
        ScriptFormat::from_path(Path::new("episode.txt")),
        ScriptFormat::PlainText
    );
}
