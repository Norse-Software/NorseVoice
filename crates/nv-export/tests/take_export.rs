//! Integration tests for take / EditList / PartPlan assembly and export.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nv_export::loudness::measure;
use nv_export::*;
use nv_record::{
    Caller, CivilTime, EditList, Op, SampleFormat, SilenceFill, Take, TakeOptions, TrackSpec,
};

struct CleanDir {
    path: PathBuf,
    chmod_on_drop: Option<PathBuf>,
}

impl CleanDir {
    fn new(name: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("nv-export-take-{name}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self {
            path,
            chmod_on_drop: None,
        }
    }
}

impl Drop for CleanDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(p) = &self.chmod_on_drop {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn start_time() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 13,
        hour: 9,
        minute: 30,
        second: 0,
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

fn pink_noise(rate: u32, channels: u16, frames: usize, target_lufs: f64, seed: u64) -> Vec<f32> {
    let mut samples = vec![0.0f32; frames * channels as usize];
    for c in 0..channels as usize {
        let mut r = Rng(seed + c as u64 * 7919);
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..frames {
            let w = r.next();
            b0 = 0.99886 * b0 + w * 0.0555179;
            b1 = 0.99332 * b1 + w * 0.0750759;
            b2 = 0.96900 * b2 + w * 0.1538520;
            b3 = 0.86650 * b3 + w * 0.3104856;
            b4 = 0.55000 * b4 + w * 0.5329522;
            b5 = -0.7616 * b5 - w * 0.0168980;
            let p = b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362;
            b6 = w * 0.115926;
            samples[i * channels as usize + c] = (p * 0.11) as f32;
        }
    }
    let mut a = Audio::new(rate, channels, samples).unwrap();
    let m = measure(&a).unwrap();
    let g = 10f64.powf((target_lufs - m.lufs) / 20.0) as f32;
    for s in &mut a.samples {
        *s *= g;
    }
    a.samples
}

fn write_wav_f32(path: &Path, audio: &Audio) {
    let s = ExportSettings {
        format: Format::Wav(PcmDepth::Float32),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };
    export(
        audio,
        &s,
        path,
        &Capabilities::default(),
        true,
        &mut Control::none(),
    )
    .unwrap();
}

#[test]
fn whole_take_export_applies_cuts_silences_soft_crossfades_and_loudness() {
    let root = CleanDir::new("whole-take");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total_frames = 6 * rate as usize; // 6 seconds

    // Build stereo Mix with distinct regions:
    // - [0..1s): pink noise at -28 LUFS
    // - [1s..2s): loud 0.9 square burst (will be CUT out)
    // - [2s..3s): inverted pink noise at -28 LUFS (creates polarity jump across cut!)
    // - [3s..4s): loud 0.8 burst (will be SILENCED digitally)
    // - [4s..6s): pink noise at -28 LUFS
    let mut mix = pink_noise(rate, 2, total_frames, -28.0, 0xABCD_0001);
    for f in rate as usize..2 * rate as usize {
        let v = if (f / 24) % 2 == 0 { 0.9 } else { -0.9 };
        mix[f * 2] = v;
        mix[f * 2 + 1] = v;
    }
    for f in 2 * rate as usize..3 * rate as usize {
        mix[f * 2] = -mix[f * 2];
        mix[f * 2 + 1] = -mix[f * 2 + 1];
    }
    for f in 3 * rate as usize..4 * rate as usize {
        mix[f * 2] = 0.8;
        mix[f * 2 + 1] = -0.8;
    }

    let mono_tx: Vec<f32> = mix.as_chunks::<2>().0.iter().map(|lr| lr[0]).collect();

    let tracks = vec![
        TrackSpec {
            name: "TX1".into(),
            file_name: "01 TX1.wav".into(),
            sample_format: SampleFormat::Pcm24,
            channels: 1,
        },
        TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        },
    ];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Episode 12",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &mono_tx).unwrap();
    take.write(1, &mix).unwrap();
    take.finish().unwrap();

    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "cut and silence",
            &[
                Op::Cut {
                    from: rate as u64,
                    to: 2 * rate as u64,
                    why: "burst".into(),
                },
                Op::Silence {
                    track: "Mix".into(),
                    from: 3 * rate as u64,
                    to: 4 * rate as u64,
                    fill: SilenceFill::Digital,
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let yt = preset_by_id("youtube-voice-wav").unwrap();
    let opts = TakeExportOptions::new(yt.settings);
    let out_file = out_dir.join("edited.wav");
    let outcome = export_take_to_file(
        &take_dir,
        &out_file,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();

    // 6s - 1s cut = 5s = 240_000 frames.
    assert_eq!(outcome.frames, 5 * rate as usize);
    assert_eq!(outcome.sample_rate, rate);
    assert_eq!(outcome.channels, 1);

    let back = Audio::read_wav(&out_file).unwrap();
    assert_eq!(back.frames(), 5 * rate as usize);
    assert_eq!(back.channels, 1);

    // At the cut splice (48_000) and digital-silence boundaries (96_000, 144_000),
    // the 10 ms soft fade brings samples smoothly to zero without clicks.
    assert!(
        back.samples[47_999].abs() < 1e-4,
        "left of cut: {}",
        back.samples[47_999]
    );
    assert!(
        back.samples[48_000].abs() < 1e-4,
        "right of cut: {}",
        back.samples[48_000]
    );

    // The silenced region [2s..3s) in output time ([96_000..144_000)) must be digital silence.
    let sil_peak = back.samples[2 * rate as usize..3 * rate as usize]
        .iter()
        .fold(0.0f32, |m, &s| m.max(s.abs()));
    assert!(
        sil_peak < 1e-5,
        "silenced span was not zero: peak={sil_peak}"
    );

    // Verify LUFS loudness hits YouTube voice target (-16 LUFS +/- 0.5, <= -1 dBTP).
    let rep = outcome.loudness.unwrap();
    assert!(rep.meets_target, "{rep:?}");
    let m = measure(&back).unwrap();
    assert!((m.lufs + 16.0).abs() <= 0.5, "got {} LUFS", m.lufs);
    assert!(
        m.true_peak_dbtp <= -1.0 + 0.01,
        "got {} dBTP",
        m.true_peak_dbtp
    );
}

#[test]
fn per_part_export_splits_parts_skips_fully_cut_part_and_verifies_loudness() {
    let root = CleanDir::new("per-part");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total_frames = 8 * rate as usize; // 8 seconds
    let mono = pink_noise(rate, 1, total_frames, -26.0, 0xCAFE_BEEF);

    let tracks = vec![TrackSpec {
        name: "PodMic".into(),
        file_name: "01 PodMic.wav".into(),
        sample_format: SampleFormat::Pcm24,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Show 1",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &mono).unwrap();
    take.finish().unwrap();

    // Parts:
    // - [0..2s): Intro (2.0s)
    // - [2s..6s): Main (with 0.5s cut at [4.0s..4.5s) -> 3.5s kept)
    // - [6s..7s): Outro (1.0s)
    // - [7s..8s): Tail (completely cut away -> skipped!)
    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "parts and cuts",
            &[
                Op::Split {
                    at: 0,
                    name: "Intro".into(),
                },
                Op::Split {
                    at: 2 * rate as u64,
                    name: "Main".into(),
                },
                Op::Split {
                    at: 6 * rate as u64,
                    name: "Outro".into(),
                },
                Op::Split {
                    at: 7 * rate as u64,
                    name: "Tail".into(),
                },
                Op::Cut {
                    from: 4 * rate as u64,
                    to: (4 * rate + rate / 2) as u64,
                    why: "middle cut".into(),
                },
                Op::Cut {
                    from: 7 * rate as u64,
                    to: 8 * rate as u64,
                    why: "drop tail".into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let yt_fin = preset_by_id("youtube-finished-wav").unwrap();
    let mut opts = TakeExportOptions::new(yt_fin.settings);
    opts.scope = ExportScope::PerPart;

    let reports = Arc::new(Mutex::new(Vec::<Progress>::new()));
    let r2 = Arc::clone(&reports);
    let mut ctl = Control::new(
        CancelToken::new(),
        Some(Box::new(move |p| r2.lock().unwrap().push(p))),
    );

    let res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut ctl,
    )
    .unwrap();

    // "Tail" was completely cut away, so 3 files are produced.
    assert_eq!(res.items.len(), 3);
    assert_eq!(res.items[0].part_index, Some(1));
    assert_eq!(res.items[0].part_name, "Intro");
    assert_eq!(
        res.items[0].outcome.path.file_name().unwrap(),
        "Show 1 - 01 Intro.wav"
    );
    assert_eq!(res.items[0].outcome.frames, 2 * rate as usize);

    assert_eq!(res.items[1].part_index, Some(2));
    assert_eq!(res.items[1].part_name, "Main");
    assert_eq!(
        res.items[1].outcome.path.file_name().unwrap(),
        "Show 1 - 02 Main.wav"
    );
    assert_eq!(
        res.items[1].outcome.frames,
        3 * rate as usize + rate as usize / 2
    );

    assert_eq!(res.items[2].part_index, Some(3));
    assert_eq!(res.items[2].part_name, "Outro");
    assert_eq!(
        res.items[2].outcome.path.file_name().unwrap(),
        "Show 1 - 03 Outro.wav"
    );
    assert_eq!(res.items[2].outcome.frames, rate as usize);

    let total_part_frames: usize = res.items.iter().map(|i| i.outcome.frames).sum();
    assert_eq!(
        total_part_frames as u64,
        edits.edited_len(total_frames as u64)
    );

    // Every exported part file meets -14 LUFS and <= -1 dBTP.
    for item in &res.items {
        let back = Audio::read_wav(&item.outcome.path).unwrap();
        assert_eq!(back.frames(), item.outcome.frames);
        let m = measure(&back).unwrap();
        assert!(
            (m.lufs + 14.0).abs() <= 0.5,
            "{}: got {} LUFS",
            item.part_name,
            m.lufs
        );
        assert!(m.true_peak_dbtp <= -1.0 + 0.01);
    }

    // Progress is monotonic and ends at 1.0 Finishing.
    let reps = reports.lock().unwrap();
    assert!(!reps.is_empty());
    for w in reps.windows(2) {
        assert!(w[1].fraction >= w[0].fraction);
    }
    assert_eq!(reps.last().unwrap().stage, Stage::Finishing);
    assert!((reps.last().unwrap().fraction - 1.0).abs() < 1e-6);
}

#[test]
fn room_tone_silence_fill_supports_wav_noise_floor_and_digital_fallback() {
    let root = CleanDir::new("room-tone");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total_frames = 4 * rate as usize;
    let mut src = pink_noise(rate, 1, total_frames, -22.0, 0x1111_2222);
    // Loud burst in [1s..2s) that will be silenced with SilenceFill::RoomTone.
    for s in &mut src[rate as usize..2 * rate as usize] {
        *s = 0.85;
    }

    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "RT Take",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &src).unwrap();
    take.finish().unwrap();

    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "room tone silence",
            &[Op::Silence {
                track: "Mix".into(),
                from: rate as u64,
                to: 2 * rate as u64,
                fill: SilenceFill::RoomTone,
            }],
            None,
            start_time(),
        )
        .unwrap();

    let raw_wav = ExportSettings {
        format: Format::Wav(PcmDepth::Float32),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };

    // Case A: Auto without room-tone.wav falls back cleanly to smooth zero fill.
    let mut opts_fallback = TakeExportOptions::new(raw_wav);
    opts_fallback.base_name = Some("fallback".into());
    let res_fallback = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_fallback,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let back_fb = Audio::read_wav(&res_fallback.items[0].outcome.path).unwrap();
    assert_eq!(back_fb.frames(), total_frames);
    let fb_peak = back_fb.samples[rate as usize..2 * rate as usize]
        .iter()
        .fold(0.0f32, |m, &s| m.max(s.abs()));
    assert!(fb_peak < 1e-6);

    // Case B: NoiseFloor comfort noise (-48 dBFS).
    let mut opts_noise = TakeExportOptions::new(raw_wav);
    opts_noise.base_name = Some("noisefloor".into());
    opts_noise.assembly.room_tone = RoomToneFill::NoiseFloor { rms_dbfs: -48.0 };
    let res_noise = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_noise,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let back_nf = Audio::read_wav(&res_noise.items[0].outcome.path).unwrap();
    assert_eq!(back_nf.frames(), total_frames);
    let interior = &back_nf.samples[rate as usize + 2400..2 * rate as usize - 2400];
    let nf_rms = (interior.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
        / interior.len() as f64)
        .sqrt();
    let nf_db = 20.0 * nf_rms.log10();
    assert!((nf_db + 48.0).abs() < 1.5, "comfort noise RMS {nf_db} dBFS");

    // Case C: room-tone.wav placed in take dir, picked up automatically by RoomToneFill::Auto.
    let rt_samples = pink_noise(rate, 1, rate as usize / 2, -40.0, 0x3333_4444);
    let rt_audio = Audio::new(rate, 1, rt_samples).unwrap();
    write_wav_f32(&take_dir.join(ROOM_TONE_FILE), &rt_audio);

    let mut opts_rt = TakeExportOptions::new(raw_wav);
    opts_rt.base_name = Some("with-rt".into());
    let res_rt = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_rt,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let back_rt = Audio::read_wav(&res_rt.items[0].outcome.path).unwrap();
    assert_eq!(back_rt.frames(), total_frames);
    let rt_gap = &back_rt.samples[rate as usize..2 * rate as usize];
    let gap_rms =
        (rt_gap.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / rt_gap.len() as f64).sqrt();
    let gap_peak = rt_gap.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    assert!(gap_rms > 1e-4, "room tone should be non-zero");
    assert!(
        gap_peak < 0.1,
        "silenced 0.85 burst leaked into room tone: {gap_peak}"
    );
}

#[test]
fn multitrack_sum_and_per_track_apply_per_track_nudge_and_silence() {
    let root = CleanDir::new("multitrack");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total = 2 * rate as usize;

    let tx1 = vec![0.25f32; total];
    let mut tx2 = vec![0.0f32; total];
    tx2[10_000..20_000].fill(0.25);

    let tracks = vec![
        TrackSpec {
            name: "TX1".into(),
            file_name: "01 TX1.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        },
        TrackSpec {
            name: "TX2".into(),
            file_name: "02 TX2.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        },
    ];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Dual",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &tx1).unwrap();
    take.write(1, &tx2).unwrap();
    take.finish().unwrap();

    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "silence tx1 and nudge tx2",
            &[
                Op::Silence {
                    track: "TX1".into(),
                    from: 24_000,
                    to: 48_000,
                    fill: SilenceFill::Digital,
                },
                Op::Nudge {
                    track: "TX2".into(),
                    samples: 1000,
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let raw_wav = ExportSettings {
        format: Format::Wav(PcmDepth::Float32),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };

    // No Mix track exists, so TrackSelection::Mix sums TX1 + TX2.
    let opts_sum = TakeExportOptions::new(raw_wav);
    let res_sum = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_sum,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(res_sum.items.len(), 1);
    let back_sum = Audio::read_wav(&res_sum.items[0].outcome.path).unwrap();
    assert_eq!(back_sum.frames(), total);
    // TX2 shifted later by +1000 frames: [11_000..21_000) sums 0.25 + 0.25 = 0.50.
    assert!((back_sum.samples[15_000] - 0.50).abs() < 1e-5);
    // In [25_000..47_000), TX1 is silenced and TX2 is 0.0 -> sum is 0.0.
    assert!(back_sum.samples[36_000].abs() < 1e-6);

    // Per-track export produces one file per track.
    let mut opts_pt = TakeExportOptions::new(raw_wav);
    opts_pt.tracks = TrackSelection::PerTrack(Vec::new());
    let res_pt = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_pt,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(res_pt.items.len(), 2);
    assert_eq!(res_pt.items[0].track_name, "TX1");
    assert_eq!(res_pt.items[1].track_name, "TX2");
    assert_eq!(
        Audio::read_wav(&res_pt.items[0].outcome.path)
            .unwrap()
            .frames(),
        total
    );
    assert_eq!(
        Audio::read_wav(&res_pt.items[1].outcome.path)
            .unwrap()
            .frames(),
        total
    );
}

#[test]
fn collisions_use_unique_suffixes_and_unwritable_dir_fails_fast() {
    let root = CleanDir::new("collisions");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let samples = pink_noise(rate, 1, rate as usize, -24.0, 0x7777_8888);
    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Clip",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &samples).unwrap();
    take.finish().unwrap();

    let raw_wav = ExportSettings {
        format: Format::Wav(PcmDepth::Int24),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };
    let opts = TakeExportOptions::new(raw_wav);

    let r1 = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let r2 = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let r3 = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(r1.items[0].outcome.path.file_name().unwrap(), "Clip.wav");
    assert_eq!(
        r2.items[0].outcome.path.file_name().unwrap(),
        "Clip (2).wav"
    );
    assert_eq!(
        r3.items[0].outcome.path.file_name().unwrap(),
        "Clip (3).wav"
    );

    // ConflictPolicy::Fail rejects existing file.
    let mut opts_fail = opts.clone();
    opts_fail.conflict = ConflictPolicy::Fail;
    let err = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts_fail,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::AlreadyExists(_)), "{err:?}");

    // Missing destination folder is rejected upfront.
    let missing = root.path.join("no-such-dir");
    let err = export_take_to_dir(
        &take_dir,
        &missing,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::NotWritable { .. }), "{err:?}");
}

#[test]
fn cancel_via_atomic_bool_stops_multipart_export_and_leaves_no_orphans() {
    let root = CleanDir::new("cancel-take");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total = 8 * rate as usize; // 8 seconds across 4 parts
    let samples = pink_noise(rate, 2, total, -25.0, 0x9999_AAAA);

    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 2,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Cancel Show",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &samples).unwrap();
    take.finish().unwrap();

    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "four parts",
            &[
                Op::Split {
                    at: 0,
                    name: "One".into(),
                },
                Op::Split {
                    at: 2 * rate as u64,
                    name: "Two".into(),
                },
                Op::Split {
                    at: 4 * rate as u64,
                    name: "Three".into(),
                },
                Op::Split {
                    at: 6 * rate as u64,
                    name: "Four".into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let yt = preset_by_id("youtube-voice-wav").unwrap();
    let mut opts = TakeExportOptions::new(yt.settings);
    opts.scope = ExportScope::PerPart;

    // 1. Pre-cancelled AtomicBool stops immediately.
    let pre_flag = Arc::new(AtomicBool::new(true));
    let mut pre_ctl = Control::new(CancelToken::from_atomic(pre_flag), None);
    let err = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut pre_ctl,
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::Cancelled), "{err:?}");
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0);

    // 2. Mid-batch cancellation via AtomicBool triggered by progress callback.
    let mid_flag = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&mid_flag);
    let mut mid_ctl = Control::new(
        CancelToken::from_atomic(mid_flag),
        Some(Box::new(move |p| {
            if p.fraction >= 0.25 {
                trigger.store(true, Ordering::Relaxed);
            }
        })),
    );
    let err = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut mid_ctl,
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::Cancelled), "{err:?}");
    // No .part or completed files from the cancelled batch remain.
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0);
}

