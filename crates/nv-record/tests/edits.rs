//! S8: the cut list `edits.toml`: out(t), undo and redo with a saved history, export plans.
//! Temp dirs only.

use nv_record::edits::{MAX_STEPS, union_ranges};
use nv_record::*;
use proptest::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-edits-test-{}-{tag}", std::process::id()));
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

fn cut(from: u64, to: u64) -> Op {
    Op::Cut {
        from,
        to,
        why: "you".into(),
    }
}

fn apply(e: &mut EditList, by: Caller, label: &str, ops: &[Op]) -> Applied {
    e.apply(by, label, ops, None, now()).unwrap()
}

#[test]
fn out_maps_edited_and_source_time() {
    let tmp = Tmp::new("out");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "cuts",
        &[cut(100, 200), cut(150, 300), cut(1000, 1100)],
    );
    // The union is 100..300 and 1000..1100.
    assert_eq!(e.cut_union(), vec![100..300, 1000..1100]);
    assert_eq!(e.out(0), 0);
    assert_eq!(e.out(100), 100);
    assert_eq!(e.out(250), 100, "inside a cut: where the cut sits");
    assert_eq!(e.out(300), 100);
    assert_eq!(e.out(1000), 800);
    assert_eq!(e.out(1100), 800);
    assert_eq!(e.out(2000), 1700);
    assert_eq!(e.edited_len(2000), 1700);
    assert_eq!(e.edited_len(250), 100, "a take that ends inside a cut");
    assert!(e.is_cut(100) && e.is_cut(299) && !e.is_cut(300) && !e.is_cut(99));
    // source_at is the inverse on kept time.
    for t in [0u64, 50, 99, 300, 700, 999, 1100, 1500] {
        assert_eq!(e.source_at(e.out(t)), t, "t = {t}");
    }
    assert_eq!(
        e.source_at(100),
        300,
        "edited 100 is the first kept frame after the cut"
    );
}

#[test]
fn overlapping_cuts_keep_their_ids_so_undo_hits_the_right_one() {
    let tmp = Tmp::new("ids");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "one", &[cut(100, 200)]);
    apply(&mut e, Caller::Agent, "two", &[cut(150, 300)]);
    assert_eq!(
        e.cuts().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c1", "c2"]
    );
    assert_eq!(e.cuts()[1].by, Caller::Agent);
    assert_eq!(e.cuts()[1].step, 2);
    e.undo(None).unwrap();
    assert_eq!(e.cut_union(), vec![100..200]);
    // Restore c1 by id leaves c2 (after redo).
    e.redo(None).unwrap();
    apply(
        &mut e,
        Caller::User,
        "restore",
        &[Op::Restore { id: "c1".into() }],
    );
    assert_eq!(e.cut_union(), vec![150..300]);
    assert!(
        e.apply(
            Caller::User,
            "x",
            &[Op::Restore { id: "c1".into() }],
            None,
            now()
        )
        .is_err()
    );
}

#[test]
fn restore_range_shortens_and_splits_cuts() {
    let tmp = Tmp::new("range");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "cut", &[cut(100, 500)]);
    apply(
        &mut e,
        Caller::User,
        "restore",
        &[Op::RestoreRange { from: 200, to: 300 }],
    );
    assert_eq!(e.cut_union(), vec![100..200, 300..500]);
    e.undo(None).unwrap();
    assert_eq!(e.cut_union(), vec![100..500]);
    e.redo(None).unwrap();
    apply(
        &mut e,
        Caller::User,
        "restore",
        &[Op::RestoreRange { from: 0, to: 150 }],
    );
    assert_eq!(e.cut_union(), vec![150..200, 300..500]);
    assert!(
        e.apply(
            Caller::User,
            "none",
            &[Op::RestoreRange { from: 0, to: 50 }],
            None,
            now()
        )
        .is_err()
    );
}

