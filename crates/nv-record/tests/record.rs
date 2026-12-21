//! Phase 8 tests: write, "kill", recover, read back with hound; cut fixtures; RF64; naming; disk.

use nv_record::disk::{self, DiskStatus};
use nv_record::naming;
use nv_record::*;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-record-test-{}-{tag}", std::process::id()));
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
        day: 12,
        hour: 19,
        minute: 30,
        second: 5,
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

/// Feeds `seconds` of audio in 100 ms blocks, flushing each second and syncing every 2 s.
fn feed(take: &mut Take, seconds: u32) {
    let block = (RATE / 10) as usize;
    for b in 0..seconds * 10 {
        let mono: Vec<f32> = (0..block)
            .map(|i| ((i + b as usize) % 100) as f32 / 200.0)
            .collect();
        let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s, -s]).collect();
        take.write(0, &mono).unwrap();
        take.write(1, &stereo).unwrap();
        if (b + 1) % 10 == 0 {
            take.flush().unwrap();
        }
        if (b + 1) % 20 == 0 {
            take.sync().unwrap();
        }
    }
}

fn wav_frames(path: &Path) -> (u32, u16, u32) {
    let r = hound::WavReader::open(path).unwrap();
    (r.duration(), r.spec().channels, r.spec().sample_rate)
}

fn new_take(dir: &Path, rf64_limit: u64) -> Take {
    let mut o = TakeOptions::new(dir.to_path_buf(), "Episode 12", RATE, start(), tracks());
    o.rf64_limit = rf64_limit;
    Take::create(o).unwrap()
}

#[test]
fn clean_finish_reads_back_with_hound() {
    let tmp = Tmp::new("clean");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    feed(&mut take, 3);
    take.add_marker(RATE as u64, MarkerKind::User, "Hello")
        .unwrap();
    take.finish().unwrap();
    assert_eq!(wav_frames(&dir.join("01 PodMic.wav")), (3 * RATE, 1, RATE));
    assert_eq!(wav_frames(&dir.join("Mix.wav")), (3 * RATE, 2, RATE));
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Complete);
    assert_eq!(j.markers.len(), 1);
    // Samples survive: 24-bit value of 0.0 / 0.005 ...
    let mut r = hound::WavReader::open(dir.join("01 PodMic.wav")).unwrap();
    assert_eq!(r.spec().bits_per_sample, 24);
    let first: Vec<i32> = r.samples::<i32>().take(3).map(|s| s.unwrap()).collect();
    assert_eq!(first[0], 0);
    assert_eq!(first[1], (0.005f32 * 8_388_607.0).round() as i32);
    // bext, cue and the marker label are in the file.
    let bytes = fs::read(dir.join("01 PodMic.wav")).unwrap();
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    assert!(has(b"bext") && has(b"Norse Voice") && has(b"cue ") && has(b"Hello"));
    assert!(has(b"2026-12-12") && has(b"19:30:05"));
}

#[test]
fn killed_writer_is_recovered() {
    let tmp = Tmp::new("kill");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    feed(&mut take, 10);
    take.tx_dropped(5 * RATE as u64, "TX2").unwrap();
    take.tx_back(6 * RATE as u64, "TX2").unwrap();
    // A last unflushed half second, then the process "dies": no finish, no flush.
    take.write(0, &vec![0.25; RATE as usize / 2]).unwrap();
    take.write(1, &vec![0.25; RATE as usize]).unwrap();
    drop(take);

    assert_eq!(find_unfinished(tmp.path()), vec![dir.clone()]);
    let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert!(find_unfinished(tmp.path()).is_empty());

    // Everything flushed survives; at most the unflushed buffer (under 2 s) is gone.
    assert!(
        report.frames >= 10 * RATE as u64,
        "recovered {}",
        report.frames
    );
    assert!(report.frames <= 10 * RATE as u64 + RATE as u64 / 2);
    assert_eq!(report.lost_synced_frames, 0);
    assert!(report.lost_seconds() <= 2.0);
    let (a, _, _) = wav_frames(&dir.join("01 PodMic.wav"));
    let (b, _, _) = wav_frames(&dir.join("Mix.wav"));
    assert_eq!(u64::from(a), report.frames);
    assert_eq!(a, b, "tracks stay the same length");
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Recovered);
    assert_eq!(j.markers.len(), 2);
    assert_eq!(j.markers[0].label, "TX2 dropped");
    assert_eq!(j.markers[1].kind, MarkerKind::TxBack);
    // Recovering twice is refused.
    assert!(recover_take(&dir, DEFAULT_RF64_LIMIT).is_err());
}

