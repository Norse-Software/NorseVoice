//! S3 (pure part): the transport state machine with pause, resume, pick-up, pre-roll,
//! "Continue this take", automatic pause and the agent rules. Temp dirs only.

use nv_record::*;
use std::fs;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p =
            std::env::temp_dir().join(format!("nv-transport-test-{}-{tag}", std::process::id()));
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

fn start_time() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 19,
        minute: 30,
        second: 0,
    }
}

fn opts(dir: &Path) -> TakeOptions {
    TakeOptions::new(
        dir.join("take"),
        "Test take",
        RATE,
        start_time(),
        vec![
            TrackSpec {
                name: "PodMic".into(),
                file_name: "01 PodMic.wav".into(),
                sample_format: SampleFormat::Pcm24,
                channels: 1,
            },
            TrackSpec {
                name: "TX1".into(),
                file_name: "02 TX1.wav".into(),
                sample_format: SampleFormat::Float32,
                channels: 1,
            },
        ],
    )
}

fn transport(config: AutoPauseConfig) -> (Transport<ManualClock>, ManualClock) {
    let clock = ManualClock::new(start_time());
    (Transport::new(clock.clone(), config), clock)
}

/// Records `secs` seconds in 100 ms blocks on both tracks, with a flush each second.
fn feed(t: &mut Transport<ManualClock>, secs: u32) {
    let block = (RATE / 10) as usize;
    let samples: Vec<f32> = (0..block).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    for b in 0..secs * 10 {
        t.write(0, &samples).unwrap();
        t.write(1, &samples).unwrap();
        if b % 10 == 9 {
            t.flush().unwrap();
        }
    }
}

fn frames_in(path: &Path) -> u32 {
    hound::WavReader::open(path).unwrap().duration()
}

fn secs(n: u64) -> u64 {
    n * u64::from(RATE)
}

#[test]
fn record_pause_resume_gives_15_s_and_equal_tracks() {
    let tmp = Tmp::new("seq");
    let (mut t, clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 10);
    t.pause(Caller::User).unwrap();
    assert_eq!(t.state(), TransportState::Paused);

    // The journal on disk already has the pause, with the files synced (a crash costs nothing).
    let dir = t.dir().unwrap().to_path_buf();
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.pauses.len(), 1);
    assert_eq!(j.pauses[0].at, secs(10));
    assert_eq!(j.pauses[0].by, PauseBy::You);
    assert_eq!(j.pauses[0].reason, "user");
    assert!(j.pauses[0].wall_end.is_none());
    assert_eq!(j.tracks[0].frames_synced, secs(10));

    // Nothing is written during the pause: the file sizes stand still and writes are refused.
    let sizes: Vec<u64> = j
        .tracks
        .iter()
        .map(|tr| fs::metadata(dir.join(&tr.file)).unwrap().len())
        .collect();
    clock.advance_secs(3);
    assert!(t.write(0, &[0.1; 480]).is_err());
    assert!(t.write_silence(1, 480).is_err());
    t.flush().unwrap();
    t.sync().unwrap();
    let after: Vec<u64> = j
        .tracks
        .iter()
        .map(|tr| fs::metadata(dir.join(&tr.file)).unwrap().len())
        .collect();
    assert_eq!(sizes, after);
    assert_eq!(t.status().paused_secs, Some(3));

    let r = t.resume(Caller::User, ResumeOptions::here()).unwrap();
    assert_eq!(r.at, secs(10));
    assert_eq!(r.paused_secs, 3);
    assert!(r.preroll.is_none());
    feed(&mut t, 5);
    let stopped = t.stop(Caller::User).unwrap();
    assert_eq!(stopped.frames, secs(15));
    assert_eq!(t.state(), TransportState::Stopped);

    assert_eq!(frames_in(&dir.join("01 PodMic.wav")), secs(15) as u32);
    assert_eq!(frames_in(&dir.join("02 TX1.wav")), secs(15) as u32);

    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert_eq!(j.pauses.len(), 1);
    let p = &j.pauses[0];
    assert_eq!((p.at, p.seconds), (secs(10), Some(3)));
    assert_eq!(p.wall_start, "2026-12-13T19:30:00");
    assert_eq!(p.wall_end.as_deref(), Some("2026-12-13T19:30:03"));
    // The seam is a marker in the journal, with the length in the label.
    let seams: Vec<_> = j
        .markers
        .iter()
        .filter(|m| m.kind == MarkerKind::Pause)
        .collect();
    assert_eq!(seams.len(), 1);
    assert_eq!(seams[0].frame, secs(10));
    assert_eq!(seams[0].label, "Pause 1, 0:03");
    // No edits were made by a plain pause and resume.
    assert!(!dir.join(EDITS_FILE).exists());
}

