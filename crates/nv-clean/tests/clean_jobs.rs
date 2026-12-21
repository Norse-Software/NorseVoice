use nv_clean::{
    AudioBuf, BreathConfig, CancelToken, CleanAudioInput, CleanError, CleanJob, CleanJobOutcome,
    CleanOutcomeData, CleanProgress, CleanStage, CleanTool, ClickConfig, DEFAULT_CROSSFADE_MS,
    MatchVoiceConfig, PlatformTarget, PopConfig, RoomTone, RoomToneInput, SilenceConfig,
    TightenPausesConfig, active_clean_jobs, run_clean_job, spawn_clean_job,
    spawn_clean_job_with_done, spawn_clean_job_with_interval,
};
use nv_record::{Caller, CivilTime, EditList, SilenceFill};
use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Serializes tests that inspect the global `active_clean_jobs()` counter so parallel test
/// execution cannot observe another test's active worker.
static JOB_TEST_LOCK: Mutex<()> = Mutex::new(());

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nv-clean-job-test-{name}-{}-{id}",
            std::process::id()
        ));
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

fn sec(s: f64, rate: u32) -> usize {
    (s * f64::from(rate)).round() as usize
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

fn voiced_phrase(f0_hz: f64, rms_db: f64, rate: u32, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames];
    let harmonics = [(1.0, 1.0), (2.0, 0.7), (3.0, 0.45), (4.0, 0.25)];
    for (i, dst) in out.iter_mut().enumerate() {
        let t = i as f64 / f64::from(rate);
        let mut s = 0.0f64;
        for &(mul, amp) in &harmonics {
            s += amp * (2.0 * PI * f0_hz * mul * t).sin();
        }
        *dst = s as f32;
    }
    let cur = {
        let sq: f64 = out.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sq / frames.max(1) as f64).sqrt() as f32
    };
    if cur > 0.0 {
        let gain = db_to_lin(rms_db) / cur;
        for s in &mut out {
            *s *= gain;
        }
    }
    out
}

fn breath_noise(rms_db: f64, rate: u32, frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut buf: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
    let hp_a = (-2.0 * PI * 400.0 / f64::from(rate)).exp();
    let lp_a = (-2.0 * PI * 4500.0 / f64::from(rate)).exp();
    let mut prev_x = 0.0f64;
    let mut hp_y = 0.0f64;
    let mut lp_y = 0.0f64;
    for s in &mut buf {
        let x = f64::from(*s);
        hp_y = hp_a * (hp_y + x - prev_x);
        prev_x = x;
        lp_y = (1.0 - lp_a) * hp_y + lp_a * lp_y;
        *s = lp_y as f32;
    }
    let sq: f64 = buf.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let cur = (sq / frames.max(1) as f64).sqrt() as f32;
    if cur > 0.0 {
        let gain = db_to_lin(rms_db) / cur;
        for s in &mut buf {
            *s *= gain;
        }
    }
    buf
}

fn speech_with_pauses(rate: u32) -> AudioBuf {
    // 1s speech, 1.5s pause, 1s speech, 2.2s pause, 1s speech
    let mut samples = Vec::new();
    samples.extend(sine_rms(240.0, -18.0, rate, sec(1.0, rate)));
    samples.extend(white_noise_rms(-65.0, sec(1.5, rate), 11));
    samples.extend(sine_rms(260.0, -18.0, rate, sec(1.0, rate)));
    samples.extend(white_noise_rms(-65.0, sec(2.2, rate), 22));
    samples.extend(sine_rms(220.0, -18.0, rate, sec(1.0, rate)));
    AudioBuf::mono(rate, samples).unwrap()
}

fn speech_with_breath(rate: u32) -> AudioBuf {
    let mut samples = Vec::new();
    samples.extend(white_noise_rms(-68.0, sec(0.2, rate), 1));
    samples.extend(voiced_phrase(150.0, -18.0, rate, sec(0.9, rate)));
    samples.extend(white_noise_rms(-68.0, sec(0.15, rate), 2));
    samples.extend(breath_noise(-36.0, rate, sec(0.32, rate), 3));
    samples.extend(white_noise_rms(-68.0, sec(0.15, rate), 4));
    samples.extend(voiced_phrase(165.0, -18.0, rate, sec(0.9, rate)));
    samples.extend(white_noise_rms(-68.0, sec(0.2, rate), 5));
    AudioBuf::mono(rate, samples).unwrap()
}

