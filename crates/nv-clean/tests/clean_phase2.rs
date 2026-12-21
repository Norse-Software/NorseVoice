use nv_clean::{
    AudioBuf, BreathConfig, CleanError, ClickConfig, MatchVoiceConfig, PopConfig,
    analyze_match_voice, find_breaths, find_clicks, find_pops, fix_pops, match_voice,
    reduce_breaths,
};
use nv_dsp::{Stage, VoiceEq, VoiceEqParams};
use nv_record::MarkerKind;
use std::f64::consts::PI;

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

fn rms_db(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return -120.0;
    }
    let sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sq / samples.len() as f64).sqrt();
    if rms > 0.0 {
        (20.0 * rms.log10()).max(-120.0)
    } else {
        -120.0
    }
}

fn sec(s: f64, rate: u32) -> usize {
    (s * f64::from(rate)).round() as usize
}

/// Synthetic voiced speech phrase: fundamental + harmonics with smooth 10 ms fade edges.
fn voiced_phrase(f0_hz: f64, target_rms_db: f64, rate: u32, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames];
    let harmonics = [
        (1.0, 1.0),
        (2.0, 0.7),
        (3.0, 0.45),
        (4.0, 0.25),
        (6.0, 0.12),
    ];
    for (i, dst) in out.iter_mut().enumerate() {
        let t = i as f64 / f64::from(rate);
        let mut s = 0.0f64;
        for &(mul, amp) in &harmonics {
            s += amp * (2.0 * PI * f0_hz * mul * t).sin();
        }
        *dst = s as f32;
    }
    let fade = sec(0.010, rate).min(frames / 4);
    for i in 0..fade {
        let w = (i as f64 + 0.5) / fade as f64;
        out[i] *= w as f32;
        out[frames - 1 - i] *= w as f32;
    }
    let cur = rms_db(&out);
    let gain = db_to_lin(target_rms_db - cur);
    for s in &mut out {
        *s *= gain;
    }
    out
}

/// Band-limited white noise approximating breath turbulence (500..4000 Hz) with smooth edges.
fn breath_noise(target_rms_db: f64, rate: u32, frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut buf: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
    // Simple 1-pole high-pass (~400 Hz) and 1-pole low-pass (~4500 Hz).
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
    let fade = sec(0.015, rate).min(frames / 4);
    for i in 0..fade {
        let w = (i as f64 + 0.5) / fade as f64;
        buf[i] *= w as f32;
        buf[frames - 1 - i] *= w as f32;
    }
    let cur = rms_db(&buf);
    let gain = db_to_lin(target_rms_db - cur);
    for s in &mut buf {
        *s *= gain;
    }
    buf
}

fn white_noise(target_rms_db: f64, frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng(seed);
    let mut buf: Vec<f32> = (0..frames).map(|_| rng.next_f64() as f32).collect();
    let cur = rms_db(&buf);
    let gain = db_to_lin(target_rms_db - cur);
    for s in &mut buf {
        *s *= gain;
    }
    buf
}

fn pink_noise(rate: u32, secs: f64, target_rms_db: f64, seed: u64) -> Vec<f32> {
    let frames = sec(secs, rate);
    let mut r = Rng(seed);
    let mut out = Vec::with_capacity(frames);
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for _ in 0..frames {
        let w = r.next_f64();
        b0 = 0.99886 * b0 + w * 0.0555179;
        b1 = 0.99332 * b1 + w * 0.0750759;
        b2 = 0.96900 * b2 + w * 0.1538520;
        b3 = 0.86650 * b3 + w * 0.3104856;
        b4 = 0.55000 * b4 + w * 0.5329522;
        b5 = -0.7616 * b5 - w * 0.0168980;
        let p = b0 + b1 + b2 + b3 + b4 + b5 + b6 + w * 0.5362;
        b6 = w * 0.115926;
        out.push((p * 0.11) as f32);
    }
    let cur = rms_db(&out);
    let gain = db_to_lin(target_rms_db - cur);
    for s in &mut out {
        *s *= gain;
    }
    out
}

fn add_into(dst: &mut [f32], src: &[f32]) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d += s;
    }
}

// ---------- 1. Reduce breaths ----------