fn killed_take(tmp: &Tmp, rf64_limit: u64) -> PathBuf {
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, rf64_limit);
    feed(&mut take, 4);
    take.flush().unwrap();
    drop(take);
    dir
}

#[test]
fn cut_mid_frame_is_trimmed_to_whole_frames() {
    let tmp = Tmp::new("midframe");
    let dir = killed_take(&tmp, DEFAULT_RF64_LIMIT);
    // 100 whole frames and 1 stray byte (mono 24-bit) / 150 whole frames and 3 stray bytes (stereo float).
    let f0 = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("01 PodMic.wav"))
        .unwrap();
    f0.set_len(HEADER_LEN + 100 * 3 + 1).unwrap();
    let f1 = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("Mix.wav"))
        .unwrap();
    f1.set_len(HEADER_LEN + 150 * 8 + 3).unwrap();
    drop((f0, f1));
    let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(report.frames, 100, "effective common length is shortest");
    assert_eq!(report.min_frames, 100);
    assert_eq!(report.max_frames, 150);
    assert!(report.track_length_mismatch);
    assert!(report.mismatch_note.is_some());
    assert_eq!(report.tracks[0].recovered_frames, 100);
    assert_eq!(report.tracks[1].recovered_frames, 150);
    assert_eq!(wav_frames(&dir.join("01 PodMic.wav")).0, 100);
    assert_eq!(wav_frames(&dir.join("Mix.wav")).0, 150);
    assert_eq!(report.tracks[0].truncated_bytes, 1);
    assert_eq!(report.tracks[1].truncated_bytes, 3);
    // Whole frames: the file ends exactly at the audio (plus a pad byte for odd lengths).
    let len = fs::metadata(dir.join("01 PodMic.wav")).unwrap().len();
    assert_eq!(len, HEADER_LEN + 300);

    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.frames(), 100);
    assert_eq!(j.min_frames(), 100);
    assert_eq!(j.max_frames(), 150);
    assert!(j.has_track_length_mismatch());
    assert_eq!(j.tracks[0].final_frames, Some(100));
    assert_eq!(j.tracks[1].final_frames, Some(150));
}