#[test]
fn stop_while_paused_drops_the_open_pause() {
    let tmp = Tmp::new("stop-paused");
    let (mut t, clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 2);
    t.pause(Caller::User).unwrap();
    clock.advance_secs(60);
    let s = t.stop(Caller::User).unwrap();
    assert_eq!(s.frames, secs(2));
    let j = Journal::read(&s.dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert!(j.pauses.is_empty());
    assert!(j.markers.iter().all(|m| m.kind != MarkerKind::Pause));
    // The take ended where the audio ended, not a minute later.
    assert_eq!(j.stopped.as_deref(), Some("2026-12-13T19:30:00"));
}

#[test]
fn invalid_transitions_are_refused() {
    let tmp = Tmp::new("invalid");
    let (mut t, _clock) = transport(AutoPauseConfig::default());
    assert!(t.pause(Caller::User).is_err());
    assert!(t.stop(Caller::User).is_err());
    assert!(t.resume(Caller::User, ResumeOptions::here()).is_err());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    assert!(t.resume(Caller::User, ResumeOptions::here()).is_err());
    assert!(t.start(Caller::User, opts(tmp.path()), 0.0).is_err());
    t.pause(Caller::User).unwrap();
    assert!(t.pause(Caller::User).is_err());
    assert!(
        t.resume(Caller::User, ResumeOptions::pick_up(5))
            .is_err_and(|e| e.to_string().contains("after the pause"))
    );
    assert!(
        t.resume(Caller::User, ResumeOptions::here().with_preroll(11.0))
            .is_err()
    );
    assert_eq!(t.state(), TransportState::Paused);
}

#[test]
fn the_agent_may_pause_and_stop_but_never_resume_or_start() {
    let tmp = Tmp::new("agent");
    let (mut t, _clock) = transport(AutoPauseConfig::default());
    assert!(matches!(
        t.start(Caller::Agent, opts(tmp.path()), 0.0),
        Err(Error::NeedsConfirmation(_))
    ));
    assert_eq!(t.state(), TransportState::Idle);
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 1);

    t.pause(Caller::Agent).unwrap();
    let j = t.journal().unwrap();
    assert_eq!(j.pauses[0].by, PauseBy::Assistant);
    assert_eq!(j.pauses[0].reason, "agent");

    for opts in [
        ResumeOptions::here(),
        ResumeOptions::pick_up(0),
        ResumeOptions::here().with_preroll(2.0),
    ] {
        let e = t.resume(Caller::Agent, opts).unwrap_err();
        assert!(matches!(e, Error::NeedsConfirmation(_)));
        assert!(e.to_string().contains("needs confirmation in the app"));
        assert_eq!(t.state(), TransportState::Paused, "still paused");
    }

    let s = t.stop(Caller::Agent).unwrap();
    assert!(matches!(
        t.continue_take(Caller::Agent, &s.dir, &ContinueOptions::default()),
        Err(Error::NeedsConfirmation(_))
    ));
    assert_eq!(t.state(), TransportState::Stopped);
    // The person can.
    t.continue_take(Caller::User, &s.dir, &ContinueOptions::default())
        .unwrap();
    assert_eq!(t.state(), TransportState::Recording);
}

