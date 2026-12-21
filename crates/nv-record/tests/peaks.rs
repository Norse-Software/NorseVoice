//! S6: the peak pyramid equals brute force, level choice, the `.nvpk` file, rebuild from WAV.

use nv_record::peaks::{
    self, BASE_FRAMES, ColumnKind, Detail, LEVELS, PEAKS_VERSION, PeakBuilder, PeakRebuild,
    PeakWriter, Pyramid, active_rebuilds, bucket_frames, quantize,
};
use nv_record::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("nv-peaks-test-{}-{tag}", std::process::id()));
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

/// A small deterministic generator (xorshift), so the tests need no extra crate.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn sample(&mut self) -> f32 {
        // Uniform in -1.1..1.1: includes values that clip.
        (self.next() % 22_000) as f32 / 10_000.0 - 1.1
    }
}

fn random_signal(frames: usize, channels: usize, seed: u64) -> Vec<f32> {
    let mut r = Rng(seed | 1);
    (0..frames * channels).map(|_| r.sample()).collect()
}

/// The reference: min/max/rms per bucket by looking at every frame.
fn brute(samples: &[f32], channels: usize, level: usize) -> Vec<(i16, i16, f64)> {
    let b = bucket_frames(level) as usize;
    let frames = samples.len() / channels;
    let mut out = Vec::new();
    for start in (0..frames).step_by(b) {
        let end = (start + b).min(frames);
        for c in 0..channels {
            let (mut mn, mut mx, mut sq) = (f32::INFINITY, f32::NEG_INFINITY, 0f64);
            for f in start..end {
                let s = samples[f * channels + c].clamp(-1.0, 1.0);
                mn = mn.min(s);
                mx = mx.max(s);
                sq += f64::from(s) * f64::from(s);
            }
            out.push((
                quantize(mn),
                quantize(mx),
                (sq / (end - start) as f64).sqrt() * 65535.0,
            ));
        }
    }
    out
}

fn assert_equals_brute(p: &Pyramid, samples: &[f32], channels: usize) {
    assert_eq!(p.frames as usize, samples.len() / channels);
    #[allow(clippy::needless_range_loop)]
    for level in 0..LEVELS {
        let want = brute(samples, channels, level);
        assert_eq!(
            p.levels[level].len(),
            want.len(),
            "level {level} bucket count"
        );
        for (i, (got, w)) in p.levels[level].iter().zip(&want).enumerate() {
            assert_eq!((got.min, got.max), (w.0, w.1), "level {level} bucket {i}");
            assert!(
                (f64::from(got.rms) - w.2).abs() <= 1.0,
                "level {level} bucket {i} rms {} vs {}",
                got.rms,
                w.2
            );
        }
    }
}

#[test]
fn pyramid_equals_brute_force_on_random_signals() {
    // Odd lengths, so every level ends in a partial bucket; mono and stereo.
    for (frames, ch, seed) in [
        (64 * 8 * 8 * 3 + 37, 1, 7u64),
        (64 * 8 * 8 * 8 + 1, 2, 99),
        (63, 1, 3),
        (64, 1, 4),
        (1, 2, 5),
    ] {
        let s = random_signal(frames, ch, seed);
        let mut b = PeakBuilder::new(ch as u16, 48_000);
        b.push(&s);
        assert_equals_brute(&b.pyramid(), &s, ch);
    }
    // The empty pyramid.
    let b = PeakBuilder::new(1, 48_000);
    assert!(b.pyramid().levels.iter().all(Vec::is_empty));
}

#[test]
fn block_size_does_not_matter() {
    let s = random_signal(40_000, 2, 11);
    let mut whole = PeakBuilder::new(2, 48_000);
    whole.push(&s);
    let mut parts = PeakBuilder::new(2, 48_000);
    let mut at = 0;
    let mut n = 1;
    while at < s.len() {
        let end = (at + n * 2).min(s.len());
        parts.push(&s[at..end]);
        at = end;
        n = n * 3 % 5000 + 1;
    }
    assert_eq!(whole.pyramid(), parts.pyramid());
    // Silence is the same as zeros.
    let mut a = PeakBuilder::new(1, 48_000);
    a.push_silence(10_000);
    let mut b = PeakBuilder::new(1, 48_000);
    b.push(&vec![0.0; 10_000]);
    assert_eq!(a.pyramid(), b.pyramid());
}

#[test]
fn non_finite_samples_are_silence() {
    let mut b = PeakBuilder::new(1, 48_000);
    b.push(&[f32::NAN, f32::INFINITY, -f32::INFINITY, 0.5]);
    let p = b.pyramid();
    assert_eq!((p.levels[0][0].min, p.levels[0][0].max), (0, quantize(0.5)));
}