#[test]
fn recovery_preserves_per_track_valid_lengths_and_records_mismatch() {
    let tmp = Tmp::new("unequal-tracks");
    let dir = tmp.path().join("t");
    let specs = vec![
        spec("TX1", "TX1.wav", SampleFormat::Pcm24, 1),
        spec("TX2", "TX2.wav", SampleFormat::Pcm24, 1),
        spec("Mix", "Mix.wav", SampleFormat::Float32, 2),
    ];
    let mut take = Take::create(TakeOptions::new(
        dir.clone(),
        "Unequal Crash",
        RATE,
        start(),
        specs,
    ))
    .unwrap();
    let mono: Vec<f32> = (0..RATE as usize)
        .map(|i| ((i % 200) as f32 / 200.0) - 0.5)
        .collect();
    let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s, -s]).collect();
    take.write(0, &mono).unwrap();
    take.write(1, &mono).unwrap();
    take.write(2, &stereo).unwrap();
    take.flush().unwrap();
    take.set_stopped("2026-12-12T19:30:06", Some(3));
    take.add_marker(20_000, MarkerKind::User, "Early").unwrap();
    take.add_marker(45_000, MarkerKind::User, "Late on TX1")
        .unwrap();
    drop(take);

    // TX1.wav: 48,000 valid frames (untouched);
    // TX2.wav: truncated mid-frame at 30,000 frames + 2 stray bytes;
    // Mix.wav: truncated at 40,000 frames.
    fs::OpenOptions::new()
        .write(true)
        .open(dir.join("TX2.wav"))
        .unwrap()
        .set_len(HEADER_LEN + 30_000 * 3 + 2)
        .unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(dir.join("Mix.wav"))
        .unwrap()
        .set_len(HEADER_LEN + 40_000 * 8)
        .unwrap();

    let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(report.frames, 30_000);
    assert_eq!(report.min_frames, 30_000);
    assert_eq!(report.max_frames, 48_000);
    assert!(report.track_length_mismatch);
    let note = report
        .mismatch_note
        .as_deref()
        .expect("mismatch note expected");
    assert!(note.contains("TX1") && note.contains("TX2") && note.contains("Mix"));

    assert_eq!(report.tracks.len(), 3);
    assert_eq!(report.tracks[0].name, "TX1");
    assert_eq!(report.tracks[0].recovered_frames, 48_000);
    assert_eq!(report.tracks[0].frames_found, 48_000);
    assert_eq!(report.tracks[0].truncated_bytes, 0);
    assert!(!report.tracks[0].missing);

    assert_eq!(report.tracks[1].name, "TX2");
    assert_eq!(report.tracks[1].recovered_frames, 30_000);
    assert_eq!(report.tracks[1].frames_found, 30_000);
    assert_eq!(report.tracks[1].truncated_bytes, 2);
    assert!(!report.tracks[1].missing);
    assert!(report.tracks[1].header_rewritten);

    assert_eq!(report.tracks[2].name, "Mix");
    assert_eq!(report.tracks[2].recovered_frames, 40_000);
    assert_eq!(report.tracks[2].frames_found, 40_000);
    assert_eq!(report.tracks[2].truncated_bytes, 0);
    assert!(!report.tracks[2].missing);
    assert!(report.tracks[2].header_rewritten);

    // All three WAV files open cleanly in hound with their own full recovered lengths.
    assert_eq!(wav_frames(&dir.join("TX1.wav")), (48_000, 1, RATE));
    assert_eq!(wav_frames(&dir.join("TX2.wav")), (30_000, 1, RATE));
    assert_eq!(wav_frames(&dir.join("Mix.wav")), (40_000, 2, RATE));

    // Verify TX1 samples near the end (beyond 30,000) survived intact.
    let tx1_samples: Vec<i32> = hound::WavReader::open(dir.join("TX1.wav"))
        .unwrap()
        .samples::<i32>()
        .map(|s| s.unwrap())
        .collect();
    assert_eq!(tx1_samples.len(), 48_000);
    let expected_at_45000 = (((45_000 % 200) as f32 / 200.0 - 0.5) * 8_388_607.0).round() as i32;
    assert_eq!(tx1_samples[45_000], expected_at_45000);

    // Verify take.toml journal records per-track lengths, mismatch flag, and recovery table.
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Recovered);
    assert_eq!(j.stopped.as_deref(), Some("2026-12-12T19:30:06"));
    assert_eq!(j.edits_version, Some(3));
    assert_eq!(j.frames(), 30_000);
    assert_eq!(j.min_frames(), 30_000);
    assert_eq!(j.max_frames(), 48_000);
    assert!(j.has_track_length_mismatch());
    assert_eq!(j.tracks[0].final_frames, Some(48_000));
    assert_eq!(j.tracks[1].final_frames, Some(30_000));
    assert_eq!(j.tracks[2].final_frames, Some(40_000));
    assert_eq!(j.markers[1].frame, 45_000);

    let rec = j.recovery.as_ref().unwrap();
    assert_eq!(rec.frames, 30_000);
    assert_eq!(rec.min_frames, Some(30_000));
    assert_eq!(rec.max_frames, Some(48_000));
    assert_eq!(rec.truncated_bytes, 2);
    assert!(rec.track_length_mismatch);
    assert!(rec.note.is_some());
    assert_eq!(rec.tracks.len(), 3);
    assert_eq!(rec.tracks[0].frames, 48_000);
    assert_eq!(rec.tracks[1].frames, 30_000);
    assert_eq!(rec.tracks[2].frames, 40_000);

    // Library inspection sees per-track lengths and mismatch metadata.
    let summary = inspect_take(&dir).unwrap();
    assert_eq!(summary.frames, 30_000);
    assert_eq!(summary.max_frames, 48_000);
    assert!(summary.track_length_mismatch);
    assert!(summary.recovery_note.is_some());
    assert_eq!(summary.tracks[0].frames, 48_000);
    assert_eq!(summary.tracks[1].frames, 30_000);
    assert_eq!(summary.tracks[2].frames, 40_000);
}