#[test]
fn undo_and_redo_give_the_same_state_and_one_batch_is_one_step() {
    let tmp = Tmp::new("undo");
    let mut e = EditList::new(tmp.path(), RATE);
    let s0 = e.state().clone();
    apply(&mut e, Caller::User, "Cut", &[cut(10, 20)]);
    let s1 = e.state().clone();
    let a = apply(
        &mut e,
        Caller::Agent,
        "Removed pauses",
        &[
            cut(100, 200),
            cut(300, 400),
            Op::Silence {
                track: "TX1".into(),
                from: 5,
                to: 9,
                fill: SilenceFill::RoomTone,
            },
            Op::Nudge {
                track: "TX1".into(),
                samples: 576,
            },
            Op::Split {
                at: 1000,
                name: "Setup".into(),
            },
        ],
    );
    let s2 = e.state().clone();
    assert_eq!(e.history().len(), 2, "a batch is one step");
    assert_eq!(a.version, 2);
    assert_eq!(e.undo_hint(), Some((Caller::Agent, "Removed pauses")));

    let u = e.undo(None).unwrap();
    assert_eq!((u.by, u.label.as_str()), (Caller::Agent, "Removed pauses"));
    assert_eq!(e.state(), &s1);
    assert_eq!(e.redo_hint(), Some((Caller::Agent, "Removed pauses")));
    e.undo(None).unwrap();
    assert_eq!(e.state(), &s0);
    assert!(!e.can_undo() && e.can_redo());
    assert!(e.undo(None).is_err());
    e.redo(None).unwrap();
    e.redo(None).unwrap();
    assert_eq!(e.state(), &s2);
    assert!(e.redo(None).is_err());
    assert_eq!(
        e.version(),
        6,
        "every change, undo and redo bumps the version"
    );

    // A new change after an undo drops the redo tail.
    e.undo(None).unwrap();
    apply(&mut e, Caller::User, "Other", &[cut(7, 8)]);
    assert!(!e.can_redo());
    assert_eq!(e.history().len(), 2);
}

#[test]
fn history_survives_save_and_load() {
    let tmp = Tmp::new("persist");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "Cut 0:01-0:02",
        &[cut(48_000, 96_000)],
    );
    apply(
        &mut e,
        Caller::Agent,
        "Removed pauses",
        &[
            cut(200_000, 210_000),
            Op::Nudge {
                track: "TX2".into(),
                samples: -12,
            },
        ],
    );
    apply(
        &mut e,
        Caller::User,
        "Third",
        &[Op::Split {
            at: 5,
            name: "A".into(),
        }],
    );
    e.undo(None).unwrap();
    let state = e.state().clone();
    let version = e.version();

    let mut e2 = EditList::open(tmp.path(), RATE).unwrap();
    assert_eq!(e2.state(), &state);
    assert_eq!(e2.version(), version);
    assert_eq!(e2.history(), e.history());
    assert_eq!((e2.cursor(), e2.can_redo()), (2, true));
    assert_eq!(e2.undo_hint(), Some((Caller::Agent, "Removed pauses")));

    // Undo and redo work on the reloaded list and reach the same states.
    e2.redo(None).unwrap();
    e.redo(None).unwrap();
    assert_eq!(e2.state(), e.state());
    for _ in 0..3 {
        e2.undo(None).unwrap();
    }
    assert_eq!(e2.state(), &EditState::default());
    // The file has the schema and version in the form of the spec.
    let text = fs::read_to_string(tmp.path().join(EDITS_FILE)).unwrap();
    assert!(text.contains("schema = 1"));
    assert!(text.contains("version ="));
    assert!(text.contains("[[step]]"));
    assert!(!tmp.path().join("edits.toml.tmp").exists());
}

#[test]
fn expect_version_refuses_after_a_change() {
    let tmp = Tmp::new("version");
    let mut e = EditList::new(tmp.path(), RATE);
    let a = apply(&mut e, Caller::User, "one", &[cut(1, 2)]);
    let seen = a.version;
    apply(&mut e, Caller::Agent, "two", &[cut(3, 4)]);
    let err = e
        .apply(Caller::User, "three", &[cut(5, 6)], Some(seen), now())
        .unwrap_err();
    assert!(matches!(
        err,
        Error::VersionMismatch {
            expected: 1,
            actual: 2
        }
    ));
    assert!(matches!(
        e.undo(Some(seen)),
        Err(Error::VersionMismatch { .. })
    ));
    assert!(matches!(
        e.redo(Some(seen)),
        Err(Error::VersionMismatch { .. })
    ));
    assert_eq!(e.cuts().len(), 2, "nothing changed");
    e.apply(Caller::User, "three", &[cut(5, 6)], Some(2), now())
        .unwrap();
}