#[test]
fn level_choice_never_gives_more_than_8_buckets_per_pixel() {
    assert_eq!(peaks::select(0.5), Detail::Samples);
    assert_eq!(peaks::select(1.0), Detail::Raw);
    assert_eq!(peaks::select(63.9), Detail::Raw);
    assert!(matches!(
        peaks::select(64.0),
        Detail::Level {
            level: 0,
            per_pixel: 1,
            ..
        }
    ));
    assert!(matches!(
        peaks::select(511.0),
        Detail::Level {
            level: 0,
            per_pixel: 8,
            ..
        }
    ));
    assert!(matches!(
        peaks::select(512.0),
        Detail::Level {
            level: 1,
            per_pixel: 1,
            ..
        }
    ));
    // The table of section 6.5: levels 4096, 32 768 and 262 144 frames.
    assert!(matches!(
        peaks::select(4096.0),
        Detail::Level { level: 2, .. }
    ));
    assert!(matches!(
        peaks::select(262_144.0),
        Detail::Level { level: 4, .. }
    ));
    // A sweep over zoom: 64 frames per pixel up to a very long take on a narrow window.
    let mut spp = 64.0;
    while spp < 1e8 {
        match peaks::select(spp) {
            Detail::Level {
                bucket_frames: bf,
                per_pixel,
                level,
            } => {
                assert!(
                    bf as f64 <= spp,
                    "bucket {bf} larger than {spp} frames per pixel"
                );
                assert!(
                    per_pixel <= 8,
                    "{per_pixel} buckets per pixel at {spp}, level {level}"
                );
            }
            d => panic!("{d:?} at {spp}"),
        }
        spp *= 1.037;
    }
}

#[test]
fn columns_merge_at_most_9_buckets_and_match_brute_force() {
    let frames = 600_000usize;
    let s = random_signal(frames, 1, 21);
    let mut b = PeakBuilder::new(1, 48_000);
    b.push(&s);
    let p = b.pyramid();
    let mut rng = Rng(5);
    for _ in 0..200 {
        let spp = 64.0 + (rng.next() % 40_000) as f64 / 10.0 * (1 + rng.next() % 12) as f64;
        let start = rng.next() % 100_000;
        let cols = p.columns(0, start, spp, 500).unwrap();
        assert!(
            cols.max_buckets_per_pixel <= 9,
            "{} at spp {spp}",
            cols.max_buckets_per_pixel
        );
        // Each column covers every frame in its window: its min/max bound the raw min/max.
        for (px, col) in cols.columns.iter().enumerate().take(40) {
            let lo = (start as f64 + px as f64 * spp) as usize;
            let hi = ((start as f64 + (px + 1) as f64 * spp) as usize).min(frames);
            if lo >= frames {
                assert!(col.is_none());
                continue;
            }
            let c = col.unwrap();
            let raw = &s[lo..hi.max(lo + 1)];
            let mn = raw.iter().fold(f32::INFINITY, |a, b| a.min(*b));
            let mx = raw.iter().fold(f32::NEG_INFINITY, |a, b| a.max(*b));
            assert!(c.min <= quantize(mn) && c.max >= quantize(mx));
        }
    }
    // Past the end there is nothing; the raw detail levels give no columns.
    assert!(
        p.columns(0, 10_000_000, 100.0, 4)
            .unwrap()
            .columns
            .iter()
            .all(Option::is_none)
    );
    assert!(p.columns(0, 0, 10.0, 4).is_none());
}

#[test]
fn a_three_hour_source_gives_the_right_overview() {
    // Generated, no big file. 8 kHz keeps the test quick; the pyramid does not care about the rate.
    let rate = 8000u32;
    let frames = 3 * 3600 * u64::from(rate);
    let block: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
    let mut b = PeakBuilder::new(1, rate);
    let mut left = frames;
    while left > 0 {
        let n = left.min(block.len() as u64) as usize;
        b.push(&block[..n]);
        left -= n as u64;
    }
    let p = b.pyramid();
    assert_eq!(p.frames, frames);
    for level in 0..LEVELS {
        assert_eq!(
            p.bucket_count(level) as u64,
            frames.div_ceil(bucket_frames(level))
        );
    }
    // The top overview is a handful of buckets and all of them peak at the sine's amplitude.
    let top = LEVELS - 1;
    for i in 0..p.bucket_count(top) {
        let pk = p.peak(top, i, 0);
        assert!(pk.max >= quantize(0.49) && pk.min <= quantize(-0.49));
    }
    // 3 h over 1920 px is 45 000 frames per pixel at 8 kHz: level 3 or 4, at most 8 buckets.
    let spp = frames as f64 / 1920.0;
    let cols = p.columns(0, 0, spp, 1920).unwrap();
    assert!(cols.max_buckets_per_pixel <= 9);
    assert!(cols.columns.iter().all(Option::is_some));
}