#[test]
fn recovery_preserves_rf64_track_alongside_shorter_riff_track() {
    let tmp = Tmp::new("rf64-unequal");
    let dir = tmp.path().join("t");
    let specs = vec![
        spec("TX1", "TX1.wav", SampleFormat::Pcm24, 1),
        spec("TX2", "TX2.wav", SampleFormat::Pcm24, 1),
    ];
    let mut opts = TakeOptions::new(dir.clone(), "RF64 Unequal", RATE, start(), specs);
    opts.rf64_limit = 100_000;
    let mut take = Take::create(opts).unwrap();
    let mono = vec![0.1f32; RATE as usize]; // 48,000 frames = 144,000 bytes (> 100,000)
    take.write(0, &mono).unwrap();
    take.write(1, &mono).unwrap();
    take.flush().unwrap();
    drop(take);

    // Truncate TX2 below rf64_limit (10,000 frames = 30,000 bytes) + 1 stray byte.
    fs::OpenOptions::new()
        .write(true)
        .open(dir.join("TX2.wav"))
        .unwrap()
        .set_len(HEADER_LEN + 10_000 * 3 + 1)
        .unwrap();

    let report = recover_take(&dir, 100_000).unwrap();
    assert!(report.track_length_mismatch);
    assert_eq!(report.tracks[0].recovered_frames, 48_000);
    assert_eq!(report.tracks[1].recovered_frames, 10_000);
    assert_eq!(report.tracks[1].truncated_bytes, 1);

    let tx1_bytes = fs::read(dir.join("TX1.wav")).unwrap();
    let (riff, data, samples) = rf64_info(&tx1_bytes);
    assert_eq!(data, 48_000 * 3);
    assert_eq!(samples, 48_000);
    assert_eq!(riff, tx1_bytes.len() as u64 - 8);

    // TX2 fits in RIFF and opens in hound.
    let tx2_bytes = fs::read(dir.join("TX2.wav")).unwrap();
    assert_eq!(&tx2_bytes[0..4], b"RIFF");
    assert_eq!(wav_frames(&dir.join("TX2.wav")), (10_000, 1, RATE));
}

#[test]
fn legacy_recovery_take_toml_deserializes_cleanly() {
    let tmp = Tmp::new("legacy-recovery");
    let dir = tmp.path().join("t");
    fs::create_dir_all(&dir).unwrap();
    let legacy = r#"
version = 1
name = "Legacy"
state = "recovered"
rate = 48000
started = "2026-12-12T19:30:05"
time_reference = 0

[recovery]
frames = 12345
truncated_bytes = 2

[[track]]
name = "Mic"
file = "01 Mic.wav"
channels = 1
sample_format = "pcm24"
frames_written = 12345
frames_flushed = 12345
frames_synced = 12345
final_frames = 12345
"#;
    fs::write(dir.join(JOURNAL_FILE), legacy).unwrap();
    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.state, TakeState::Recovered);
    assert_eq!(j.frames(), 12345);
    assert_eq!(j.min_frames(), 12345);
    assert_eq!(j.max_frames(), 12345);
    assert!(!j.has_track_length_mismatch());
    let rec = j.recovery.as_ref().unwrap();
    assert_eq!(rec.frames, 12345);
    assert_eq!(rec.truncated_bytes, 2);
    assert!(rec.tracks.is_empty());
    assert!(!rec.track_length_mismatch);

    let summary = inspect_take(&dir).unwrap();
    assert_eq!(summary.frames, 12345);
    assert_eq!(summary.max_frames, 12345);
    assert!(!summary.track_length_mismatch);
    assert_eq!(summary.recovery_note, None);
}

