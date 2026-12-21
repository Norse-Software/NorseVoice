use nv_record::{Caller, CivilTime, EditList, Op, Piece};
use nv_script::{
    AdvanceReason, DEFAULT_RELINK_THRESHOLD, DEFAULT_WPM, LineId, LineTakeStatus, MAX_WPM, MIN_WPM,
    MissingReason, ParseOptions, PauseKind, Prompter, PrompterConfig, PrompterEvent, PrompterMode,
    PrompterWaitState, RETAKE_CUT_WHY, RelinkKind, SpeechEnvelopeSample, TakeStore, parse,
    parse_markdown, parse_text, text_similarity,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nv-script-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ten_word_line_script() -> nv_script::Script {
    parse_text(
        "One two three four five six seven eight nine ten.\n\
         Alpha bravo charlie delta echo foxtrot golf hotel india juliet.\n",
    )
}

fn fixed_time() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 10,
        minute: 15,
        second: 30,
    }
}

#[test]
fn follow_voice_ignores_short_false_triggers_under_100ms() {
    let script = ten_word_line_script();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    // 90 ms burst (< 100 ms onset hold) must not activate VAD or advance words.
    for _ in 0..9 {
        let events = prompter.step(SpeechEnvelopeSample::from_prob(0.95), 10);
        assert!(events.is_empty(), "unexpected events: {events:?}");
    }
    assert!(!prompter.is_voice_active());
    assert_eq!(prompter.current_word_index(), 0);

    // Level spike +15 dB above -60 dBFS for 80 ms (< 100 ms) also ignored after silence reset.
    prompter.step(SpeechEnvelopeSample::silent(), 50);
    for _ in 0..8 {
        prompter.step(SpeechEnvelopeSample::from_level_db(-45.0, Some(-60.0)), 10);
    }
    assert!(!prompter.is_voice_active());
    assert_eq!(prompter.current_word_index(), 0);

    // 20 ms more (+15 dB) reaches 100 ms onset hold -> VAD activates.
    let events = prompter.step(SpeechEnvelopeSample::from_level_db(-45.0, Some(-60.0)), 20);
    assert!(prompter.is_voice_active());
    assert!(events.contains(&PrompterEvent::VadChanged { active: true }));
}

#[test]
fn follow_voice_never_advances_while_speaking_and_switches_at_450ms_silence_when_80pct() {
    let script = ten_word_line_script();
    let line0_id = script.lines[0].id.clone();
    let line1_id = script.lines[1].id.clone();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    // 100 ms onset + 3200 ms speaking at 150 WPM = 8.0 words (80% of 10 words).
    let mut events = prompter.step(SpeechEnvelopeSample::speaking(), 100);
    assert!(events.contains(&PrompterEvent::VadChanged { active: true }));
    events = prompter.step(SpeechEnvelopeSample::speaking(), 3200);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);
    assert!(prompter.snapshot().word_progress_fraction >= 0.8);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PrompterEvent::LineAdvanced { .. }))
    );

    // 200 ms brief consonant gap keeps VAD on (hangover = 250 ms) and never advances.
    prompter.step(SpeechEnvelopeSample::silent(), 200);
    assert!(prompter.is_voice_active());
    assert_eq!(prompter.current_line().unwrap().id, line0_id);

    // Speak 100 ms more, then stop for 440 ms: still on line 0!
    prompter.step(SpeechEnvelopeSample::speaking(), 100);
    let silent_440 = prompter.step(SpeechEnvelopeSample::silent(), 440);
    assert!(!prompter.is_voice_active());
    assert_eq!(prompter.snapshot().silence_ms, 440);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);
    assert!(
        !silent_440
            .iter()
            .any(|e| matches!(e, PrompterEvent::LineAdvanced { .. }))
    );

    // 10 ms more reaches 450 ms silence at >= 80% -> advances to line 1.
    let advance_events = prompter.step(SpeechEnvelopeSample::silent(), 10);
    assert_eq!(prompter.current_line().unwrap().id, line1_id);
    assert!(advance_events.contains(&PrompterEvent::LineAdvanced {
        from: line0_id,
        to: line1_id,
        reason: AdvanceReason::VoiceSilence,
    }));
}