#[test]
fn the_file_roundtrips_and_a_crash_leaves_it_readable() {
    let tmp = Tmp::new("file");
    let path = peaks::peaks_path(tmp.path(), "01 PodMic.wav");
    assert!(path.ends_with("peaks/01 PodMic.wav.nvpk"));
    let s = random_signal(100_000, 2, 33);
    let mut w = PeakWriter::create(&path, 2, 48_000).unwrap();
    w.push(&s[..60_000]);
    w.flush().unwrap();
    // While recording the file can already be read; it is not complete.
    let mid = Pyramid::read(&path).unwrap();
    assert!(!mid.complete);
    assert_eq!(mid.frames, 30_000);
    assert_eq!(mid.bucket_count(0), 30_000 / 64);
    w.push(&s[60_000..]);
    let fin = w.finish().unwrap();
    let back = Pyramid::read(&path).unwrap();
    assert!(back.complete);
    assert_eq!(back, fin);
    assert_equals_brute(&back, &s, 2);

    // A crash after the last flush: the tail records are missing, the rest reads fine.
    let mut w = PeakWriter::create(&path, 2, 48_000).unwrap();
    w.push(&s);
    w.flush().unwrap();
    drop(w);
    let crashed = Pyramid::read(&path).unwrap();
    assert!(!crashed.complete);
    assert_eq!(crashed.bucket_count(0), 100_000 / 64);
    // Cut in the middle of a record: still readable.
    let len = fs::metadata(&path).unwrap().len();
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(len - 7).unwrap();
    drop(f);
    assert!(Pyramid::read(&path).is_ok());
}

#[test]
fn the_file_is_versioned_and_compact() {
    let tmp = Tmp::new("version");
    let path = tmp.path().join("x.nvpk");
    let mut w = PeakWriter::create(&path, 1, 48_000).unwrap();
    w.push_silence(48_000 * 10);
    w.finish().unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], b"NVPK");
    assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), PEAKS_VERSION);
    // Level 0 has 750 buckets per second; 6 bytes each, plus a little for the other levels.
    assert!(
        bytes.len() < 32 + 10 * 750 * 6 * 8 / 7 + 400,
        "{} bytes",
        bytes.len()
    );
    let mut bad = bytes.clone();
    bad[4] = 9;
    fs::write(&path, &bad).unwrap();
    assert!(Pyramid::read(&path).is_err_and(|e| e.to_string().contains("version")));
    bad[..4].copy_from_slice(b"RIFF");
    fs::write(&path, &bad).unwrap();
    assert!(Pyramid::read(&path).is_err());
}

fn write_take(
    dir: &Path,
    sample_format: SampleFormat,
    ch: u16,
    frames: usize,
) -> (PathBuf, Vec<f32>) {
    let start = CivilTime::from_unix_utc(1_800_000_000);
    let mut take = Take::create(TakeOptions::new(
        dir.join("take"),
        "Peaks",
        48_000,
        start,
        vec![TrackSpec {
            name: "A".into(),
            file_name: "a.wav".into(),
            sample_format,
            channels: ch,
        }],
    ))
    .unwrap();
    let s: Vec<f32> = random_signal(frames, usize::from(ch), 77)
        .into_iter()
        .map(|x| x.clamp(-1.0, 1.0))
        .collect();
    take.write(0, &s).unwrap();
    take.finish().unwrap();
    (dir.join("take").join("a.wav"), s)
}

#[test]
fn rebuild_from_wav_matches_the_signal_and_can_be_cancelled() {
    let tmp = Tmp::new("rebuild");
    for (fmt, ch) in [(SampleFormat::Float32, 1u16), (SampleFormat::Pcm24, 2)] {
        let dir = tmp.path().join(format!("{fmt:?}"));
        fs::create_dir_all(&dir).unwrap();
        let (wav, s) = write_take(&dir, fmt, ch, 200_000);
        let mut calls = 0;
        let out = dir.join("a.nvpk");
        let p = peaks::rebuild_from_wav(&wav, Some(&out), &mut |done, total| {
            calls += 1;
            assert!(done <= total);
            true
        })
        .unwrap()
        .unwrap();
        assert!(calls >= 3, "progress is reported per block");
        // 24-bit audio is rounded to 24 bits; compare against the decoded file.
        let decoded: Vec<f32> = match fmt {
            SampleFormat::Float32 => s.clone(),
            SampleFormat::Pcm24 => hound::WavReader::open(&wav)
                .unwrap()
                .samples::<i32>()
                .map(|v| v.unwrap() as f32 / 8_388_608.0)
                .collect(),
        };
        assert_equals_brute(&p, &decoded, usize::from(ch));
        assert_eq!(Pyramid::read(&out).unwrap(), p);

        // Cancel after the first block.
        let r = peaks::rebuild_from_wav(&wav, None, &mut |_, _| false).unwrap();
        assert!(r.is_none());
    }
    assert!(peaks::rebuild_from_wav(&tmp.path().join("nope.wav"), None, &mut |_, _| true).is_err());
    let junk = tmp.path().join("junk.wav");
    fs::write(&junk, b"not a wav file at all").unwrap();
    assert!(peaks::rebuild_from_wav(&junk, None, &mut |_, _| true).is_err());
}