#[test]
fn plan_and_export_resolve_duplicate_part_and_sanitized_track_names() {
    let root = CleanDir::new("dup-part-track");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total = 3 * rate as usize;
    let t1 = pink_noise(rate, 1, total, -26.0, 0xAAAA_0001);
    let t2 = pink_noise(rate, 1, total, -22.0, 0xAAAA_0002);

    // Two track names whose sanitized filenames collide ("Mic/1" and "Mic:1" -> "Mic_1").
    let tracks = vec![
        TrackSpec {
            name: "Mic/1".into(),
            file_name: "01 Mic_1.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        },
        TrackSpec {
            name: "Mic:1".into(),
            file_name: "02 Mic_1.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 1,
        },
    ];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Dup Show",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &t1).unwrap();
    take.write(1, &t2).unwrap();
    take.finish().unwrap();

    // Two parts share the exact same name "Chorus".
    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "duplicate part names",
            &[
                Op::Split {
                    at: 0,
                    name: "Chorus".into(),
                },
                Op::Split {
                    at: (rate * 3 / 2) as u64,
                    name: "Chorus".into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let raw_wav = ExportSettings {
        format: Format::Wav(PcmDepth::Int24),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };
    let mut opts = TakeExportOptions::new(raw_wav);
    opts.scope = ExportScope::PerPart;
    opts.tracks = TrackSelection::PerTrack(Vec::new());

    // Pre-populate disk collisions for the first part/track slot.
    std::fs::write(out_dir.join("Dup Show - 01 Chorus - Mic-1.wav"), b"old1").unwrap();
    std::fs::write(
        out_dir.join("Dup Show - 01 Chorus - Mic-1 (2).wav"),
        b"old2",
    )
    .unwrap();

    let planned = plan_take_export_paths(&take_dir, &out_dir, &opts).unwrap();
    let planned_names: Vec<String> = planned
        .iter()
        .map(|p| p.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        planned_names,
        vec![
            "Dup Show - 01 Chorus - Mic-1 (3).wav",
            "Dup Show - 02 Chorus - Mic-1.wav",
            "Dup Show - 01 Chorus - Mic-1 (4).wav",
            "Dup Show - 02 Chorus - Mic-1 (2).wav",
        ]
    );
    assert!(planned.iter().all(|p| !p.existed_before));

    // Export writes the exact planned paths and leaves pre-existing files untouched.
    let res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(res.items.len(), 4);
    for (item, plan) in res.items.iter().zip(&planned) {
        assert_eq!(item.outcome.path, plan.path);
        assert!(item.outcome.path.is_file());
    }
    assert_eq!(
        std::fs::read(out_dir.join("Dup Show - 01 Chorus - Mic-1.wav")).unwrap(),
        b"old1"
    );
    assert_eq!(
        std::fs::read(out_dir.join("Dup Show - 01 Chorus - Mic-1 (2).wav")).unwrap(),
        b"old2"
    );

    // Report covers all 4 files with measured loudness even when loudness target is None.
    assert_eq!(res.report.files.len(), 4);
    for f in &res.report.files {
        assert!(f.measured_lufs.is_some());
        assert!(f.measured_true_peak_dbtp.is_some());
        assert_eq!(f.target_lufs, None);
        assert_eq!(f.target_ceiling_dbtp, None);
        assert_eq!(f.change_db, None);
        assert_eq!(f.meets_target, None);
        assert_eq!(f.sample_rate, rate);
        assert_eq!(f.format, raw_wav.format);
        assert!((f.duration_secs - 1.5).abs() < 1e-6);
    }
    assert_eq!(res.report.files[0].label, "01 Chorus - Mic/1");
    assert_eq!(res.report.files[2].label, "01 Chorus - Mic:1");
    let text = res.format_report();
    assert!(text.contains("Exported 4 files (0:06.00,"), "{text}");
    assert!(text.contains("WAV 24-bit"), "{text}");
    assert!(text.contains("—"), "{text}");

    // Same batch under ConflictPolicy::Fail rejects upfront before encoding.
    let mut fail_opts = opts.clone();
    fail_opts.conflict = ConflictPolicy::Fail;
    let err = plan_take_export_paths(&take_dir, &out_dir, &fail_opts).unwrap_err();
    assert!(matches!(err, ExportError::AlreadyExists(_)), "{err:?}");
}

#[test]
fn take_export_report_records_measured_target_and_change_per_file() {
    let root = CleanDir::new("loudness-report");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    // Part 1 at -28 LUFS (+12 dB gain needed), Part 2 at -20 LUFS (+4 dB gain needed).
    let mut samples = pink_noise(rate, 1, 2 * rate as usize, -28.0, 0xBBBB_0001);
    samples.extend(pink_noise(rate, 1, 2 * rate as usize, -20.0, 0xBBBB_0002));

    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Report Show",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &samples).unwrap();
    take.finish().unwrap();

    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "two parts",
            &[
                Op::Split {
                    at: 0,
                    name: "Quiet Intro".into(),
                },
                Op::Split {
                    at: 2 * rate as u64,
                    name: "Main Body".into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let yt = preset_by_id("youtube-voice-wav").unwrap();
    let mut opts = TakeExportOptions::new(yt.settings);
    opts.scope = ExportScope::PerPart;

    let res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();

    assert_eq!(res.items.len(), 2);
    assert_eq!(res.report.files.len(), 2);
    assert_eq!(res.report.total_bytes, res.total_bytes);
    assert!((res.report.total_duration_secs - 4.0).abs() < 1e-6);

    for (item, rep) in res.items.iter().zip(&res.report.files) {
        let l = item.outcome.loudness.unwrap();
        assert_eq!(rep.path, item.outcome.path);
        assert_eq!(rep.sample_rate, rate);
        assert_eq!(rep.format, yt.settings.format);
        assert!((rep.duration_secs - 2.0).abs() < 1e-6);
        assert!((rep.measured_lufs.unwrap() - l.measured_lufs).abs() < 1e-9);
        assert!((rep.measured_true_peak_dbtp.unwrap() - l.measured_true_peak_dbtp).abs() < 1e-9);
        assert!((rep.target_lufs.unwrap() + 16.0).abs() < 1e-9);
        assert!((rep.target_ceiling_dbtp.unwrap() + 1.0).abs() < 1e-9);
        assert!((rep.change_db.unwrap() - l.change_db).abs() < 1e-9);
        assert!((rep.change_db.unwrap() - (l.target_lufs - l.measured_lufs)).abs() < 1e-9);
        assert_eq!(rep.meets_target, Some(true));
    }

    // Quiet Intro needed ~ +12 dB; Main Body needed ~ +4 dB.
    assert!(
        res.report.files[0].change_db.unwrap() > res.report.files[1].change_db.unwrap() + 5.0,
        "{:?}",
        res.report.files
    );

    let formatted = res.format_report();
    assert!(
        formatted.contains("Exported 2 files (0:04.00,"),
        "{formatted}"
    );
    assert!(formatted.contains("01 Quiet Intro"), "{formatted}");
    assert!(formatted.contains("02 Main Body"), "{formatted}");
    assert!(formatted.contains("48000 Hz"), "{formatted}");
    assert!(formatted.contains("WAV 24-bit"), "{formatted}");
    assert!(formatted.contains("-16.0 LUFS / -1.0 dBTP"), "{formatted}");
    assert!(
        formatted.contains(&res.items[0].outcome.path.display().to_string()),
        "{formatted}"
    );
    assert!(
        formatted.contains(&res.items[1].outcome.path.display().to_string()),
        "{formatted}"
    );
}

#[test]
fn range_and_split_at_pauses_plan_and_export_cleanly() {
    let root = CleanDir::new("range-pauses");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total_frames = 4 * rate as usize;
    let samples = pink_noise(rate, 1, total_frames, -20.0, 0xAAAA_5555);
    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Pause Range Show",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    let sec = rate as usize;
    take.write(0, &samples[..sec]).unwrap();
    take.begin_pause(&start_time().to_iso(), nv_record::PauseBy::You, "user")
        .unwrap();
    take.end_pause(&start_time().to_iso(), 2).unwrap();
    take.write(0, &samples[sec..3 * sec]).unwrap();
    take.begin_pause(&start_time().to_iso(), nv_record::PauseBy::You, "user")
        .unwrap();
    take.end_pause(&start_time().to_iso(), 2).unwrap();
    take.write(0, &samples[3 * sec..]).unwrap();
    take.set_stopped(&start_time().to_iso(), None);
    take.finish().unwrap();

    // Cut [0.5s..1.5s) -> edited length is 3s (144_000 frames).
    // Note: pause at 1s (48_000) lies inside the cut [24_000..72_000), snaps to 72_000 (edited 24_000).
    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "cut across first pause",
            &[Op::Cut {
                from: 24_000,
                to: 72_000,
                why: "you".into(),
            }],
            None,
            start_time(),
        )
        .unwrap();

    let raw_wav = ExportSettings {
        format: Format::Wav(PcmDepth::Int24),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };

    // 1. Invalid range is rejected.
    let mut bad_opts = TakeExportOptions::new(raw_wav);
    bad_opts.range = Some((50_000, 50_000));
    assert!(plan_take_export_paths(&take_dir, &out_dir, &bad_opts).is_err());
    bad_opts.range = Some((0, 200_000));
    assert!(plan_take_export_paths(&take_dir, &out_dir, &bad_opts).is_err());

    // 2. Range [12_000..120_000) in edited time (2.25s = 108_000 frames) + split_at_pauses.
    let mut opts = TakeExportOptions::new(raw_wav);
    opts.range = Some((12_000, 120_000));
    opts.split_at_pauses = true;
    opts.base_name = Some("Clip".into());

    let planned = plan_take_export_paths(&take_dir, &out_dir, &opts).unwrap();
    assert_eq!(planned.len(), 3, "expected 3 pause segments: {planned:?}");

    let outcome = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let total_exported_frames: usize = outcome.items.iter().map(|i| i.outcome.frames).sum();
    assert_eq!(total_exported_frames, 108_000);
    for (p, item) in planned.iter().zip(&outcome.items) {
        assert_eq!(p.path, item.outcome.path);
    }
}

#[test]
fn chapter_export_sanitizes_names_writes_youtube_txt_and_embeds_mp3_and_m4a_metadata() {
    let root = CleanDir::new("chapters-meta");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();

    let rate = 48_000u32;
    let total = 6 * rate as usize; // 6s raw; 2s cut -> 4s edited
    let samples = pink_noise(rate, 2, total, -22.0, 0xCCCC_1234);
    let tracks = vec![TrackSpec {
        name: "Mix".into(),
        file_name: "Mix.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 2,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Episode 13",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &samples).unwrap();
    take.finish().unwrap();

    // Chapters:
    // - 0s: "Intro: A/B*?" (cut [1s..3s) inside Intro -> edited Intro is 2s, Setup starts at 00:02)
    // - 4s: "   " (blank -> falls back to "Chapter 2" for files, "Chapter 2" for timestamps)
    // - 5s: "Outro\x07|End"
    let mut edits = EditList::open(&take_dir, rate).unwrap();
    edits
        .apply(
            Caller::User,
            "chapters and cut",
            &[
                Op::Split {
                    at: 0,
                    name: "Intro: A/B*?".into(),
                },
                Op::Split {
                    at: 4 * rate as u64,
                    name: "   ".into(),
                },
                Op::Split {
                    at: 5 * rate as u64,
                    name: "Outro\x07|End".into(),
                },
                Op::Cut {
                    from: rate as u64,
                    to: 3 * rate as u64,
                    why: "you".into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    // 1. One file per chapter (WAV) + YouTube timestamps.txt.
    let wav = ExportSettings {
        format: Format::Wav(PcmDepth::Int24),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };
    let mut opts = TakeExportOptions::new(wav);
    opts.scope = ExportScope::PerPart;
    opts.write_chapter_timestamps = true;

    let res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let names: Vec<String> = res
        .items
        .iter()
        .map(|i| {
            i.outcome
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names,
        [
            "Episode 13 - 01 Intro- A-B.wav",
            "Episode 13 - 02 Chapter 2.wav",
            "Episode 13 - 03 Outro-End.wav",
        ]
    );
    let txt_path = res.chapter_timestamps_file.expect("timestamps file");
    assert_eq!(txt_path.file_name().unwrap(), "Episode 13 - chapters.txt");
    let txt = std::fs::read_to_string(&txt_path).unwrap();
    assert_eq!(
        txt,
        "00:00 Intro: A/B*?\n00:02 Chapter 2\n00:03 Outro\x07|End\n"
    );

    // 2. Whole-take MP3 embeds ID3v2 CTOC + CHAP frames in edited time, and decodes cleanly.
    let mp3 = ExportSettings {
        format: Format::Mp3 { kbps: 128 },
        sample_rate: Some(48_000),
        channels: ChannelMode::Stereo,
        loudness: None,
    };
    let mut mp3_opts = TakeExportOptions::new(mp3);
    mp3_opts.base_name = Some("Podcast".into());
    mp3_opts.write_chapter_timestamps = true;
    let mp3_res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &mp3_opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    assert_eq!(mp3_res.items.len(), 1);
    let mp3_bytes = std::fs::read(&mp3_res.items[0].outcome.path).unwrap();
    let parsed = parse_id3v2_chapters(&mp3_bytes).unwrap();
    assert_eq!(parsed.toc_entries, ["chp1", "chp2", "chp3"]);
    assert_eq!(
        parsed.chapters,
        [
            ("chp1".into(), 0, 2000, "Intro: A/B*?".into()),
            ("chp2".into(), 2000, 3000, "Chapter 2".into()),
            ("chp3".into(), 3000, 4000, "Outro\x07|End".into()),
        ]
    );

    // 3. Formats without chapter metadata (FLAC, Opus, Vorbis, AIFF, CAF, ALAC) succeed cleanly.
    for fmt in [
        Format::Flac { bits: 16 },
        Format::Opus { kbps: 96 },
        Format::Vorbis { kbps: 128 },
        Format::Aiff(PcmDepth::Int16),
        Format::Caf(PcmDepth::Int16),
        Format::Alac,
    ] {
        let mut f_opts = TakeExportOptions::new(ExportSettings {
            format: fmt,
            sample_rate: None,
            channels: ChannelMode::AsSource,
            loudness: None,
        });
        f_opts.base_name = Some(format!("NoChap-{}", fmt.extension()));
        let out = export_take_to_dir(
            &take_dir,
            &out_dir,
            &f_opts,
            &Capabilities::default(),
            &mut Control::none(),
        )
        .unwrap();
        assert_eq!(out.items.len(), 1);
        assert!(out.items[0].outcome.path.is_file());
    }

    // 4. M4A args unit check + optional real ffmpeg+ffprobe smoke when ffmpeg with aac is present.
    let chapters = chapters_from_edits(&edits, total as u64, rate, None);
    let args = build_aac_args(
        48_000,
        2,
        128,
        Path::new("out.m4a"),
        Some(Path::new("/tmp/meta.txt")),
    );
    let arg_strs: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(arg_strs.windows(2).any(|w| w == ["-f", "ffmetadata"]));
    assert!(arg_strs.windows(2).any(|w| w == ["-map_chapters", "1"]));
    assert_eq!(chapters.len(), 3);

    let caps = Capabilities::detect();
    if caps.ffmpeg.is_some() {
        let mut m4a_opts = TakeExportOptions::new(ExportSettings {
            format: Format::Aac { kbps: 128 },
            sample_rate: Some(48_000),
            channels: ChannelMode::Stereo,
            loudness: None,
        });
        m4a_opts.base_name = Some("VideoAudio".into());
        let m4a_res =
            export_take_to_dir(&take_dir, &out_dir, &m4a_opts, &caps, &mut Control::none())
                .unwrap();
        let m4a_path = &m4a_res.items[0].outcome.path;
        assert!(m4a_path.is_file());
        if let Ok(probe) = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_chapters", "-of", "json"])
            .arg(m4a_path)
            .output()
            && probe.status.success()
        {
            let text = String::from_utf8_lossy(&probe.stdout);
            assert!(text.contains("Intro: A/B*?"), "{text}");
            assert!(text.contains("Chapter 2"), "{text}");
        }
    }
}

/// Short pieces get one gain: a quiet line stays quieter than a loud one, and together they reach
/// the target. Their numbers are the caller's, wide enough to sort.
#[test]
fn ranges_share_one_gain_and_default_parts_split_a_take_without_parts() {
    let root = CleanDir::new("ranges");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rate = 48_000u32;
    let s = u64::from(rate);
    let mut mono = pink_noise(rate, 1, 4 * rate as usize, -20.0, 7);
    mono.extend(pink_noise(rate, 1, 4 * rate as usize, -26.0, 8));
    let tracks = vec![TrackSpec {
        name: "PodMic".into(),
        file_name: "01 PodMic.wav".into(),
        sample_format: SampleFormat::Pcm24,
        channels: 1,
    }];
    let opts = TakeOptions::new(take_dir.clone(), "Show", rate, start_time(), tracks);
    let mut take = Take::create(opts).unwrap();
    take.write(0, &mono).unwrap();
    take.finish().unwrap();

    let preset = preset_by_id("youtube-voice-wav").unwrap();
    let mut opts = TakeExportOptions::new(preset.settings);
    opts.scope = ExportScope::Ranges;
    let range = |number, from, to, name: &str| NamedRange {
        number,
        from,
        to,
        name: name.into(),
    };
    opts.ranges = vec![
        range(7, 0, 4 * s, "Loud"),
        range(112, 4 * s, 8 * s, "Quiet"),
        range(113, 8 * s, 9 * s, "Past the end"),
    ];
    let caps = Capabilities::default();
    let export = |opts: &TakeExportOptions| {
        export_take_to_dir(&take_dir, &out_dir, opts, &caps, &mut Control::none()).unwrap()
    };
    let names = |o: &TakeExportOutcome| -> Vec<String> {
        let name = |i: &ExportedItem| i.outcome.path.file_name().unwrap().to_owned();
        let items = o.items.iter();
        items.map(|i| name(i).into_string().unwrap()).collect()
    };
    let out = export(&opts);
    assert_eq!(names(&out), ["Show - 007 Loud.wav", "Show - 112 Quiet.wav"]);
    let loud: Vec<_> = out
        .items
        .iter()
        .map(|i| i.outcome.loudness.unwrap())
        .collect();
    assert_eq!(loud[0].change_db, loud[1].change_db);
    let apart = loud[0].result_lufs - loud[1].result_lufs;
    assert!((apart - 6.0).abs() < 0.3, "still 6 LU apart: {apart}");
    assert!(loud[0].result_lufs > -16.0 && loud[1].result_lufs < -16.0);
    assert!(
        loud.iter()
            .all(|l| l.result_true_peak_dbtp <= -0.99 && l.meets_target)
    );

    // A take without parts is split by the ones given, and they are not written to it.
    opts.scope = ExportScope::PerPart;
    opts.default_parts = vec![(0, "Intro".into()), (5 * s, "Main".into())];
    opts.write_chapter_timestamps = true;
    let out = export(&opts);
    assert_eq!(names(&out), ["Show - 01 Intro.wav", "Show - 02 Main.wav"]);
    assert_eq!(out.items[1].outcome.frames, 3 * rate as usize);
    let text = std::fs::read_to_string(out.chapter_timestamps_file.unwrap()).unwrap();
    assert!(text.contains("00:05 Main"), "{text}");
    let edits = EditList::open(&take_dir, rate).unwrap();
    assert!(edits.state().parts.is_empty());
}

/// "Retake chapter": chapter 2 read again at the end of the take. One file per chapter comes out
/// in chapter order with the new reading in file 2, and the whole take plays it in its place.
#[test]
fn chapter_retake_exports_in_chapter_order() {
    let root = CleanDir::new("chapter-retake");
    let take_dir = root.path.join("take");
    let out_dir = root.path.join("export");
    std::fs::create_dir_all(&out_dir).unwrap();
    let rate = 48_000u32;
    let sec = rate as u64;
    // Four seconds, each with its own noise: 0 One, 1 Two (first reading), 2 Three, 3 Two again.
    let mut mono = Vec::new();
    for seed in 0..4u64 {
        mono.extend(pink_noise(rate, 1, rate as usize, -26.0, 0x1000 + seed));
    }
    let tracks = vec![TrackSpec {
        name: "PodMic".into(),
        file_name: "01 PodMic.wav".into(),
        sample_format: SampleFormat::Float32,
        channels: 1,
    }];
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Show 2",
        rate,
        start_time(),
        tracks,
    ))
    .unwrap();
    take.write(0, &mono).unwrap();
    take.finish().unwrap();
    let mut edits = EditList::open(&take_dir, rate).unwrap();
    let split = |at: u64, name: &str| Op::Split {
        at,
        name: name.into(),
    };
    edits
        .apply(
            Caller::User,
            "chapters",
            &[split(0, "One"), split(sec, "Two"), split(2 * sec, "Three")],
            None,
            start_time(),
        )
        .unwrap();
    edits
        .apply(
            Caller::User,
            "Retake chapter 2",
            &[
                Op::SplitRetake {
                    at: 3 * sec,
                    name: "Two".into(),
                    plays_at: sec,
                },
                Op::Cut {
                    from: sec,
                    to: 2 * sec,
                    why: nv_record::CHAPTER_RETAKE_WHY.into(),
                },
            ],
            None,
            start_time(),
        )
        .unwrap();

    let settings = ExportSettings {
        format: Format::Wav(PcmDepth::Float32),
        sample_rate: None,
        channels: ChannelMode::AsSource,
        loudness: None,
    };
    let mut opts = TakeExportOptions::new(settings);
    opts.scope = ExportScope::PerPart;
    let res = export_take_to_dir(
        &take_dir,
        &out_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let names: Vec<&str> = res.items.iter().map(|i| i.part_name.as_str()).collect();
    assert_eq!(names, ["One", "Two", "Three"]);
    // A stretch in the middle of each file is the reading it should be (no edge fades there).
    let mid = |path: &Path| -> Vec<f32> {
        let a = Audio::read_wav(path).unwrap();
        a.samples[20_000..20_100].to_vec()
    };
    let src = |s: u64| -> Vec<f32> {
        let at = (s * sec) as usize + 20_000;
        mono[at..at + 100].to_vec()
    };
    let close = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
    assert!(close(&mid(&res.items[0].outcome.path), &src(0)));
    assert!(
        close(&mid(&res.items[1].outcome.path), &src(3)),
        "chapter 2 is the new reading"
    );
    assert!(close(&mid(&res.items[2].outcome.path), &src(2)));

    // The whole take: One, Two (new), Three.
    let whole_dir = root.path.join("whole");
    std::fs::create_dir_all(&whole_dir).unwrap();
    let opts = TakeExportOptions::new(settings);
    let res = export_take_to_dir(
        &take_dir,
        &whole_dir,
        &opts,
        &Capabilities::default(),
        &mut Control::none(),
    )
    .unwrap();
    let whole = Audio::read_wav(&res.items[0].outcome.path).unwrap();
    assert_eq!(whole.frames(), 3 * rate as usize);
    let at = rate as usize + 20_000;
    assert!(close(&whole.samples[at..at + 100], &src(3)));
    let at = 2 * rate as usize + 20_000;
    assert!(close(&whole.samples[at..at + 100], &src(2)));

    // Chapter marks for the timestamps file follow the same order.
    let marks = chapters_from_edits(&edits, 4 * sec, rate, None);
    let titles: Vec<&str> = marks.iter().map(|m| m.title.as_str()).collect();
    assert_eq!(titles, ["One", "Two", "Three"]);
    assert_eq!(marks[1].start_frame, sec);
    assert_eq!(marks[2].start_frame, 2 * sec);
}
