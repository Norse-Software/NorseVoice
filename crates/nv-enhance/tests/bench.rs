//! Real-time factor for 60 s of audio on the CPU. It only logs; it is never a limit in CI,
//! because test builds are unoptimised and machines differ. The DeepFilterNet3 part needs
//! `NV_MODELS_DIR` and a release build:
//! `NV_MODELS_DIR=... cargo test -p nv-enhance --release --test bench -- --nocapture`.

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::*;
use nv_enhance::{
    Continue, DEEPFILTERNET3, Denoiser, EnhanceOptions, Enhancer, FakeModel, ModelFiles,
};

fn log_rtf(name: &str, e: &Enhancer, input: &std::path::Path, dir: &TempDir) {
    let output = dir.path("out.wav");
    let r = e.enhance_file(input, &output, |_| Continue::Yes).unwrap();
    eprintln!(
        "{name:<34} {:>2} threads: {:>6.2} s for {:.0} s of audio, RTF {:.4} ({:.1}x real time)",
        r.threads,
        r.wall_seconds,
        r.audio_seconds,
        r.realtime_factor,
        1.0 / r.realtime_factor.max(1e-9)
    );
    std::fs::remove_file(output).unwrap();
}

#[test]
fn log_realtime_factor_for_60_s() {
    let profile = if cfg!(debug_assertions) {
        "debug build, numbers are high"
    } else {
        "release build"
    };
    eprintln!("Enhance, 60 s mono at 48 kHz, 30 s chunks ({profile}):");
    let dir = TempDir::new("bench");
    let (_, noisy) = noisy_speech(60.0, 5.0, 71);
    let input = dir.path("in.wav");
    write_wav(&input, SR, 1, &noisy, Fmt::I24);

    let fake: Arc<dyn Denoiser> = Arc::new(FakeModel::default());
    for threads in [1, 0] {
        let o = EnhanceOptions {
            threads,
            ..EnhanceOptions::default()
        };
        log_rtf(
            "fake model",
            &Enhancer::with_model(fake.clone(), o).unwrap(),
            &input,
            &dir,
        );
    }

    let Some(models) = std::env::var_os("NV_MODELS_DIR") else {
        eprintln!("DeepFilterNet3: skipped, NV_MODELS_DIR is not set");
        return;
    };
    if cfg!(debug_assertions) {
        eprintln!("DeepFilterNet3: skipped in a debug build (run with --release)");
        return;
    }
    let path = PathBuf::from(models).join(DEEPFILTERNET3.archive.name);
    let files = ModelFiles::from_archive_verified(&path, &DEEPFILTERNET3).unwrap();
    let t = std::time::Instant::now();
    let one = Enhancer::new(
        &files,
        EnhanceOptions {
            threads: 1,
            ..EnhanceOptions::default()
        },
    )
    .unwrap();
    eprintln!(
        "DeepFilterNet3 load and optimise: {:.2} s",
        t.elapsed().as_secs_f64()
    );
    log_rtf("DeepFilterNet3", &one, &input, &dir);
    let auto = Enhancer::new(&files, EnhanceOptions::default()).unwrap();
    log_rtf("DeepFilterNet3", &auto, &input, &dir);
    // 60 s in 30 s chunks keeps at most two threads busy; 10 s chunks show the scaling.
    let short = Enhancer::new(
        &files,
        EnhanceOptions {
            chunk_seconds: 10.0,
            ..EnhanceOptions::default()
        },
    )
    .unwrap();
    log_rtf("DeepFilterNet3, 10 s chunks", &short, &input, &dir);
}