#[test]
fn rebuild_reads_a_wav_that_is_still_being_written() {
    let tmp = Tmp::new("live");
    let start = CivilTime::from_unix_utc(1_800_000_000);
    let mut take = Take::create(TakeOptions::new(
        tmp.path().join("take"),
        "Live",
        48_000,
        start,
        vec![TrackSpec {
            name: "A".into(),
            file_name: "a.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        }],
    ))
    .unwrap();
    take.write(0, &vec![0.25; 48_000]).unwrap();
    take.flush().unwrap();
    // The header has been updated by the flush: 1 s of audio.
    let p = peaks::rebuild_from_wav(&tmp.path().join("take").join("a.wav"), None, &mut |_, _| {
        true
    })
    .unwrap()
    .unwrap();
    assert_eq!(p.frames, 48_000);
    assert_eq!(p.levels[0][0].max, quantize(0.25));
    assert_eq!(BASE_FRAMES, 64);
}

static BG_TEST_LOCK: Mutex<()> = Mutex::new(());

fn has_rebuild_os_thread() -> bool {
    let Ok(entries) = fs::read_dir("/proc/self/task") else {
        return false;
    };
    for entry in entries.flatten() {
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm"))
            && comm.trim().starts_with("nv-peaks-rebuil")
        {
            return true;
        }
    }
    false
}

/// The system can list a thread for a moment after it was joined.
fn rebuild_os_threads_end() -> bool {
    (0..500).any(|_| {
        let gone = !has_rebuild_os_thread();
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        gone
    })
}

#[test]
fn background_rebuild_matches_inline_writer_reports_progress_and_exits_cleanly() {
    let _guard = BG_TEST_LOCK.lock().unwrap();
    let tmp = Tmp::new("bg-ok");
    let (wav, _samples) = write_take(tmp.path(), SampleFormat::Pcm24, 2, 300_000);

    // Inline reference via rebuild_from_wav (and PeakWriter).
    let ref_path = tmp.path().join("ref.nvpk");
    let expected = peaks::rebuild_from_wav(&wav, Some(&ref_path), &mut |_, _| true)
        .unwrap()
        .unwrap();

    let reports = Arc::new(Mutex::new(Vec::<f32>::new()));
    let reports_cb = Arc::clone(&reports);
    let out = tmp.path().join("peaks").join("a.wav.nvpk");
    let job = PeakRebuild::spawn_with(
        &wav,
        Some(out.clone()),
        Arc::new(AtomicBool::new(false)),
        Some(Box::new(move |frac| {
            reports_cb.lock().unwrap().push(frac);
        })),
    )
    .unwrap();

    let result = job.join().unwrap().unwrap();
    assert_eq!(result, expected);
    assert_eq!(Pyramid::read(&out).unwrap(), expected);
    assert_eq!(fs::read(&out).unwrap(), fs::read(&ref_path).unwrap());

    let seen = reports.lock().unwrap();
    assert!(seen.len() >= 4, "expected block progress reports: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    assert!((*seen.last().unwrap() - 1.0).abs() < 1e-6);
    assert!(seen.iter().all(|f| (0.0..=1.0).contains(f)));

    // Zero idle threads after completion.
    assert_eq!(active_rebuilds(), 0);
    assert!(rebuild_os_threads_end());
}

#[test]
fn background_rebuild_empty_wav_reaches_full_progress() {
    let _guard = BG_TEST_LOCK.lock().unwrap();
    let tmp = Tmp::new("bg-empty");
    let (wav, _) = write_take(tmp.path(), SampleFormat::Float32, 1, 0);
    let out = tmp.path().join("empty.nvpk");

    let reports = Arc::new(Mutex::new(Vec::<f32>::new()));
    let reports_cb = Arc::clone(&reports);
    let job = PeakRebuild::spawn_with(
        &wav,
        Some(out.clone()),
        Arc::new(AtomicBool::new(false)),
        Some(Box::new(move |frac| {
            reports_cb.lock().unwrap().push(frac);
        })),
    )
    .unwrap();
    let p = job.join().unwrap().unwrap();
    assert_eq!(p.frames, 0);
    assert_eq!(Pyramid::read(&out).unwrap(), p);
    assert_eq!(reports.lock().unwrap().last().copied(), Some(1.0));
    assert_eq!(active_rebuilds(), 0);
}

#[test]
fn background_rebuild_cancel_mid_rebuild_preserves_existing_file_and_cleans_temp() {
    let _guard = BG_TEST_LOCK.lock().unwrap();
    let tmp = Tmp::new("bg-cancel");
    // Pre-existing valid peak file that must remain completely untouched on cancellation.
    let out = tmp.path().join("track.nvpk");
    let mut w = PeakWriter::create(&out, 1, 48_000).unwrap();
    w.push(&vec![0.33; 1024]);
    let sentinel = w.finish().unwrap();
    let sentinel_bytes = fs::read(&out).unwrap();

    // Large enough WAV for multiple 64k-frame blocks.
    let (wav, _) = write_take(tmp.path(), SampleFormat::Float32, 1, 400_000);

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = Arc::clone(&cancel);
    let first_progress = Arc::new(Mutex::new(None::<f32>));
    let fp_cb = Arc::clone(&first_progress);

    let job = PeakRebuild::spawn_with(
        &wav,
        Some(out.clone()),
        cancel,
        Some(Box::new(move |frac| {
            let mut slot = fp_cb.lock().unwrap();
            if slot.is_none() {
                *slot = Some(frac);
                cancel_cb.store(true, Ordering::Release);
            }
        })),
    )
    .unwrap();

    let res = job.join().unwrap();
    assert!(res.is_none(), "cancelled rebuild must return Ok(None)");
    let p = first_progress.lock().unwrap().unwrap();
    assert!(p > 0.0 && p < 1.0, "cancelled mid-rebuild at {p}");

    // Existing file was not corrupted or overwritten.
    assert_eq!(fs::read(&out).unwrap(), sentinel_bytes);
    assert_eq!(Pyramid::read(&out).unwrap(), sentinel);

    // No leftover temp files in directory.
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    assert_eq!(active_rebuilds(), 0);
    assert!(rebuild_os_threads_end());
}

#[test]
fn dropping_background_rebuild_cancels_and_joins_without_leaking_threads() {
    let _guard = BG_TEST_LOCK.lock().unwrap();
    let tmp = Tmp::new("bg-drop");
    let (wav, _) = write_take(tmp.path(), SampleFormat::Pcm24, 2, 500_000);
    let out = tmp.path().join("drop.nvpk");

    let job = PeakRebuild::spawn(&wav, Some(out.clone())).unwrap();
    job.cancel();
    assert!(job.is_cancelled());
    drop(job);

    assert_eq!(active_rebuilds(), 0);
    assert!(rebuild_os_threads_end());
    assert!(!out.exists(), "cancelled before finishing leaves no output");

    // Invalid WAV returns error and does not leak threads.
    let err = PeakRebuild::spawn(tmp.path().join("missing.wav"), None)
        .unwrap()
        .join();
    assert!(err.is_err());
    assert_eq!(active_rebuilds(), 0);
}

fn make_take_and_pyramid(
    dir: &Path,
    samples: &[f32],
    channels: u16,
) -> (PathBuf, Pyramid, EditList) {
    let start = CivilTime::from_unix_utc(1_800_000_000);
    let take_dir = dir.join("take");
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "EditPeaks",
        48_000,
        start,
        vec![TrackSpec {
            name: "A".into(),
            file_name: "a.wav".into(),
            sample_format: SampleFormat::Float32,
            channels,
        }],
    ))
    .unwrap();
    take.write(0, samples).unwrap();
    take.finish().unwrap();

    let wav_path = take_dir.join("a.wav");
    let mut b = PeakBuilder::new(channels, 48_000);
    b.push(samples);
    let pyramid = b.pyramid();
    let edits = EditList::new(&take_dir, 48_000);
    (wav_path, pyramid, edits)
}

#[test]
fn edited_columns_match_raw_columns_when_unedited() {
    let tmp = Tmp::new("ed-unedited");
    let s = random_signal(100_000, 1, 51)
        .into_iter()
        .map(|x| x.clamp(-1.0, 1.0))
        .collect::<Vec<_>>();
    let (_wav, pyr, edits) = make_take_and_pyramid(tmp.path(), &s, 1);

    let spp = 200.0;
    let pixels = 500usize;
    let raw_cols = pyr.columns(0, 0, spp, pixels).unwrap();
    let ed_cols = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, 100_000, pixels)
        .unwrap();

    assert_eq!(ed_cols.level, raw_cols.level);
    assert_eq!(ed_cols.columns.len(), raw_cols.columns.len());
    for (got, want) in ed_cols.columns.iter().zip(&raw_cols.columns) {
        match (got, want) {
            (Some(g), Some(w)) => {
                assert_eq!(g.as_column(), *w);
                assert_eq!(g.kind, ColumnKind::Audio);
                assert!(!g.is_silence());
                assert!(!g.has_silence());
            }
            (None, None) => {}
            _ => panic!("mismatch {got:?} vs {want:?}"),
        }
    }
}