#[test]
fn continue_this_take_after_a_reopen_days_later() {
    let tmp = Tmp::new("continue");
    let (mut t, clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 4);
    t.add_marker("line 1").unwrap();
    let dir = t.stop(Caller::User).unwrap().dir;
    drop(t);
    assert_eq!(frames_in(&dir.join("01 PodMic.wav")), secs(4) as u32);

    // A new process, three days later.
    clock.advance_secs(3 * 86_400 + 90);
    let (mut t2, _) = (
        Transport::new(clock.clone(), AutoPauseConfig::default()),
        (),
    );
    t2.continue_take(
        Caller::User,
        &dir,
        &ContinueOptions {
            expect_tracks: Some(vec!["PodMic".into(), "TX1".into()]),
            ..ContinueOptions::default()
        },
    )
    .unwrap();
    assert_eq!(t2.state(), TransportState::Recording);
    assert_eq!(t2.position(), secs(4));
    feed(&mut t2, 3);
    t2.stop(Caller::User).unwrap();

    // One file per track, seamless audio, one seam.
    assert_eq!(frames_in(&dir.join("01 PodMic.wav")), secs(7) as u32);
    assert_eq!(frames_in(&dir.join("02 TX1.wav")), secs(7) as u32);
    let files = fs::read_dir(&dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "wav")
        })
        .count();
    assert_eq!(files, 2);
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert_eq!(j.pauses.len(), 1);
    let p = &j.pauses[0];
    assert_eq!(p.reason, "continued");
    assert_eq!(p.at, secs(4));
    assert_eq!(p.seconds, Some(3 * 86_400 + 90));
    assert_eq!(p.wall_start, "2026-12-13T19:30:00");
    assert_eq!(p.wall_end.as_deref(), Some("2026-12-16T19:31:30"));
    let seam = j
        .markers
        .iter()
        .find(|m| m.kind == MarkerKind::Pause)
        .unwrap();
    assert_eq!(
        (seam.frame, seam.label.as_str()),
        (secs(4), "Pause 1, 72:01:30")
    );
    // The marker from before the stop is kept and the cue chunk is rewritten at the end.
    assert!(j.markers.iter().any(|m| m.label == "line 1"));
    for tr in &j.tracks {
        assert_eq!(tr.final_frames, Some(secs(7)));
    }
}

#[test]
fn continue_refuses_another_setup_or_an_edited_take() {
    let tmp = Tmp::new("continue-refuse");
    let (mut t, clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 3);
    let dir = t.stop(Caller::User).unwrap().dir;

    let wrong_setup = ContinueOptions {
        expect_tracks: Some(vec!["PodMic".into()]),
        ..ContinueOptions::default()
    };
    let (mut t2, _) = transport(AutoPauseConfig::default());
    assert!(
        t2.continue_take(Caller::User, &dir, &wrong_setup)
            .is_err_and(|e| e.to_string().contains("setup is not the same"))
    );
    assert_eq!(t2.state(), TransportState::Idle);

    // Somebody edits the take after the stop.
    let mut edits = EditList::open(&dir, RATE).unwrap();
    edits
        .cut(Caller::User, 100, 200, "you", clock.now())
        .unwrap();
    assert!(
        t2.continue_take(Caller::User, &dir, &ContinueOptions::default())
            .is_err_and(|e| e.to_string().contains("edited"))
    );
    t2.continue_take(
        Caller::User,
        &dir,
        &ContinueOptions {
            allow_edited: true,
            ..ContinueOptions::default()
        },
    )
    .unwrap();
}

#[test]
fn pick_up_cuts_the_failed_attempt_so_it_can_be_restored() {
    let tmp = Tmp::new("pickup");
    let (mut t, clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 10);
    t.pause(Caller::User).unwrap();
    clock.advance_secs(5);
    // The line started at 6 s; the attempt 6..10 s was bad.
    let r = t
        .resume(Caller::User, ResumeOptions::pick_up(secs(6)))
        .unwrap();
    assert_eq!(r.at, secs(10));
    feed(&mut t, 2);
    let dir = t.stop(Caller::User).unwrap().dir;

    // The raw file keeps everything.
    assert_eq!(frames_in(&dir.join("01 PodMic.wav")), secs(12) as u32);
    let mut edits = EditList::open(&dir, RATE).unwrap();
    let cuts = edits.cuts();
    assert_eq!(cuts.len(), 1);
    assert_eq!((cuts[0].from, cuts[0].to), (secs(6), secs(10)));
    assert_eq!(cuts[0].why, "retake");
    assert_eq!(cuts[0].by, Caller::User);
    assert_eq!(edits.edited_len(secs(12)), secs(8));
    assert_eq!(edits.history()[0].label, "Pick up: cut 0:06-0:10");

    // And it can be restored: nothing was deleted.
    let id = cuts[0].id.clone();
    edits
        .apply(
            Caller::User,
            "Restore",
            &[Op::Restore { id }],
            None,
            start_time(),
        )
        .unwrap();
    assert_eq!(edits.edited_len(secs(12)), secs(12));
}

