//! Tests for the recording library (`list_takes`, `inspect_take`), crash discovery
//! (`find_unfinished` with temp artifacts), and `LocalClock`. Temp dirs only.

use nv_record::*;
use std::fs;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-library-test-{}-{tag}", std::process::id()));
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

fn spec(name: &str, file: &str, f: SampleFormat, ch: u16) -> TrackSpec {
    TrackSpec {
        name: name.into(),
        file_name: file.into(),
        sample_format: f,
        channels: ch,
    }
}

fn tracks() -> Vec<TrackSpec> {
    vec![
        spec("PodMic", "01 PodMic.wav", SampleFormat::Pcm24, 1),
        spec("Mix", "Mix.wav", SampleFormat::Float32, 2),
    ]
}

fn write_seconds(take: &mut Take, secs: u32) {
    let mono = vec![0.1f32; RATE as usize];
    let stereo = vec![0.1f32; RATE as usize * 2];
    for _ in 0..secs {
        take.write(0, &mono).unwrap();
        take.write(1, &stereo).unwrap();
    }
    take.flush().unwrap();
}

#[test]
fn list_takes_returns_empty_for_missing_or_empty_root() {
    let tmp = Tmp::new("empty");
    assert!(list_takes(&tmp.path().join("does-not-exist")).is_empty());
    assert!(list_takes(tmp.path()).is_empty());

    // Non-take directories (like Export/) and loose files are ignored.
    fs::create_dir_all(tmp.path().join("Export")).unwrap();
    fs::write(tmp.path().join("notes.txt"), "hello").unwrap();
    assert!(list_takes(tmp.path()).is_empty());
}

#[test]
fn list_takes_reports_metadata_finished_unfinished_and_edits() {
    let tmp = Tmp::new("meta");
    let root = tmp.path();

    // 1) Older completed take with edits and markers.
    let dir1 = root.join("2026-12-12 1000 Episode 1");
    let t1_start = CivilTime {
        year: 2026,
        month: 12,
        day: 12,
        hour: 10,
        minute: 0,
        second: 0,
    };
    let mut take1 = Take::create(TakeOptions::new(
        dir1.clone(),
        "Episode 1",
        RATE,
        t1_start,
        tracks(),
    ))
    .unwrap();
    write_seconds(&mut take1, 4);
    take1
        .add_marker(RATE as u64, MarkerKind::User, "Intro")
        .unwrap();
    take1.set_stopped("2026-12-12T10:00:04", None);
    take1.finish().unwrap();

    let mut edits = EditList::open(&dir1, RATE).unwrap();
    edits
        .cut(Caller::User, 0, RATE as u64, "trim", t1_start)
        .unwrap();

    // 2) Newer unfinished (crashed) take that never called finish().
    let dir2 = root.join("2026-12-13 1830 Episode 2");
    let t2_start = CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 18,
        minute: 30,
        second: 0,
    };
    let mut take2 = Take::create(TakeOptions::new(
        dir2.clone(),
        "Episode 2",
        RATE,
        t2_start,
        tracks(),
    ))
    .unwrap();
    // Write 2 s without flushing to take.toml (size on disk still reflects it).
    take2.write(0, &vec![0.2; RATE as usize * 2]).unwrap();
    take2.write(1, &vec![0.2; RATE as usize * 4]).unwrap();
    drop(take2);

    // 3) Recovered take.
    let dir3 = root.join("2026-12-12 2200 Episode 1.5");
    let t3_start = CivilTime {
        year: 2026,
        month: 12,
        day: 12,
        hour: 22,
        minute: 0,
        second: 0,
    };
    let mut take3 = Take::create(TakeOptions::new(
        dir3.clone(),
        "Episode 1.5",
        RATE,
        t3_start,
        tracks(),
    ))
    .unwrap();
    write_seconds(&mut take3, 2);
    drop(take3);
    recover_take(&dir3, DEFAULT_RF64_LIMIT).unwrap();

    let listed = list_takes(root);
    assert_eq!(listed.len(), 3);
    // Sorted newest-first.
    assert_eq!(
        listed.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        vec!["Episode 2", "Episode 1.5", "Episode 1"]
    );

    let u = &listed[0];
    assert_eq!(u.id, "2026-12-13 1830 Episode 2");
    assert_eq!(u.path, dir2);
    assert_eq!(u.started, Some(t2_start));
    assert_eq!(u.started_iso, "2026-12-13T18:30:00");
    assert_eq!(u.rate, RATE);
    assert_eq!(u.frames, 2 * RATE as u64);
    assert!((u.duration_secs - 2.0).abs() < 1e-6);
    assert_eq!(u.duration().as_secs(), 2);
    assert_eq!(u.channels, 3);
    assert_eq!(u.tracks.len(), 2);
    assert_eq!(u.state, TakeState::Recording);
    assert_eq!(u.status, TakeStatus::Unfinished);
    assert!(u.is_unfinished());
    assert!(!u.is_finished());
    assert!(u.size_bytes > 2 * (HEADER_LEN + 2 * RATE as u64 * 3));
    assert!(!u.has_temp_artifacts);

    let r = &listed[1];
    assert_eq!(r.state, TakeState::Recovered);
    assert_eq!(r.status, TakeStatus::Finished);
    assert!(r.is_finished());
    assert_eq!(r.frames, 2 * RATE as u64);

    let f = &listed[2];
    assert_eq!(f.state, TakeState::Complete);
    assert_eq!(f.status, TakeStatus::Finished);
    assert_eq!(f.frames, 4 * RATE as u64);
    assert_eq!(f.edited_frames, 3 * RATE as u64);
    assert!((f.edited_duration_secs - 3.0).abs() < 1e-6);
    assert!(f.has_edits);
    assert_eq!(f.edits_version, Some(1));
    assert_eq!(f.marker_count, 1);
    assert_eq!(
        f.stopped,
        Some(CivilTime {
            year: 2026,
            month: 12,
            day: 12,
            hour: 10,
            minute: 0,
            second: 4,
        })
    );
}

