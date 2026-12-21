//! The pipeline with the fake model (no weights needed): length, alignment, strength 0 % bit for
//! bit, thread-count independence, silence, NaN, cancel, suspend and resume, other rates.

mod common;

use std::sync::Arc;

use common::*;
use nv_enhance::{Continue, EnhanceOptions, Enhancer, Error, FakeModel, mix, mix_files};

/// Short chunks so a few seconds of audio cross several chunk boundaries.
fn opts(threads: usize) -> EnhanceOptions {
    EnhanceOptions {
        threads,
        chunk_seconds: 1.5,
        overlap_seconds: 0.5,
        crossfade_seconds: 0.1,
        ..EnhanceOptions::default()
    }
}

fn fake(o: EnhanceOptions) -> Enhancer {
    Enhancer::with_model(Arc::new(FakeModel::default()), o).unwrap()
}

fn go(_: f32) -> Continue {
    Continue::Yes
}

#[test]
fn output_has_the_same_length_and_no_lag() {
    let dir = TempDir::new("len");
    for (seconds, extra) in [(4.0, 0usize), (4.0, 1), (4.0, 479), (0.3, 7)] {
        let (_, mut noisy) = noisy_speech(seconds, 10.0, 3);
        noisy.extend(std::iter::repeat_n(0.01, extra));
        let input = dir.path("in.wav");
        let output = dir.path("out.wav");
        write_wav(&input, SR, 1, &noisy, Fmt::F32);
        let report = fake(opts(3)).enhance_file(&input, &output, go).unwrap();
        let (rate, ch, out) = read_wav(&output);
        assert_eq!((rate, ch), (SR, 1));
        assert_eq!(out.len(), noisy.len(), "length must match to the sample");
        assert_eq!(report.frames, noisy.len() as u64);
        assert_eq!(
            xcorr_lag(&noisy, &out, 2_000),
            0,
            "the model delay must be removed"
        );
    }
}

#[test]
fn strength_zero_is_the_original_bit_for_bit() {
    let dir = TempDir::new("mix");
    let (_, noisy) = noisy_speech(3.0, 5.0, 4);
    let original = dir.path("orig.wav");
    let enhanced = dir.path("enh.wav");
    // A 24-bit raw track, as the recorder writes them.
    write_wav(&original, SR, 1, &noisy, Fmt::I24);
    fake(opts(2))
        .enhance_file(&original, &enhanced, go)
        .unwrap();
    let (_, _, orig) = read_wav(&original);
    let (_, _, enh) = read_wav(&enhanced);
    assert_ne!(orig, enh);

    let blended = dir.path("mix0.wav");
    mix_files(&original, &enhanced, &blended, 0.0, go).unwrap();
    let (_, _, m0) = read_wav(&blended);
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    assert_eq!(
        bits(&m0),
        bits(&orig),
        "0 % must be the original bit for bit"
    );

    mix_files(&original, &enhanced, &blended, 1.0, go).unwrap();
    let (_, _, m1) = read_wav(&blended);
    assert_eq!(
        bits(&m1),
        bits(&enh),
        "100 % must be the enhanced file bit for bit"
    );

    // In memory, and in between.
    let mut half = vec![0.0; orig.len()];
    mix(&orig, &enh, 0.5, &mut half);
    let mid = orig.len() / 2;
    assert!((half[mid] - (orig[mid] + enh[mid]) / 2.0).abs() < 1e-6);
    // Only the output file is left (no partial files).
    assert_eq!(dir.files(), vec!["enh.wav", "mix0.wav", "orig.wav"]);
}

#[test]
fn one_and_eight_threads_give_the_same_result() {
    let dir = TempDir::new("threads");
    let (_, noisy) = noisy_speech(9.0, 5.0, 5);
    let input = dir.path("in.wav");
    write_wav(&input, SR, 1, &noisy, Fmt::F32);
    let a = dir.path("t1.wav");
    let b = dir.path("t8.wav");
    let ra = fake(opts(1)).enhance_file(&input, &a, go).unwrap();
    let rb = fake(opts(8)).enhance_file(&input, &b, go).unwrap();
    // Never more threads than chunks: 8 asked, 6 chunks.
    assert_eq!((ra.threads, rb.threads), (1, 6));
    assert_eq!(ra.chunks, 6);
    let (_, _, ya) = read_wav(&a);
    let (_, _, yb) = read_wav(&b);
    let d = diff_db(&ya, &yb);
    assert!(d <= -60.0, "1 and 8 threads differ by {d:.1} dB");
    assert_eq!(
        ya, yb,
        "the chunk layout does not depend on threads, so the bits match"
    );
}