#[test]
fn edited_columns_skip_cuts_zero_silences_and_apply_nudge_shifts() {
    let tmp = Tmp::new("ed-ops");
    // Build 12,800 frames (200 buckets of 64 frames) with distinct amplitude zones:
    //   [0, 3200)     -> +/- 0.20
    //   [3200, 6400)  -> +/- 0.95 (to be cut!)
    //   [6400, 9600)  -> +/- 0.40
    //   [9600, 12800) -> +/- 0.60
    let mut s = Vec::with_capacity(12_800);
    for i in 0..12_800 {
        let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
        let amp = match i {
            0..3200 => 0.20,
            3200..6400 => 0.95,
            6400..9600 => 0.40,
            _ => 0.60,
        };
        s.push(sign * amp);
    }
    let (wav, pyr, mut edits) = make_take_and_pyramid(tmp.path(), &s, 1);
    let now = CivilTime::from_unix_utc(1_800_000_000);

    // 1. Cut the loud [3200, 6400) region. Edited length becomes 9600.
    edits
        .apply(
            Caller::User,
            "cut loud",
            &[Op::Cut {
                from: 3200,
                to: 6400,
                why: "you".into(),
            }],
            None,
            now,
        )
        .unwrap();
    let edited_len = edits.edited_len(pyr.frames);
    assert_eq!(edited_len, 9600);

    // 150 columns => 64 frames per column.
    let cols = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, edited_len, 150)
        .unwrap();
    assert_eq!(cols.columns.len(), 150);
    for (idx, col) in cols.columns.iter().enumerate() {
        let c = col.unwrap();
        assert_eq!(c.kind, ColumnKind::Audio);
        let expected_amp = match idx {
            0..50 => 0.20,
            50..100 => 0.40,
            _ => 0.60,
        };
        assert_eq!(c.max, quantize(expected_amp), "col {idx}");
        assert_eq!(c.min, quantize(-expected_amp), "col {idx}");
        assert!(
            c.max < quantize(0.90),
            "cut region leaked into col {idx}: {c:?}"
        );
    }

    // 2. Insert Digital silence at raw [6400, 7680) (edited [3200, 4480))
    //    and RoomTone silence at raw [7680, 8960) (edited [4480, 5760)).
    edits
        .apply(
            Caller::Agent,
            "silence",
            &[
                Op::Silence {
                    track: "A".into(),
                    from: 6400,
                    to: 7680,
                    fill: SilenceFill::Digital,
                },
                Op::Silence {
                    track: "A".into(),
                    from: 7680,
                    to: 8960,
                    fill: SilenceFill::RoomTone,
                },
            ],
            None,
            now,
        )
        .unwrap();
    let cols = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, edited_len, 150)
        .unwrap();
    // Digital silence: cols 50..70 (edited 3200..4480).
    for col in &cols.columns[50..70] {
        let c = col.unwrap();
        assert_eq!(
            (c.min, c.max, c.rms, c.kind),
            (0, 0, 0, ColumnKind::DigitalSilence)
        );
        assert!(c.is_silence());
    }
    // RoomTone silence: cols 70..90 (edited 4480..5760).
    for col in &cols.columns[70..90] {
        let c = col.unwrap();
        assert_eq!(
            (c.min, c.max, c.rms, c.kind),
            (0, 0, 0, ColumnKind::RoomToneSilence)
        );
        assert!(c.is_silence());
    }
    // Audio resumes at col 90..100 (raw 8960..9600 => amp 0.40).
    for col in &cols.columns[90..100] {
        let c = col.unwrap();
        assert_eq!(c.kind, ColumnKind::Audio);
        assert_eq!(c.max, quantize(0.40));
    }

    // Check Mixed boundary column when straddling audio + silence (15 columns => 640 frames/col).
    let coarse = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, edited_len, 15)
        .unwrap();
    // Col 6 covers edited 3840..4480 (all DigitalSilence), col 8 covers edited 5120..5760 (all RoomTone),
    // col 10 covers 6400..7040 (all Audio). Let's slice 3200..4480 with 1 col covering half audio/half silence:
    let straddle = pyr
        .edited_columns_for_edits(0, "A", &edits, 2880, 3520, 1)
        .unwrap();
    let sc = straddle.columns[0].unwrap();
    assert_eq!(sc.kind, ColumnKind::Mixed);
    assert!(sc.has_silence() && !sc.is_silence());
    assert_eq!(sc.max, quantize(0.20));
    assert!(coarse.columns[6].unwrap().is_silence());

    // 3. Undo silences and test positive & negative Nudge.
    edits.undo(None).unwrap();
    edits
        .apply(
            Caller::User,
            "nudge later",
            &[Op::Nudge {
                track: "A".into(),
                samples: 640,
            }],
            None,
            now,
        )
        .unwrap();
    let nudged_pos = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, edited_len, 150)
        .unwrap();
    // First 10 cols (0..640) are leading digital silence gap from positive nudge.
    for col in &nudged_pos.columns[..10] {
        let c = col.unwrap();
        assert_eq!(
            (c.min, c.max, c.rms, c.kind),
            (0, 0, 0, ColumnKind::DigitalSilence)
        );
    }
    // Next 50 cols (640..3840) map to raw [0..3200) (amp 0.20), wait: raw 2560..3200 is cut at 3200,
    // so common 640..3200 (cols 10..50) reads raw [0..2560) (amp 0.20).
    for col in &nudged_pos.columns[10..50] {
        assert_eq!(col.unwrap().max, quantize(0.20));
    }

    // Negative nudge (-640): shifts track earlier, leaving trailing silence at the end.
    edits
        .apply(
            Caller::User,
            "nudge earlier",
            &[Op::Nudge {
                track: "A".into(),
                samples: -640,
            }],
            None,
            now,
        )
        .unwrap();
    let nudged_neg = pyr
        .edited_columns_for_edits(0, "A", &edits, 0, edited_len, 150)
        .unwrap();
    // Trailing 10 cols (140..150, edited 8960..9600) correspond to raw 12800..13440 => silence!
    for col in &nudged_neg.columns[140..150] {
        let c = col.unwrap();
        assert_eq!(
            (c.min, c.max, c.rms, c.kind),
            (0, 0, 0, ColumnKind::DigitalSilence)
        );
    }
    // Col 40..50 (edited 2560..3200, common 2560..3200 -> raw 3200..3840) pulls in the 0.95 region!
    assert_eq!(nudged_neg.columns[40].unwrap().max, quantize(0.95));

    // 4. Window slicing across cut boundary + past edited_len + sub-64 spp with WAV fallback.
    edits.undo(None).unwrap(); // back to +640 nudge
    edits.undo(None).unwrap(); // back to only Cut [3200, 6400)
    // Slice [3190, 3210) with 20 columns (1 frame per column) using WAV fallback:
    let plan = edits.plan_track("A", pyr.frames);
    let fine = pyr
        .edited_columns_with_wav(Some(&wav), 0, &plan, 3190, 3210, 20)
        .unwrap();
    assert_eq!(fine.columns.len(), 20);
    // First 10 frames (3190..3200) have +/-0.20; next 10 frames (3200..3210 edited = 6400..6410 raw) have +/-0.40!
    for (i, col) in fine.columns[..10].iter().enumerate() {
        let sign = if (3190 + i) % 2 == 0 { 1.0 } else { -1.0 };
        let q = quantize(sign * 0.20);
        let c = col.unwrap();
        assert_eq!((c.min, c.max), (q, q));
    }
    for (i, col) in fine.columns[10..20].iter().enumerate() {
        let sign = if (6400 + i) % 2 == 0 { 1.0 } else { -1.0 };
        let q = quantize(sign * 0.40);
        let c = col.unwrap();
        assert_eq!((c.min, c.max), (q, q));
    }

    // Window past the end of edited_len (9600): [9280, 10240) at 15 cols => 64 frames/col.
    // First 5 cols (9280..9600) are Some, last 10 cols (9600..10240) are None.
    let tail = pyr.edited_columns(0, &plan, 9280, 10240, 15).unwrap();
    assert!(tail.columns[..5].iter().all(Option::is_some));
    assert!(tail.columns[5..].iter().all(Option::is_none));

    // Error & edge cases.
    assert!(pyr.edited_columns(1, &plan, 0, 100, 10).is_err());
    assert!(pyr.edited_columns(0, &plan, 200, 100, 10).is_err());
    assert!(
        pyr.edited_columns(0, &plan, 0, 100, 0)
            .unwrap()
            .columns
            .is_empty()
    );
    assert!(
        pyr.edited_columns(0, &plan, 50, 50, 4)
            .unwrap()
            .columns
            .iter()
            .all(Option::is_none)
    );
}