#[test]
fn follow_voice_waits_at_3s_silence_on_50pct_and_shows_hint_at_4s() {
    let script = ten_word_line_script();
    let line0_id = script.lines[0].id.clone();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    // 100 ms onset + 2000 ms speaking at 150 WPM = 5.0 words (50% of 10).
    prompter.step(SpeechEnvelopeSample::speaking(), 100);
    prompter.step(SpeechEnvelopeSample::speaking(), 2000);
    assert!((prompter.snapshot().word_progress_fraction - 0.5).abs() < 1e-6);

    // 3000 ms silence: still waiting on line 0, no hint yet (< 4000 ms).
    let events_3s = prompter.step(SpeechEnvelopeSample::silent(), 3000);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);
    assert!(!prompter.suggest_press_space());
    assert!(!events_3s.contains(&PrompterEvent::PressSpaceHintShown));

    // +1000 ms reaches 4000 ms -> hint appears, still waiting without advancing.
    let events_4s = prompter.step(SpeechEnvelopeSample::silent(), 1000);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);
    assert!(prompter.suggest_press_space());
    assert!(events_4s.contains(&PrompterEvent::PressSpaceHintShown));

    // Resuming speech clears the hint.
    prompter.step(SpeechEnvelopeSample::speaking(), 100);
    assert!(!prompter.suggest_press_space());
}

#[test]
fn follow_voice_overrun_advances_after_1500ms_past_last_word() {
    let script = ten_word_line_script();
    let line0_id = script.lines[0].id.clone();
    let line1_id = script.lines[1].id.clone();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    // 100 ms onset + 4000 ms speaking = 10/10 words, 0 ms overrun.
    prompter.step(SpeechEnvelopeSample::speaking(), 100);
    prompter.step(SpeechEnvelopeSample::speaking(), 4000);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);

    // 1500 ms continuous speaking past 100%: still on line 0 (requires > 1.5 s).
    prompter.step(SpeechEnvelopeSample::speaking(), 1500);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);

    // +10 ms (> 1500 ms overrun) forces advance.
    let events = prompter.step(SpeechEnvelopeSample::speaking(), 10);
    assert_eq!(prompter.current_line().unwrap().id, line1_id);
    assert!(events.contains(&PrompterEvent::LineAdvanced {
        from: line0_id,
        to: line1_id,
        reason: AdvanceReason::VoiceOverrun,
    }));
}

#[test]
fn follow_voice_learns_wpm_via_ema_and_clamps_to_bounds() {
    let script = ten_word_line_script();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );
    assert_eq!(prompter.current_wpm(), DEFAULT_WPM);

    // Read 10 words fast (100 ms onset + 3200 ms speaking + 450 ms silence -> 3450 ms active
    // speaking including 250 ms hangover => ~173.9 WPM).
    prompter.step(SpeechEnvelopeSample::speaking(), 100);
    prompter.step(SpeechEnvelopeSample::speaking(), 3200);
    let events = prompter.step(SpeechEnvelopeSample::silent(), 450);

    assert!(prompter.current_wpm() > DEFAULT_WPM);
    assert!(prompter.current_wpm() <= MAX_WPM);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PrompterEvent::LearnedWpmUpdated { .. }))
    );

    // Early manual skip (< 80% words) must not distort learned WPM.
    let before_skip = prompter.current_wpm();
    prompter.step(SpeechEnvelopeSample::speaking(), 200);
    prompter.next_line();
    assert_eq!(prompter.current_wpm(), before_skip);
}