#[test]
fn silence_in_gives_silence_out() {
    let dir = TempDir::new("silence");
    for rate in [SR, 44_100] {
        let input = dir.path("in.wav");
        let output = dir.path("out.wav");
        let zeros = vec![0.0f32; rate as usize * 4 + 11];
        write_wav(&input, rate, 2, &interleave(&[&zeros, &zeros]), Fmt::I16);
        fake(opts(2)).enhance_file(&input, &output, go).unwrap();
        let (r, ch, out) = read_wav(&output);
        assert_eq!((r, ch, out.len()), (rate, 2, zeros.len() * 2));
        assert!(
            out.iter().all(|&v| v == 0.0),
            "silence must stay digital silence"
        );
    }
    // Speech, then digital silence: the silent part stays exactly zero.
    let (_, noisy) = noisy_speech(2.0, 10.0, 6);
    let mut x = noisy.clone();
    x.extend(std::iter::repeat_n(0.0, SR as usize * 3));
    let y = fake(opts(2)).enhance_buffer(SR, 1, &x, go).unwrap();
    assert_eq!(y.len(), x.len());
    // After the crossfade and STFT tail (well under 0.5 s), the output is exactly zero.
    assert!(y[noisy.len() + SR as usize / 2..].iter().all(|&v| v == 0.0));
}

#[test]
fn nan_or_infinity_in_the_input_is_an_error_and_leaves_nothing() {
    let dir = TempDir::new("nan");
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (_, mut noisy) = noisy_speech(5.0, 10.0, 7);
        noisy[SR as usize * 4 + 123] = bad;
        let input = dir.path("in.wav");
        let output = dir.path("out.wav");
        write_wav(&input, SR, 1, &noisy, Fmt::F32);
        let err = fake(opts(3)).enhance_file(&input, &output, go).unwrap_err();
        assert!(matches!(err, Error::InvalidAudio(_)), "{err}");
        assert!(err.to_string().contains("frame 192123"), "{err}");
        assert_eq!(dir.files(), vec!["in.wav"], "no output and no partial file");
        let err = fake(opts(3)).enhance_buffer(SR, 1, &noisy, go).unwrap_err();
        assert!(matches!(err, Error::InvalidAudio(_)));
    }
}

#[test]
fn cancel_mid_file_leaves_no_partial_output() {
    let dir = TempDir::new("cancel");
    let (_, noisy) = noisy_speech(12.0, 10.0, 8);
    let input = dir.path("in.wav");
    let output = dir.path("out.wav");
    write_wav(&input, SR, 1, &noisy, Fmt::F32);
    let mut calls = 0;
    let mut seen = Vec::new();
    let err = fake(opts(2))
        .enhance_file(&input, &output, |f| {
            calls += 1;
            seen.push(f);
            if f > 0.3 {
                Continue::Cancel
            } else {
                Continue::Yes
            }
        })
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert!(calls >= 2);
    assert!(
        seen.windows(2).all(|w| w[1] >= w[0]),
        "progress never goes back"
    );
    assert_eq!(dir.files(), vec!["in.wav"]);
    // Cancel before the first chunk.
    let err = fake(opts(2))
        .enhance_file(&input, &output, |_| Continue::Cancel)
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert_eq!(dir.files(), vec!["in.wav"]);
}

#[test]
fn suspend_then_resume_gives_the_same_bits() {
    let dir = TempDir::new("resume");
    for (rate, channels) in [(SR, 1u16), (44_100, 2)] {
        let (_, a) = noisy_speech(10.0, 8.0, 9);
        let (_, b) = noisy_speech(10.0, 8.0, 10);
        let x = if channels == 1 {
            a
        } else {
            interleave(&[&a, &b])
        };
        let input = dir.path("in.wav");
        write_wav(&input, rate, channels, &x, Fmt::F32);
        let whole = dir.path("whole.wav");
        fake(opts(3)).enhance_file(&input, &whole, go).unwrap();

        let output = dir.path("out.wav");
        let part = Enhancer::part_path(&output);
        let err = fake(opts(1))
            .enhance_file(&input, &output, |f| {
                if f > 0.55 {
                    Continue::Suspend
                } else {
                    Continue::Yes
                }
            })
            .unwrap_err();
        assert!(matches!(err, Error::Suspended));
        assert!(part.exists() && !output.exists());

        let resumed = EnhanceOptions {
            resume: true,
            ..opts(2)
        };
        let report = fake(resumed).enhance_file(&input, &output, go).unwrap();
        let k = report
            .resumed_at_chunk
            .expect("it should continue, not start over");
        assert!(k >= 2, "resumed at chunk {k}");
        assert!(!part.exists());
        let (_, _, y1) = read_wav(&whole);
        let (_, _, y2) = read_wav(&output);
        assert_eq!(y1.len(), y2.len());
        assert!(
            y1 == y2,
            "a resumed job must give the same bits ({rate} Hz)"
        );
        std::fs::remove_file(&output).unwrap();
        std::fs::remove_file(&whole).unwrap();
    }
}