#[test]
fn a_growing_file_is_read_on_from_where_the_last_read_stopped() {
    let tmp = Tmp::new("more");
    let path = tmp.path().join("grow.nvpk");
    let s = random_signal(200_000, 2, 41);
    let mut w = PeakWriter::create(&path, 2, 48_000).unwrap();
    w.push(&s[..20_000]);
    w.flush().unwrap();
    let (mut pyr, mut log) = Pyramid::read_log(&path).unwrap();
    assert_eq!(pyr, Pyramid::read(&path).unwrap());
    assert_eq!(log.offset, fs::metadata(&path).unwrap().len());
    for part in s[20_000..].chunks(30_000) {
        w.push(part);
        w.flush().unwrap();
        let len = fs::metadata(&path).unwrap().len();
        let before = log.bytes_read;
        let offset = log.offset;
        pyr.read_more(&path, &mut log).unwrap();
        // The header and the new records only.
        assert_eq!(log.bytes_read - before, 32 + (len - offset));
        assert_eq!(log.offset, len);
        assert_eq!(pyr, Pyramid::read(&path).unwrap());
    }
    // Half a record (a writer in the middle of an append) waits for the next read.
    w.push(&s[..640]);
    w.flush().unwrap();
    let len = fs::metadata(&path).unwrap().len();
    let full = fs::read(&path).unwrap();
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(len - 3).unwrap();
    drop(f);
    pyr.read_more(&path, &mut log).unwrap();
    assert!(log.offset < len - 3, "a cut-off record is not taken");
    fs::write(&path, &full).unwrap();
    pyr.read_more(&path, &mut log).unwrap();
    assert_eq!(log.offset, len);
    assert_eq!(pyr, Pyramid::read(&path).unwrap());
    // Finished: the partial buckets come last; after them nothing can be added.
    let fin = w.finish().unwrap();
    pyr.read_more(&path, &mut log).unwrap();
    assert!(log.tail);
    assert!(pyr.complete);
    assert_eq!(pyr, fin);
    assert!(pyr.read_more(&path, &mut log).is_err());
    // A file that got shorter (written over) is refused: read it whole.
    let mut log2 = Pyramid::read_log(&path).unwrap().1;
    log2.tail = false;
    let w = PeakWriter::create(&path, 2, 48_000).unwrap();
    drop(w);
    assert!(pyr.clone().read_more(&path, &mut log2).is_err());
}

