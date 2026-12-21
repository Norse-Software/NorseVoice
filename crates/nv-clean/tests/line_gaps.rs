//! "Clean gaps between lines" (D17.47) on a synthetic teleprompter take: a voice-like signal, a
//! breath before each line, and the key or mouse click of Next line at each line change.

use nv_clean::{LINE_GAP_WHY, LineGapConfig, LineGapKind, LineGapPlan, LineSpan, plan_line_gaps};
use nv_record::{Caller, CivilTime, EditList, Piece, SilenceFill};
use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const RATE: u32 = 48_000;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("nv-clean-gaps-{name}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self { path: dir }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
    }
}

fn f(secs: f64) -> usize {
    (secs * f64::from(RATE)).round() as usize
}

fn fr(secs: f64) -> u64 {
    f(secs) as u64
}

fn db(db: f64) -> f32 {
    10f64.powf(db / 20.0) as f32
}

/// A take of `secs` seconds of quiet room noise (about −62 dBFS).
fn room(secs: f64) -> Vec<f32> {
    let mut rng = Rng(0x5EED);
    let amp = db(-62.0) * 3f32.sqrt();
    (0..f(secs)).map(|_| rng.next() * amp).collect()
}

/// Voice-like speech in `[from, to)`: syllables of a 140 Hz voice with harmonics, 180 ms each
/// with 40 ms dips between them.
fn speech(audio: &mut [f32], from: f64, to: f64) {
    let amp = db(-20.0);
    let (a, b) = (f(from), f(to));
    let syl = f(0.18);
    let dip = f(0.04);
    let mut phase = 0.0f64;
    for (k, out) in audio[a..b].iter_mut().enumerate() {
        let t = (a + k) as f64 / f64::from(RATE);
        let f0 = 140.0 + 6.0 * (2.0 * PI * 5.0 * t).sin();
        phase += 2.0 * PI * f0 / f64::from(RATE);
        let in_syl = k % (syl + dip);
        if in_syl >= syl {
            continue;
        }
        let env = (PI * in_syl as f64 / syl as f64).sin().powf(0.5) as f32;
        let mut v = 0.0;
        for h in 1..=8 {
            v += (phase * f64::from(h)).sin() / f64::from(h);
        }
        *out += amp * env * v as f32 * 0.8;
    }
}

/// A breath (band-limited noise, about −38 dBFS) in `[from, to)`.
fn breath(audio: &mut [f32], from: f64, to: f64, seed: u64) {
    let mut rng = Rng(seed);
    let (a, b) = (f(from), f(to));
    let amp = db(-34.0);
    let mut lp = 0.0f32;
    let mut prev = 0.0f32;
    for (k, out) in audio[a..b].iter_mut().enumerate() {
        let n = rng.next();
        lp += 0.35 * (n - lp);
        let hp = lp - prev;
        prev = lp;
        let env = (PI * k as f64 / (b - a) as f64).sin() as f32;
        *out += amp * 4.0 * hp * env;
    }
}

/// A key or mouse click at `at`: a 6 ms decaying burst, much louder than the voice.
fn click(audio: &mut [f32], at: f64, seed: u64) {
    let mut rng = Rng(seed);
    let a = f(at);
    let n = f(0.006);
    for k in 0..n {
        let decay = (-(k as f32) / (n as f32 / 5.0)).exp();
        audio[a + k] += 0.6 * decay * rng.next();
    }
}

struct Take {
    audio: Vec<f32>,
    lines: Vec<LineSpan>,
    /// Speech, raw seconds.
    words: Vec<(f64, f64)>,
    /// Breaths and clicks, raw seconds.
    noises: Vec<(f64, f64)>,
}

fn line(from: f64, to: f64, n: usize) -> LineSpan {
    LineSpan {
        from: fr(from),
        to: fr(to),
        name: format!("line {n}"),
    }
}