#[test]
fn a_failing_op_changes_nothing() {
    let tmp = Tmp::new("atomic");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "one", &[cut(1, 2)]);
    let before = e.state().clone();
    let r = e.apply(
        Caller::Agent,
        "bad",
        &[cut(10, 20), Op::Restore { id: "c99".into() }],
        None,
        now(),
    );
    assert!(r.is_err());
    assert_eq!(e.state(), &before);
    assert_eq!(e.version(), 1);
    assert!(
        e.apply(Caller::User, "empty", &[cut(5, 5)], None, now())
            .is_err()
    );
    assert!(e.apply(Caller::User, "nothing", &[], None, now()).is_err());
    // The next cut gets the id the failed batch did not use.
    apply(&mut e, Caller::User, "two", &[cut(30, 40)]);
    assert_eq!(e.cuts()[1].id, "c2");
}

#[test]
fn history_is_limited_to_500_steps() {
    let tmp = Tmp::new("limit");
    let mut e = EditList::new(tmp.path(), RATE);
    for i in 0..(MAX_STEPS as u64 + 10) {
        apply(&mut e, Caller::User, "c", &[cut(i * 10, i * 10 + 5)]);
    }
    assert_eq!(e.history().len(), MAX_STEPS);
    assert_eq!(e.cuts().len(), MAX_STEPS + 10);
    for _ in 0..MAX_STEPS {
        e.undo(None).unwrap();
    }
    assert!(!e.can_undo());
    assert_eq!(e.cuts().len(), 10, "older steps are folded into the state");
}

#[test]
fn rejects_unknown_schema_and_other_rate() {
    let tmp = Tmp::new("schema");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "one", &[cut(1, 2)]);
    assert!(EditList::open(tmp.path(), 44_100).is_err());
    let p = tmp.path().join(EDITS_FILE);
    let text = fs::read_to_string(&p)
        .unwrap()
        .replace("schema = 1", "schema = 9");
    fs::write(&p, text).unwrap();
    assert!(EditList::open(tmp.path(), RATE).is_err());
}

fn total_len(plan: &TrackPlan) -> u64 {
    plan.pieces.iter().map(Piece::frames).sum()
}

#[test]
fn export_plan_for_a_whole_take_and_for_parts() {
    let tmp = Tmp::new("plan");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "edit",
        &[
            cut(100, 200),
            Op::Split {
                at: 400,
                name: "Setup".into(),
            },
            // A part boundary inside a cut moves to the end of the cut.
            Op::Split {
                at: 650,
                name: "Middle".into(),
            },
            cut(600, 700),
            Op::Silence {
                track: "B".into(),
                from: 300,
                to: 350,
                fill: SilenceFill::RoomTone,
            },
        ],
    );
    let total = 1000;
    let plan = e.plan_take(total, &["A", "B"]);
    assert_eq!(plan.frames, 800);
    let a = &plan.tracks[0];
    assert_eq!(
        a.pieces,
        vec![
            Piece::Source {
                out_at: 0,
                from: 0,
                frames: 100
            },
            Piece::Source {
                out_at: 100,
                from: 200,
                frames: 400
            },
            Piece::Source {
                out_at: 500,
                from: 700,
                frames: 300
            },
        ]
    );
    let b = &plan.tracks[1];
    assert_eq!(total_len(b), 800);
    assert!(b.pieces.iter().any(|p| matches!(
        p,
        Piece::Silence {
            out_at: 200,
            frames: 50,
            fill: SilenceFill::RoomTone
        }
    )));

    let parts = e.plan_parts(total, &["A"]);
    assert_eq!(
        parts
            .iter()
            .map(|p| (p.name.as_str(), p.src_from, p.frames))
            .collect::<Vec<_>>(),
        vec![("", 0, 300), ("Setup", 400, 200), ("Middle", 700, 300)]
    );
    assert_eq!(parts.iter().map(|p| p.frames).sum::<u64>(), plan.frames);
    // Each part's pieces start at output frame 0 of that part.
    assert_eq!(
        parts[2].tracks[0].pieces,
        vec![Piece::Source {
            out_at: 0,
            from: 700,
            frames: 300
        }]
    );
}