#[test]
fn breath_finder_detects_synthetic_breath_avoids_quiet_speech_and_attenuates_10db() {
    let rate = 48_000u32;
    let total = sec(4.5, rate);
    let mut audio = white_noise(-65.0, total, 101);

    // Speech 1: 0.2..1.0 s (-18 dBFS)
    let sp1_start = sec(0.2, rate);
    let sp1 = voiced_phrase(150.0, -18.0, rate, sec(0.8, rate));
    add_into(&mut audio[sp1_start..sp1_start + sp1.len()], &sp1);

    // Breath: 1.2..1.5 s (300 ms at -34 dBFS) between speech phrases (S19 requirement)
    let br_start = sec(1.2, rate);
    let br_len = sec(0.30, rate);
    let br = breath_noise(-34.0, rate, br_len, 202);
    add_into(&mut audio[br_start..br_start + br_len], &br);

    // Speech 2: 1.7..2.4 s (-18 dBFS)
    let sp2_start = sec(1.7, rate);
    let sp2 = voiced_phrase(165.0, -18.0, rate, sec(0.7, rate));
    add_into(&mut audio[sp2_start..sp2_start + sp2.len()], &sp2);

    // Quiet speech phrase at 2.6..3.0 s (-34 dBFS, exact same RMS as the breath!)
    let qsp_start = sec(2.6, rate);
    let qsp = voiced_phrase(140.0, -34.0, rate, sec(0.4, rate));
    add_into(&mut audio[qsp_start..qsp_start + qsp.len()], &qsp);

    // Speech 3: 3.3..4.1 s (-18 dBFS)
    let sp3_start = sec(3.3, rate);
    let sp3 = voiced_phrase(155.0, -18.0, rate, sec(0.8, rate));
    add_into(&mut audio[sp3_start..sp3_start + sp3.len()], &sp3);

    let cfg = BreathConfig::default();
    let (plan, reduced) = reduce_breaths(&audio, 1, rate, &cfg).unwrap();

    assert_eq!(
        plan.breaths.len(),
        1,
        "expected exactly 1 breath (avoiding quiet speech & room tone): {:?}",
        plan.breaths
    );
    let b = &plan.breaths[0];
    let tol = sec(0.030, rate) as u64;
    assert!(
        b.from.abs_diff(br_start as u64) <= tol && b.to.abs_diff((br_start + br_len) as u64) <= tol,
        "breath bounds [{}, {}) vs expected [{}, {})",
        b.from,
        b.to,
        br_start,
        br_start + br_len
    );
    assert!(b.spectral_flatness >= 0.15);
    assert!(b.periodicity <= 0.45);
    assert!(b.confidence > 0.3);

    let edits = plan.gain_edits(Some("mic"));
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].gain_db, -10.0);
    assert_eq!(edits[0].fade_ms, 20.0);
    assert_eq!(edits[0].why, "breath");
    assert_eq!(edits[0].track.as_deref(), Some("mic"));

    // Middle of the breath should be attenuated by ~10 dB.
    let mid_a = br_start + sec(0.06, rate);
    let mid_b = br_start + br_len - sec(0.06, rate);
    let before_db = rms_db(&audio[mid_a..mid_b]);
    let after_db = rms_db(&reduced[mid_a..mid_b]);
    let delta = after_db - before_db;
    assert!(
        (delta + 10.0).abs() < 0.6,
        "expected ~ -10 dB attenuation, got {delta:.2} dB"
    );

    // Surrounding speech must be bit-for-bit untouched.
    assert_eq!(
        &audio[sp1_start..sp1_start + sp1.len()],
        &reduced[sp1_start..sp1_start + sp1.len()]
    );
    assert_eq!(
        &audio[qsp_start..qsp_start + qsp.len()],
        &reduced[qsp_start..qsp_start + qsp.len()]
    );
}