#[test]
fn pre_roll_records_at_once_and_the_handle_becomes_a_cut() {
    let tmp = Tmp::new("preroll");
    let (mut t, _clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 10);
    t.pause(Caller::User).unwrap();
    let r = t
        .resume(Caller::User, ResumeOptions::here().with_preroll(2.0))
        .unwrap();
    assert_eq!(
        r.preroll,
        Some(PreRoll {
            from: secs(8),
            frames: secs(2)
        })
    );
    // Recording is running already: 1 s in, no cut yet; after 2 s it is a cut.
    feed(&mut t, 1);
    assert!(t.edits().unwrap().cuts().is_empty());
    feed(&mut t, 4);
    let cuts = t.edits().unwrap().cuts().to_vec();
    assert_eq!(cuts.len(), 1);
    assert_eq!((cuts[0].from, cuts[0].to), (secs(10), secs(12)));
    assert_eq!(cuts[0].why, "handle");
    let dir = t.stop(Caller::User).unwrap().dir;
    assert_eq!(frames_in(&dir.join("01 PodMic.wav")), secs(15) as u32);
    let edits = EditList::open(&dir, RATE).unwrap();
    assert_eq!(edits.edited_len(secs(15)), secs(13));
}

#[test]
fn pre_roll_cut_is_clamped_when_paused_early_and_pick_up_plays_before_the_line() {
    let tmp = Tmp::new("preroll2");
    let (mut t, _clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 10);
    t.pause(Caller::User).unwrap();
    // Pick up from 1 s with 3 s pre-roll: only 1 s exists before the line.
    let r = t
        .resume(
            Caller::User,
            ResumeOptions::pick_up(secs(1)).with_preroll(3.0),
        )
        .unwrap();
    assert_eq!(
        r.preroll,
        Some(PreRoll {
            from: 0,
            frames: secs(1)
        })
    );
    feed(&mut t, 1);
    t.pause(Caller::User).unwrap();
    let cuts = t.edits().unwrap().cuts().to_vec();
    // The retake 1..10 s and the 1 s that was recorded of the 3 s handle.
    assert_eq!(cuts.len(), 2);
    assert_eq!(
        (cuts[0].from, cuts[0].to, cuts[0].why.as_str()),
        (secs(1), secs(10), "retake")
    );
    assert_eq!(
        (cuts[1].from, cuts[1].to, cuts[1].why.as_str()),
        (secs(10), secs(11), "handle")
    );
}

#[test]
fn count_in_is_recorded_as_a_handle_cut() {
    let tmp = Tmp::new("countin");
    let (mut t, _clock) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 3.0).unwrap();
    feed(&mut t, 5);
    let cuts = t.edits().unwrap().cuts().to_vec();
    assert_eq!(cuts.len(), 1);
    assert_eq!(
        (cuts[0].from, cuts[0].to, cuts[0].why.as_str()),
        (0, secs(3), "handle")
    );
}