#[test]
fn cut_mid_header_is_rebuilt() {
    for cut in [0u64, 5, 12, 100, 400, HEADER_LEN - 1] {
        let tmp = Tmp::new(&format!("midhdr{cut}"));
        let dir = killed_take(&tmp, DEFAULT_RF64_LIMIT);
        for f in ["01 PodMic.wav", "Mix.wav"] {
            fs::OpenOptions::new()
                .write(true)
                .open(dir.join(f))
                .unwrap()
                .set_len(cut)
                .unwrap();
        }
        let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
        assert_eq!(report.frames, 0, "cut at {cut}");
        assert!(report.tracks.iter().all(|t| t.header_rewritten));
        // A valid, empty file that hound opens.
        assert_eq!(
            wav_frames(&dir.join("01 PodMic.wav")),
            (0, 1, RATE),
            "cut at {cut}"
        );
        assert_eq!(
            wav_frames(&dir.join("Mix.wav")),
            (0, 2, RATE),
            "cut at {cut}"
        );
    }
}

#[test]
fn stale_header_is_fixed_from_file_size() {
    let tmp = Tmp::new("stale");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    // Audio reaches the disk, but the header was never updated (crash before the first flush).
    take.write(0, &vec![0.1; 30_000]).unwrap();
    take.write(1, &vec![0.1; 60_000]).unwrap();
    drop(take);
    let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(report.frames, 30_000);
    assert_eq!(wav_frames(&dir.join("01 PodMic.wav")).0, 30_000);
}

#[test]
fn missing_file_is_reported_and_others_recover() {
    let tmp = Tmp::new("missing");
    let dir = killed_take(&tmp, DEFAULT_RF64_LIMIT);
    fs::remove_file(dir.join("Mix.wav")).unwrap();
    let report = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert!(report.tracks[1].missing);
    assert_eq!(report.frames, 4 * RATE as u64);
}

// Minimal RF64 reader for the test: hound does not read RF64.
fn rf64_info(bytes: &[u8]) -> (u64, u64, u64) {
    assert_eq!(&bytes[0..4], b"RF64");
    assert_eq!(&bytes[4..8], &u32::MAX.to_le_bytes());
    assert_eq!(&bytes[12..16], b"ds64");
    let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
    let riff = u64_at(20);
    let data = u64_at(28);
    let samples = u64_at(36);
    assert_eq!(
        &bytes[HEADER_LEN as usize - 8..HEADER_LEN as usize - 4],
        b"data"
    );
    assert_eq!(
        &bytes[HEADER_LEN as usize - 4..HEADER_LEN as usize],
        &u32::MAX.to_le_bytes()
    );
    (riff, data, samples)
}

#[test]
fn rf64_above_the_limit_on_finish() {
    let tmp = Tmp::new("rf64");
    let dir = tmp.path().join("t");
    // 1000 bytes of audio is the limit; 1 s of mono 24-bit is 144 000 bytes.
    let mut take = new_take(&dir, 1000);
    feed(&mut take, 1);
    take.finish().unwrap();
    let bytes = fs::read(dir.join("01 PodMic.wav")).unwrap();
    let (riff, data, samples) = rf64_info(&bytes);
    assert_eq!(data, RATE as u64 * 3);
    assert_eq!(samples, RATE as u64);
    assert_eq!(riff, bytes.len() as u64 - 8);
    assert_eq!(&bytes[0..4], b"RF64");
}

#[test]
fn rf64_switch_survives_a_crash() {
    let tmp = Tmp::new("rf64crash");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, 100_000);
    feed(&mut take, 2);
    take.flush().unwrap();
    drop(take);
    // The writer went RF64 while recording, before any crash handling.
    let bytes = fs::read(dir.join("01 PodMic.wav")).unwrap();
    let (_, data, _) = rf64_info(&bytes);
    assert_eq!(data, 2 * RATE as u64 * 3);
    // Recovery keeps it RF64 and the lengths right.
    let report = recover_take(&dir, 100_000).unwrap();
    assert_eq!(report.frames, 2 * RATE as u64);
    let bytes = fs::read(dir.join("01 PodMic.wav")).unwrap();
    let (_, data, samples) = rf64_info(&bytes);
    assert_eq!((data, samples), (2 * RATE as u64 * 3, 2 * RATE as u64));
}

#[test]
fn small_files_stay_riff() {
    let tmp = Tmp::new("riff");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    feed(&mut take, 1);
    take.finish().unwrap();
    let bytes = fs::read(dir.join("01 PodMic.wav")).unwrap();
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[12..16], b"JUNK");
    // hound agrees.
    let r = hound::WavReader::new(Cursor::new(bytes)).unwrap();
    assert_eq!(r.duration(), RATE);
}