/// Three lines, read with the teleprompter: a breath before each, the key click of Next line
/// (a mouse double click before line 3) and the click of Stop at the end.
fn teleprompter_take() -> Take {
    let mut audio = room(10.5);
    let words = vec![(0.7, 2.0), (3.9, 5.2), (7.4, 8.7)];
    for &(a, b) in &words {
        speech(&mut audio, a, b);
    }
    let breaths = [(0.15, 0.55), (3.3, 3.7), (6.8, 7.2)];
    for (i, &(a, b)) in breaths.iter().enumerate() {
        breath(&mut audio, a, b, 11 + i as u64);
    }
    let clicks = [3.0, 6.5, 6.59, 9.6];
    for (i, &at) in clicks.iter().enumerate() {
        click(&mut audio, at, 101 + i as u64);
    }
    let mut noises: Vec<(f64, f64)> = breaths.to_vec();
    noises.extend(clicks.iter().map(|&c| (c, c + 0.006)));
    Take {
        audio,
        lines: vec![line(0.0, 3.0, 1), line(3.0, 6.5, 2), line(6.5, 10.0, 3)],
        words,
        noises,
    }
}

fn plan(take: &Take, cuts: &[(u64, u64)], pause_ms: u32) -> LineGapPlan {
    plan_line_gaps(
        &take.audio,
        1,
        RATE,
        &take.lines,
        cuts,
        &[],
        &LineGapConfig { pause_ms },
        None,
    )
    .unwrap()
}

fn now() -> CivilTime {
    CivilTime::parse_iso("2026-12-18T03:00:00").unwrap()
}

/// The edited Mix track: raw audio where it plays, zeros where room tone goes (so anything left of
/// a click or a breath would show).
fn render(edits: &EditList, audio: &[f32]) -> Vec<f32> {
    let plan = edits.plan_take(audio.len() as u64, &["Mix"]);
    let mut out = vec![0.0f32; plan.frames as usize];
    for p in &plan.tracks[0].pieces {
        if let Piece::Source {
            out_at,
            from,
            frames,
        } = *p
        {
            let (o, s, n) = (out_at as usize, from as usize, frames as usize);
            out[o..o + n].copy_from_slice(&audio[s..s + n]);
        }
    }
    out
}

fn apply(dir: &TempDir, plan: &LineGapPlan) -> EditList {
    let mut edits = EditList::new(&dir.path, RATE);
    let ops = plan.ops(&["Mix", "PodMic"], &[], &[]);
    edits
        .apply_with_tool(
            Caller::User,
            "Clean gaps between lines",
            Some("clean-line-gaps"),
            &ops,
            None,
            now(),
        )
        .unwrap();
    edits
}

#[test]
fn clicks_and_breaths_between_lines_become_a_pause_of_room_tone() {
    let take = teleprompter_take();
    let plan = plan(&take, &[], 500);
    assert!(plan.speech_found);
    assert!(plan.unsure.is_empty(), "{:?}", plan.unsure);
    let kinds: Vec<LineGapKind> = plan.gaps.iter().map(|g| g.kind).collect();
    assert_eq!(
        kinds,
        [
            LineGapKind::BeforeFirst,
            LineGapKind::Between,
            LineGapKind::Between,
            LineGapKind::AfterLast
        ]
    );
    assert_eq!(plan.gaps[1].place(), "line 1 \u{2192} line 2");
    assert!(plan.removed_frames(&[]) > fr(4.0), "{plan:?}");

    let dir = TempDir::new("main");
    let edits = apply(&dir, &plan);
    let state = edits.state();
    assert!(state.cuts.iter().all(|c| c.why == LINE_GAP_WHY));
    assert!(
        state
            .silences
            .iter()
            .all(|s| s.fill == SilenceFill::RoomTone)
    );
    assert_eq!(
        state
            .silences
            .iter()
            .filter(|s| s.track == "PodMic")
            .count(),
        plan.gaps.len()
    );

    // No word is cut or covered.
    for &(a, b) in &take.words {
        let (a, b) = (fr(a), fr(b));
        assert!(
            !state.cuts.iter().any(|c| c.from < b && a < c.to),
            "cut in {a}..{b}"
        );
        assert!(
            !state.silences.iter().any(|s| s.from < b && a < s.to),
            "room tone over speech {a}..{b}"
        );
    }
    // Every breath and click is cut away or under room tone.
    for &(a, b) in &take.noises {
        for t in fr(a)..fr(b) {
            let gone = edits.is_cut(t)
                || state
                    .silences
                    .iter()
                    .any(|s| s.track == "Mix" && s.from <= t && t < s.to);
            assert!(gone, "noise left at {:.3} s", t as f64 / f64::from(RATE));
        }
    }

    // The words are intact, sample for sample, and nothing loud is left between them.
    let out = render(&edits, &take.audio);
    for &(a, b) in &take.words {
        let (a, b) = (fr(a), fr(b));
        let o = edits.out(a) as usize;
        assert_eq!(
            &out[o..o + (b - a) as usize],
            &take.audio[a as usize..b as usize]
        );
    }
    let gaps_out = [
        (0, edits.out(fr(0.7))),
        (edits.out(fr(2.0)), edits.out(fr(3.9))),
        (edits.out(fr(5.2)), edits.out(fr(7.4))),
        (edits.out(fr(8.7)), out.len() as u64),
    ];
    for (a, b) in gaps_out {
        let peak = out[a as usize..b as usize]
            .iter()
            .fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak < db(-45.0), "peak {peak} between {a} and {b}");
    }

    // The pause from the last word to the next is 0.5 s; half of it before the first line and
    // after the last.
    let secs = |a: u64, b: u64| (b - a) as f64 / f64::from(RATE);
    let between = [(2.0, 3.9), (5.2, 7.4)];
    for (a, b) in between {
        let p = secs(edits.out(fr(a)), edits.out(fr(b)));
        assert!((p - 0.5).abs() < 0.06, "pause {p} s after {a} s");
    }
    let lead = secs(0, edits.out(fr(0.7)));
    assert!((lead - 0.25).abs() < 0.06, "lead {lead} s");
    let tail = secs(edits.out(fr(8.7)), out.len() as u64);
    assert!((tail - 0.25).abs() < 0.06, "tail {tail} s");
}

