use nv_clean::{
    AudioBuf, CleanError, DEFAULT_CROSSFADE_MS, LoudnessMeasurement, PlatformTarget, RoomTone,
    SilenceConfig, TightenPausesConfig, check_dsp_target, check_target, check_target_id,
    estimate_noise_floor_db, evaluate_target, find_silences, find_silences_tracks,
    measure_loudness, plan_tighten_pauses, plan_tighten_pauses_tracks, silence_ops_with_room_tone,
    tighten_pauses_ops,
};
use nv_record::{Caller, CivilTime, EditList, SilenceFill};
use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("nv-clean-test-{name}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self { path: dir }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Rng(u64);

impl Rng {
    fn next_f64(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

fn db_to_lin(db: f64) -> f32 {
    10f64.powf(db / 20.0) as f32
}

fn sine_rms(freq_hz: f64, rms_db: f64, rate: u32, frames: usize) -> Vec<f32> {
    let amp = db_to_lin(rms_db) * std::f32::consts::SQRT_2;
    (0..frames)
        .map(|i| (2.0 * PI * freq_hz * i as f64 / f64::from(rate)).sin() as f32 * amp)
        .collect()
}

fn white_noise_rms(rms_db: f64, frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut out: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
    let sum_sq: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let current_rms = (sum_sq / frames.max(1) as f64).sqrt();
    if current_rms > 0.0 {
        let scale = db_to_lin(rms_db) / current_rms as f32;
        for s in &mut out {
            *s *= scale;
        }
    }
    out
}

fn pink_noise_lufs(rate: u32, channels: u16, secs: f64, target_lufs: f64, seed: u64) -> AudioBuf {
    let frames = (f64::from(rate) * secs).round() as usize;
    let ch = channels as usize;
    let mut samples = vec![0.0f32; frames * ch];
    for c in 0..ch {
        let mut r = Rng(seed + c as u64 * 7919);
        let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for i in 0..frames {
            let w = r.next_f64();
            b0 = 0.99886 * b0 + w * 0.0555179;
            b1 = 0.99332 * b1 + w * 0.0750759;
            b2 = 0.96900 * b2 + w * 0.1538520;
            b3 = 0.86650 * b3 + w * 0.3104856;
            b4 = 0.55000 * b4 + w * 0.5329522;
            b5 = -0.7616 * b5 - w * 0.0168980;
            let p = b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362;
            b6 = w * 0.115926;
            samples[i * ch + c] = (p * 0.11) as f32;
        }
    }
    let m = measure_loudness(&samples, channels, rate).unwrap();
    let gain = db_to_lin(target_lufs - m.integrated_lufs);
    for s in &mut samples {
        *s *= gain;
    }
    AudioBuf::new(rate, channels, samples).unwrap()
}

fn sec(s: f64, rate: u32) -> usize {
    (s * f64::from(rate)).round() as usize
}

// ---------- Silence finder & Tighten pauses ----------

#[test]
fn silence_finder_auto_threshold_and_tighten_pauses_s16() {
    let rate = 48_000u32;
    // Build synthetic speech (-18 dB RMS) with pauses of 0.5 s, 1.2 s, and 3.0 s
    // over a -65 dB room noise floor.
    let segments = [
        (1.0, true),
        (0.5, false),
        (1.0, true),
        (1.2, false),
        (1.0, true),
        (3.0, false),
        (1.0, true),
    ];
    let mut audio = Vec::new();
    for (idx, &(dur, is_speech)) in segments.iter().enumerate() {
        let n = sec(dur, rate);
        let noise = white_noise_rms(-65.0, n, 100 + idx as u64);
        if is_speech {
            let voice = sine_rms(220.0, -18.0, rate, n);
            for (v, bg) in voice.into_iter().zip(noise) {
                audio.push(v + bg);
            }
        } else {
            audio.extend(noise);
        }
    }

    // All three pauses are >= 400 ms.
    let report = find_silences(
        &audio,
        1,
        rate,
        &SilenceConfig {
            min_duration_ms: 400.0,
            ..SilenceConfig::default()
        },
    )
    .unwrap();
    assert_eq!(report.silences.len(), 3, "expected 3 silences: {report:?}");
    assert!(
        (report.noise_floor_db + 65.0).abs() < 2.0,
        "noise floor {}",
        report.noise_floor_db
    );
    assert!(
        (report.threshold_db + 59.0).abs() < 2.0,
        "auto threshold {}",
        report.threshold_db
    );

    // S16: "longer than 0.7 s -> 0.4 s": only the 1.2 s and 3.0 s pauses get cut.
    let cfg = TightenPausesConfig::default();
    let plan = plan_tighten_pauses(&audio, 1, rate, &cfg).unwrap();
    assert_eq!(plan.pauses.len(), 2, "expected 2 pauses > 0.7s: {plan:?}");
    let ops = plan.ops();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops, tighten_pauses_ops(&audio, 1, rate, &cfg).unwrap());

    // Apply ops to nv_record::EditList and verify exact lengths & undoability.
    let tmp = TempDir::new("tighten");
    let mut edits = EditList::new(&tmp.path, rate);
    let total = audio.len() as u64;
    let applied = edits
        .apply(
            Caller::Agent,
            "Tighten pauses",
            &ops,
            None,
            CivilTime::parse_iso("2026-12-13T08:00:00").unwrap(),
        )
        .unwrap();
    assert_eq!(applied.step, 1);

    let expected_removed = sec(1.2 - 0.4, rate) as u64 + sec(3.0 - 0.4, rate) as u64;
    let tolerance = sec(0.02, rate) as u64; // <= 20 ms from window alignment
    assert!(
        plan.total_removed_frames().abs_diff(expected_removed) <= tolerance,
        "removed {} vs expected {}",
        plan.total_removed_frames(),
        expected_removed
    );
    assert_eq!(edits.edited_len(total), total - plan.total_removed_frames());

    let take_plan = edits.plan_take(total, &["mic"]);
    assert_eq!(take_plan.frames, total - plan.total_removed_frames());

    // Undo brings back full length.
    edits.undo(None).unwrap();
    assert_eq!(edits.edited_len(total), total);
}

#[test]
fn silence_finder_padding_and_hysteresis() {
    let rate = 48_000u32;
    let mut audio = sine_rms(300.0, -20.0, rate, sec(0.5, rate));
    // 1.0 s pause at -70 dB, except a tiny -48 dB blip for 20 ms inside it.
    let mut pause = white_noise_rms(-70.0, sec(1.0, rate), 42);
    for s in &mut pause[sec(0.40, rate)..sec(0.42, rate)] {
        *s += db_to_lin(-48.0);
    }
    audio.extend(pause);
    audio.extend(sine_rms(300.0, -20.0, rate, sec(0.5, rate)));

    // Manual threshold -50 dB with hysteresis 4 dB (exit at -46 dB): the -48 dB blip stays silent.
    let report = find_silences(
        &audio,
        1,
        rate,
        &SilenceConfig {
            threshold_db: Some(-50.0),
            hysteresis_db: 4.0,
            min_duration_ms: 500.0,
            padding_ms: 50.0,
            ..SilenceConfig::default()
        },
    )
    .unwrap();
    assert_eq!(report.silences.len(), 1);
    let dur = report.silences[0].duration_s(rate);
    // 1.0 s minus 2 * 50 ms padding = 0.9 s.
    assert!((dur - 0.9).abs() < 0.03, "padded dur={dur}");
}

#[test]
fn silence_finder_multitrack_requires_all_tracks_quiet() {
    let rate = 48_000u32;
    let n = sec(3.0, rate);
    let mut track1 = vec![0.0f32; n];
    let mut track2 = vec![0.0f32; n];

    // Track 1 talks [0, 1.0 s), Track 2 talks [0.8 s, 1.8 s), both silent [1.8 s, 3.0 s).
    track1[0..sec(1.0, rate)].copy_from_slice(&sine_rms(200.0, -18.0, rate, sec(1.0, rate)));
    track2[sec(0.8, rate)..sec(1.8, rate)].copy_from_slice(&sine_rms(
        250.0,
        -18.0,
        rate,
        sec(1.0, rate),
    ));

    let r = find_silences_tracks(
        &[&track1, &track2],
        rate,
        &SilenceConfig {
            threshold_db: Some(-50.0),
            min_duration_ms: 500.0,
            ..SilenceConfig::default()
        },
    )
    .unwrap();
    assert_eq!(r.silences.len(), 1);
    assert!(
        (r.silences[0].from as f64 / f64::from(rate) - 1.8).abs() < 0.02,
        "start {:?}",
        r.silences[0]
    );

    let plan = plan_tighten_pauses_tracks(
        &[&track1, &track2],
        rate,
        &TightenPausesConfig {
            longer_than_s: 0.7,
            target_s: 0.4,
            keep_breaths: true,
            silence: SilenceConfig {
                threshold_db: Some(-50.0),
                ..SilenceConfig::default()
            },
        },
    )
    .unwrap();
    assert_eq!(plan.pauses.len(), 1);
    assert_eq!(plan.pauses[0].kept_frames, sec(0.4, rate) as u64);
}

#[test]
fn tighten_pauses_keep_breaths_and_skip() {
    let rate = 48_000u32;
    let mut audio = sine_rms(220.0, -18.0, rate, sec(0.5, rate));
    // 2.0 s pause: first 0.25 s has a -46 dB breath, remaining 1.75 s is -70 dB quiet.
    let breath = white_noise_rms(-46.0, sec(0.25, rate), 7);
    let quiet = white_noise_rms(-70.0, sec(1.75, rate), 8);
    let pause_start = audio.len() as u64;
    audio.extend(breath);
    audio.extend(quiet);
    audio.extend(sine_rms(220.0, -18.0, rate, sec(0.5, rate)));

    let cfg = TightenPausesConfig {
        longer_than_s: 0.7,
        target_s: 0.4,
        keep_breaths: true,
        silence: SilenceConfig {
            threshold_db: Some(-40.0),
            ..SilenceConfig::default()
        },
    };
    let mut plan = plan_tighten_pauses(&audio, 1, rate, &cfg).unwrap();
    assert_eq!(plan.pauses.len(), 1);
    let p = &plan.pauses[0];
    // The 0.25 s breath at pause_start..pause_start+0.25s must NOT be cut out.
    assert!(
        p.cut_from >= pause_start + sec(0.20, rate) as u64,
        "cut_from={} invaded breath at {pause_start}",
        p.cut_from
    );
    assert_eq!(p.kept_frames, sec(0.4, rate) as u64);

    // Skipping removes it from ops().
    plan.pauses[0].skipped = true;
    assert!(plan.ops().is_empty());
    assert_eq!(plan.total_removed_frames(), 0);
}

// ---------- Room tone ----------

#[test]
fn room_tone_capture_from_take_avoids_speech_and_clicks() {
    let rate = 48_000u32;
    let mut audio = Vec::new();
    // 1.0 s speech
    audio.extend(sine_rms(200.0, -18.0, rate, sec(1.0, rate)));
    // 2.5 s noisy gap with a loud click in the middle
    let mut click_gap = white_noise_rms(-60.0, sec(2.5, rate), 11);
    click_gap[sec(1.2, rate)] = 0.7;
    audio.extend(click_gap);
    // 2.5 s clean -62 dB room tone
    let clean_start = audio.len() as u64;
    audio.extend(white_noise_rms(-62.0, sec(2.5, rate), 12));
    let clean_end = audio.len() as u64;
    // 1.0 s speech
    audio.extend(sine_rms(200.0, -18.0, rate, sec(1.0, rate)));

    let rt = RoomTone::capture_from_take(&audio, 1, rate, 2.0).unwrap();
    let (from, to) = rt.source_range.unwrap();
    assert!(
        from >= clean_start && to <= clean_end,
        "captured [{from}, {to}) outside clean [{clean_start}, {clean_end})"
    );
    assert!((rt.profile.rms_db + 62.0).abs() < 1.0);
    assert!(rt.profile.peak_db < -40.0);
}

#[test]
fn room_tone_wav_roundtrip_and_seamless_loop() {
    let rate = 48_000u32;
    let tmp = TempDir::new("roomtone");
    let wav_path = tmp.path.join("room-tone.wav");

    let raw = white_noise_rms(-60.0, sec(0.5, rate), 77);
    let rt = RoomTone::from_recording(raw, 1, rate).unwrap();
    rt.save_wav(&wav_path).unwrap();
    let loaded = RoomTone::load_wav(&wav_path).unwrap();
    assert_eq!(loaded.sample_rate, rate);
    assert_eq!(loaded.channels, 1);
    assert_eq!(loaded.frames(), rt.frames());
    assert!((loaded.profile.rms_db - rt.profile.rms_db).abs() < 1e-4);

    // Loop 0.5 s room tone out to 3.0 s (multiple wrap seams).
    let looped = loaded
        .render_loop(sec(3.0, rate), DEFAULT_CROSSFADE_MS, 12345)
        .unwrap();
    assert_eq!(looped.len(), sec(3.0, rate));
    let looped_buf = AudioBuf::mono(rate, looped.clone()).unwrap();
    assert!(
        (looped_buf.rms_db() - rt.profile.rms_db).abs() < 1.0,
        "looped rms {} vs {}",
        looped_buf.rms_db(),
        rt.profile.rms_db
    );
    // Peak should never jump far beyond the original clip's peak across seams.
    let max_abs = looped.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    assert!(max_abs <= db_to_lin(f64::from(rt.profile.peak_db)) * 1.45);
}

#[test]
fn room_tone_fill_range_crossfades_without_jumps() {
    let rate = 48_000u32;
    let rt = RoomTone::from_recording(white_noise_rms(-60.0, sec(1.0, rate), 55), 1, rate).unwrap();

    // Audio has -20 dB tone on both sides and loud buzz inside [1.06s, 1.94s) of the [1.0s, 2.0s) gap.
    let mut audio = sine_rms(220.0, -20.0, rate, sec(3.0, rate));
    let gap_from = sec(1.0, rate) as u64;
    let gap_to = sec(2.0, rate) as u64;
    for s in &mut audio[sec(1.06, rate)..sec(1.94, rate)] {
        *s = 0.5; // loud unwanted DC/buzz inside the gap
    }

    rt.fill_range_in_place(&mut audio, 1, rate, gap_from, gap_to, 50.0, 99)
        .unwrap();

    // Seam at gap_from: sample delta across boundary must be smooth (no step jump to 0.5).
    let seam_jump_left = (audio[gap_from as usize] - audio[gap_from as usize - 1]).abs();
    let seam_jump_right = (audio[gap_to as usize] - audio[gap_to as usize - 1]).abs();
    assert!(seam_jump_left < 0.02, "left jump {seam_jump_left}");
    assert!(seam_jump_right < 0.02, "right jump {seam_jump_right}");

    // Interior of gap (well inside the 50 ms crossfades) matches the -60 dB room tone.
    let interior = &audio[sec(1.1, rate)..sec(1.9, rate)];
    let interior_buf = AudioBuf::mono(rate, interior.to_vec()).unwrap();
    assert!(
        (interior_buf.rms_db() + 60.0).abs() < 1.0,
        "interior rms {}",
        interior_buf.rms_db()
    );

    // Silence ops integrate cleanly with nv_record::EditList.
    let ops = silence_ops_with_room_tone("TX1", &[(gap_from, gap_to)]);
    let tmp = TempDir::new("rt-edits");
    let mut edits = EditList::new(&tmp.path, rate);
    edits
        .apply(
            Caller::User,
            "Room tone silence",
            &ops,
            None,
            CivilTime::parse_iso("2026-12-13T08:05:00").unwrap(),
        )
        .unwrap();
    assert_eq!(edits.state().silences.len(), 1);
    assert_eq!(edits.state().silences[0].fill, SilenceFill::RoomTone);
}

#[test]
fn room_tone_reads_24bit_pcm_wav_from_hound() {
    let tmp = TempDir::new("hound24");
    let path = tmp.path.join("pcm24.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&path, spec).unwrap();
    for s in white_noise_rms(-58.0, 24_000, 33) {
        let q = (s * 8_388_607.0).round() as i32;
        w.write_sample(q).unwrap();
    }
    w.finalize().unwrap();

    let rt = RoomTone::load_wav(&path).unwrap();
    assert_eq!(rt.frames(), 24_000);
    assert!((rt.profile.rms_db + 58.0).abs() < 0.5);
}

// ---------- Loudness & Platform targets ----------

#[test]
fn acx_check_matches_s16_criteria() {
    let rate = 48_000u32;
    // Build 12 s signal: 9 s of speech-like tone at ~ -18.75 dB RMS + 3 s of -65 dB pauses
    // so overall RMS is right around -20.0 dB and peaks stay well below -3.5 dB.
    let build = |pause_noise_db: f64, inject_peak: Option<f32>| -> Vec<f32> {
        let mut out = Vec::new();
        for i in 0..3 {
            out.extend(sine_rms(250.0, -18.75, rate, sec(3.0, rate)));
            out.extend(white_noise_rms(pause_noise_db, sec(1.0, rate), 200 + i));
        }
        if let Some(pk) = inject_peak {
            out[sec(1.0, rate)] = pk;
        }
        out
    };

    // 1. Passing ACX signal.
    let good = build(-65.0, None);
    let eval_good = check_target_id(&good, 1, rate, "acx").unwrap();
    let nf = estimate_noise_floor_db(&good, 1, rate).unwrap();
    assert!((f64::from(nf) - eval_good.measurement.noise_floor_db).abs() < 1e-6);
    assert!(eval_good.passed, "expected ACX pass: {eval_good:?}");
    assert!(
        (eval_good.measurement.rms_db + 20.0).abs() < 0.5,
        "rms {}",
        eval_good.measurement.rms_db
    );
    assert!(eval_good.measurement.noise_floor_db <= -60.0);

    // 2. Peak at -2.0 dBFS fails ACX.
    let hot_peak = build(-65.0, Some(db_to_lin(-2.0)));
    let eval_peak = check_target(&hot_peak, 1, rate, PlatformTarget::Acx).unwrap();
    assert!(!eval_peak.passed);
    assert!(
        !eval_peak
            .checks
            .iter()
            .find(|c| c.metric == "Peak level")
            .unwrap()
            .passed
    );
    assert!(
        eval_peak
            .checks
            .iter()
            .find(|c| c.metric == "RMS level")
            .unwrap()
            .passed
    );

    // 3. Noise floor at -55.0 dBFS fails ACX.
    let noisy = build(-55.0, None);
    let eval_noise = check_target(&noisy, 1, rate, PlatformTarget::Acx).unwrap();
    assert!(!eval_noise.passed);
    assert!(
        !eval_noise
            .checks
            .iter()
            .find(|c| c.metric == "Noise floor")
            .unwrap()
            .passed
    );

    // 4. Too quiet RMS fails ACX.
    let quiet = white_noise_rms(-26.0, sec(4.0, rate), 999);
    let eval_quiet = check_target(&quiet, 1, rate, PlatformTarget::Acx).unwrap();
    assert!(!eval_quiet.passed);
    assert!(
        !eval_quiet
            .checks
            .iter()
            .find(|c| c.metric == "RMS level")
            .unwrap()
            .passed
    );
}

#[test]
fn platform_lufs_targets_youtube_podcast_and_ebu_r128() {
    let rate = 48_000u32;

    // Stereo -16 LUFS: passes YouTube voice & Podcast stereo, fails YouTube (-14) & EBU R128 (-23).
    let st_16 = pink_noise_lufs(rate, 2, 8.0, -16.0, 1);
    assert!(
        check_target(&st_16.samples, 2, rate, PlatformTarget::YoutubeVoice)
            .unwrap()
            .passed
    );
    assert!(
        check_target(&st_16.samples, 2, rate, PlatformTarget::Podcast)
            .unwrap()
            .passed
    );
    assert!(
        !check_target(&st_16.samples, 2, rate, PlatformTarget::Youtube)
            .unwrap()
            .passed
    );
    assert!(
        !check_target(&st_16.samples, 2, rate, PlatformTarget::EbuR128)
            .unwrap()
            .passed
    );

    // Stereo -14 LUFS: passes YouTube, fails YouTube voice (-16).
    let st_14 = pink_noise_lufs(rate, 2, 8.0, -14.0, 2);
    assert!(
        check_target(&st_14.samples, 2, rate, PlatformTarget::Youtube)
            .unwrap()
            .passed
    );
    assert!(
        !check_target(&st_14.samples, 2, rate, PlatformTarget::YoutubeVoice)
            .unwrap()
            .passed
    );

    // Mono -19 LUFS: passes Podcast mono, while mono -16 LUFS fails Podcast mono.
    let mono_19 = pink_noise_lufs(rate, 1, 8.0, -19.0, 3);
    assert!(
        check_target(&mono_19.samples, 1, rate, PlatformTarget::Podcast)
            .unwrap()
            .passed
    );
    let mono_16 = pink_noise_lufs(rate, 1, 8.0, -16.0, 4);
    assert!(
        !check_target(&mono_16.samples, 1, rate, PlatformTarget::Podcast)
            .unwrap()
            .passed
    );

    // Broadcast EBU R128 (-23 LUFS +/- 0.5).
    let st_23 = pink_noise_lufs(rate, 2, 8.0, -23.0, 5);
    assert!(
        check_target(&st_23.samples, 2, rate, PlatformTarget::EbuR128)
            .unwrap()
            .passed
    );

    // True peak violation fails even at target LUFS.
    let mut clipped = st_16.clone();
    clipped.samples[48_000] = 0.99;
    clipped.samples[48_001] = 0.99;
    let eval_tp = check_target(&clipped.samples, 2, rate, PlatformTarget::YoutubeVoice).unwrap();
    assert!(!eval_tp.passed);
    assert!(!eval_tp.checks[1].passed);
}

#[test]
fn loudness_measurement_handles_silence_and_dsp_targets() {
    let rate = 48_000u32;
    let silent = vec![0.0f32; sec(2.0, rate)];
    let m: LoudnessMeasurement = measure_loudness(&silent, 1, rate).unwrap();
    assert!(m.integrated_lufs.is_finite());
    assert!(m.true_peak_dbtp.is_finite());
    assert_eq!(m.integrated_lufs, f64::from(nv_dsp::SILENCE_DB));

    let eval = evaluate_target(&m, PlatformTarget::YoutubeVoice);
    assert!(!eval.passed);
    assert!(eval.suggested_gain_db.is_none());

    // Integration with nv_dsp::Preset loudness targets.
    let st_16 = pink_noise_lufs(rate, 2, 6.0, -16.0, 9);
    let m_16 = measure_loudness(&st_16.samples, 2, rate).unwrap();
    let checks = check_dsp_target(&m_16, nv_dsp::Preset::PodcastHost.target());
    assert!(!checks.is_empty());
    assert!(checks.iter().all(|c| c.passed));
}

#[test]
fn invalid_inputs_return_errors() {
    assert!(matches!(
        find_silences(&[0.0], 0, 48_000, &SilenceConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
    assert!(matches!(
        find_silences(&[f32::NAN; 100], 1, 48_000, &SilenceConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
    assert!(matches!(
        check_target_id(&[0.0; 100], 1, 48_000, "unknown-target"),
        Err(CleanError::InvalidInput(_))
    ));
}