#[test]
fn export_plan_with_nudge_pads_and_trims() {
    let tmp = Tmp::new("nudge");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "nudge",
        &[
            Op::Nudge {
                track: "late".into(),
                samples: 30,
            },
            Op::Nudge {
                track: "early".into(),
                samples: -30,
            },
        ],
    );
    let plan = e.plan_take(100, &["plain", "late", "early"]);
    assert_eq!(
        plan.tracks[0].pieces,
        vec![Piece::Source {
            out_at: 0,
            from: 0,
            frames: 100
        }]
    );
    assert_eq!(
        plan.tracks[1].pieces,
        vec![
            Piece::Silence {
                out_at: 0,
                frames: 30,
                fill: SilenceFill::Digital
            },
            Piece::Source {
                out_at: 30,
                from: 0,
                frames: 70
            },
        ]
    );
    assert_eq!(
        plan.tracks[2].pieces,
        vec![
            Piece::Source {
                out_at: 0,
                from: 30,
                frames: 70
            },
            Piece::Silence {
                out_at: 70,
                frames: 30,
                fill: SilenceFill::Digital
            },
        ]
    );
    // Setting 0 removes the nudge.
    apply(
        &mut e,
        Caller::User,
        "reset",
        &[Op::Nudge {
            track: "late".into(),
            samples: 0,
        }],
    );
    assert_eq!(e.state().nudges.len(), 1);
}

#[test]
fn a_part_entirely_inside_a_cut_disappears() {
    let tmp = Tmp::new("hidden-part");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "x",
        &[
            Op::Split {
                at: 200,
                name: "gone".into(),
            },
            Op::Split {
                at: 300,
                name: "next".into(),
            },
            cut(150, 300),
        ],
    );
    let parts = e.plan_parts(500, &["A"]);
    // "gone" starts inside the cut, so it moves to 300, where "next" starts: one part.
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1].src_from, 300);
    assert_eq!(
        parts[1].name, "gone",
        "the first of two boundaries on one spot keeps its name"
    );
    // Whole-take plan ignores the parts.
    assert_eq!(e.plan_take(500, &["A"]).frames, 350);
}

#[test]
fn revert_agent_since_reverts_assistant_steps_as_one_undoable_step() {
    let tmp = Tmp::new("revert-agent");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "user 1", &[cut(10, 20)]);
    let a1 = apply(&mut e, Caller::Agent, "agent 1", &[cut(100, 200)]);
    let before_step_3 = e.state().clone();

    let a2 = apply(
        &mut e,
        Caller::Agent,
        "agent 2",
        &[
            cut(300, 400),
            Op::Silence {
                track: "TX1".into(),
                from: 500,
                to: 600,
                fill: SilenceFill::RoomTone,
            },
            Op::Nudge {
                track: "TX1".into(),
                samples: 48,
            },
            Op::Split {
                at: 1000,
                name: "Part".into(),
            },
        ],
    );
    apply(&mut e, Caller::Agent, "agent 3", &[cut(1200, 1300)]);
    let with_all_agent = e.state().clone();

    assert!(e.can_revert_agent_since(a2.step));
    assert!(e.can_revert_agent_since(a1.step));
    assert!(!e.can_revert_agent_since(a2.step + 99));

    // Expect version mismatch is rejected without changing anything.
    assert!(matches!(
        e.revert_agent_since(a2.step, Some(a2.version), now()),
        Err(Error::VersionMismatch { .. })
    ));
    assert_eq!(e.state(), &with_all_agent);

    let rev = e
        .revert_agent_since(a2.step, Some(e.version()), now())
        .unwrap();
    assert_eq!(rev.by, Caller::User);
    assert!(rev.label.contains(&a2.step.to_string()));
    assert_eq!(
        e.state(),
        &before_step_3,
        "step 2 (agent 1) and step 1 kept"
    );

    // Undo and redo the revert step, including across reload.
    e.undo(None).unwrap();
    assert_eq!(e.state(), &with_all_agent);
    let mut reloaded = EditList::open(tmp.path(), RATE).unwrap();
    reloaded.redo(None).unwrap();
    assert_eq!(reloaded.state(), &before_step_3);

    // The revert step itself is authored by User, so reverting again finds no new agent steps >= rev.step.
    assert!(!reloaded.can_revert_agent_since(rev.step));
    assert!(reloaded.revert_agent_since(rev.step, None, now()).is_err());
}