#[test]
fn manual_pause_marker_waits_for_space_in_follow_voice_and_fixed_speed() {
    let script = parse_markdown(
        "One two three four five.\n\
         [pause]\n\
         Six seven eight nine ten.\n",
    );
    let line0_id = script.lines[0].id.clone();
    let line1_id = script.lines[1].id.clone();

    // FollowVoice stops at [pause] after finishing line 0.
    let mut fv = Prompter::new(
        script.clone(),
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );
    fv.step(SpeechEnvelopeSample::speaking(), 100);
    fv.step(SpeechEnvelopeSample::speaking(), 2000);
    let events = fv.step(SpeechEnvelopeSample::silent(), 450);
    assert_eq!(
        fv.wait_state(),
        PrompterWaitState::ManualPauseMarker {
            kind: PauseKind::Manual
        }
    );
    assert!(events.contains(&PrompterEvent::PausedAtMarker {
        kind: PauseKind::Manual,
        after_line: Some(line0_id.clone()),
    }));

    // Additional speaking or silence does not bypass [pause].
    fv.step(SpeechEnvelopeSample::speaking(), 3000);
    fv.step(SpeechEnvelopeSample::silent(), 2000);
    assert_eq!(fv.current_line().unwrap().id, line0_id);

    // Manual Space (`next_line` / `confirm_pause`) advances to line 1.
    let confirm_events = fv.confirm_pause();
    assert_eq!(fv.wait_state(), PrompterWaitState::Reading);
    assert_eq!(fv.current_line().unwrap().id, line1_id);
    assert!(confirm_events.contains(&PrompterEvent::LineAdvanced {
        from: line0_id.clone(),
        to: line1_id.clone(),
        reason: AdvanceReason::Manual,
    }));

    // FixedSpeed also stops at [pause] and waits for manual Space.
    let mut fs_prompter = Prompter::new(
        script,
        PrompterConfig::default()
            .with_mode(PrompterMode::FixedSpeed)
            .with_fixed_wpm(150),
    );
    fs_prompter.tick(3000);
    assert_eq!(
        fs_prompter.wait_state(),
        PrompterWaitState::ManualPauseMarker {
            kind: PauseKind::Manual
        }
    );
    fs_prompter.next_line();
    assert_eq!(fs_prompter.current_line().unwrap().id, line1_id);
}

#[test]
fn recording_pause_and_manual_hold_freeze_auto_progression_but_allow_manual_nav() {
    let script = ten_word_line_script();
    let line0_id = script.lines[0].id.clone();
    let line1_id = script.lines[1].id.clone();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    prompter.set_recording_paused(true);
    let ev = prompter.step(SpeechEnvelopeSample::speaking(), 5000);
    assert!(ev.is_empty());
    assert_eq!(prompter.current_word_index(), 0);
    assert_eq!(prompter.current_line().unwrap().id, line0_id);

    // Page Down / Page Up (`next_line` / `prev_line`) still move while paused (§7.4).
    prompter.next_line();
    assert_eq!(prompter.current_line().unwrap().id, line1_id);
    prompter.prev_line();
    assert_eq!(prompter.current_line().unwrap().id, line0_id);

    prompter.set_recording_paused(false);
    prompter.set_manual_hold(true);
    assert!(
        prompter
            .step(SpeechEnvelopeSample::speaking(), 2000)
            .is_empty()
    );
    assert_eq!(prompter.current_word_index(), 0);
}

#[test]
fn fixed_speed_honors_timed_and_breath_pauses_and_end_of_script() {
    let script = parse_text("One two three. // Four five six. [pause 2s] Seven eight nine.\n");
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default()
            .with_mode(PrompterMode::FixedSpeed)
            .with_fixed_wpm(180),
    );

    assert_eq!(prompter.increase_speed(), 190);
    assert_eq!(prompter.increase_speed(), 200);
    assert_eq!(prompter.increase_speed(), 210);
    assert_eq!(prompter.increase_speed(), MAX_WPM);
    assert_eq!(prompter.increase_speed(), MAX_WPM);
    prompter.set_fixed_wpm(180);
    assert_eq!(prompter.decrease_speed(), 170);
    prompter.set_fixed_wpm(50);
    assert_eq!(prompter.current_wpm(), MIN_WPM);

    // At 180 WPM (3 words/sec): 3 words = 1000 ms, then 500 ms breath pause (`//`).
    prompter.set_fixed_wpm(180);
    prompter.tick(1000);
    assert_eq!(
        prompter.wait_state(),
        PrompterWaitState::TimedPause {
            kind: PauseKind::Breath,
            remaining_ms: 500
        }
    );
    prompter.tick(500);
    assert_eq!(prompter.current_line().unwrap().index, 1);

    // Line 1 (3 words = 1000 ms) + [pause 2s] (2000 ms).
    prompter.tick(1500);
    assert!(matches!(
        prompter.wait_state(),
        PrompterWaitState::TimedPause {
            kind: PauseKind::Timed { duration_ms: 2000 },
            remaining_ms: 1500
        }
    ));
    prompter.tick(1500);
    assert_eq!(prompter.current_line().unwrap().index, 2);

    // Line 2 (3 words = 1000 ms) -> EndOfScript with auto-pause request.
    let end_events = prompter.tick(1000);
    assert!(prompter.is_end_of_script());
    assert!(end_events.contains(&PrompterEvent::EndOfScript {
        should_auto_pause: true
    }));
}

