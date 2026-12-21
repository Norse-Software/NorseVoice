//! F1: level changes in the edit list (`Op::Gain`, from "Reduce breaths" and "Fix pops") reach
//! the exported file: quieter inside, sample-for-sample the same outside, no click at the edges.

use std::path::{Path, PathBuf};

use nv_export::*;
use nv_record::{Caller, CivilTime, EditList, Op, SampleFormat, Take, TakeOptions, TrackSpec};

struct CleanDir(PathBuf);

impl CleanDir {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("nv-export-gain-{name}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for CleanDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 19,
        hour: 3,
        minute: 0,
        second: 0,
    }
}

const RATE: u32 = 48_000;

fn rms(s: &[f32]) -> f64 {
    (s.iter().map(|&x| f64::from(x) * f64::from(x)).sum::<f64>() / s.len() as f64).sqrt()
}

fn db(x: f64) -> f64 {
    20.0 * x.log10()
}

/// A 4 s mono take ("Mix") of a 220 Hz tone at 0.5.
fn make_take(dir: &Path) -> Vec<f32> {
    let frames = 4 * RATE as usize;
    let tone: Vec<f32> = (0..frames)
        .map(|i| {
            (0.5 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / f64::from(RATE)).sin()) as f32
        })
        .collect();
    let mut take = Take::create(TakeOptions::new(
        dir.to_path_buf(),
        "Gain test",
        RATE,
        now(),
        vec![TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        }],
    ))
    .unwrap();
    take.write(0, &tone).unwrap();
    take.finish().unwrap();
    tone
}

fn wav_opts() -> TakeExportOptions {
    TakeExportOptions::new(ExportSettings {
        format: Format::Wav(PcmDepth::Float32),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    })
}

#[test]
fn exported_audio_is_attenuated_in_the_gain_ranges_and_unchanged_outside() {
    let root = CleanDir::new("ranges");
    let take_dir = root.0.join("take");
    let tone = make_take(&take_dir);
    let s = |sec: f64| (sec * f64::from(RATE)) as u64;

    let mut edits = EditList::open(&take_dir, RATE).unwrap();
    edits
        .apply_with_tool(
            Caller::Agent,
            "Reduce breaths",
            Some("reduce-breaths"),
            &[
                // A breath at 1.0-1.5 s, -10 dB with 20 ms edges.
                Op::gain(None, s(1.0), s(1.5), -10.0, 20.0, "breath"),
                // A cut at 2.0-2.2 s moves the second breath (2.5-2.7 s raw) to 2.3-2.5 s.
                Op::Cut {
                    from: s(2.0),
                    to: s(2.2),
                    why: "you".into(),
                },
                Op::gain(None, s(2.5), s(2.7), -10.0, 20.0, "breath"),
            ],
            None,
            now(),
        )
        .unwrap();
    assert_eq!(edits.history().len(), 1, "one undo step");

    let out = root.0.join("out.wav");
    export_take_to_file(
        &take_dir,
        &out,
        &wav_opts(),
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let back = Audio::read_wav(&out).unwrap();
    assert_eq!(back.frames() as u64, s(4.0) - s(0.2));
    let o = &back.samples;
    let u = |a: f64, b: f64| s(a) as usize..s(b) as usize;

    // Inside the first breath (away from the edges): -10 dB.
    let inside = db(rms(&o[u(1.05, 1.45)]) / rms(&tone[u(1.05, 1.45)]));
    assert!((inside + 10.0).abs() < 0.05, "first breath: {inside:.2} dB");
    // Inside the second breath, in output time after the cut.
    let inside2 = db(rms(&o[u(2.32, 2.48)]) / rms(&tone[u(2.52, 2.68)]));
    assert!(
        (inside2 + 10.0).abs() < 0.05,
        "second breath: {inside2:.2} dB"
    );

    // Outside: sample for sample the same (away from the cut's own 10 ms fade).
    for r in [u(0.0, 1.0), u(1.5, 1.99)] {
        for i in r {
            assert_eq!(o[i], tone[i], "frame {i} changed outside the ranges");
        }
    }
    for i in u(3.0, 3.8) {
        assert_eq!(o[i], tone[i + s(0.2) as usize], "frame {i} after the cut");
    }

    // No click: across each edge the level moves in small steps (the tone itself moves at most
    // 0.5 * 2*pi*220/48000 ~ 0.0144 per frame).
    for edge in [s(1.0), s(1.5)] {
        let e = edge as usize;
        for i in e - 2_000..e + 2_000 {
            let step = (o[i + 1] - o[i]).abs();
            assert!(step < 0.02, "jump of {step} at frame {i}");
        }
    }

    // Undo brings the exported audio back to the raw tone (outside the cut).
    let mut edits = EditList::open(&take_dir, RATE).unwrap();
    edits.undo(None).unwrap();
    let out2 = root.0.join("undone.wav");
    export_take_to_file(
        &take_dir,
        &out2,
        &wav_opts(),
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let back2 = Audio::read_wav(&out2).unwrap();
    assert_eq!(back2.samples, tone, "after undo the export is the raw take");
}

#[test]
fn raw_export_ignores_gains_and_per_track_export_applies_them() {
    let root = CleanDir::new("raw");
    let take_dir = root.0.join("take");
    let tone = make_take(&take_dir);
    let mut edits = EditList::open(&take_dir, RATE).unwrap();
    edits
        .apply(
            Caller::User,
            "Fix pops",
            &[Op::gain(None, 48_000, 52_800, -10.0, 5.0, "pop")],
            None,
            now(),
        )
        .unwrap();

    // Raw (unedited) export: untouched.
    let mut raw = wav_opts();
    raw.apply_edits = false;
    let out = root.0.join("raw.wav");
    export_take_to_file(
        &take_dir,
        &out,
        &raw,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(Audio::read_wav(&out).unwrap().samples, tone);

    // Per-track export to a folder: attenuated.
    let mut per = wav_opts();
    per.tracks = TrackSelection::PerTrack(Vec::new());
    let dir = root.0.join("per");
    std::fs::create_dir_all(&dir).unwrap();
    let res = export_take_to_dir(
        &take_dir,
        &dir,
        &per,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let path = &res.items[0].outcome.path;
    let back = Audio::read_wav(path).unwrap();
    let r = 49_000..51_000;
    let d = db(rms(&back.samples[r.clone()]) / rms(&tone[r]));
    assert!((d + 10.0).abs() < 0.05, "per-track export: {d:.2} dB");
}