#[test]
fn revert_agent_since_preserves_interleaved_user_edits_and_handles_split_cuts() {
    let tmp = Tmp::new("revert-interleaved");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "user cut", &[cut(10, 50)]);
    let s2 = apply(
        &mut e,
        Caller::Agent,
        "agent big cut",
        &[
            cut(100, 500),
            Op::Nudge {
                track: "TX1".into(),
                samples: 15,
            },
        ],
    );
    // User splits the agent's cut with RestoreRange, nudges TX1 themselves, and adds a user part.
    apply(
        &mut e,
        Caller::User,
        "user edits",
        &[
            Op::RestoreRange { from: 200, to: 300 },
            Op::Nudge {
                track: "TX1".into(),
                samples: 30,
            },
            Op::Split {
                at: 700,
                name: "UserPart".into(),
            },
        ],
    );
    // Agent then restores the user's original cut c1 and adds a silence.
    apply(
        &mut e,
        Caller::Agent,
        "agent restores user cut",
        &[
            Op::Restore { id: "c1".into() },
            Op::Silence {
                track: "TX2".into(),
                from: 800,
                to: 900,
                fill: SilenceFill::Digital,
            },
        ],
    );

    let before_revert = e.state().clone();
    e.revert_agent_since(s2.step, None, now()).unwrap();

    // User's original cut c1 is back, both split fragments of the agent cut (100..200, 300..500)
    // are gone, user's nudge (30) and user's part (700) are preserved, and agent silence is gone.
    assert_eq!(e.cut_union(), vec![10..50]);
    assert_eq!(
        e.state().nudges,
        vec![Nudge {
            track: "TX1".into(),
            samples: 30
        }]
    );
    assert_eq!(
        e.state().parts,
        vec![Part {
            at: 700,
            name: "UserPart".into(),
            plays_at: None,
        }]
    );
    assert!(e.state().silences.is_empty());

    // Undoing the revert restores the exact pre-revert state.
    e.undo(None).unwrap();
    assert_eq!(e.state(), &before_revert);
}

#[test]
fn revert_agent_since_ignores_undone_agent_steps() {
    let tmp = Tmp::new("revert-undone");
    let mut e = EditList::new(tmp.path(), RATE);
    apply(&mut e, Caller::User, "user", &[cut(10, 20)]);
    let a = apply(&mut e, Caller::Agent, "agent", &[cut(100, 200)]);
    e.undo(None).unwrap();
    assert!(!e.can_revert_agent_since(a.step));
    assert!(e.revert_agent_since(a.step, None, now()).is_err());
}

// ----- Properties -----