#[test]
fn step_granularity_10ms_vs_bulk_produces_same_progression() {
    let script = ten_word_line_script();
    let cfg = PrompterConfig::default().with_mode(PrompterMode::FollowVoice);
    let mut step10 = Prompter::new(script.clone(), cfg);
    let mut bulk = Prompter::new(script, cfg);

    for _ in 0..350 {
        step10.step(SpeechEnvelopeSample::speaking(), 10);
    }
    bulk.step(SpeechEnvelopeSample::speaking(), 3500);

    assert_eq!(step10.current_word_index(), bulk.current_word_index());
    assert_eq!(step10.is_voice_active(), bulk.is_voice_active());
    assert_eq!(
        step10.current_line().map(|l| &l.id),
        bulk.current_line().map(|l| &l.id)
    );
}

#[test]
fn manual_mode_stops_at_last_word_and_empty_script_never_panics() {
    let script = ten_word_line_script();
    let mut prompter = Prompter::new(script, PrompterConfig::default());
    prompter.tick(20_000);
    assert_eq!(prompter.current_line().unwrap().index, 0);
    assert_eq!(prompter.current_word_index(), 9);
    prompter.next_line();
    assert_eq!(prompter.current_line().unwrap().index, 1);

    let mut empty = Prompter::new(
        parse("", ParseOptions::plain_text()),
        PrompterConfig::default(),
    );
    assert!(empty.is_end_of_script());
    assert!(
        empty
            .step(SpeechEnvelopeSample::speaking(), 1000)
            .is_empty()
    );
    assert!(empty.next_line().is_empty());
    assert_eq!(empty.prev_line(), None);
}