#[test]
fn find_unfinished_discovers_temp_journal_artifacts_and_recovers() {
    let tmp = Tmp::new("tmp-artifacts");
    let root = tmp.path();

    // Case A: Crash during Take::create before atomic rename: only take.toml.tmp exists.
    let dir_a = root.join("2026-12-13 1200 CrashCreate");
    let t_start = CivilTime::from_unix_utc(1_800_000_000);
    let mut take_a = Take::create(TakeOptions::new(
        dir_a.clone(),
        "CrashCreate",
        RATE,
        t_start,
        tracks(),
    ))
    .unwrap();
    write_seconds(&mut take_a, 1);
    drop(take_a);
    fs::rename(dir_a.join(JOURNAL_FILE), dir_a.join("take.toml.tmp")).unwrap();
    assert!(!dir_a.join(JOURNAL_FILE).exists());

    // Case B: Crash during Take::reopen: take.toml still says complete, take.toml.tmp says recording.
    let dir_b = root.join("2026-12-13 1300 CrashReopen");
    let mut take_b = Take::create(TakeOptions::new(
        dir_b.clone(),
        "CrashReopen",
        RATE,
        t_start,
        tracks(),
    ))
    .unwrap();
    write_seconds(&mut take_b, 2);
    take_b.finish().unwrap();
    let complete_toml = fs::read_to_string(dir_b.join(JOURNAL_FILE)).unwrap();
    let recording_toml = complete_toml.replace("state = \"complete\"", "state = \"recording\"");
    fs::write(dir_b.join("take.toml.tmp"), recording_toml).unwrap();

    // Case C: Completed take with a leftover edits.toml.tmp is NOT unfinished, but reports has_temp_artifacts.
    let dir_c = root.join("2026-12-13 1400 CleanWithEditsTmp");
    let mut take_c = Take::create(TakeOptions::new(
        dir_c.clone(),
        "CleanWithEditsTmp",
        RATE,
        t_start,
        tracks(),
    ))
    .unwrap();
    write_seconds(&mut take_c, 1);
    take_c.finish().unwrap();
    fs::write(dir_c.join("edits.toml.tmp"), "partial").unwrap();

    assert_eq!(find_unfinished(root), vec![dir_a.clone(), dir_b.clone()]);

    let listed = list_takes(root);
    assert_eq!(listed.len(), 3);
    assert!(listed.iter().all(|t| t.has_temp_artifacts));

    // recover_take recovers both Case A and Case B and cleans up take.toml.tmp.
    let rep_a = recover_take(&dir_a, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(rep_a.frames, RATE as u64);
    assert!(dir_a.join(JOURNAL_FILE).is_file());
    assert!(!dir_a.join("take.toml.tmp").exists());

    let rep_b = recover_take(&dir_b, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(rep_b.frames, 2 * RATE as u64);
    assert!(!dir_b.join("take.toml.tmp").exists());

    assert!(find_unfinished(root).is_empty());
}

#[test]
fn local_clock_produces_valid_civil_time_and_matches_transport() {
    let now = LocalClock.now();
    assert!((2020..=9999).contains(&now.year));
    assert!((1..=12).contains(&now.month));
    assert!((1..=31).contains(&now.day));
    assert_eq!(CivilTime::parse_iso(&now.to_iso()), Some(now));

    let from_unix = CivilTime::from_unix_local(1_797_103_805);
    assert_eq!(CivilTime::parse_iso(&from_unix.to_iso()), Some(from_unix));

    // Works cleanly with Transport<LocalClock>.
    let tmp = Tmp::new("local-clock");
    let mut t = Transport::new(LocalClock, AutoPauseConfig::default());
    let opts = TakeOptions::new(
        tmp.path().join("take"),
        "Local Clock Take",
        RATE,
        LocalClock.now(),
        tracks(),
    );
    t.start(Caller::User, opts, 0.0).unwrap();
    t.write(0, &vec![0.1; 4800]).unwrap();
    t.write(1, &vec![0.1; 9600]).unwrap();
    let stopped = t.stop(Caller::User).unwrap();
    let summary = inspect_take(&stopped.dir).unwrap();
    assert_eq!(summary.status, TakeStatus::Finished);
    assert!(summary.started.is_some());
}