#[test]
fn breath_plan_respects_duration_limits_and_skip() {
    let rate = 48_000u32;
    let total = sec(5.0, rate);
    let mut audio = white_noise(-65.0, total, 303);

    // Speech blocks around candidates
    let sp1 = voiced_phrase(160.0, -18.0, rate, sec(0.6, rate));
    add_into(&mut audio[sec(0.1, rate)..sec(0.7, rate)], &sp1);
    // Too short (60 ms)
    let short_br = breath_noise(-34.0, rate, sec(0.06, rate), 304);
    add_into(&mut audio[sec(0.85, rate)..sec(0.91, rate)], &short_br);

    add_into(&mut audio[sec(1.1, rate)..sec(1.7, rate)], &sp1);
    // Valid 250 ms breath
    let ok_br = breath_noise(-34.0, rate, sec(0.25, rate), 305);
    add_into(&mut audio[sec(1.9, rate)..sec(2.15, rate)], &ok_br);

    add_into(&mut audio[sec(2.3, rate)..sec(2.9, rate)], &sp1);
    // Too long (1100 ms > 800 ms default max)
    let long_br = breath_noise(-34.0, rate, sec(1.1, rate), 306);
    add_into(&mut audio[sec(3.1, rate)..sec(4.2, rate)], &long_br);

    add_into(&mut audio[sec(4.3, rate)..sec(4.9, rate)], &sp1);

    let mut plan = find_breaths(&audio, 1, rate, &BreathConfig::default()).unwrap();
    assert_eq!(plan.breaths.len(), 1, "got {:?}", plan.breaths);
    let id = plan.breaths[0].id.clone();

    // Skipping the only breath leaves audio identical.
    assert!(plan.set_skipped(&id, true));
    assert_eq!(plan.active_count(), 0);
    assert!(plan.gain_edits(None).is_empty());

    let untouched = plan
        .apply_to_buffer(&AudioBuf::mono(rate, audio.clone()).unwrap())
        .unwrap();
    assert_eq!(untouched.samples, audio);
}

// ---------- 2. Fix pops (plosives) ----------

#[test]
fn plosive_finder_detects_60hz_burst_and_repairs_without_dulling_speech() {
    let rate = 48_000u32;
    let total = sec(3.0, rate);
    let mut audio = white_noise(-68.0, total, 404);

    // Speech before: 0.2..0.9 s
    let sp1 = voiced_phrase(190.0, -20.0, rate, sec(0.7, rate));
    add_into(&mut audio[sec(0.2, rate)..sec(0.9, rate)], &sp1);

    // 60 Hz plosive burst at 1.05..1.10 s (50 ms, -12 dBFS, sharp 5 ms onset)
    let pop_start = sec(1.05, rate);
    let pop_len = sec(0.05, rate);
    let pop_amp = db_to_lin(-12.0) * std::f32::consts::SQRT_2;
    for i in 0..pop_len {
        let env = if i < sec(0.004, rate) {
            (i as f64 + 0.5) / sec(0.004, rate) as f64
        } else if i > pop_len - sec(0.012, rate) {
            (pop_len - i) as f64 / sec(0.012, rate) as f64
        } else {
            1.0
        };
        let s = (2.0 * PI * 60.0 * i as f64 / f64::from(rate)).sin() * env;
        audio[pop_start + i] += s as f32 * pop_amp;
    }

    // Speech after: 1.25..2.0 s
    let sp2 = voiced_phrase(210.0, -20.0, rate, sec(0.75, rate));
    add_into(&mut audio[sec(1.25, rate)..sec(2.0, rate)], &sp2);

    // Sustained 60 Hz hum: 2.2..2.8 s (600 ms > max_duration_ms) should NOT be flagged as a transient pop
    let hum_start = sec(2.2, rate);
    let hum_len = sec(0.60, rate);
    let hum_amp = db_to_lin(-18.0) * std::f32::consts::SQRT_2;
    for i in 0..hum_len {
        let env = if i < sec(0.003, rate) {
            i as f64 / sec(0.003, rate) as f64
        } else {
            1.0
        };
        audio[hum_start + i] +=
            ((2.0 * PI * 60.0 * i as f64 / f64::from(rate)).sin() * env) as f32 * hum_amp;
    }

    let (plan, fixed) = fix_pops(&audio, 1, rate, &PopConfig::default()).unwrap();
    assert_eq!(
        plan.pops.len(),
        1,
        "expected 1 plosive burst (ignoring speech & 600ms hum): {:?}",
        plan.pops
    );
    let p = &plan.pops[0];
    assert!(
        p.peak_time_s(rate) >= 1.04 && p.peak_time_s(rate) <= 1.12,
        "peak_time_s = {}",
        p.peak_time_s(rate)
    );

    // The 60 Hz burst energy should drop by > 15 dB after fix_pops.
    let before_pop_db = rms_db(&audio[pop_start..pop_start + pop_len]);
    let after_pop_db = rms_db(&fixed[pop_start..pop_start + pop_len]);
    assert!(
        before_pop_db - after_pop_db > 15.0,
        "pop attenuated only {:.2} dB (before {before_pop_db:.2}, after {after_pop_db:.2})",
        before_pop_db - after_pop_db
    );

    // Surrounding speech outside the pop window is untouched (bit-for-bit identical).
    assert_eq!(
        &audio[sec(0.2, rate)..sec(0.9, rate)],
        &fixed[sec(0.2, rate)..sec(0.9, rate)]
    );
    assert_eq!(
        &audio[sec(1.25, rate)..sec(2.0, rate)],
        &fixed[sec(1.25, rate)..sec(2.0, rate)]
    );
}