#[test]
fn takes_selection_produces_edit_ops_and_single_undo_step_in_edit_list() {
    let dir = TempDir::new("takes-edits");
    let script = parse_text("Line one here.\nLine two here.\n");
    let line1 = &script.lines[0];
    let mut store = TakeStore::new();

    // Record 3 takes for line 1; last take (3) is selected by default (D17.29).
    assert_eq!(
        store.record_take_for_line(line1, 1000, 3000, Some("2026-12-13T10:00:01".into())),
        1
    );
    assert_eq!(
        store.record_take_for_line(line1, 3000, 5500, Some("2026-12-13T10:00:05".into())),
        2
    );
    assert_eq!(
        store.record_take_for_line(line1, 5500, 8000, Some("2026-12-13T10:00:09".into())),
        3
    );
    assert_eq!(
        store
            .get(&line1.id)
            .unwrap()
            .selected_take()
            .unwrap()
            .take_number,
        3
    );

    // Choose take 2 of 3 (S14): cuts take 1 and take 3 in ONE undo step.
    let mut edits = EditList::new(&dir.0, 48_000);
    let plan2 = store
        .select_take_and_plan(&line1.id, 2, Some(line1.number()), Some(edits.state()))
        .expect("plan take 2");
    assert_eq!(
        plan2.ops,
        vec![
            Op::Cut {
                from: 1000,
                to: 3000,
                why: RETAKE_CUT_WHY.to_string(),
            },
            Op::Cut {
                from: 5500,
                to: 8000,
                why: RETAKE_CUT_WHY.to_string(),
            },
        ]
    );
    edits
        .apply(Caller::User, &plan2.label, &plan2.ops, None, fixed_time())
        .expect("apply take 2");
    assert_eq!(edits.history().len(), 1);
    assert_eq!(edits.edited_len(8000), 3500); // 1000 lead-in + 2500 take 2

    let chosen = store.get(&line1.id).unwrap().selected_take().unwrap();
    assert_eq!(chosen.accessible_label(1, 3), "Line 1, take 2 of 3, chosen");

    // Preserve an unrelated "pace" cut inside take 1 when switching to take 1.
    edits
        .apply(
            Caller::Agent,
            "Tighten pause",
            &[Op::Cut {
                from: 1200,
                to: 1400,
                why: "pace".into(),
            }],
            None,
            fixed_time(),
        )
        .expect("apply pace cut");

    let plan1 = store
        .select_take_and_plan(&line1.id, 1, Some(line1.number()), Some(edits.state()))
        .expect("plan take 1");
    // Restores take 1's retake cut (without clobbering the pace cut) and cuts take 2; take 3 is already cut!
    assert_eq!(
        plan1.ops,
        vec![
            Op::Restore {
                id: "c1".to_string()
            },
            Op::Cut {
                from: 3000,
                to: 5500,
                why: RETAKE_CUT_WHY.to_string(),
            },
        ]
    );
    edits
        .apply(Caller::User, &plan1.label, &plan1.ops, None, fixed_time())
        .expect("apply take 1");

    let take_plan = edits.plan_take(8000, &["mix"]);
    // Audible audio: [0..1200), [1400..3000).
    let sources: Vec<(u64, u64)> = take_plan.tracks[0]
        .pieces
        .iter()
        .filter_map(|p| match p {
            Piece::Source { from, frames, .. } => Some((*from, *from + *frames)),
            _ => None,
        })
        .collect();
    assert_eq!(sources, vec![(0, 1200), (1400, 3000)]);

    // Undoing returns cleanly to take 2 active (take 1 and take 3 cut).
    edits.undo(None).expect("undo");
    assert!(!edits.is_cut(3500));
    assert!(edits.is_cut(1500));
    assert!(edits.is_cut(6000));
}

#[test]
fn missing_lines_queue_detects_none_rejected_and_empty_and_feeds_prompter() {
    let script = parse_text("Line zero.\nLine one.\nLine two.\nLine three.\n");
    let mut store = TakeStore::new();

    // Line 0: valid take.
    store.record_take_for_line(&script.lines[0], 0, 1000, None);
    // Line 1: no takes.
    // Line 2: take recorded then rejected.
    let t = store.record_take_for_line(&script.lines[2], 1000, 2000, None);
    store
        .set_take_status(&script.lines[2].id, t, LineTakeStatus::Rejected)
        .unwrap();
    // Line 3: empty take (from == to).
    store.record_take_for_line(&script.lines[3], 2000, 2000, None);

    // Selecting rejected/empty takes fails safely.
    assert!(store.select_take(&script.lines[2].id, t).is_err());
    assert!(store.select_take(&script.lines[3].id, 1).is_err());

    let missing = store.missing_lines(&script);
    assert_eq!(missing.len(), 3);
    assert_eq!(missing.line_indices(), vec![1, 2, 3]);
    assert_eq!(missing.lines[0].reason, MissingReason::NoTakes);
    assert_eq!(missing.lines[1].reason, MissingReason::AllRejected);
    assert_eq!(missing.lines[1].previous_attempts, 1);
    assert_eq!(missing.lines[2].reason, MissingReason::AllEmpty);

    // Targeted "Record missing lines" prompter skips line 0 and runs 1 -> 2 -> 3.
    let mut prompter = Prompter::with_line_queue(
        script.clone(),
        missing.line_indices(),
        PrompterConfig::default().with_mode(PrompterMode::Manual),
    );
    assert_eq!(prompter.current_line().unwrap().index, 1);
    prompter.next_line();
    assert_eq!(prompter.current_line().unwrap().index, 2);
    prompter.next_line();
    assert_eq!(prompter.current_line().unwrap().index, 3);
    let end = prompter.next_line();
    assert!(prompter.is_end_of_script());
    assert!(end.contains(&PrompterEvent::EndOfScript {
        should_auto_pause: true
    }));
}

