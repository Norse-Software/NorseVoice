//! Phase 2: meters (peak, RMS, true peak, LUFS, clips, ballistics).

mod common;
use common::*;
use nv_dsp::{Ballistics, Meter, MeterError, SILENCE_DB};

#[test]
fn sine_at_minus_20_gives_peak_minus_20_and_rms_minus_23_01() {
    for sr in [44_100, 48_000, 96_000] {
        let x = sine(1000.0, -20.0, sr, 1.0);
        let mut m = Meter::new(1, sr).unwrap();
        m.process(&x);
        let r = m.read()[0];
        assert!((r.peak_db + 20.0).abs() <= 0.01, "{sr}: peak {}", r.peak_db);
        assert!((r.rms_db + 23.0103).abs() <= 0.01, "{sr}: rms {}", r.rms_db);
        assert!(
            (r.true_peak_db + 20.0).abs() <= 0.1,
            "{sr}: tp {}",
            r.true_peak_db
        );
        assert!(!r.clipped);
    }
}

#[test]
fn channels_are_measured_apart() {
    let sr = 48_000;
    let l = sine(1000.0, -20.0, sr, 1.0);
    let r = sine(500.0, -40.0, sr, 1.0);
    let mut m = Meter::new(2, sr).unwrap();
    // Odd block sizes, to catch chunking bugs.
    for block in interleave(&[&l, &r]).chunks(2 * 333) {
        m.process(block);
    }
    let rd = m.read();
    assert_eq!(rd.len(), 2);
    assert!((rd[0].peak_db + 20.0).abs() <= 0.01);
    assert!((rd[1].peak_db + 40.0).abs() <= 0.01);
    assert!((rd[1].rms_db + 43.0103).abs() <= 0.01);
}

#[test]
fn ebu_1khz_minus_23_dbfs_reads_minus_23_lufs() {
    // EBU Tech 3341, test 1: 1 kHz at −23 dBFS gives −23 LUFS (M, S and I).
    for sr in [44_100, 48_000] {
        let x = sine(1000.0, -23.0, sr, 20.0);
        let mut m = Meter::new(2, sr).unwrap();
        m.process(&interleave(&[&x, &x]));
        for r in m.read() {
            assert!(
                (r.momentary_lufs + 23.0).abs() <= 0.1,
                "M {}",
                r.momentary_lufs
            );
            assert!(
                (r.short_term_lufs + 23.0).abs() <= 0.1,
                "S {}",
                r.short_term_lufs
            );
            assert!(
                (r.integrated_lufs + 23.0).abs() <= 0.1,
                "I {}",
                r.integrated_lufs
            );
        }
    }
}

#[test]
fn ebu_minus_33_dbfs_reads_minus_33_lufs() {
    // EBU Tech 3341, test 2.
    let sr = 48_000;
    let x = sine(1000.0, -33.0, sr, 20.0);
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&x);
    let r = m.read()[0];
    assert!(
        (r.integrated_lufs + 33.0).abs() <= 0.1,
        "I {}",
        r.integrated_lufs
    );
}

#[test]
fn integrated_gates_out_silence() {
    // 10 s of tone with 10 s of silence: the absolute gate (−70 LUFS) leaves the silence out.
    let sr = 48_000;
    let mut x = sine(1000.0, -23.0, sr, 10.0);
    x.extend(std::iter::repeat_n(0.0, 10 * sr as usize));
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&x);
    let r = m.read()[0];
    assert!(
        (r.integrated_lufs + 23.0).abs() <= 0.1,
        "I {}",
        r.integrated_lufs
    );
    assert_eq!(r.momentary_lufs, SILENCE_DB);
}

#[test]
fn true_peak_sees_between_the_samples() {
    // A 12 kHz sine at 48 kHz with a 45° phase: every sample is at ±0.707 (−3 dB) while the
    // wave itself reaches 0 dBFS.
    let sr = 48_000;
    let x: Vec<f32> = (0..48_000)
        .map(|i| {
            (0.5 * (2.0 * std::f64::consts::PI * 12_000.0 * i as f64 / 48_000.0
                + std::f64::consts::FRAC_PI_4)
                .sin()) as f32
        })
        .collect();
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&x);
    let r = m.read()[0];
    assert!((r.peak_db + 9.03).abs() < 0.05, "peak {}", r.peak_db);
    assert!(
        (r.true_peak_db + 6.02).abs() < 0.6,
        "true peak {}",
        r.true_peak_db
    );
}

