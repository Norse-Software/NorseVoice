//! `[[soundboard_hit]]` in `take.toml` (soundboard.md F2 step 1, F7) and renaming a take: the
//! hits survive every later journal write (Continue this take, recovery), and a rename changes
//! only the display name. Temp dirs only.

use nv_record::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-extras-test-{}-{tag}", std::process::id()));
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

fn start() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 18,
        hour: 9,
        minute: 0,
        second: 0,
    }
}

fn record(dir: &Path, secs: u32) {
    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 2,
    }];
    let mut take = Take::create(TakeOptions::new(
        dir.to_path_buf(),
        "Episode 1",
        RATE,
        start(),
        tracks,
    ))
    .unwrap();
    let stereo = vec![0.1f32; RATE as usize * 2];
    for _ in 0..secs {
        take.write(0, &stereo).unwrap();
    }
    take.soundboard_marker(RATE as u64, "Applause").unwrap();
    take.set_stopped("2026-12-18T09:00:02", None);
    take.finish().unwrap();
}

fn hit(pad: &str, frame: u64, end: u64, by: Caller) -> SoundboardHit {
    SoundboardHit {
        pad: pad.into(),
        bank: Some("default".into()),
        label: "Applause".into(),
        frame,
        end_frame: Some(end),
        by,
        removed: false,
    }
}

#[test]
fn hits_are_added_read_back_and_kept_by_every_later_journal_write() {
    let tmp = Tmp::new("hits");
    let dir = tmp.path().join("take");
    record(&dir, 2);
    assert!(read_soundboard_hits(&dir).is_empty());

    add_soundboard_hits(&dir, &[hit("pad-1", 48_000, 72_000, Caller::User)]).unwrap();
    add_soundboard_hits(&dir, &[hit("pad-2", 60_000, 96_000, Caller::Agent)]).unwrap();
    let hits = read_soundboard_hits(&dir);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].pad, "pad-1");
    assert_eq!(hits[1].by, Caller::Agent);
    let text = fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert!(text.contains("[[soundboard_hit]]"), "{text}");
    assert!(text.contains("by = \"assistant\""), "{text}");

    // The journal itself still reads, markers and all.
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.markers.len(), 1);
    assert_eq!(j.markers[0].kind, MarkerKind::Soundboard);

    // "Continue this take": the recorder rewrites the journal many times; the hits stay.
    let mut take = Take::reopen(&dir, DEFAULT_RF64_LIMIT).unwrap();
    take.write(0, &vec![0.1f32; RATE as usize * 2]).unwrap();
    take.flush().unwrap();
    assert_eq!(read_soundboard_hits(&dir).len(), 2);
    take.finish().unwrap();
    assert_eq!(read_soundboard_hits(&dir), hits);
    assert_eq!(Journal::read(&dir).unwrap().frames(), 3 * RATE as u64);

    // Adding none changes nothing.
    add_soundboard_hits(&dir, &[]).unwrap();
    assert_eq!(read_soundboard_hits(&dir).len(), 2);
}

#[test]
fn rename_changes_only_the_name_and_checks_it() {
    let tmp = Tmp::new("rename");
    let dir = tmp.path().join("2026-12-18 0900 Episode 1");
    record(&dir, 1);
    add_soundboard_hits(&dir, &[hit("pad-1", 0, 10, Caller::User)]).unwrap();
    let before = Journal::read(&dir).unwrap();

    let j = Journal::rename(&dir, "  Episode 1, the long cut  ").unwrap();
    assert_eq!(j.name, "Episode 1, the long cut");
    let after = Journal::read(&dir).unwrap();
    assert_eq!(after.name, "Episode 1, the long cut");
    assert_eq!(
        Journal {
            name: before.name.clone(),
            ..after
        },
        before,
        "nothing but the name changed"
    );
    assert!(dir.is_dir(), "the folder keeps its name");
    assert_eq!(read_soundboard_hits(&dir).len(), 1, "the hits stay");

    for bad in ["", "   ", "two\nlines", "tab\there"] {
        assert!(Journal::rename(&dir, bad).is_err(), "{bad:?}");
    }
    assert!(Journal::rename(&dir, &"x".repeat(121)).is_err());
    assert!(Journal::rename(&dir, &"x".repeat(120)).is_ok());
}

#[test]
fn hits_are_marked_removed_and_back_without_losing_them() {
    let tmp = Tmp::new("hits-removed");
    let dir = tmp.path().join("take");
    record(&dir, 2);
    add_soundboard_hits(
        &dir,
        &[
            hit("pad-1", 10_000, 20_000, Caller::User),
            hit("pad-2", 30_000, 40_000, Caller::User),
        ],
    )
    .unwrap();

    let hits = set_soundboard_hits_removed(&dir, &BTreeSet::from([1])).unwrap();
    assert!(!hits[0].removed && hits[1].removed);
    let text = fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert_eq!(text.matches("removed = true").count(), 1, "{text}");
    assert_eq!(read_soundboard_hits(&dir), hits);
    // A later journal write keeps the flag.
    Journal::rename(&dir, "Renamed").unwrap();
    assert!(read_soundboard_hits(&dir)[1].removed);

    // Back again: the flag goes and the hit stays.
    let hits = set_soundboard_hits_removed(&dir, &BTreeSet::new()).unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|h| !h.removed));
    let text = fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert!(!text.contains("removed"), "{text}");

    // A hit that is not there is refused and nothing changes.
    assert!(set_soundboard_hits_removed(&dir, &BTreeSet::from([2])).is_err());
    assert_eq!(read_soundboard_hits(&dir).len(), 2);
}

fn fx_use(channel: &str, frame: u64, end: u64) -> VoiceFxUse {
    VoiceFxUse {
        channel: channel.into(),
        effect: "robot".into(),
        custom: None,
        name: "Robot".into(),
        amount: 50,
        frame,
        end_frame: Some(end),
        latency_frames: 1200,
        by: Caller::User,
    }
}

/// D17.56: `[[voice_fx]]` says which voice effect was on when, and how late the processed
/// tracks and the mix are; the tables survive every later journal write, next to the hits.
#[test]
fn voice_effects_are_added_and_kept_by_every_later_journal_write() {
    let tmp = Tmp::new("voice-fx");
    let dir = tmp.path().join("take");
    record(&dir, 2);
    assert!(read_voice_fx_uses(&dir).is_empty());
    add_voice_fx_uses(&dir, &[fx_use("usb-1/tx1", 0, 48_000)]).unwrap();
    add_soundboard_hits(&dir, &[hit("pad-1", 0, 10, Caller::User)]).unwrap();
    add_voice_fx_uses(&dir, &[fx_use("usb-1/tx2", 100, 200)]).unwrap();
    let uses = read_voice_fx_uses(&dir);
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].channel, "usb-1/tx1");
    assert_eq!(uses[1].latency_frames, 1200);
    assert_eq!(read_soundboard_hits(&dir).len(), 1, "the hits stay");
    let text = fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert!(text.contains("[[voice_fx]]"), "{text}");
    Journal::rename(&dir, "Renamed").unwrap();
    let mut take = Take::reopen(&dir, DEFAULT_RF64_LIMIT).unwrap();
    take.write(0, &vec![0.1f32; RATE as usize * 2]).unwrap();
    take.finish().unwrap();
    assert_eq!(read_voice_fx_uses(&dir), uses);
    assert_eq!(read_soundboard_hits(&dir).len(), 1);
    add_voice_fx_uses(&dir, &[]).unwrap();
    assert_eq!(read_voice_fx_uses(&dir).len(), 2);
}