#[test]
fn relinks_takes_after_script_edit_by_similarity_and_tracks_orphans() {
    let old_script = parse_text(
        "Welcome back to the recording studio.\n\
         Today we test the PodMic USB on Linux.\n\
         This line will be removed completely.\n",
    );
    let mut store = TakeStore::new();
    for (idx, line) in old_script.lines.iter().enumerate() {
        let start = (idx as u64) * 1000;
        store.record_take_for_line(line, start, start + 900, None);
    }

    // Line 0 unchanged; Line 1 minor edit (> 0.8 similarity); Line 2 replaced completely.
    let new_script = parse_text(
        "Welcome back to the recording studio.\n\
         Today we test the PodMic USB mic on Linux.\n\
         Subscribe for weekly microphone reviews.\n",
    );
    assert!(
        text_similarity(&old_script.lines[1].text, &new_script.lines[1].text)
            > DEFAULT_RELINK_THRESHOLD
    );
    assert!(
        text_similarity(&old_script.lines[2].text, &new_script.lines[2].text)
            <= DEFAULT_RELINK_THRESHOLD
    );

    let report = store.relink_to_script(&new_script, Some(&old_script), DEFAULT_RELINK_THRESHOLD);
    assert_eq!(report.matched.len(), 2);
    assert_eq!(report.matched[0].kind, RelinkKind::ExactId);
    assert_eq!(report.matched[0].new_id, new_script.lines[0].id);
    assert_eq!(report.matched[1].kind, RelinkKind::Similarity);
    assert_eq!(report.matched[1].new_id, new_script.lines[1].id);
    assert!(report.matched[1].similarity > DEFAULT_RELINK_THRESHOLD);

    // Line 1 takes moved to the new LineId.
    assert!(
        store
            .get(&new_script.lines[1].id)
            .unwrap()
            .has_usable_take()
    );
    // Line 2 takes preserved as orphaned ("Not in the script any more"), and line 2 shows missing.
    assert_eq!(report.orphaned.len(), 1);
    assert_eq!(store.orphaned().len(), 1);
    assert_eq!(store.orphaned()[0].original_line_id, old_script.lines[2].id);
    assert_eq!(store.missing_lines(&new_script).line_indices(), vec![2]);

    // Roundtrip serde check on TakeStore and PrompterSnapshot.
    let json = serde_json::to_string(&store).expect("serialize TakeStore");
    let roundtrip: TakeStore = serde_json::from_str(&json).expect("deserialize TakeStore");
    assert_eq!(store, roundtrip);

    // Editing the script back restores the previously orphaned line from orphaned storage.
    let restored_report = store.relink_to_script(&old_script, None, DEFAULT_RELINK_THRESHOLD);
    assert!(store.orphaned().is_empty());
    assert!(
        restored_report
            .matched
            .iter()
            .any(|m| m.new_id == old_script.lines[2].id)
    );
}