#[test]
fn silence_keeps_tracks_in_step() {
    let tmp = Tmp::new("silence");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    take.write(0, &vec![0.5; 1000]).unwrap();
    take.write_silence(0, 4000).unwrap();
    take.write(1, &vec![0.5; 2000]).unwrap();
    take.write_silence(1, 4000).unwrap();
    assert_eq!(take.frames(0), 5000);
    assert_eq!(take.frames(1), 5000);
    assert_eq!(take.position(), 5000);
    take.finish().unwrap();
    let mut r = hound::WavReader::open(dir.join("01 PodMic.wav")).unwrap();
    let s: Vec<i32> = r.samples::<i32>().map(|s| s.unwrap()).collect();
    assert_eq!(s.len(), 5000);
    assert!(s[1000..].iter().all(|&v| v == 0));
}

#[test]
fn bad_input_is_refused() {
    let tmp = Tmp::new("bad");
    let dir = tmp.path().join("t");
    let mut take = new_take(&dir, DEFAULT_RF64_LIMIT);
    assert!(
        take.write(1, &[0.0; 3]).is_err(),
        "3 samples is not whole stereo frames"
    );
    assert!(take.write(9, &[0.0]).is_err());
    let o = TakeOptions::new(
        tmp.path().join("u"),
        "x",
        RATE,
        start(),
        vec![spec("a", "../evil.wav", SampleFormat::Pcm24, 1)],
    );
    assert!(Take::create(o).is_err());
    // A second take in the same folder is refused.
    let o = TakeOptions::new(dir, "x", RATE, start(), tracks());
    assert!(Take::create(o).is_err());
}

// ---- naming ----

#[test]
fn names_are_never_unsafe() {
    let nasty = [
        "a/b",
        "a\\b",
        "12:30",
        "../../etc/passwd",
        "..",
        ".",
        "",
        "   ",
        "***???",
        "con",
        "NUL.txt",
        "COM1",
        "a\u{0}b\nc\td",
        "name.",
        "trailing space ",
        "\u{202e}rtl",
        "-rf",
        &"x".repeat(500),
        "Ünï©ode ✓ ok",
    ];
    for n in nasty {
        let s = naming::sanitize_component(n);
        assert!(!s.is_empty());
        assert!(
            !s.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0']),
            "{n:?} -> {s:?}"
        );
        assert!(!s.chars().any(char::is_control), "{n:?} -> {s:?}");
        assert!(
            !s.ends_with(['.', ' ']) && !s.starts_with(['.', '-']),
            "{n:?} -> {s:?}"
        );
        assert!(s.len() <= 120);
        assert_ne!(s, ".");
        assert_ne!(s, "..");
        let folder = naming::render_folder(naming::DEFAULT_FOLDER_TEMPLATE, n, &start()).unwrap();
        assert!(
            !folder.contains(['/', '\\', ':', '\0']),
            "{n:?} -> {folder:?}"
        );
        let file = naming::render_file(naming::DEFAULT_FILE_TEMPLATE, Some(1), n).unwrap();
        assert!(
            file.ends_with(".wav") && !file.contains(['/', '\\', ':', '\0']),
            "{file:?}"
        );
    }
    assert_eq!(naming::sanitize_component("12:30"), "12-30");
    assert_eq!(naming::sanitize_component("con"), "_con");
    assert_eq!(naming::sanitize_component("a  b"), "a b");
    assert_eq!(naming::sanitize_component("Ünï ✓"), "Ünï ✓");
}

#[test]
fn templates_render_like_the_plan() {
    let f = naming::render_folder("{date} {time} {name}", "Episode 12", &start()).unwrap();
    assert_eq!(f, "2026-12-12 1930 Episode 12");
    assert_eq!(
        naming::render_file("{n} {track}", Some(1), "PodMic USB").unwrap(),
        "01 PodMic USB.wav"
    );
    assert_eq!(
        naming::render_file("{n} {track}", None, "Mix").unwrap(),
        "Mix.wav"
    );
    let all =
        naming::render_files("{n} {track}", &["PodMic USB", "TX1", "TX1", "Mix"], true).unwrap();
    assert_eq!(
        all,
        ["01 PodMic USB.wav", "02 TX1.wav", "03 TX1.wav", "Mix.wav"]
    );
    let same = naming::render_files("{track}", &["TX", "TX"], false).unwrap();
    assert_eq!(same, ["TX.wav", "TX (2).wav"]);
    assert_eq!(
        naming::render_folder("{foo}", "x", &start()),
        Err(naming::TemplateError::UnknownField("foo".into()))
    );
    assert_eq!(
        naming::check_file_template("{n"),
        Err(naming::TemplateError::Unbalanced)
    );
    assert!(
        naming::check_folder_template("{date}/{name}").is_ok(),
        "slash in a template is sanitised"
    );
    let f = naming::render_folder("{date}/{name}", "x", &start()).unwrap();
    assert!(!f.contains('/'));
}