#[test]
fn plosive_detection_handles_stereo_channel_burst() {
    let rate = 48_000u32;
    let frames = sec(1.0, rate);
    let mut stereo = vec![0.0f32; frames * 2];

    // Put a 70 Hz burst only on the right channel at 0.30..0.34 s.
    let pop_start = sec(0.30, rate);
    let pop_len = sec(0.04, rate);
    let amp = db_to_lin(-14.0) * std::f32::consts::SQRT_2;
    for i in 0..pop_len {
        let s = (2.0 * PI * 70.0 * i as f64 / f64::from(rate)).sin() as f32 * amp;
        stereo[(pop_start + i) * 2 + 1] = s;
    }

    let plan = find_pops(&stereo, 2, rate, &PopConfig::default()).unwrap();
    assert_eq!(plan.pops.len(), 1);
}

// ---------- 3. Match voice ----------

#[test]
fn match_voice_recovers_known_eq_difference_within_1db_and_converges() {
    let rate = 48_000u32;
    // Construct a speech-like signal with pauses so active-frame gating is exercised too.
    let mut reference = Vec::new();
    for s in 0..3 {
        reference.extend(pink_noise(rate, 1.2, -18.0, 500 + s));
        reference.extend(white_noise(-65.0, sec(0.5, rate), 600 + s));
    }

    // Create target by applying a known inverse EQ difference and a -2.5 dB level shift.
    let applied_tilt = VoiceEqParams {
        warmth_db: -3.5,
        presence_db: 3.0,
        air_db: -2.5,
        ..VoiceEqParams::default()
    };
    let mut target = reference.clone();
    let mut eq = VoiceEq::new(rate, applied_tilt);
    eq.process(&mut target);
    let level_shift = db_to_lin(-2.5);
    for s in &mut target {
        *s *= level_shift;
    }

    let cfg = MatchVoiceConfig::default();
    let (plan, matched) = match_voice(&reference, 1, &target, 1, rate, &cfg).unwrap();

    // S19 requirement: suggested Voice EQ parameters match the inverse difference within ±1.0 dB.
    assert!(
        (plan.voice_eq.warmth_db - 3.5).abs() <= 1.0,
        "warmth_db = {} (expected ~+3.5)",
        plan.voice_eq.warmth_db
    );
    assert!(
        (plan.voice_eq.presence_db + 3.0).abs() <= 1.0,
        "presence_db = {} (expected ~-3.0)",
        plan.voice_eq.presence_db
    );
    assert!(
        (plan.voice_eq.air_db - 2.5).abs() <= 1.0,
        "air_db = {} (expected ~+2.5)",
        plan.voice_eq.air_db
    );
    assert!(
        (plan.level_offset_db - 2.5).abs() <= 1.0,
        "level_offset_db = {} (expected ~+2.5)",
        plan.level_offset_db
    );

    // Every band delta must respect the safe cap (±6 dB).
    for b in &plan.bands {
        assert!(b.delta_db.abs() <= cfg.max_gain_db + 1e-5);
    }

    // Verify spectral convergence: re-analyzing matched vs reference yields tiny error.
    let post = analyze_match_voice(&reference, 1, &matched, 1, rate, &cfg).unwrap();
    assert!(
        post.spectral_error_before_db < 1.0,
        "post-match spectral error {:.3} dB (pre was {:.3} dB)",
        post.spectral_error_before_db,
        plan.spectral_error_before_db
    );
    assert!(post.spectral_error_before_db < plan.spectral_error_before_db * 0.25);

    // Also check apply_voice_eq alone converges cleanly on VoiceEq differences.
    let mut matched_eq_only = target.clone();
    plan.apply_voice_eq(&mut matched_eq_only, 1, true).unwrap();
    let post_eq = analyze_match_voice(&reference, 1, &matched_eq_only, 1, rate, &cfg).unwrap();
    assert!(
        post_eq.spectral_error_before_db < 1.0,
        "post VoiceEq-only error {:.3} dB",
        post_eq.spectral_error_before_db
    );
    assert!(plan.summary().contains("Warmth"));
}