fn speech_with_pop(rate: u32) -> AudioBuf {
    let mut samples = white_noise_rms(-65.0, sec(2.0, rate), 41);
    let speech = voiced_phrase(170.0, -22.0, rate, sec(0.8, rate));
    samples[sec(1.0, rate)..sec(1.8, rate)].copy_from_slice(&speech);
    // Inject a 60 Hz plosive burst at 0.45 s.
    let burst_start = sec(0.45, rate);
    let burst_len = sec(0.055, rate);
    for i in 0..burst_len {
        let env = (PI * i as f64 / burst_len as f64).sin();
        let val = 0.35 * env * (2.0 * PI * 60.0 * i as f64 / f64::from(rate)).sin();
        samples[burst_start + i] += val as f32;
    }
    AudioBuf::mono(rate, samples).unwrap()
}

fn speech_with_click(rate: u32) -> AudioBuf {
    let mut samples = white_noise_rms(-65.0, sec(1.5, rate), 77);
    let speech = voiced_phrase(180.0, -22.0, rate, sec(0.5, rate));
    samples[sec(0.8, rate)..sec(1.3, rate)].copy_from_slice(&speech);
    // Short ~2 ms high-frequency mouth click at 0.40 s.
    let center = sec(0.40, rate);
    let width = sec(0.002, rate).max(4);
    for d in 0..width {
        let w = (PI * d as f64 / width as f64).sin() as f32;
        samples[center + d] +=
            0.25 * w * (2.0 * PI * 4200.0 * d as f64 / f64::from(rate)).sin() as f32;
    }
    AudioBuf::mono(rate, samples).unwrap()
}