#[test]
fn full_scale_square_clips_and_minus_one_db_does_not() {
    let sr = 48_000;
    let square: Vec<f32> = (0..4800)
        .map(|i| if (i / 24) % 2 == 0 { 1.0 } else { -1.0 })
        .collect();
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&square);
    let r = m.read()[0];
    assert!(r.clipped);
    assert_eq!(r.clip_samples, 4800);
    // Clip state restarts after a reading.
    m.process(&sine(1000.0, -1.0, sr, 0.5));
    let r = m.read()[0];
    assert!(!r.clipped);
    assert_eq!(r.clip_samples, 0);
    // −0.1 dBFS counts.
    m.process(&sine(1000.0, -0.09, sr, 0.1));
    assert!(m.read()[0].clipped);
}

#[test]
fn peak_restarts_after_each_reading() {
    let sr = 48_000;
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&sine(1000.0, -6.0, sr, 0.1));
    assert!((m.read()[0].peak_db + 6.0).abs() < 0.01);
    m.process(&sine(1000.0, -30.0, sr, 0.1));
    assert!((m.read()[0].peak_db + 30.0).abs() < 0.01);
    m.process(&[]);
    assert_eq!(m.read()[0].peak_db, SILENCE_DB);
}

#[test]
fn bad_samples_are_counted_and_readings_stay_finite() {
    let sr = 48_000;
    let mut x = sine(1000.0, -20.0, sr, 1.0);
    x[10] = f32::NAN;
    x[20] = f32::INFINITY;
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&x);
    let r = m.read()[0];
    assert_eq!(r.bad_samples, 2);
    for v in [
        r.peak_db,
        r.true_peak_db,
        r.rms_db,
        r.momentary_lufs,
        r.short_term_lufs,
        r.integrated_lufs,
    ] {
        assert!(v.is_finite());
    }
    assert!((r.integrated_lufs + 20.0).abs() < 0.2);
}

#[test]
fn silence_reads_as_the_floor_and_reset_clears_integrated() {
    let sr = 48_000;
    let mut m = Meter::new(1, sr).unwrap();
    m.process(&vec![0.0; 48_000]);
    let r = m.read()[0];
    assert_eq!(r.peak_db, SILENCE_DB);
    assert_eq!(r.rms_db, SILENCE_DB);
    assert_eq!(r.integrated_lufs, SILENCE_DB);
    m.process(&sine(1000.0, -23.0, sr, 5.0));
    assert!(m.read()[0].integrated_lufs > -24.0);
    m.reset();
    assert_eq!(m.read()[0].integrated_lufs, SILENCE_DB);
}

#[test]
fn bad_formats_are_refused() {
    assert!(matches!(
        Meter::new(0, 48_000),
        Err(MeterError::BadFormat { .. })
    ));
    assert!(matches!(
        Meter::new(2, 0),
        Err(MeterError::BadFormat { .. })
    ));
}

#[test]
fn ballistics_jump_up_fall_24_db_per_second_and_hold() {
    let mut b = Ballistics::default();
    let o = b.update(-10.0, 0.0);
    assert_eq!(o.level_db, -10.0);
    assert_eq!(o.hold_db, -10.0);
    // Half a second of silence: the bar falls 12 dB, the hold stays (hold 1.5 s).
    let mut o = o;
    for _ in 0..15 {
        o = b.update(SILENCE_DB, 1.0 / 30.0);
    }
    assert!((o.level_db + 22.0).abs() < 1e-3, "{}", o.level_db);
    assert_eq!(o.hold_db, -10.0);
    // After 1.5 s the hold starts to fall at the same rate.
    for _ in 0..45 {
        o = b.update(SILENCE_DB, 1.0 / 30.0);
    }
    assert!((o.hold_db + 22.0).abs() < 1e-3, "{}", o.hold_db);
    // It never falls below the floor, and a louder input jumps up at once.
    o = b.update(SILENCE_DB, 100.0);
    assert_eq!(o.level_db, SILENCE_DB);
    o = b.update(-3.0, 0.01);
    assert_eq!(o.level_db, -3.0);
    assert_eq!(o.hold_db, -3.0);
    // NaN input or time is harmless.
    o = b.update(f32::NAN, f32::NAN);
    assert!(o.level_db.is_finite() && o.hold_db.is_finite());
}