#[test]
fn match_voice_respects_safe_gain_cap_on_extreme_tilt() {
    let rate = 48_000u32;
    let reference = pink_noise(rate, 2.0, -18.0, 701);

    // Create an extreme 12 dB mismatch at 180 Hz & 3.5 kHz.
    let mut target = reference.clone();
    let mut eq1 = VoiceEq::new(
        rate,
        VoiceEqParams {
            warmth_db: -6.0,
            presence_db: 6.0,
            ..VoiceEqParams::default()
        },
    );
    eq1.process(&mut target);
    eq1.process(&mut target);

    let cfg = MatchVoiceConfig {
        max_gain_db: 6.0,
        ..MatchVoiceConfig::default()
    };
    let plan = analyze_match_voice(&reference, 1, &target, 1, rate, &cfg).unwrap();
    assert!(plan.voice_eq.warmth_db.abs() <= 6.0 + 1e-5);
    assert!(plan.voice_eq.presence_db.abs() <= 6.0 + 1e-5);
    assert!(plan.voice_eq.air_db.abs() <= 6.0 + 1e-5);
    assert!(plan.voice_eq.mud_cut_db >= -6.0 - 1e-5 && plan.voice_eq.mud_cut_db <= 0.0);
    for b in &plan.bands {
        assert!(b.delta_db.abs() <= 6.0 + 1e-5);
    }
}

// ---------- 4. Mouth clicks — MARKERS ONLY (D17.29) ----------

#[test]
fn find_clicks_returns_markers_only_and_ignores_sibilants_and_vowels() {
    let rate = 48_000u32;
    let total = sec(3.0, rate);
    let mut audio = white_noise(-65.0, total, 801);

    // Normal voiced speech: 0.2..0.8 s
    let sp1 = voiced_phrase(165.0, -18.0, rate, sec(0.6, rate));
    add_into(&mut audio[sec(0.2, rate)..sec(0.8, rate)], &sp1);

    // Sustained 80 ms "s" sibilant (high-frequency noise around 5..8 kHz) at 1.0..1.08 s
    // Must NOT be flagged as a mouth click.
    let sib_start = sec(1.0, rate);
    let sib_len = sec(0.08, rate);
    let sib_amp = db_to_lin(-22.0);
    let mut rng = Rng(802);
    for i in 0..sib_len {
        let t = i as f64 / f64::from(rate);
        let carrier = (2.0 * PI * 6200.0 * t).sin() * (0.5 + 0.5 * rng.next_f64());
        audio[sib_start + i] += carrier as f32 * sib_amp;
    }

    // Two genuine mouth clicks (1.5 ms damped 3.5 kHz impulsive smacks) at 1.45 s and 2.20 s
    let click_frames = [sec(1.45, rate), sec(2.20, rate)];
    let click_amp = db_to_lin(-14.0);
    for &cf in &click_frames {
        let len = sec(0.0025, rate);
        for i in 0..len {
            let t = i as f64 / f64::from(rate);
            let env = (-t / 0.0005).exp();
            let s = (2.0 * PI * 3600.0 * t).sin() * env;
            audio[cf + i] += s as f32 * click_amp;
        }
    }

    // More voiced speech after: 2.35..2.85 s
    let sp2 = voiced_phrase(155.0, -18.0, rate, sec(0.5, rate));
    add_into(&mut audio[sec(2.35, rate)..sec(2.85, rate)], &sp2);

    let snapshot = audio.clone();
    let report = find_clicks(&audio, 1, rate, &ClickConfig::default()).unwrap();

    // Audio was passed immutably and never altered (D17.29).
    assert_eq!(audio, snapshot);

    assert_eq!(
        report.clicks.len(),
        2,
        "expected exactly 2 click markers (ignoring vowel & 80ms sibilant): {:?}",
        report.clicks
    );

    let tol = sec(0.003, rate) as u64;
    for (detected, &expected) in report.clicks.iter().zip(&click_frames) {
        assert!(
            detected.frame.abs_diff(expected as u64) <= tol,
            "detected frame {} vs expected {expected}",
            detected.frame
        );
        assert!(detected.duration_ms <= 6.0);
        assert!(detected.confidence > 0.25);
        assert!(detected.spike_ratio_db >= 12.0);
    }

    let markers = report.markers();
    assert_eq!(markers.len(), 2);
    assert_eq!(markers[0].kind, MarkerKind::User);
    assert!(markers[0].label.starts_with("Click"));
    assert_eq!(report.positions_frames().len(), 2);
}