fn arb_ops(total: u64) -> impl Strategy<Value = Vec<Op>> {
    let one = prop_oneof![
        (0..total, 1..total / 4).prop_map(move |(a, l)| Op::Cut {
            from: a,
            to: (a + l).min(total + total / 4),
            why: "you".into()
        }),
        (0..total, 1..total / 4, prop::sample::select(vec!["A", "B"])).prop_map(
            move |(a, l, t)| Op::Silence {
                track: t.into(),
                from: a,
                to: a + l,
                fill: SilenceFill::Digital
            }
        ),
        (prop::sample::select(vec!["A", "B"]), -50i64..50).prop_map(|(t, n)| Op::Nudge {
            track: t.into(),
            samples: n
        }),
        (0..total).prop_map(|at| Op::Split {
            at,
            name: format!("p{at}")
        }),
    ];
    prop::collection::vec(one, 1..12)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn edited_length_is_source_length_minus_the_union_of_cuts(
        total in 1000u64..100_000,
        ranges in prop::collection::vec((0u64..120_000, 1u64..30_000), 0..20),
    ) {
        let tmp = Tmp::new(&format!("prop-len-{}", total));
        let mut e = EditList::new(tmp.path(), RATE);
        let ops: Vec<Op> = ranges.iter().map(|&(a, l)| cut(a, a + l)).collect();
        if !ops.is_empty() {
            e.apply(Caller::User, "cuts", &ops, None, now()).unwrap();
        }
        // Brute force: mark every frame.
        let mut cutmask = vec![false; total as usize];
        for &(a, l) in &ranges {
            for t in a..(a + l).min(total) {
                cutmask[t as usize] = true;
            }
        }
        let kept = cutmask.iter().filter(|c| !**c).count() as u64;
        prop_assert_eq!(e.edited_len(total), kept);
        let u: u64 = union_ranges(ranges.iter().map(|&(a, l)| a..(a + l).min(total)).collect())
            .iter().map(|r| r.end - r.start).sum();
        prop_assert_eq!(e.edited_len(total), total - u);
        // out(t) is the number of kept frames before t, and source_at inverts it.
        let mut run = 0;
        for t in (0..total).step_by(97) {
            let before = cutmask[..t as usize].iter().filter(|c| !**c).count() as u64;
            prop_assert_eq!(e.out(t), before);
            run += 1;
            if !cutmask[t as usize] {
                prop_assert_eq!(e.source_at(e.out(t)), t);
            }
        }
        prop_assert!(run > 0);
        // out is non-decreasing and moves by at most 1 per frame.
        let mut last = 0;
        for t in 0..total.min(3000) {
            let o = e.out(t);
            prop_assert!(o >= last && o - last <= 1);
            last = o;
        }
    }

    #[test]
    fn plans_cover_exactly_the_edited_length(
        ops in arb_ops(20_000),
    ) {
        let total = 20_000u64;
        let tmp = Tmp::new("prop-plan");
        let mut e = EditList::new(tmp.path(), RATE);
        let _ = e.apply(Caller::User, "x", &ops, None, now());
        let plan = e.plan_take(total, &["A", "B", "C"]);
        prop_assert_eq!(plan.frames, e.edited_len(total));
        for t in &plan.tracks {
            prop_assert_eq!(total_len(t), plan.frames);
            let mut at = 0;
            for p in &t.pieces {
                prop_assert_eq!(p.out_at(), at);
                at += p.frames();
                prop_assert!(p.frames() > 0);
                if let Piece::Source { from, frames, .. } = p {
                    prop_assert!(from + frames <= total);
                }
            }
        }
        let parts = e.plan_parts(total, &["A", "B"]);
        prop_assert_eq!(parts.iter().map(|p| p.frames).sum::<u64>(), plan.frames);
        for p in &parts {
            for t in &p.tracks {
                prop_assert_eq!(total_len(t), p.frames);
            }
        }
    }

    #[test]
    fn undo_all_then_redo_all_gives_the_same_states_and_survives_reload(
        batches in prop::collection::vec(arb_ops(20_000), 1..8),
        reload_at in 0usize..8,
    ) {
        let tmp = Tmp::new("prop-undo");
        let mut e = EditList::new(tmp.path(), RATE);
        let mut states = vec![e.state().clone()];
        for (i, ops) in batches.iter().enumerate() {
            let by = if i % 2 == 0 { Caller::User } else { Caller::Agent };
            if e.apply(by, &format!("step {i}"), ops, None, now()).is_ok() {
                states.push(e.state().clone());
            }
        }
        let n = states.len() - 1;
        // Undo all of them, one by one, checking each state; reload part of the way.
        for k in (0..n).rev() {
            if k == reload_at.min(n) {
                e = EditList::open(tmp.path(), RATE).unwrap();
            }
            e.undo(None).unwrap();
            prop_assert_eq!(e.state(), &states[k]);
        }
        prop_assert!(!e.can_undo());
        e = EditList::open(tmp.path(), RATE).unwrap();
        for state in states.iter().skip(1) {
            e.redo(None).unwrap();
            prop_assert_eq!(e.state(), state);
        }
        prop_assert!(!e.can_redo());
        // The saved file after all that reads back to the same list.
        let again = EditList::open(tmp.path(), RATE).unwrap();
        prop_assert_eq!(again.state(), e.state());
        prop_assert_eq!(again.history(), e.history());
    }
}

// ---- chapter retakes (`Part::plays_at`) ----------------------------------------------------

/// Three chapters at 0, 1000 and 2000 in a take of 3000 frames, then chapter 2 read again at the
/// end (3000..4000) and the first reading cut: chapter 2 plays between 1 and 3.
fn retaken() -> (Tmp, EditList) {
    let tmp = Tmp::new(&format!("retake-{:?}", std::thread::current().id()));
    let mut e = EditList::new(tmp.path(), RATE);
    apply(
        &mut e,
        Caller::User,
        "chapters",
        &[
            Op::Split {
                at: 0,
                name: "One".into(),
            },
            Op::Split {
                at: 1000,
                name: "Two".into(),
            },
            Op::Split {
                at: 2000,
                name: "Three".into(),
            },
        ],
    );
    apply(
        &mut e,
        Caller::User,
        "Retake chapter 2",
        &[Op::SplitRetake {
            at: 3000,
            name: "Two".into(),
            plays_at: 1000,
        }],
    );
    apply(
        &mut e,
        Caller::User,
        "Use the new reading",
        &[Op::Cut {
            from: 1000,
            to: 2000,
            why: CHAPTER_RETAKE_WHY.into(),
        }],
    );
    (tmp, e)
}