#[test]
fn auto_pause_defaults_and_rules() {
    // D17.29: one wireless source: dropout pauses; two: it does not.
    let tmp = Tmp::new("auto");
    let (mut t, clock) = transport(AutoPauseConfig::defaults(1, true));
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 10);
    // Silence is off by default.
    assert_eq!(
        t.auto_pause(AutoPauseEvent::Silence { silent_secs: 600 })
            .unwrap(),
        None
    );
    assert_eq!(t.state(), TransportState::Recording);
    let note = t
        .auto_pause(AutoPauseEvent::TransmitterDropout { tx: "TX1".into() })
        .unwrap()
        .unwrap();
    assert_eq!(note.reason, "transmitter_dropout");
    assert_eq!(
        note.message,
        "TX1 dropped out at 00:00:10. Press P to resume."
    );
    assert_eq!(t.state(), TransportState::Paused);
    let j = t.journal().unwrap();
    assert_eq!(j.pauses[0].by, PauseBy::Auto);
    assert_eq!(j.pauses[0].reason, "transmitter_dropout");
    // Never resumes by itself: time passes, events come, it stays paused and nothing is written.
    clock.advance_secs(3600);
    assert_eq!(
        t.auto_pause(AutoPauseEvent::ScriptEnd).unwrap(),
        None,
        "already paused"
    );
    assert_eq!(t.state(), TransportState::Paused);
    let st = t.status();
    assert_eq!(st.paused_secs, Some(3600));
    assert_eq!(st.auto_pause, Some(note));
    assert_eq!(st.position, secs(10));
    t.resume(Caller::User, ResumeOptions::here()).unwrap();
    assert_eq!(t.status().auto_pause, None);

    // Two wireless sources: no auto pause on dropout (the track is written as silence instead).
    let tmp2 = Tmp::new("auto2");
    let (mut t2, _) = transport(AutoPauseConfig::defaults(2, false));
    t2.start(Caller::User, opts(tmp2.path()), 0.0).unwrap();
    feed(&mut t2, 1);
    assert_eq!(
        t2.auto_pause(AutoPauseEvent::TransmitterDropout { tx: "TX2".into() })
            .unwrap(),
        None
    );
    assert_eq!(
        t2.auto_pause(AutoPauseEvent::ScriptEnd).unwrap(),
        None,
        "no prompter"
    );
    assert_eq!(t2.state(), TransportState::Recording);
    // Before sleep always pauses.
    let note = t2.auto_pause(AutoPauseEvent::BeforeSleep).unwrap().unwrap();
    assert_eq!(note.reason, "before_sleep");
    assert_eq!(t2.state(), TransportState::Paused);
}

#[test]
fn silence_and_script_end_rules() {
    let tmp = Tmp::new("auto3");
    let cfg = AutoPauseConfig {
        tx_dropout: false,
        silence_secs: Some(30),
        script_end: true,
    };
    let (mut t, _) = transport(cfg);
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 1);
    assert_eq!(
        t.auto_pause(AutoPauseEvent::Silence { silent_secs: 29 })
            .unwrap(),
        None
    );
    let n = t
        .auto_pause(AutoPauseEvent::Silence { silent_secs: 30 })
        .unwrap()
        .unwrap();
    assert_eq!(n.reason, "silence");
    t.resume(Caller::User, ResumeOptions::here()).unwrap();
    let n = t.auto_pause(AutoPauseEvent::ScriptEnd).unwrap().unwrap();
    assert_eq!(n.reason, "script_end");
    // Not while stopped.
    t.stop(Caller::User).unwrap();
    assert_eq!(t.auto_pause(AutoPauseEvent::BeforeSleep).unwrap(), None);
}

#[test]
fn a_crash_while_paused_loses_nothing() {
    let tmp = Tmp::new("crash");
    let (mut t, _) = transport(AutoPauseConfig::default());
    t.start(Caller::User, opts(tmp.path()), 0.0).unwrap();
    feed(&mut t, 3);
    // Audio since the last flush is in the buffer; pause syncs it at once.
    t.write(0, &vec![0.2; 4800]).unwrap();
    t.write(1, &vec![0.2; 4800]).unwrap();
    t.pause(Caller::User).unwrap();
    let dir = t.dir().unwrap().to_path_buf();
    drop(t); // "the process dies" while paused: the journal still says recording
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Recording);
    assert_eq!(j.pauses.len(), 1);
    let rep = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(rep.frames, secs(3) + 4800);
    assert_eq!(rep.lost_frames, 0);
}