#[test]
fn take_dirs_are_unique() {
    let tmp = Tmp::new("dirs");
    let root = tmp.path().join("Norse Voice");
    let a = naming::create_take_dir(&root, "2026-12-12 1930 Ep").unwrap();
    let b = naming::create_take_dir(&root, "2026-12-12 1930 Ep").unwrap();
    assert_ne!(a, b);
    assert!(b.ends_with("2026-12-12 1930 Ep (2)"));
    assert!(a.starts_with(&root));
}

#[test]
fn default_folder_follows_xdg() {
    let home = Path::new("/home/exampleuser");
    let dirs = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_MUSIC_DIR=\"$HOME/Musikk\"\n";
    assert_eq!(
        naming::parse_user_dirs(dirs, home),
        Some(PathBuf::from("/home/exampleuser/Musikk"))
    );
    assert_eq!(
        naming::default_record_dir_from(None, Some(dirs), Some(home)),
        Some(PathBuf::from("/home/exampleuser/Musikk/Norse Voice"))
    );
    // The environment wins, if absolute.
    assert_eq!(
        naming::default_record_dir_from(Some("/srv/music"), Some(dirs), Some(home)),
        Some(PathBuf::from("/srv/music/Norse Voice"))
    );
    // Fallbacks.
    assert_eq!(
        naming::default_record_dir_from(None, None, Some(home)),
        Some(PathBuf::from("/home/exampleuser/Music/Norse Voice"))
    );
    assert_eq!(
        naming::default_record_dir_from(
            Some("relative"),
            Some("XDG_MUSIC_DIR=\"nope\""),
            Some(home)
        ),
        Some(PathBuf::from("/home/exampleuser/Music/Norse Voice"))
    );
    assert_eq!(naming::default_record_dir_from(None, None, None), None);
}

// ---- disk ----

fn fmt(sf: SampleFormat, ch: u16) -> Format {
    Format {
        sample_format: sf,
        channels: ch,
        rate: RATE,
    }
}

#[test]
fn bytes_per_second_matches_the_plan() {
    // Mono 24-bit at 48 kHz is 144 kB/s.
    assert_eq!(
        disk::bytes_per_second(&[fmt(SampleFormat::Pcm24, 1)]),
        144_000
    );
    // Three raw tracks and a float stereo mix: about 2.9 GB an hour.
    let set = [
        fmt(SampleFormat::Pcm24, 1),
        fmt(SampleFormat::Pcm24, 1),
        fmt(SampleFormat::Pcm24, 1),
        fmt(SampleFormat::Float32, 2),
    ];
    let bps = disk::bytes_per_second(&set);
    assert_eq!(bps, 3 * 144_000 + 384_000);
    let per_hour = bps * 3600;
    assert!((2.8e9..3.1e9).contains(&(per_hour as f64)), "{per_hour}");
}

#[test]
fn disk_warnings() {
    let bps = 144_000;
    // 212 GB free is about 409 hours of one track.
    assert_eq!(disk::seconds_left(212_000_000_000, bps), 1_472_222);
    assert!(matches!(
        disk::assess(212_000_000_000, bps),
        DiskStatus::Ok { .. }
    ));
    // 30 minutes is 259.2 MB, but below 500 MB we stop; so use a big rate to see the warning.
    let big = 1_000_000;
    assert!(matches!(
        disk::assess(2_000_000_000, big),
        DiskStatus::Ok { seconds_left: 2000 }
    ));
    assert_eq!(
        disk::assess(1_799_000_000, big),
        DiskStatus::Low { seconds_left: 1799 }
    );
    assert_eq!(
        disk::assess(1_800_000_000, big),
        DiskStatus::Ok { seconds_left: 1800 }
    );
    // Stop below 500 MB, whatever the rate.
    assert!(disk::assess(499_999_999, bps).should_stop());
    assert!(!disk::assess(500_000_000, bps).should_stop());
    assert!(disk::assess(0, bps).should_stop());
    // Zero bytes per second does not divide by zero.
    assert_eq!(disk::seconds_left(10, 0), 10);
}