#[test]
fn the_pause_follows_the_setting_and_undo_takes_it_all_back() {
    let take = teleprompter_take();
    let short = plan(&take, &[], 300);
    let long = plan(&take, &[], 1200);
    assert!(short.removed_frames(&[]) > long.removed_frames(&[]));

    let dir = TempDir::new("undo");
    let mut edits = apply(&dir, &long);
    let p = (edits.out(fr(3.9)) - edits.out(fr(2.0))) as f64 / f64::from(RATE);
    assert!((p - 1.2).abs() < 0.06, "pause {p} s");
    assert_eq!(edits.history().len(), 1, "one undo step");

    edits.undo(None).unwrap();
    assert!(edits.state().cuts.is_empty());
    assert!(edits.state().silences.is_empty());
    assert_eq!(
        edits.edited_len(take.audio.len() as u64),
        take.audio.len() as u64
    );
}

#[test]
fn a_second_run_changes_nothing_more() {
    let take = teleprompter_take();
    let first = plan(&take, &[], 500);
    let dir = TempDir::new("twice");
    let edits = apply(&dir, &first);
    let cuts: Vec<(u64, u64)> = edits.state().cuts.iter().map(|c| (c.from, c.to)).collect();
    let existing: Vec<(String, u64, u64)> = edits
        .state()
        .silences
        .iter()
        .map(|s| (s.track.clone(), s.from, s.to))
        .collect();
    let again = plan(&take, &cuts, 500);
    assert_eq!(again.removed_frames(&[]), 0);
    assert!(again.ops(&["Mix", "PodMic"], &existing, &[]).is_empty());
}

#[test]
fn skipped_gaps_are_left_alone() {
    let take = teleprompter_take();
    let plan = plan(&take, &[], 500);
    let ops = plan.ops(&["Mix"], &[], &[1]);
    let g = &plan.gaps[1];
    assert!(ops.iter().all(|op| match op {
        nv_record::Op::Cut { from, to, .. } => *to <= g.from || *from >= g.to,
        nv_record::Op::Silence { from, to, .. } => *to <= g.from || *from >= g.to,
        _ => true,
    }));
    assert!(plan.removed_frames(&[1]) < plan.removed_frames(&[]));
}