#[test]
fn continuing_a_take_reads_only_the_tail_of_its_audio() {
    let tmp = Tmp::new("resume");
    let top = bucket_frames(LEVELS - 1);
    let frames = top as usize + 50_000;
    // Mono 24-bit like a TX track, written in blocks.
    let start = CivilTime::from_unix_utc(1_800_000_000);
    let dir = tmp.path().join("take");
    let mut take = Take::create(TakeOptions::new(
        dir.clone(),
        "Resume",
        48_000,
        start,
        vec![TrackSpec {
            name: "TX1".into(),
            file_name: "01 TX1.wav".into(),
            sample_format: SampleFormat::Pcm24,
            channels: 1,
        }],
    ))
    .unwrap();
    let mut left = frames;
    let mut seed = 5;
    while left > 0 {
        let n = left.min(1 << 20);
        take.write(0, &random_signal(n, 1, seed)).unwrap();
        seed += 1;
        left -= n;
    }
    take.finish().unwrap();
    let wav = dir.join("01 TX1.wav");
    let pk = peaks::peaks_path(&dir, "01 TX1.wav");
    // The overview from the first recording.
    let old = peaks::rebuild_from_wav(&wav, Some(&pk), &mut |_, _| true)
        .unwrap()
        .unwrap();
    assert_eq!(old.frames, frames as u64);

    let (w, read) = PeakWriter::resume(&pk, &wav, 1, 48_000, Some(&old), frames as u64).unwrap();
    assert_eq!(
        read, 50_000,
        "only the frames after the last whole top bucket"
    );
    assert_eq!(w.builder().frames(), frames as u64);
    let resumed = w.finish().unwrap();
    assert_eq!(resumed, old);
    assert_eq!(Pyramid::read(&pk).unwrap(), old);

    // Without a usable overview (missing, another channel count, too short) all is read.
    let (w, read) = PeakWriter::resume(&pk, &wav, 1, 48_000, None, 70_000).unwrap();
    assert_eq!(read, 70_000);
    let short = w.finish().unwrap();
    assert_eq!(short.frames, 70_000);
    let (w, read) = PeakWriter::resume(&pk, &wav, 1, 48_000, Some(&short), 60_000).unwrap();
    assert_eq!(read, 60_000, "less than one top bucket: nothing to keep");
    drop(w);
    let mut wrong = old.clone();
    wrong.rate = 44_100;
    let (w, read) = PeakWriter::resume(&pk, &wav, 1, 48_000, Some(&wrong), 1000).unwrap();
    assert_eq!(read, 1000);
    drop(w);
}