#[test]
fn all_twelve_clean_jobs_execute_and_report_monotonic_progress() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    assert_eq!(active_clean_jobs(), 0);

    let rate = 48_000u32;
    let pauses_buf = speech_with_pauses(rate);
    let breath_buf = speech_with_breath(rate);
    let pop_buf = speech_with_pop(rate);
    let click_buf = speech_with_click(rate);
    let tmp = TempDir::new("all-tools");
    let rt_wav = tmp.path.join("room-tone.wav");

    let run_checked = |job: CleanJob| -> CleanJobOutcome {
        let tool = job.tool();
        let updates: Arc<Mutex<Vec<CleanProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let handle = spawn_clean_job_with_interval(
            job,
            CancelToken::new(),
            Some(Box::new(move |p| {
                updates_cb.lock().unwrap().push(p);
            })),
            Duration::ZERO,
        )
        .unwrap();
        let out = handle.join().unwrap();
        assert_eq!(active_clean_jobs(), 0);
        assert_eq!(out.tool, tool);

        let log = updates.lock().unwrap();
        assert!(
            log.len() >= 2,
            "{tool:?} emitted too few progress updates: {}",
            log.len()
        );
        assert_eq!(log.first().unwrap().fraction, 0.0);
        assert_eq!(log.last().unwrap().fraction, 1.0);
        assert_eq!(log.last().unwrap().stage, CleanStage::Finishing);
        for w in log.windows(2) {
            assert!(
                w[1].fraction >= w[0].fraction && (0.0..=1.0).contains(&w[1].fraction),
                "{tool:?} non-monotonic progress: {} -> {}",
                w[0].fraction,
                w[1].fraction
            );
        }
        out
    };

    // 1. FindSilences
    let out = run_checked(CleanJob::FindSilences {
        input: CleanAudioInput::buffer(pauses_buf.clone()),
        config: SilenceConfig::default(),
    });
    assert!(!out.has_edit_ops());
    assert!(matches!(out.data, CleanOutcomeData::Silences(r) if r.silences.len() == 2));

    // 2. TightenPauses
    let out = run_checked(CleanJob::TightenPauses {
        input: CleanAudioInput::buffer(pauses_buf.clone()),
        config: TightenPausesConfig::default(),
        preview: false,
    });
    assert!(out.has_edit_ops());
    assert_eq!(out.edit_ops.len(), 2);
    assert_eq!(out.undo_label.as_deref(), Some("Tighten pauses"));
    assert!(matches!(out.data, CleanOutcomeData::TightenPauses(p) if p.pauses.len() == 2));

    // 3. CaptureRoomTone (writes WAV on worker thread)
    let out = run_checked(CleanJob::CaptureRoomTone {
        input: CleanAudioInput::buffer(pauses_buf.clone()),
        duration_s: 1.0,
        from_dedicated_recording: false,
        range: None,
        save_to: Some(rt_wav.clone()),
    });
    assert!(!out.has_edit_ops());
    assert!(rt_wav.exists());
    let captured_rt = match out.data {
        CleanOutcomeData::CaptureRoomTone(rt) => rt,
        other => panic!("unexpected CaptureRoomTone outcome: {other:?}"),
    };
    assert!(captured_rt.source_range.is_some());

    // 4. FillRoomTone (both EditList ops and rendered crossfade output)
    let gap = (sec(1.0, rate) as u64, sec(2.0, rate) as u64);
    let out = run_checked(CleanJob::FillRoomTone {
        track: "TX1".into(),
        ranges: vec![gap],
        room_tone: Some(RoomToneInput::Wav(rt_wav.clone())),
        audio: Some(CleanAudioInput::buffer(pauses_buf.clone())),
        crossfade_ms: DEFAULT_CROSSFADE_MS,
        seed: 7,
        preview: false,
    });
    assert!(out.has_edit_ops());
    assert_eq!(out.edit_ops.len(), 1);
    assert_eq!(out.undo_label.as_deref(), Some("Fill room tone"));
    assert!(matches!(
        out.data,
        CleanOutcomeData::FillRoomTone {
            ops_count: 1,
            room_tone: Some(_),
            rendered: Some(_),
        }
    ));

    // 5. MeasureLoudness
    let out = run_checked(CleanJob::MeasureLoudness {
        input: CleanAudioInput::buffer(pauses_buf.clone()),
        range: None,
    });
    assert!(matches!(out.data, CleanOutcomeData::Loudness(m) if m.duration_s > 6.0));

    // 6. CheckTarget
    let out = run_checked(CleanJob::CheckTarget {
        input: CleanAudioInput::buffer(pauses_buf.clone()),
        target: PlatformTarget::YoutubeVoice,
        range: None,
    });
    assert!(
        matches!(out.data, CleanOutcomeData::TargetCheck(eval) if eval.target == PlatformTarget::YoutubeVoice)
    );

    // 7. FindBreaths
    let out = run_checked(CleanJob::FindBreaths {
        input: CleanAudioInput::buffer(breath_buf.clone()),
        config: BreathConfig::default(),
        range: None,
    });
    let breath_count = match out.data {
        CleanOutcomeData::Breaths(p) => p.breaths.len(),
        other => panic!("unexpected FindBreaths outcome: {other:?}"),
    };
    assert!(breath_count >= 1, "expected at least 1 breath");

    // 8. ReduceBreaths
    let out = run_checked(CleanJob::ReduceBreaths {
        input: CleanAudioInput::buffer(breath_buf.clone()),
        config: BreathConfig::default(),
        track: Some("mic".into()),
        skip_ids: Vec::new(),
        range: None,
        preview: false,
    });
    assert_eq!(out.undo_label.as_deref(), Some("Reduce breaths"));
    // F1: the breaths reach the edit list as level changes, one per active breath.
    assert!(out.has_edit_ops());
    assert!(out.edit_ops.iter().all(|op| matches!(
        op,
        nv_record::edits::Op::Gain { track: Some(t), gain_mdb: -10_000, why, .. }
            if t == "mic" && why == "breath"
    )));
    let breath_ops = out.edit_ops.len();
    match out.data {
        CleanOutcomeData::ReduceBreaths {
            plan,
            gain_edits,
            rendered,
        } => {
            assert!(!plan.breaths.is_empty());
            assert_eq!(gain_edits.len(), plan.active_count());
            assert!(rendered.is_some());
            assert_eq!(breath_ops, plan.active_count());
        }
        other => panic!("unexpected ReduceBreaths outcome: {other:?}"),
    }

    // 9. FindPops
    let out = run_checked(CleanJob::FindPops {
        input: CleanAudioInput::buffer(pop_buf.clone()),
        config: PopConfig::default(),
        range: None,
    });
    let pop_count = match out.data {
        CleanOutcomeData::Pops(p) => p.pops.len(),
        other => panic!("unexpected FindPops outcome: {other:?}"),
    };
    assert!(pop_count >= 1, "expected at least 1 pop");

    // 10. FixPops
    let out = run_checked(CleanJob::FixPops {
        input: CleanAudioInput::buffer(pop_buf.clone()),
        config: PopConfig::default(),
        only_ids: None,
        range: None,
        preview: false,
    });
    assert_eq!(out.undo_label.as_deref(), Some("Fix pops"));
    // F1: every pop becomes a soft level dip in the edit list, for every track.
    assert!(out.has_edit_ops());
    assert!(out.edit_ops.iter().all(|op| matches!(
        op,
        nv_record::edits::Op::Gain { track: None, gain_mdb: -10_000, why, .. } if why == "pop"
    )));
    assert!(matches!(
        out.data,
        CleanOutcomeData::FixPops {
            rendered: Some(_),
            ..
        }
    ));

    // 11. FindClicks (markers only per D17.29)
    let out = run_checked(CleanJob::FindClicks {
        input: CleanAudioInput::buffer(click_buf.clone()),
        config: ClickConfig::default(),
        range: None,
    });
    assert!(!out.has_edit_ops());
    assert!(out.undo_label.is_none());
    assert!(!out.markers.is_empty());
    assert!(matches!(out.data, CleanOutcomeData::Clicks(c) if !c.clicks.is_empty()));

    // 12. MatchVoice
    let ref_voice =
        AudioBuf::mono(rate, voiced_phrase(160.0, -20.0, rate, sec(2.0, rate))).unwrap();
    let tgt_voice =
        AudioBuf::mono(rate, voiced_phrase(160.0, -26.0, rate, sec(2.0, rate))).unwrap();
    let out = run_checked(CleanJob::MatchVoice {
        reference: CleanAudioInput::buffer(ref_voice),
        target: CleanAudioInput::buffer(tgt_voice),
        config: MatchVoiceConfig::default(),
        preview: false,
    });
    assert_eq!(out.undo_label.as_deref(), Some("Match voice"));
    assert!(matches!(
        out.data,
        CleanOutcomeData::MatchVoice {
            rendered: Some(_),
            ..
        }
    ));
}