#[test]
fn disk_check_uses_the_injected_function() {
    let fake = |_: &Path| Ok(1_000_000_000u64);
    let s = disk::check(Path::new("/anywhere"), 1_000_000, &fake).unwrap();
    assert_eq!(s, DiskStatus::Low { seconds_left: 1000 });
    let broken = |_: &Path| Err(std::io::Error::other("gone"));
    assert!(disk::check(Path::new("/anywhere"), 1, &broken).is_err());
    // The real statvfs answers for a temp folder.
    let tmp = Tmp::new("statvfs");
    assert!(disk::free_space(tmp.path()).unwrap() > 0);
}

#[test]
fn civil_time_from_unix() {
    let t = CivilTime::from_unix_utc(0);
    assert_eq!((t.year, t.month, t.day, t.hour), (1970, 1, 1, 0));
    let t = CivilTime::from_unix_utc(1_797_103_805); // 2026-12-12 19:30:05 UTC
    assert_eq!(t.to_iso(), "2026-12-12T19:30:05");
    assert_eq!(CivilTime::parse_iso(&t.to_iso()), Some(t));
}

#[test]
fn soundboard_marker_and_stereo_float32_track_round_trip() {
    let tmp = Tmp::new("soundboard");
    let dir = tmp.path().join("t");
    let mut track_list = tracks();
    track_list.push(spec(
        "Soundboard",
        SOUNDBOARD_TRACK_FILE,
        SampleFormat::Float32,
        2,
    ));
    let opts = TakeOptions::new(dir.clone(), "Soundboard Take", RATE, start(), track_list);
    let mut take = Take::create(opts).unwrap();

    let block = (RATE / 10) as usize;
    let mono = vec![0.1f32; block];
    let stereo_mix = vec![0.2f32; block * 2];
    let stereo_sb: Vec<f32> = (0..block)
        .flat_map(|i| [0.25f32, -0.25f32 + (i as f32 * 0.0)])
        .collect();
    take.write(0, &mono).unwrap();
    take.write(1, &stereo_mix).unwrap();
    take.write(2, &stereo_sb).unwrap();
    take.soundboard_marker(block as u64, "Default: Applause")
        .unwrap();
    take.write(0, &mono).unwrap();
    take.write(1, &stereo_mix).unwrap();
    take.write(2, &stereo_sb).unwrap();
    take.finish().unwrap();

    let j = Journal::read(&dir).unwrap();
    assert_eq!(j.tracks.len(), 3);
    assert_eq!(j.tracks[2].file, SOUNDBOARD_TRACK_FILE);
    assert_eq!(j.tracks[2].channels, 2);
    assert_eq!(j.tracks[2].sample_format, SampleFormat::Float32);
    assert_eq!(j.markers.len(), 1);
    assert_eq!(j.markers[0].kind, MarkerKind::Soundboard);
    assert_eq!(j.markers[0].frame, block as u64);
    assert_eq!(j.markers[0].label, "Default: Applause");

    // Verify TOML wire format uses `kind = "soundboard"`.
    let raw_toml = fs::read_to_string(dir.join(JOURNAL_FILE)).unwrap();
    assert!(
        raw_toml.contains(r#"kind = "soundboard""#),
        "expected kind = \"soundboard\" in take.toml:\n{raw_toml}"
    );

    let r = hound::WavReader::open(dir.join(SOUNDBOARD_TRACK_FILE)).unwrap();
    assert_eq!(r.spec().channels, 2);
    assert_eq!(r.spec().sample_rate, RATE);
    assert_eq!(r.spec().sample_format, hound::SampleFormat::Float);
    assert_eq!(r.spec().bits_per_sample, 32);
    assert_eq!(r.duration(), (block * 2) as u32);
}