#[test]
fn prompter_navigation_break_marker_and_partial_restore_range() {
    let script = parse_markdown("First line here.\n---\nSecond line here.\nThird line here.\n");
    let id0 = script.lines[0].id.clone();
    let id2 = script.lines[2].id.clone();
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default().with_mode(PrompterMode::FollowVoice),
    );

    // Envelope helper crosses `---` break marker and pauses.
    let envelope = vec![SpeechEnvelopeSample::speaking(); 150];
    prompter.step_envelope(&envelope, 10);
    let silence_env = vec![SpeechEnvelopeSample::silent(); 45];
    let ev = prompter.step_envelope(&silence_env, 10);
    assert!(ev.contains(&PrompterEvent::PausedAtMarker {
        kind: PauseKind::Break,
        after_line: Some(id0),
    }));

    // Jump by ID to line 2, then restart current line.
    prompter.jump_to_line_id(&id2).expect("jump to line 2");
    assert_eq!(prompter.current_line().unwrap().id, id2);
    prompter.step(SpeechEnvelopeSample::speaking(), 600);
    assert!(prompter.snapshot().word_progress_fraction > 0.0);
    prompter.restart_current_line();
    assert_eq!(prompter.current_word_index(), 0);
    assert_eq!(prompter.snapshot().word_progress_fraction, 0.0);

    // PrompterSnapshot serde roundtrip (compare float fields with epsilon for JSON 1-ULP).
    let snap = prompter.snapshot();
    let snap_json = serde_json::to_string(&snap).expect("serialize snapshot");
    let snap_back: nv_script::PrompterSnapshot =
        serde_json::from_str(&snap_json).expect("deserialize snapshot");
    assert_eq!(snap.line_id, snap_back.line_id);
    assert_eq!(snap.current_wpm, snap_back.current_wpm);
    assert_eq!(snap.wait_state, snap_back.wait_state);
    assert_eq!(snap.remaining_words, snap_back.remaining_words);
    assert!((snap.estimated_remaining_secs - snap_back.estimated_remaining_secs).abs() < 1e-12);
    assert!((snap.word_progress_fraction - snap_back.word_progress_fraction).abs() < 1e-12);

    // Partial overlapping retake cut triggers Op::RestoreRange cleanly.
    let dir = TempDir::new("partial-restore");
    let mut edits = EditList::new(&dir.0, 48_000);
    edits
        .apply(
            Caller::User,
            "Wide retake cut",
            &[Op::Cut {
                from: 500,
                to: 3500,
                why: RETAKE_CUT_WHY.to_string(),
            }],
            None,
            fixed_time(),
        )
        .unwrap();
    let mut store = TakeStore::new();
    let line_id = LineId::from("L-partial");
    store.record_take(line_id.clone(), 1000, 2000, None);
    store.record_take(line_id.clone(), 2000, 3000, None);
    let plan = store
        .select_take_and_plan(&line_id, 1, Some(1), Some(edits.state()))
        .unwrap();
    assert!(plan.ops.contains(&Op::RestoreRange {
        from: 1000,
        to: 2000
    }));
    edits
        .apply(Caller::User, &plan.label, &plan.ops, None, fixed_time())
        .unwrap();
    assert!(!edits.is_cut(1500));
    assert!(edits.is_cut(2500));
}

#[test]
fn feed_vad_updates_voice_active_in_manual_and_fixed_speed() {
    let script = parse_markdown("One two three four.\n[breath] Five six.\n");
    let mut prompter = Prompter::new(
        script,
        PrompterConfig::default()
            .with_mode(PrompterMode::Manual)
            .with_fixed_wpm(120),
    );
    assert!(!prompter.is_voice_active());
    assert_eq!(prompter.ms_until_next_fixed_event(), None);

    // Feed speech -> onset hold triggers VadChanged(true) without advancing words in Manual mode.
    let mut saw_on = false;
    for _ in 0..8 {
        let evs = prompter.feed_vad(SpeechEnvelopeSample::speaking(), 25);
        if evs.contains(&PrompterEvent::VadChanged { active: true }) {
            saw_on = true;
        }
    }
    assert!(saw_on);
    assert!(prompter.is_voice_active());
    assert_eq!(prompter.current_word_index(), 0);

    // Feed silence -> hangover drops voice_active back to false.
    let mut saw_off = false;
    for _ in 0..16 {
        let evs = prompter.feed_vad(SpeechEnvelopeSample::silent(), 25);
        if evs.contains(&PrompterEvent::VadChanged { active: false }) {
            saw_off = true;
        }
    }
    assert!(saw_off);
    assert!(!prompter.is_voice_active());

    // FixedSpeed computes next line/pause event delay (4 words @ 120 WPM = 2000ms) and pauses when paused.
    prompter.set_mode(PrompterMode::FixedSpeed);
    let next_ms = prompter.ms_until_next_fixed_event();
    assert_eq!(next_ms, Some(2000));
    prompter.set_recording_paused(true);
    assert_eq!(prompter.ms_until_next_fixed_event(), None);
}