// ---------- 5. Error handling & empty inputs ----------

#[test]
fn phase2_validates_inputs_and_handles_empty_or_silent_audio() {
    let rate = 48_000u32;

    // Empty buffers produce empty results for detectors, and error for match_voice.
    assert!(
        find_breaths(&[], 1, rate, &BreathConfig::default())
            .unwrap()
            .breaths
            .is_empty()
    );
    assert!(
        find_pops(&[], 1, rate, &PopConfig::default())
            .unwrap()
            .pops
            .is_empty()
    );
    assert!(
        find_clicks(&[], 1, rate, &ClickConfig::default())
            .unwrap()
            .clicks
            .is_empty()
    );
    assert!(matches!(
        analyze_match_voice(&[], 1, &[0.1; 1024], 1, rate, &MatchVoiceConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));

    // Digital silence has no active voice -> match_voice returns InvalidInput, detectors return empty.
    let silence = vec![0.0f32; rate as usize];
    assert!(
        find_breaths(&silence, 1, rate, &BreathConfig::default())
            .unwrap()
            .breaths
            .is_empty()
    );
    assert!(
        find_pops(&silence, 1, rate, &PopConfig::default())
            .unwrap()
            .pops
            .is_empty()
    );
    assert!(
        find_clicks(&silence, 1, rate, &ClickConfig::default())
            .unwrap()
            .clicks
            .is_empty()
    );
    assert!(matches!(
        analyze_match_voice(&silence, 1, &silence, 1, rate, &MatchVoiceConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));

    // NaN samples are rejected cleanly.
    let bad = [0.0, f32::NAN, 0.1, 0.2];
    assert!(matches!(
        find_breaths(&bad, 1, rate, &BreathConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
    assert!(matches!(
        find_pops(&bad, 1, rate, &PopConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
    assert!(matches!(
        find_clicks(&bad, 1, rate, &ClickConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
    assert!(matches!(
        analyze_match_voice(&bad, 1, &[0.1; 1024], 1, rate, &MatchVoiceConfig::default()),
        Err(CleanError::InvalidInput(_))
    ));
}

#[test]
fn stereo_breath_pop_skip_and_click_marker_behave_consistently() {
    let rate = 48_000u32;
    let total = sec(2.5, rate);
    let mono_noise = white_noise(-65.0, total, 901);
    let mut stereo = Vec::with_capacity(total * 2);
    for &s in &mono_noise {
        stereo.push(s);
        stereo.push(s);
    }

    // Add stereo voiced phrases + breath between them.
    let sp1 = voiced_phrase(160.0, -18.0, rate, sec(0.6, rate));
    let br = breath_noise(-34.0, rate, sec(0.28, rate), 902);
    let sp2 = voiced_phrase(170.0, -18.0, rate, sec(0.6, rate));
    for (i, &v) in sp1.iter().enumerate() {
        let f = sec(0.15, rate) + i;
        stereo[f * 2] += v;
        stereo[f * 2 + 1] += v;
    }
    for (i, &v) in br.iter().enumerate() {
        let f = sec(0.95, rate) + i;
        stereo[f * 2] += v;
        stereo[f * 2 + 1] += v;
    }
    for (i, &v) in sp2.iter().enumerate() {
        let f = sec(1.45, rate) + i;
        stereo[f * 2] += v;
        stereo[f * 2 + 1] += v;
    }

    let br_buf = AudioBuf::new(rate, 2, stereo.clone()).unwrap();
    let br_plan = find_breaths(&br_buf.samples, 2, rate, &BreathConfig::default()).unwrap();
    assert_eq!(br_plan.breaths.len(), 1);
    let reduced_buf = br_plan.apply_to_buffer(&br_buf).unwrap();
    assert_eq!(reduced_buf.channels, 2);

    // Add a 60 Hz pop on L only (with smooth fade-in and fade-out) and a 3.8 kHz click on R only.
    let pop_amp = db_to_lin(-12.0) * std::f32::consts::SQRT_2;
    let pop_len = sec(0.04, rate);
    for i in 0..pop_len {
        let f = sec(0.82, rate) + i;
        let env = if i < sec(0.004, rate) {
            (i as f64 + 0.5) / sec(0.004, rate) as f64
        } else if i > pop_len - sec(0.010, rate) {
            (pop_len - i) as f64 / sec(0.010, rate) as f64
        } else {
            1.0
        };
        stereo[f * 2] +=
            ((2.0 * PI * 60.0 * i as f64 / f64::from(rate)).sin() * env) as f32 * pop_amp;
    }
    let click_amp = db_to_lin(-14.0);
    for i in 0..sec(0.002, rate) {
        let f = sec(2.25, rate) + i;
        let t = i as f64 / f64::from(rate);
        stereo[f * 2 + 1] +=
            ((2.0 * PI * 3800.0 * t).sin() * (-t / 0.0005).exp()) as f32 * click_amp;
    }

    let mut pop_plan = find_pops(&stereo, 2, rate, &PopConfig::default()).unwrap();
    assert_eq!(pop_plan.pops.len(), 1);
    let pop_id = pop_plan.pops[0].id.clone();
    assert!(pop_plan.set_skipped(&pop_id, true));
    let mut skipped_copy = stereo.clone();
    pop_plan.apply_interleaved(&mut skipped_copy, 2).unwrap();
    assert_eq!(skipped_copy, stereo);

    let click_report = find_clicks(&stereo, 2, rate, &ClickConfig::default()).unwrap();
    assert_eq!(click_report.clicks.len(), 1);
    assert!(
        click_report.clicks[0]
            .frame
            .abs_diff(sec(2.25, rate) as u64)
            <= sec(0.003, rate) as u64
    );
}

#[test]
fn match_voice_spectral_match_converges_on_mud_and_frequency_fit() {
    let rate = 48_000u32;
    let reference = pink_noise(rate, 2.0, -18.0, 950);

    // Apply mud boost (+5 dB around 450 Hz) + shifted presence (-4 dB at 4.5 kHz) on target.
    let mut target = reference.clone();
    let mut eq = VoiceEq::new(
        rate,
        VoiceEqParams {
            warmth_db: -2.0,
            mud_cut_db: 0.0,
            presence_db: -4.0,
            presence_hz: 4500.0,
            air_db: 2.0,
            ..VoiceEqParams::default()
        },
    );
    eq.process(&mut target);

    let cfg = MatchVoiceConfig {
        max_gain_db: 9.0,
        fit_frequencies: true,
        ..MatchVoiceConfig::default()
    };
    let (plan, matched) = match_voice(&reference, 1, &target, 1, rate, &cfg).unwrap();
    assert!(plan.total_response_db(4500.0) > 1.5);

    let post = analyze_match_voice(&reference, 1, &matched, 1, rate, &cfg).unwrap();
    assert!(
        post.spectral_error_before_db < 1.0,
        "expected < 1.0 dB post-match error, got {:.3} dB",
        post.spectral_error_before_db
    );
}