#[test]
fn speech_across_a_line_change_is_left_and_reported() {
    let mut audio = room(8.0);
    // One long sentence over the change at 3.0 s, then a real gap before line 3.
    speech(&mut audio, 0.5, 4.5);
    speech(&mut audio, 6.0, 7.0);
    click(&mut audio, 5.0, 7);
    let lines = vec![line(0.0, 3.0, 1), line(3.0, 5.0, 2), line(5.0, 7.5, 3)];
    let plan = plan_line_gaps(
        &audio,
        1,
        RATE,
        &lines,
        &[],
        &[],
        &LineGapConfig::default(),
        None,
    )
    .unwrap();
    assert_eq!(plan.unsure.len(), 1, "{:?}", plan.unsure);
    assert!(plan.unsure[0].reason.contains("runs across"));
    assert_eq!(plan.unsure[0].place(), "line 1 \u{2192} line 2");
    // The gap before line 3 is still cleaned.
    assert!(plan.gaps.iter().any(|g| {
        g.before_line.as_deref() == Some("line 3") && g.from < fr(5.0) && g.to > fr(5.01)
    }));
}

#[test]
fn a_line_without_speech_and_a_soundboard_sound_are_left() {
    let mut audio = room(9.0);
    speech(&mut audio, 0.5, 2.0);
    click(&mut audio, 3.0, 3);
    // Line 2 is silent (passed by), line 3 is read.
    speech(&mut audio, 6.5, 7.5);
    let lines = vec![line(0.0, 3.0, 1), line(3.0, 5.5, 2), line(5.5, 8.0, 3)];
    let plan = plan_line_gaps(
        &audio,
        1,
        RATE,
        &lines,
        &[],
        &[(fr(7.8), fr(8.5))],
        &LineGapConfig::default(),
        None,
    )
    .unwrap();
    let reasons: Vec<&str> = plan.unsure.iter().map(|u| u.reason.as_str()).collect();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("No speech found in line 2")),
        "{reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r.contains("soundboard")),
        "{reasons:?}"
    );
}

#[test]
fn a_retake_cut_between_lines_is_bridged() {
    // Line 2 was read twice; the first reading is cut (an unused take).
    let mut audio = room(12.0);
    speech(&mut audio, 0.5, 2.0);
    speech(&mut audio, 3.5, 4.5); // line 2, take 1 (cut)
    click(&mut audio, 5.0, 9);
    breath(&mut audio, 5.4, 5.8, 5);
    speech(&mut audio, 6.0, 7.5); // line 2, take 2
    let lines = vec![line(0.0, 3.0, 1), line(5.0, 8.5, 2)];
    let cut = (fr(3.0), fr(5.0));
    let plan = plan_line_gaps(
        &audio,
        1,
        RATE,
        &lines,
        &[cut],
        &[],
        &LineGapConfig::default(),
        None,
    )
    .unwrap();
    assert!(plan.unsure.is_empty(), "{:?}", plan.unsure);
    let dir = TempDir::new("retake");
    let mut edits = EditList::new(&dir.path, RATE);
    let retake = nv_record::Op::Cut {
        from: cut.0,
        to: cut.1,
        why: "retake".into(),
    };
    edits
        .apply(Caller::User, "Cut", &[retake], None, now())
        .unwrap();
    edits
        .apply(
            Caller::User,
            "Gaps",
            &plan.ops(&["Mix"], &[], &[]),
            None,
            now(),
        )
        .unwrap();
    let p = (edits.out(fr(6.0)) - edits.out(fr(2.0))) as f64 / f64::from(RATE);
    assert!((p - 0.5).abs() < 0.06, "pause {p} s");
}

#[test]
fn a_take_without_lines_or_speech_plans_nothing() {
    let take = teleprompter_take();
    let none = plan_line_gaps(
        &take.audio,
        1,
        RATE,
        &[],
        &[],
        &[],
        &LineGapConfig::default(),
        None,
    )
    .unwrap();
    assert!(none.gaps.is_empty() && none.unsure.is_empty());

    let quiet = room(5.0);
    let plan = plan_line_gaps(
        &quiet,
        1,
        RATE,
        &[line(0.0, 5.0, 1)],
        &[],
        &[],
        &LineGapConfig::default(),
        None,
    )
    .unwrap();
    assert!(!plan.speech_found);
    assert!(plan.gaps.is_empty());
}