#[test]
fn resume_ignores_a_partial_file_from_another_job() {
    let dir = TempDir::new("resume-other");
    let (_, x) = noisy_speech(6.0, 8.0, 11);
    let input = dir.path("in.wav");
    let output = dir.path("out.wav");
    write_wav(&input, SR, 1, &x, Fmt::F32);
    let err = fake(opts(1))
        .enhance_file(&input, &output, |f| {
            if f > 0.5 {
                Continue::Suspend
            } else {
                Continue::Yes
            }
        })
        .unwrap_err();
    assert!(matches!(err, Error::Suspended));
    // Other options make another job: it starts over and gives the other job's result.
    let other = EnhanceOptions {
        resume: true,
        chunk_seconds: 2.0,
        ..opts(1)
    };
    let report = fake(other.clone())
        .enhance_file(&input, &output, go)
        .unwrap();
    assert_eq!(report.resumed_at_chunk, None);
    let reference = dir.path("ref.wav");
    fake(other).enhance_file(&input, &reference, go).unwrap();
    assert_eq!(read_wav(&output).2, read_wav(&reference).2);
}

#[test]
fn other_rates_and_stereo_keep_rate_length_and_alignment() {
    let dir = TempDir::new("rates");
    for rate in [44_100u32, 16_000, 96_000] {
        let n = (f64::from(rate) * 4.3) as usize;
        // A click train is easy to line up by cross-correlation.
        let mut left = vec![0.0f32; n];
        for i in (rate as usize / 10..n).step_by(rate as usize / 3) {
            left[i] = 0.5;
        }
        let right: Vec<f32> = (0..n)
            .map(|i| 0.2 * (i as f32 * 2000.0 / rate as f32).sin())
            .collect();
        let input = dir.path("in.wav");
        let output = dir.path("out.wav");
        write_wav(&input, rate, 2, &interleave(&[&left, &right]), Fmt::F32);
        let report = fake(opts(4)).enhance_file(&input, &output, go).unwrap();
        assert!(report.resampled);
        let (r, ch, y) = read_wav(&output);
        assert_eq!((r, ch, y.len()), (rate, 2, n * 2));
        let yl = channel(&y, 2, 0);
        assert_eq!(xcorr_lag(&left, &yl, 200), 0, "{rate} Hz must line up");
    }
}

#[test]
fn empty_and_tiny_inputs_work() {
    let dir = TempDir::new("tiny");
    for n in [0usize, 1, 2, 479, 480, 481] {
        let x: Vec<f32> = (0..n).map(|i| (i as f32 * 0.1).sin() * 0.1).collect();
        let input = dir.path("in.wav");
        let output = dir.path("out.wav");
        write_wav(&input, 44_100, 1, &x, Fmt::F32);
        let mut last = 0.0;
        let report = fake(opts(4))
            .enhance_file(&input, &output, |f| {
                last = f;
                Continue::Yes
            })
            .unwrap();
        assert_eq!(report.frames, n as u64);
        assert_eq!(read_wav(&output).2.len(), n);
        assert_eq!(last, 1.0);
    }
}

#[test]
fn the_output_must_not_be_the_input() {
    let dir = TempDir::new("same");
    let input = dir.path("in.wav");
    write_wav(&input, SR, 1, &[0.1; 100], Fmt::F32);
    assert!(matches!(
        fake(opts(1)).enhance_file(&input, &input, go),
        Err(Error::Invalid(_))
    ));
    assert!(
        fake(opts(1))
            .enhance_file(&dir.path("missing.wav"), &dir.path("o.wav"), go)
            .is_err()
    );
    std::fs::write(dir.path("bad.wav"), b"not a wav").unwrap();
    assert!(matches!(
        fake(opts(1)).enhance_file(&dir.path("bad.wav"), &dir.path("o.wav"), go),
        Err(Error::InvalidAudio(_))
    ));
    assert_eq!(dir.files(), vec!["bad.wav", "in.wav"]);
}

#[test]
fn the_fake_model_lowers_steady_noise() {
    // Pink noise and hum only: once its noise floor has settled, the gate must close.
    let n = SR as usize * 6;
    let pink = pink_noise(n, 13);
    let mains = hum(n);
    let x: Vec<f32> = pink
        .iter()
        .zip(&mains)
        .map(|(&p, &h)| 0.02 * p + 0.01 * h)
        .collect();
    let y = fake(opts(2)).enhance_buffer(SR, 1, &x, go).unwrap();
    let a = SR as usize;
    let gain_db = 20.0 * (rms(&y[a..]) / rms(&x[a..])).log10();
    eprintln!("fake model: steady noise changed by {gain_db:.1} dB");
    assert!(gain_db < -8.0, "{gain_db:.1} dB");
}

#[test]
fn chunk_boundaries_are_inaudible_on_a_steady_tone() {
    // A steady tone through the gate: at every chunk boundary the output must stay smooth.
    let n = SR as usize * 6;
    let x: Vec<f32> = (0..n)
        .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SR as f32).sin())
        .collect();
    let y = fake(opts(3)).enhance_buffer(SR, 1, &x, go).unwrap();
    let whole = fake(EnhanceOptions {
        chunk_seconds: 60.0,
        ..opts(1)
    })
    .enhance_buffer(SR, 1, &x, go)
    .unwrap();
    // Skip the start, where the noise tracker of the single run is still settling.
    let a = SR as usize;
    let d = diff_db(&whole[a..], &y[a..]);
    eprintln!("chunked against one chunk: {d:.1} dB");
    assert!(d < -30.0, "{d:.1} dB");
}