#[test]
fn recovering_a_take_removes_the_overview_the_crash_cut_off() {
    let tmp = Tmp::new("recover");
    let start = CivilTime::from_unix_utc(1_800_000_000);
    let dir = tmp.path().join("take");
    let mut take = Take::create(TakeOptions::new(
        dir.clone(),
        "Crash",
        48_000,
        start,
        vec![
            TrackSpec {
                name: "TX1".into(),
                file_name: "01 TX1.wav".into(),
                sample_format: SampleFormat::Pcm24,
                channels: 1,
            },
            TrackSpec {
                name: "TX2".into(),
                file_name: "02 TX2.wav".into(),
                sample_format: SampleFormat::Pcm24,
                channels: 1,
            },
        ],
    ))
    .unwrap();
    let s = random_signal(96_000, 1, 3);
    take.write(0, &s).unwrap();
    take.write(1, &s).unwrap();
    take.flush().unwrap();
    // TX1's overview was flushed part way (a crash); TX2's is whole and matches the audio.
    let pk1 = peaks::peaks_path(&dir, "01 TX1.wav");
    let mut w = PeakWriter::create(&pk1, 1, 48_000).unwrap();
    w.push(&s[..50_000]);
    w.flush().unwrap();
    drop(w);
    let pk2 = peaks::peaks_path(&dir, "02 TX2.wav");
    let mut w = PeakWriter::create(&pk2, 1, 48_000).unwrap();
    w.push(&s);
    w.finish().unwrap();
    drop(take); // the process dies: the journal still says recording

    let rep = recover_take(&dir, DEFAULT_RF64_LIMIT).unwrap();
    assert_eq!(rep.frames, 96_000);
    assert!(rep.tracks[0].peaks_removed);
    assert!(!pk1.exists(), "built again from the repaired audio");
    assert!(!rep.tracks[1].peaks_removed);
    assert!(pk2.exists(), "a whole, matching overview is kept");
}