#[test]
fn a_chapter_retake_plays_in_its_chapter() {
    let (_tmp, e) = retaken();
    let total = 4000;
    let s = e.state();
    assert!(s.reordered());
    assert_eq!(
        s.kept_in_order(total),
        vec![0..1000, 3000..4000, 2000..3000],
        "chapter 2's retake plays before chapter 3 although it was recorded last"
    );
    let chapters = s.chapters(total);
    let names: Vec<&str> = chapters.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["One", "Two", "Three"]);
    assert_eq!(chapters[1].readings, vec![1000..2000, 3000..4000]);
    // Edited time follows the play order; source and out are inverses on kept time.
    assert_eq!(s.out_in_take(0, total), 0);
    assert_eq!(s.out_in_take(3000, total), 1000);
    assert_eq!(s.out_in_take(3500, total), 1500);
    assert_eq!(s.out_in_take(2000, total), 2000);
    assert_eq!(s.out_in_take(total, total), 3000);
    for o in [0u64, 999, 1000, 1999, 2000, 2999] {
        assert_eq!(
            s.out_in_take(s.source_in_take(o, total), total),
            o,
            "o = {o}"
        );
    }
    assert_eq!(s.source_in_take(1000, total), 3000);
    assert_eq!(s.source_in_take(2000, total), 2000);
    // The whole take plays in that order too.
    let plan = s.plan_take(total, &["Mix"]);
    assert_eq!(plan.frames, 3000);
    let froms: Vec<(u64, u64)> = plan.tracks[0]
        .pieces
        .iter()
        .map(|p| match p {
            Piece::Source { from, frames, .. } => (*from, *frames),
            Piece::Silence { .. } => panic!("no silence here"),
        })
        .collect();
    assert_eq!(froms, vec![(0, 1000), (3000, 1000), (2000, 1000)]);
}

#[test]
fn one_file_per_chapter_after_a_retake_is_in_chapter_order() {
    let (_tmp, e) = retaken();
    let parts = e.plan_parts(4000, &["Mix"]);
    let got: Vec<(&str, u64, u64)> = parts
        .iter()
        .map(|p| (p.name.as_str(), p.src_from, p.frames))
        .collect();
    assert_eq!(
        got,
        vec![("One", 0, 1000), ("Two", 3000, 1000), ("Three", 2000, 1000)]
    );
}

#[test]
fn undoing_the_choice_brings_the_first_reading_back_in_place() {
    let (_tmp, mut e) = retaken();
    e.undo(None).unwrap();
    let s = e.state();
    assert_eq!(
        s.kept_in_order(4000),
        vec![0..1000, 1000..2000, 3000..4000, 2000..3000],
        "both readings of chapter 2, the first one first, still before chapter 3"
    );
    assert_eq!(s.chapters(4000)[1].readings, vec![1000..2000, 3000..4000]);
    // Undoing the retake boundary too gives the plain raw order again.
    e.undo(None).unwrap();
    assert!(!e.state().reordered());
    assert_eq!(e.state().kept_in_order(4000), vec![0..4000]);
}

#[test]
fn a_retake_survives_a_reload_and_a_bad_one_is_refused() {
    let (tmp, mut e) = retaken();
    let again = EditList::open(tmp.path(), RATE).unwrap();
    assert_eq!(again.state(), e.state());
    let bad = e.apply(
        Caller::User,
        "bad",
        &[Op::SplitRetake {
            at: 500,
            name: "x".into(),
            plays_at: 600,
        }],
        None,
        now(),
    );
    assert!(bad.is_err(), "a retake plays where an earlier part plays");
}

#[test]
fn a_retake_of_a_removed_boundary_plays_with_the_part_that_holds_it() {
    let (_tmp, mut e) = retaken();
    apply(
        &mut e,
        Caller::User,
        "remove",
        &[Op::RemovePart { at: 1000 }],
    );
    let s = e.state();
    let chapters = s.chapters(4000);
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].readings, vec![0..2000, 3000..4000]);
}
