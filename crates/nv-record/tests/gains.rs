//! F1: `Op::Gain`, the non-destructive level change used by "Reduce breaths" and "Fix pops".
//! One history step, undo and redo, saved in `edits.toml`, soft edges, nudges. Temp dirs only.

use nv_record::edits::{GAIN_MAX_FADE_MS, GAIN_MDB_RANGE};
use nv_record::*;
use std::fs;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-gains-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now() -> CivilTime {
    CivilTime::from_unix_utc(1_800_000_000)
}

#[test]
fn gain_is_one_step_with_undo_redo_and_survives_reopen() {
    let tmp = Tmp::new("step");
    let mut e = EditList::new(tmp.path(), RATE);
    let ops = vec![
        Op::gain(None, 1_000, 5_000, -10.0, 20.0, "breath"),
        Op::gain(None, 9_000, 12_000, -10.0, 20.0, "breath"),
    ];
    let a = e
        .apply_with_tool(
            Caller::Agent,
            "Reduce breaths",
            Some("reduce-breaths"),
            &ops,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(e.history().len(), 1, "both breaths are one undo step");
    assert_eq!(e.gains().len(), 2);
    assert_eq!(e.gains()[0].id, "g1");
    assert_eq!(e.gains()[0].gain_mdb, -10_000);
    assert_eq!(e.gains()[0].by, Caller::Agent);
    assert_eq!(e.gains()[0].step, a.step);

    let text = fs::read_to_string(tmp.path().join(EDITS_FILE)).unwrap();
    assert!(text.contains("[[gain]]"), "saved in edits.toml:\n{text}");

    let reopened = EditList::open(tmp.path(), RATE).unwrap();
    assert_eq!(reopened.gains(), e.gains());

    e.undo(None).unwrap();
    assert!(e.gains().is_empty());
    e.redo(None).unwrap();
    assert_eq!(e.gains().len(), 2);

    // Reverting the assistant takes them out as one new step.
    e.revert_agent_since(a.step, None, now()).unwrap();
    assert!(e.gains().is_empty());

    // A new gain gets a fresh id after a reopen.
    let mut again = EditList::open(tmp.path(), RATE).unwrap();
    again
        .apply(
            Caller::User,
            "Gain",
            &[Op::gain(Some("Mix".into()), 0, 10, -3.0, 0.0, "you")],
            None,
            now(),
        )
        .unwrap();
    assert_eq!(again.gains()[0].id, "g3");
    let id = again.gains()[0].id.clone();
    again
        .apply(
            Caller::User,
            "Remove",
            &[Op::RemoveGain { id }],
            None,
            now(),
        )
        .unwrap();
    assert!(again.gains().is_empty());
}

#[test]
fn bad_gains_are_refused() {
    let tmp = Tmp::new("bad");
    let mut e = EditList::new(tmp.path(), RATE);
    for op in [
        Op::gain(None, 10, 10, -10.0, 0.0, "x"),
        Op::gain(None, 10, 20, -70.0, 0.0, "x"),
        Op::gain(None, 10, 20, 0.0, 0.0, "x"),
        Op::gain(None, 10, 20, f32::NAN, 0.0, "x"),
        Op::gain(None, 10, 20, -10.0, 5_000.0, "x"),
        Op::RemoveGain { id: "g9".into() },
    ] {
        assert!(
            e.apply(Caller::User, "bad", std::slice::from_ref(&op), None, now())
                .is_err(),
            "{op:?} must be refused"
        );
    }
    assert!(e.history().is_empty());
}

#[test]
fn apply_gains_attenuates_inside_with_soft_edges_and_leaves_outside_alone() {
    let tmp = Tmp::new("apply");
    let mut e = EditList::new(tmp.path(), RATE);
    // 4800 frames (100 ms) at -20 dB with 10 ms (480 frame) edges.
    e.apply(
        Caller::User,
        "Gain",
        &[Op::gain(None, 10_000, 14_800, -20.0, 10.0, "breath")],
        None,
        now(),
    )
    .unwrap();
    let st = e.state();
    // Stereo buffer of ones over raw frames 9_000..16_000.
    let frames = 7_000usize;
    let mut buf = vec![1.0f32; frames * 2];
    st.apply_gains("Mix", 9_000, &mut buf, 2, RATE);
    let at = |f: u64| buf[((f - 9_000) as usize) * 2];
    assert_eq!(at(9_000), 1.0);
    assert_eq!(at(9_999), 1.0, "untouched before");
    assert_eq!(at(14_800), 1.0, "untouched after");
    assert_eq!(at(15_999), 1.0);
    let mid = at(12_400);
    assert!((mid - 0.1).abs() < 1e-4, "-20 dB in the middle, got {mid}");
    // The edge ramps without a jump: neighbouring frames differ by little.
    let mut max_step = 0.0f32;
    for f in 9_000..15_999u64 {
        max_step = max_step.max((at(f + 1) - at(f)).abs());
    }
    assert!(max_step < 0.01, "soft edges, largest step {max_step}");
    // Both channels get the same factor.
    let i = (12_400 - 9_000) * 2;
    assert_eq!(buf[i], buf[i + 1]);
}

#[test]
fn apply_gains_follows_track_and_nudge() {
    let tmp = Tmp::new("track");
    let mut e = EditList::new(tmp.path(), RATE);
    e.apply(
        Caller::User,
        "Gain",
        &[
            Op::gain(Some("TX1".into()), 100, 200, -6.0, 0.0, "pop"),
            Op::Nudge {
                track: "TX2".into(),
                samples: 50,
            },
            Op::gain(Some("TX2".into()), 100, 200, -6.0, 0.0, "pop"),
        ],
        None,
        now(),
    )
    .unwrap();
    let st = e.state();
    let g = 10f32.powf(-6.0 / 20.0);

    let mut other = vec![1.0f32; 300];
    st.apply_gains("Mix", 0, &mut other, 1, RATE);
    assert!(
        other.iter().all(|&s| s == 1.0),
        "another track is untouched"
    );

    let mut tx1 = vec![1.0f32; 300];
    st.apply_gains("TX1", 0, &mut tx1, 1, RATE);
    assert!((tx1[150] - g).abs() < 1e-5);
    assert_eq!(tx1[99], 1.0);

    // TX2 is 50 frames later: its file frame 50 plays at common frame 100.
    let mut tx2 = vec![1.0f32; 300];
    st.apply_gains("TX2", 0, &mut tx2, 1, RATE);
    assert_eq!(tx2[49], 1.0);
    assert!((tx2[50] - g).abs() < 1e-5);
    assert!((tx2[149] - g).abs() < 1e-5);
    assert_eq!(tx2[150], 1.0);
}

/// The factor `apply_gains` gives one mono frame at common time `t`.
fn level_at(e: &EditList, t: u64) -> f32 {
    let mut one = [1.0f32];
    e.state().apply_gains("Mix", t, &mut one, 1, RATE);
    one[0]
}

#[test]
fn running_the_same_tool_twice_replaces_instead_of_stacking() {
    // F8: "Reduce breaths" at -20 dB twice must give -20 dB, not -40 dB; Undo gives the first run.
    let tmp = Tmp::new("restack");
    let mut e = EditList::new(tmp.path(), RATE);
    let run = |e: &mut EditList, db: f32| {
        e.apply_with_tool(
            Caller::Agent,
            "Reduce breaths",
            Some("reduce-breaths"),
            &[
                Op::gain(None, 1_000, 5_000, db, 0.0, "breath"),
                Op::gain(None, 9_000, 12_000, db, 0.0, "breath"),
            ],
            None,
            now(),
        )
        .unwrap()
    };
    run(&mut e, -20.0);
    let once = level_at(&e, 3_000);
    assert!((once - 0.1).abs() < 1e-5, "-20 dB once, got {once}");

    run(&mut e, -20.0);
    assert_eq!(e.history().len(), 2, "the second run is its own undo step");
    assert_eq!(e.gains().len(), 2, "replaced, not added: {:?}", e.gains());
    assert!(
        (level_at(&e, 3_000) - once).abs() < 1e-6,
        "two runs = one run"
    );
    assert!((level_at(&e, 10_000) - once).abs() < 1e-6);

    // A third run at another depth replaces too.
    run(&mut e, -10.0);
    let ten = level_at(&e, 3_000);
    assert!((ten - 10f32.powf(-0.5)).abs() < 1e-5, "-10 dB, got {ten}");

    // Undo brings back the run before, exactly.
    e.undo(None).unwrap();
    assert!((level_at(&e, 3_000) - once).abs() < 1e-6);
    e.undo(None).unwrap();
    assert!((level_at(&e, 3_000) - once).abs() < 1e-6);
    assert_eq!(e.gains().len(), 2);
    e.undo(None).unwrap();
    assert!(e.gains().is_empty());
    assert_eq!(level_at(&e, 3_000), 1.0);

    // And the replacement survives a reopen.
    e.redo(None).unwrap();
    e.redo(None).unwrap();
    let reopened = EditList::open(tmp.path(), RATE).unwrap();
    assert_eq!(reopened.gains(), e.gains());
    assert!((level_at(&reopened, 3_000) - once).abs() < 1e-6);
}

#[test]
fn other_kinds_tracks_and_untouched_stretches_are_kept() {
    let tmp = Tmp::new("keep");
    let mut e = EditList::new(tmp.path(), RATE);
    e.apply(
        Caller::User,
        "first",
        &[
            Op::gain(None, 1_000, 5_000, -20.0, 0.0, "breath"),
            Op::gain(None, 20_000, 22_000, -20.0, 0.0, "breath"),
            Op::gain(None, 1_000, 5_000, -6.0, 0.0, "pop"),
            Op::gain(Some("TX1".into()), 1_000, 5_000, -6.0, 0.0, "breath"),
        ],
        None,
        now(),
    )
    .unwrap();
    e.apply(
        Caller::User,
        "again",
        &[Op::gain(None, 2_000, 6_000, -20.0, 0.0, "breath")],
        None,
        now(),
    )
    .unwrap();
    let whys: Vec<(String, Option<String>, u64)> = e
        .gains()
        .iter()
        .map(|g| (g.why.clone(), g.track.clone(), g.from))
        .collect();
    assert_eq!(e.gains().len(), 4, "{whys:?}");
    assert!(
        whys.contains(&("breath".into(), None, 20_000)),
        "elsewhere kept"
    );
    assert!(
        whys.contains(&("pop".into(), None, 1_000)),
        "other kind kept"
    );
    assert!(
        whys.contains(&("breath".into(), Some("TX1".into()), 1_000)),
        "other track kept"
    );
    assert!(
        whys.contains(&("breath".into(), None, 2_000)),
        "the new one"
    );
    // Breath (-20) and pop (-6) still both apply where they overlap: different kinds.
    let both = 10f32.powf(-26.0 / 20.0);
    assert!((level_at(&e, 3_000) - both).abs() < 1e-5);
    // Two overlapping changes of one kind in one step both stay (the tool asked for both).
    let tmp2 = Tmp::new("onestep");
    let mut f = EditList::new(tmp2.path(), RATE);
    f.apply(
        Caller::User,
        "one",
        &[
            Op::gain(None, 0, 100, -6.0, 0.0, "pop"),
            Op::gain(None, 50, 150, -6.0, 0.0, "pop"),
        ],
        None,
        now(),
    )
    .unwrap();
    assert_eq!(f.gains().len(), 2);
}

#[test]
fn a_damaged_edits_file_is_repaired_with_notes_and_no_nan() {
    // F10: a hand-edited edits.toml with absurd values must not panic or put inf/NaN in the audio.
    let tmp = Tmp::new("damaged");
    let mut e = EditList::new(tmp.path(), RATE);
    e.apply(
        Caller::User,
        "Gain",
        &[
            Op::gain(None, 1_000, 5_000, -20.0, 10.0, "breath"),
            Op::gain(None, 6_000, 7_000, -20.0, 10.0, "breath"),
            Op::gain(None, 8_000, 9_000, -20.0, 10.0, "breath"),
            Op::Cut {
                from: 30_000,
                to: 31_000,
                why: "x".into(),
            },
        ],
        None,
        now(),
    )
    .unwrap();
    let path = tmp.path().join(EDITS_FILE);
    let text = fs::read_to_string(&path).unwrap();
    // g1: a huge level (also in the history, so Redo cannot bring it back); g2: reversed;
    // g3: a far too long edge; c1: reversed.
    let mut doc: toml::Table = toml::from_str(&text).unwrap();
    let set = |t: &mut toml::Value, k: &str, v: i64| {
        t.as_table_mut()
            .unwrap()
            .insert(k.into(), toml::Value::Integer(v));
    };
    let gains = doc.get_mut("gain").unwrap().as_array_mut().unwrap();
    set(&mut gains[0], "gain_mdb", 2_000_000_000);
    set(&mut gains[1], "from", 7_500);
    set(&mut gains[2], "fade_ms", 4_000_000_000);
    let cuts = doc.get_mut("cut").unwrap().as_array_mut().unwrap();
    set(&mut cuts[0], "from", 40_000);
    let steps = doc.get_mut("step").unwrap().as_array_mut().unwrap();
    let changes = steps[0]
        .as_table_mut()
        .unwrap()
        .get_mut("change")
        .unwrap()
        .as_array_mut()
        .unwrap();
    set(&mut changes[0], "gain_mdb", 2_000_000_000);
    let damaged = toml::to_string(&doc).unwrap();
    fs::write(&path, &damaged).unwrap();

    let mut opened = EditList::open(tmp.path(), RATE).expect("opens, does not fail or panic");
    let notes = opened.load_notes().join("\n");
    assert!(notes.contains("limited to 12 dB"), "{notes}");
    assert!(notes.contains("ends before it starts"), "{notes}");
    assert!(notes.contains("1000 ms"), "{notes}");
    assert!(notes.contains("cut c1"), "{notes}");
    for g in opened.gains() {
        assert!(GAIN_MDB_RANGE.contains(&g.gain_mdb), "{g:?}");
        assert!(g.fade_ms <= GAIN_MAX_FADE_MS, "{g:?}");
        assert!(g.from < g.to, "{g:?}");
    }
    assert!(opened.cuts().is_empty(), "the reversed cut is left out");
    for t in (0..40_000).step_by(97) {
        let f = level_at(&opened, t);
        assert!(
            f.is_finite() && f <= 10f32.powf(12.0 / 20.0) + 1e-4,
            "{t}: {f}"
        );
    }
    // Undo and redo through the damaged history stay finite too.
    opened.undo(None).unwrap();
    opened.redo(None).unwrap();
    for t in (0..40_000).step_by(97) {
        assert!(level_at(&opened, t).is_finite());
    }

    // A value that is not a number at all is a load error with the file name, not a panic.
    fs::write(&path, text.replace("gain_mdb = -20000", "gain_mdb = nan")).unwrap();
    let err = EditList::open(tmp.path(), RATE).unwrap_err().to_string();
    assert!(err.contains(EDITS_FILE), "{err}");

    // A file this program wrote has no notes.
    fs::write(&path, &text).unwrap();
    assert!(
        EditList::open(tmp.path(), RATE)
            .unwrap()
            .load_notes()
            .is_empty()
    );
}

#[test]
fn factor_at_stays_finite_for_any_stored_value() {
    let g = GainEntry {
        id: "g1".into(),
        track: None,
        from: 0,
        to: 100,
        gain_mdb: i32::MAX,
        fade_ms: u32::MAX,
        why: "x".into(),
        by: Caller::User,
        step: 1,
    };
    for t in 0..100 {
        let f = g.factor_at(t, RATE);
        assert!(f.is_finite() && f <= 4.0, "{t}: {f}");
    }
    let low = GainEntry {
        gain_mdb: i32::MIN,
        ..g
    };
    assert!(low.factor_at(50, RATE) >= 0.0);
}