#[test]
fn progress_callback_is_rate_limited_and_still_reports_start_and_finish() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    let rate = 48_000u32;
    let buf = speech_with_pauses(rate);

    let count = Arc::new(Mutex::new(Vec::new()));
    let count_cb = Arc::clone(&count);

    let handle = spawn_clean_job_with_interval(
        CleanJob::TightenPauses {
            input: CleanAudioInput::buffer(buf),
            config: TightenPausesConfig::default(),
            preview: false,
        },
        CancelToken::new(),
        Some(Box::new(move |p| {
            count_cb.lock().unwrap().push(p);
        })),
        Duration::from_secs(60),
    )
    .unwrap();

    handle.join().unwrap();
    assert_eq!(active_clean_jobs(), 0);

    let log = count.lock().unwrap();
    assert_eq!(
        log.len(),
        2,
        "expected only initial 0.0 and final 1.0 under 60s throttle"
    );
    assert_eq!(log[0].fraction, 0.0);
    assert_eq!(log[1].fraction, 1.0);
    assert_eq!(log[1].stage, CleanStage::Finishing);
}

#[test]
fn mid_job_cancellation_stops_between_chunks_and_exits_thread() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    assert_eq!(active_clean_jobs(), 0);

    let rate = 48_000u32;
    // Long enough to contain many chunks/windows across every tool.
    let long_speech = speech_with_breath(rate);
    let mut long_samples = Vec::with_capacity(long_speech.samples.len() * 6);
    for _ in 0..6 {
        long_samples.extend_from_slice(&long_speech.samples);
    }
    let long_buf = AudioBuf::mono(rate, long_samples).unwrap();

    // Case A: cancel from inside the progress callback mid-job (after fraction > 0.0).
    for tool_job in [
        CleanJob::FindSilences {
            input: CleanAudioInput::buffer(long_buf.clone()),
            config: SilenceConfig::default(),
        },
        CleanJob::MeasureLoudness {
            input: CleanAudioInput::buffer(long_buf.clone()),
            range: None,
        },
        CleanJob::FindBreaths {
            input: CleanAudioInput::buffer(long_buf.clone()),
            config: BreathConfig::default(),
            range: None,
        },
        CleanJob::FindPops {
            input: CleanAudioInput::buffer(long_buf.clone()),
            config: PopConfig::default(),
            range: None,
        },
        CleanJob::FindClicks {
            input: CleanAudioInput::buffer(long_buf.clone()),
            config: ClickConfig::default(),
            range: None,
        },
        CleanJob::MatchVoice {
            reference: CleanAudioInput::buffer(long_buf.clone()),
            target: CleanAudioInput::buffer(long_buf.clone()),
            config: MatchVoiceConfig::default(),
            preview: false,
        },
    ] {
        let tool = tool_job.tool();
        let cancel = CancelToken::new();
        let cancel_cb = cancel.clone();
        let seen_finishing = Arc::new(Mutex::new(false));
        let seen_fin_cb = Arc::clone(&seen_finishing);
        let saw_mid_progress = Arc::new(Mutex::new(false));
        let saw_mid_cb = Arc::clone(&saw_mid_progress);

        let handle = spawn_clean_job_with_interval(
            tool_job,
            cancel,
            Some(Box::new(move |p| {
                if p.stage == CleanStage::Finishing {
                    *seen_fin_cb.lock().unwrap() = true;
                }
                if p.fraction > 0.05 && p.fraction < 1.0 {
                    *saw_mid_cb.lock().unwrap() = true;
                    cancel_cb.cancel();
                }
            })),
            Duration::ZERO,
        )
        .unwrap();

        let res = handle.join();
        assert_eq!(active_clean_jobs(), 0);
        assert!(
            *saw_mid_progress.lock().unwrap(),
            "{tool:?} did not report mid-job progress before cancellation"
        );
        assert!(
            !*seen_finishing.lock().unwrap(),
            "{tool:?} emitted Finishing after cancellation"
        );
        assert!(
            matches!(res, Err(CleanError::Cancelled)),
            "{tool:?} expected Cancelled, got {res:?}"
        );
    }

    // Case B: cancel asynchronously from caller thread while worker is mid-job.
    let (tx, rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let gate_rx = Arc::new(Mutex::new(gate_rx));

    let handle = spawn_clean_job_with_interval(
        CleanJob::FindBreaths {
            input: CleanAudioInput::buffer(long_buf),
            config: BreathConfig::default(),
            range: None,
        },
        CancelToken::new(),
        Some(Box::new(move |p| {
            if p.fraction > 0.0 {
                let _ = tx.send(p.fraction);
                // Hold the worker briefly until the caller observes active_clean_jobs() == 1
                // and triggers cancellation.
                let _ = gate_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
            }
        })),
        Duration::ZERO,
    )
    .unwrap();

    let frac = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!((0.0..=1.0).contains(&frac));
    assert_eq!(active_clean_jobs(), 1);
    handle.cancel();
    let _ = gate_tx.send(());

    let res = handle.join();
    assert!(matches!(res, Err(CleanError::Cancelled)));
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn dropping_handle_cancels_and_joins_leaving_zero_active_jobs() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    assert_eq!(active_clean_jobs(), 0);

    let rate = 48_000u32;
    let base = speech_with_breath(rate);
    let mut big = Vec::with_capacity(base.samples.len() * 8);
    for _ in 0..8 {
        big.extend_from_slice(&base.samples);
    }
    let buf = AudioBuf::mono(rate, big).unwrap();

    let (started_tx, started_rx) = mpsc::channel();
    let handle = spawn_clean_job_with_interval(
        CleanJob::FindBreaths {
            input: CleanAudioInput::buffer(buf),
            config: BreathConfig::default(),
            range: None,
        },
        CancelToken::new(),
        Some(Box::new(move |_| {
            let _ = started_tx.send(());
        })),
        Duration::ZERO,
    )
    .unwrap();

    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(active_clean_jobs(), 1);

    // Dropping the handle without calling join() must cancel and join cleanly.
    drop(handle);
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn done_callback_and_try_join_work_cleanly() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    assert_eq!(active_clean_jobs(), 0);

    let rate = 48_000u32;
    let buf = speech_with_pauses(rate);
    let (done_tx, done_rx) = mpsc::channel();

    let mut handle = spawn_clean_job_with_done(
        CleanJob::MeasureLoudness {
            input: CleanAudioInput::buffer(buf),
            range: None,
        },
        CancelToken::new(),
        None,
        Duration::from_millis(50),
        Some(Box::new(move |res| {
            let _ = done_tx.send(res.is_ok());
        })),
    )
    .unwrap();

    assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    // Wait briefly until the worker flips `finished` right before calling `on_done` -> already true.
    assert!(handle.is_finished());
    let outcome = handle
        .try_join()
        .expect("finished job should yield outcome")
        .unwrap();
    assert_eq!(outcome.tool, CleanTool::MeasureLoudness);
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn tighten_pauses_and_fill_room_tone_apply_as_single_undo_step() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    let rate = 48_000u32;
    let buf = speech_with_pauses(rate);
    let tmp = TempDir::new("edit-list");
    let now = CivilTime::parse_iso("2026-12-13T11:00:00").unwrap();
    let mut edits = EditList::new(&tmp.path, rate);
    assert_eq!(edits.version(), 0);

    // 1. TightenPauses produces multiple Op::Cut ops -> applied as ONE undo step.
    let tighten = spawn_clean_job(
        CleanJob::TightenPauses {
            input: CleanAudioInput::buffer(buf.clone()),
            config: TightenPausesConfig::default(),
            preview: false,
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert_eq!(tighten.edit_ops.len(), 2);

    // Mismatched expect_version must fail without modifying EditList.
    let mismatch = tighten.apply_to_edit_list(&mut edits, Caller::Agent, Some(99), now);
    assert!(matches!(
        mismatch,
        Err(nv_record::Error::VersionMismatch {
            expected: 99,
            actual: 0
        })
    ));
    assert_eq!(edits.version(), 0);
    assert!(edits.cuts().is_empty());

    // Apply with matching version and Caller::Agent.
    let applied = tighten
        .apply_to_edit_list(&mut edits, Caller::Agent, Some(0), now)
        .unwrap()
        .expect("TightenPauses should apply a step");
    assert_eq!(applied.by, Caller::Agent);
    assert_eq!(applied.label, "Tighten pauses");
    assert_eq!(edits.cuts().len(), 2);
    assert_eq!(edits.history().len(), 1);
    assert_eq!(edits.undo_hint(), Some((Caller::Agent, "Tighten pauses")));

    // 2. FillRoomTone with two gaps -> applied as ONE second undo step by Caller::User.
    let rt = RoomTone::capture_from_take(&buf.samples, buf.channels, rate, 1.0).unwrap();
    let fill = spawn_clean_job(
        CleanJob::FillRoomTone {
            track: "TX1".into(),
            ranges: vec![
                (sec(1.1, rate) as u64, sec(1.3, rate) as u64),
                (sec(3.6, rate) as u64, sec(3.8, rate) as u64),
            ],
            room_tone: Some(RoomToneInput::Captured(rt)),
            audio: None,
            crossfade_ms: DEFAULT_CROSSFADE_MS,
            seed: 42,
            preview: false,
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert_eq!(fill.edit_ops.len(), 2);

    let v_before_fill = edits.version();
    let applied_fill = fill
        .apply_to_edit_list(&mut edits, Caller::User, Some(v_before_fill), now)
        .unwrap()
        .expect("FillRoomTone should apply a step");
    assert_eq!(applied_fill.by, Caller::User);
    assert_eq!(applied_fill.label, "Fill room tone");
    assert_eq!(edits.state().silences.len(), 2);
    assert!(
        edits
            .state()
            .silences
            .iter()
            .all(|s| s.fill == SilenceFill::RoomTone)
    );
    assert_eq!(edits.history().len(), 2);

    // One undo reverts BOTH room-tone silence entries.
    edits.undo(Some(edits.version())).unwrap();
    assert!(edits.state().silences.is_empty());
    assert_eq!(edits.cuts().len(), 2);

    // One more undo reverts BOTH pause cuts from TightenPauses.
    edits.undo(Some(edits.version())).unwrap();
    assert!(edits.cuts().is_empty());

    // Redo brings TightenPauses back atomically.
    edits.redo(Some(edits.version())).unwrap();
    assert_eq!(edits.cuts().len(), 2);

    // Analysis-only / preview jobs return Ok(None) and leave EditList untouched.
    let preview_outcome = spawn_clean_job(
        CleanJob::TightenPauses {
            input: CleanAudioInput::buffer(speech_with_pauses(rate)),
            config: TightenPausesConfig::default(),
            preview: true,
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert!(!preview_outcome.has_edit_ops());
    let ver = edits.version();
    assert!(
        preview_outcome
            .apply_to_edit_list(&mut edits, Caller::User, Some(ver), now)
            .unwrap()
            .is_none()
    );
    assert_eq!(edits.version(), ver);
    // Version mismatch is still checked on empty edit_ops.
    assert!(matches!(
        preview_outcome.apply_to_edit_list(&mut edits, Caller::User, Some(999), now),
        Err(nv_record::Error::VersionMismatch { .. })
    ));
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn range_slicing_offsets_frame_coordinates_and_tracks_work_in_jobs() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    let rate = 48_000u32;

    // Frame range offset for FindClicks.
    let clicks = speech_with_click(rate);
    let offset_from = sec(0.25, rate) as u64;
    let offset_to = sec(0.75, rate) as u64;
    let out = spawn_clean_job(
        CleanJob::FindClicks {
            input: CleanAudioInput::buffer(clicks),
            config: ClickConfig::default(),
            range: Some((offset_from, offset_to)),
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert!(!out.markers.is_empty());
    let click_frame = out.markers[0].frame;
    assert!(
        (offset_from..offset_to).contains(&click_frame),
        "click frame {click_frame} should be in raw take coordinates [{offset_from}, {offset_to})"
    );

    // Multi-track input for TightenPauses + WAV input for FindSilences.
    let mut track_a = vec![0.0f32; sec(4.0, rate)];
    let mut track_b = vec![0.0f32; sec(4.0, rate)];
    // Speaker A talks [0, 1s), speaker B talks [1s, 2.2s), both silent [2.2s, 4.0s).
    let sa = sine_rms(220.0, -18.0, rate, sec(1.0, rate));
    let sb = sine_rms(300.0, -18.0, rate, sec(1.2, rate));
    track_a[..sec(1.0, rate)].copy_from_slice(&sa);
    track_b[sec(1.0, rate)..sec(2.2, rate)].copy_from_slice(&sb);
    let t_out = spawn_clean_job(
        CleanJob::TightenPauses {
            input: CleanAudioInput::tracks(vec![track_a, track_b], rate),
            config: TightenPausesConfig::default(),
            preview: false,
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert_eq!(t_out.edit_ops.len(), 1);

    let tmp = TempDir::new("wav-job");
    let wav_path = tmp.path.join("take.wav");
    speech_with_pauses(rate).write_wav_f32(&wav_path).unwrap();
    let wav_out = spawn_clean_job(
        CleanJob::FindSilences {
            input: CleanAudioInput::wav(&wav_path),
            config: SilenceConfig::default(),
        },
        CancelToken::new(),
        None,
    )
    .unwrap()
    .join()
    .unwrap();
    assert!(matches!(wav_out.data, CleanOutcomeData::Silences(r) if r.silences.len() == 2));
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn pre_cancelled_token_returns_cancelled_immediately() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    let cancel = CancelToken::new();
    cancel.cancel();

    let mut ctl = nv_clean::CleanJobControl::new(cancel.clone(), None);
    let res = run_clean_job(
        &CleanJob::MeasureLoudness {
            input: CleanAudioInput::buffer(speech_with_pauses(48_000)),
            range: None,
        },
        &mut ctl,
    );
    assert!(matches!(res, Err(CleanError::Cancelled)));

    let handle = spawn_clean_job(
        CleanJob::FindSilences {
            input: CleanAudioInput::buffer(speech_with_pauses(48_000)),
            config: SilenceConfig::default(),
        },
        cancel,
        None,
    )
    .unwrap();
    assert!(matches!(handle.join(), Err(CleanError::Cancelled)));
    assert_eq!(active_clean_jobs(), 0);
}

#[test]
fn preview_filter_ids_and_room_tone_cancellation() {
    let _guard = JOB_TEST_LOCK.lock().unwrap();
    let rate = 48_000u32;
    let breath_buf = speech_with_breath(rate);
    let pop_buf = speech_with_pop(rate);
    let pauses_buf = speech_with_pauses(rate);

    // ReduceBreaths with skip_ids & preview: true.
    let mut ctl = nv_clean::CleanJobControl::none();
    let preview_breath = run_clean_job(
        &CleanJob::ReduceBreaths {
            input: CleanAudioInput::buffer(breath_buf.clone()),
            config: BreathConfig::default(),
            track: Some("mic".into()),
            skip_ids: vec!["b1".into()],
            range: None,
            preview: true,
        },
        &mut ctl,
    )
    .unwrap();
    assert!(preview_breath.undo_label.is_none());
    match preview_breath.data {
        CleanOutcomeData::ReduceBreaths {
            plan,
            gain_edits,
            rendered,
        } => {
            assert!(rendered.is_none());
            assert!(plan.breaths[0].skipped);
            assert!(gain_edits.iter().all(|g| g.id != "b1"));
        }
        other => panic!("unexpected ReduceBreaths outcome: {other:?}"),
    }

    // FixPops with only_ids: Some([]) -> skips everything, no undo label when preview: true.
    let preview_pops = run_clean_job(
        &CleanJob::FixPops {
            input: CleanAudioInput::buffer(pop_buf),
            config: PopConfig::default(),
            only_ids: Some(Vec::new()),
            range: None,
            preview: true,
        },
        &mut nv_clean::CleanJobControl::none(),
    )
    .unwrap();
    assert!(preview_pops.undo_label.is_none());
    match preview_pops.data {
        CleanOutcomeData::FixPops { plan, rendered } => {
            assert!(rendered.is_none());
            assert_eq!(plan.active_count(), 0);
        }
        other => panic!("unexpected FixPops outcome: {other:?}"),
    }

    // CaptureRoomTone & FillRoomTone mid-job cancellation + cancel_and_join().
    let cancel = CancelToken::new();
    let cancel_cb = cancel.clone();
    let h = spawn_clean_job_with_interval(
        CleanJob::CaptureRoomTone {
            input: CleanAudioInput::buffer(pauses_buf.clone()),
            duration_s: 1.0,
            from_dedicated_recording: false,
            range: None,
            save_to: None,
        },
        cancel,
        Some(Box::new(move |p| {
            if p.fraction > 0.0 {
                cancel_cb.cancel();
            }
        })),
        Duration::ZERO,
    )
    .unwrap();
    assert!(matches!(h.cancel_and_join(), Err(CleanError::Cancelled)));
    assert_eq!(active_clean_jobs(), 0);

    let rt = RoomTone::capture_from_take(&pauses_buf.samples, 1, rate, 1.0).unwrap();
    let cancel2 = CancelToken::new();
    let cancel2_cb = cancel2.clone();
    let h2 = spawn_clean_job_with_interval(
        CleanJob::FillRoomTone {
            track: "TX1".into(),
            ranges: vec![
                (sec(1.0, rate) as u64, sec(1.2, rate) as u64),
                (sec(1.3, rate) as u64, sec(1.5, rate) as u64),
                (sec(3.5, rate) as u64, sec(3.7, rate) as u64),
            ],
            room_tone: Some(RoomToneInput::Captured(rt)),
            audio: Some(CleanAudioInput::buffer(pauses_buf)),
            crossfade_ms: DEFAULT_CROSSFADE_MS,
            seed: 9,
            preview: false,
        },
        cancel2,
        Some(Box::new(move |p| {
            if p.stage == CleanStage::Applying && p.fraction > 0.4 {
                cancel2_cb.cancel();
            }
        })),
        Duration::ZERO,
    )
    .unwrap();
    assert!(matches!(h2.join(), Err(CleanError::Cancelled)));
    assert_eq!(active_clean_jobs(), 0);
}
