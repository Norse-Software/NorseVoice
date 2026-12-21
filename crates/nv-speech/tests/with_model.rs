//! Recognition with real models (research 06, T2). Runs only when `NV_MODELS_DIR` is set;
//! otherwise every test prints why it skipped and passes.
//!
//! `NV_MODELS_DIR` holds ggml model files under their catalogue file names (`ggml-small.bin`,
//! `nb-whisper-small.bin`, ...) and a `corpus/` folder, all outside the repository:
//!
//! ```text
//! corpus/fleurs-nb/manifest.tsv        000.wav<TAB>reference text   (FLEURS nb_no, test)
//! corpus/librispeech-en/manifest.tsv   000.wav<TAB>REFERENCE TEXT   (LibriSpeech test-clean)
//! ```
//!
//! Both corpora are CC BY 4.0 (FLEURS: Google; LibriSpeech: Panayotov et al., from LibriVox).
//! The clips are 48 kHz 24-bit mono WAV like a take, so the resampler is part of the path.
//! `NV_SPEECH_THREADS` sets the threads (default 4). `NV_SPEECH_MODELS` limits the run to a
//! comma-separated list of catalogue ids. `NV_SPEECH_DUMP` names a folder for one sample
//! `transcript.json`.
//!
//! Targets: WER ≤ 15 % for Norwegian with NB-Whisper small and ≤ 8 % for English with Whisper
//! small. Smaller models are measured and logged, not judged.

use nv_speech::{
    CancelToken, Language, ProgressFn, SNAP_WINDOW_S, SpeechError, Stage, TranscribeOptions,
    Transcriber, Transcript, catalog,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn models_dir(test: &str) -> Option<PathBuf> {
    match std::env::var_os("NV_MODELS_DIR").filter(|v| !v.is_empty()) {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!(
                "{test}: skipped, set NV_MODELS_DIR to a folder with ggml models and corpus/ \
                 to run the speech model tests"
            );
            None
        }
    }
}

fn threads() -> u32 {
    std::env::var("NV_SPEECH_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

/// Lower case, letters and digits only, words split on everything else.
fn norm_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || c == '-') {
        let w: String = raw
            .chars()
            .flat_map(char::to_lowercase)
            .filter(|c| c.is_alphanumeric())
            .collect();
        if !w.is_empty() {
            out.push(w);
        }
    }
    out
}

/// Word-level edit distance.
fn edits(reference: &[String], hypothesis: &[String]) -> usize {
    let mut prev: Vec<usize> = (0..=hypothesis.len()).collect();
    for (i, r) in reference.iter().enumerate() {
        let mut cur = vec![i + 1; hypothesis.len() + 1];
        for (j, h) in hypothesis.iter().enumerate() {
            let sub = prev[j] + usize::from(r != h);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[hypothesis.len()]
}

fn corpus(dir: &Path, set: &str) -> Vec<(PathBuf, String)> {
    let base = dir.join("corpus").join(set);
    let Ok(text) = fs::read_to_string(base.join("manifest.tsv")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(f, r)| (base.join(f), r.to_owned()))
        .collect()
}

struct Measured {
    wer: f64,
    rtf: f64,
    recognise_rtf: f64,
    audio_s: f64,
}

fn run_set(t: &Transcriber, clips: &[(PathBuf, String)]) -> Measured {
    let (mut errs, mut words) = (0usize, 0usize);
    let (mut audio, mut total, mut rec) = (0.0, 0.0, 0.0);
    for (wav, reference) in clips {
        let (tr, stats) = t
            .transcribe_file_with_stats(wav, None, &CancelToken::new())
            .unwrap();
        tr.validate().unwrap();
        // Every snapped boundary is within one window of the recogniser's time for it (for a
        // boundary shared by two words: of either word's time).
        let near = |t: f64, c: &[f64]| c.iter().any(|x| (t - x).abs() <= SNAP_WINDOW_S + 0.0011);
        for (i, w) in tr.words.iter().enumerate() {
            assert!(w.start <= w.end);
            let mut sc = vec![w.raw_start];
            sc.extend(i.checked_sub(1).map(|p| tr.words[p].raw_end));
            let mut ec = vec![w.raw_end];
            ec.extend(tr.words.get(i + 1).map(|n| n.raw_start));
            assert!(near(w.start, &sc) && near(w.end, &ec), "{w:?}");
        }
        assert_eq!(Transcript::from_json(&tr.to_json()).unwrap(), tr);
        let r = norm_words(reference);
        let h = norm_words(&tr.text());
        errs += edits(&r, &h);
        words += r.len();
        audio += stats.audio_s;
        total += stats.rtf * stats.audio_s;
        rec += stats.recognise_s;
    }
    Measured {
        wer: errs as f64 / words.max(1) as f64,
        rtf: total / audio,
        recognise_rtf: rec / audio,
        audio_s: audio,
    }
}

#[test]
fn word_error_rate_and_speed_on_cpu() {
    let Some(dir) = models_dir("word_error_rate_and_speed_on_cpu") else {
        return;
    };
    let only: Option<Vec<String>> = std::env::var("NV_SPEECH_MODELS")
        .ok()
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect());
    let sets = [
        ("fleurs-nb", Language::Nb),
        ("librispeech-en", Language::En),
    ];
    let mut ran = 0;
    for m in catalog() {
        if only.as_ref().is_some_and(|o| !o.iter().any(|x| x == m.id)) {
            continue;
        }
        let path = dir.join(m.file_name);
        if !path.is_file() {
            continue;
        }
        for (set, lang) in sets {
            // NB-Whisper is for Norwegian; Whisper is measured on both.
            if m.id.starts_with("nb-") && lang != Language::Nb {
                continue;
            }
            let clips = corpus(&dir, set);
            if clips.is_empty() {
                eprintln!("no corpus/{set}/manifest.tsv in NV_MODELS_DIR, skipping {set}");
                continue;
            }
            let opts = TranscribeOptions {
                threads: threads(),
                ..TranscribeOptions::new(lang)
            };
            let t = Transcriber::new(&path, opts).unwrap();
            let r = run_set(&t, &clips);
            ran += 1;
            println!(
                "nv-speech: model={} set={set} clips={} audio={:.1}s threads={} WER={:.1}% \
                 RTF={:.3} (recogniser {:.3})",
                m.id,
                clips.len(),
                r.audio_s,
                t.threads(),
                r.wer * 100.0,
                r.rtf,
                r.recognise_rtf
            );
            match (m.id, set) {
                ("nb-whisper-small", "fleurs-nb") => {
                    assert!(r.wer <= 0.15, "NB-Whisper small WER {:.1}%", r.wer * 100.0);
                }
                ("whisper-small", "librispeech-en") => {
                    assert!(r.wer <= 0.08, "Whisper small WER {:.1}%", r.wer * 100.0);
                }
                _ => {}
            }
        }
    }
    if ran == 0 {
        eprintln!("NV_MODELS_DIR has none of the catalogue's model files; nothing measured");
    }
}

/// The smallest model file present.
fn smallest_model(dir: &Path) -> Option<(PathBuf, &'static str)> {
    catalog()
        .iter()
        .filter(|m| dir.join(m.file_name).is_file())
        .min_by_key(|m| m.bytes)
        .map(|m| (dir.join(m.file_name), m.id))
}

#[test]
fn cancel_stops_the_recogniser_and_progress_is_reported() {
    let Some(dir) = models_dir("cancel_stops_the_recogniser_and_progress_is_reported") else {
        return;
    };
    let Some((model, id)) = smallest_model(&dir) else {
        eprintln!("no model file in NV_MODELS_DIR; skipped");
        return;
    };
    let Some((wav, _)) = corpus(&dir, "fleurs-nb").into_iter().next() else {
        eprintln!("no corpus/fleurs-nb; skipped");
        return;
    };
    let opts = TranscribeOptions {
        threads: threads(),
        ..TranscribeOptions::new(Language::Nb)
    };
    let t = Transcriber::new(&model, opts).unwrap();
    assert_eq!(t.model().id, id);
    assert_eq!(t.model().sha256.len(), 64);

    // Progress goes up to 1.0 on a normal run.
    let seen = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
    let s2 = seen.clone();
    let progress: ProgressFn = Arc::new(move |p| s2.lock().unwrap().push(p.fraction));
    let tr = t
        .transcribe_file(&wav, Some(progress), &CancelToken::new())
        .unwrap();
    assert!(!tr.words.is_empty());
    assert_eq!(tr.language, "nb");
    // NV_SPEECH_DUMP=<folder> keeps this transcript for a look by eye.
    if let Some(d) = std::env::var_os("NV_SPEECH_DUMP").filter(|v| !v.is_empty()) {
        let p = tr.save(Path::new(&d)).unwrap();
        eprintln!("transcript written to {}", p.display());
    }
    assert_eq!(tr.rate, 48_000);
    let v = seen.lock().unwrap().clone();
    assert_eq!(v.last().copied(), Some(1.0));
    assert!(v.windows(2).all(|w| w[1] >= w[0]), "{v:?}");

    // Cancelled from inside the recogniser (its first progress report).
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let f2 = fired.clone();
    let progress: ProgressFn = Arc::new(move |p| {
        if p.stage == Stage::Recognising {
            f2.store(true, Ordering::Relaxed);
            c2.cancel();
        }
    });
    let res = t.transcribe_file(&wav, Some(progress), &cancel);
    assert!(fired.load(Ordering::Relaxed));
    assert!(matches!(res, Err(SpeechError::Cancelled)), "{res:?}");
}

/// The GPU (phase T4): with `NV_GPU_REQUIRE=1` (and `NV_MODELS_DIR`) the build must have the
/// Vulkan backend and a device, the recogniser must be faster there than on the CPU, and the
/// text must match the CPU's within 2 percentage points of WER (the GPU computes in a different
/// order and with flash attention, so a word may differ). Without `NV_GPU_REQUIRE=1` it skips.
/// It measures the small models (or `NV_SPEECH_MODELS`).
#[test]
fn the_gpu_is_faster_and_says_the_same() {
    if !std::env::var("NV_GPU_REQUIRE").is_ok_and(|v| v == "1") {
        eprintln!("the_gpu_is_faster_and_says_the_same: skipped, set NV_GPU_REQUIRE=1");
        return;
    }
    let Some(dir) = models_dir("the_gpu_is_faster_and_says_the_same") else {
        return;
    };
    if !nv_speech::gpu::HAS_GPU_BACKEND {
        panic!(
            "NV_GPU_REQUIRE=1, but this build has no GPU backend (build with --features vulkan)"
        );
    }
    let devices = nv_speech::gpu::vulkan_devices();
    let device = devices
        .first()
        .expect("NV_GPU_REQUIRE=1, but no Vulkan device");
    println!(
        "nv-speech: GPU {} ({} of {} MB free)",
        device.name,
        device.vram_free >> 20,
        device.vram_total >> 20
    );
    let only: Vec<String> = std::env::var("NV_SPEECH_MODELS")
        .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
        .unwrap_or_else(|_| vec!["whisper-small".into(), "nb-whisper-small".into()]);
    let mut ran = 0;
    for m in catalog().iter().filter(|m| only.iter().any(|o| o == m.id)) {
        let path = dir.join(m.file_name);
        if !path.is_file() {
            continue;
        }
        let (set, lang) = if m.id.starts_with("nb-") {
            ("fleurs-nb", Language::Nb)
        } else {
            ("librispeech-en", Language::En)
        };
        let clips = corpus(&dir, set);
        if clips.is_empty() {
            continue;
        }
        let cpu = Transcriber::new(
            &path,
            TranscribeOptions {
                threads: threads(),
                ..TranscribeOptions::new(lang)
            },
        )
        .unwrap();
        assert_eq!(cpu.device(), "cpu");
        let on_cpu = run_set(&cpu, &clips);
        drop(cpu);
        let gpu = Transcriber::new(
            &path,
            TranscribeOptions {
                threads: threads(),
                gpu_device: Some(device.index),
                ..TranscribeOptions::new(lang)
            },
        )
        .unwrap();
        assert_eq!(gpu.device(), "vulkan");
        // The first run warms up the driver (shader compilation, buffers); measure the second.
        let _ = run_set(&gpu, &clips[..1]);
        let on_gpu = run_set(&gpu, &clips);
        ran += 1;
        let speedup = on_cpu.recognise_rtf / on_gpu.recognise_rtf.max(1e-9);
        println!(
            "nv-speech: model={} set={set} clips={} audio={:.1}s CPU threads={} WER={:.1}% \
             recogniser RTF={:.4} | GPU WER={:.1}% recogniser RTF={:.4} | speedup {speedup:.1}x \
             (whole job RTF CPU {:.4}, GPU {:.4})",
            m.id,
            clips.len(),
            on_cpu.audio_s,
            threads(),
            on_cpu.wer * 100.0,
            on_cpu.recognise_rtf,
            on_gpu.wer * 100.0,
            on_gpu.recognise_rtf,
            on_cpu.rtf,
            on_gpu.rtf,
        );
        assert!(speedup > 1.0, "the GPU is not faster ({speedup:.2}x)");
        assert!(
            (on_gpu.wer - on_cpu.wer).abs() <= 0.02,
            "the GPU's WER {:.1}% is not within 2 points of the CPU's {:.1}%",
            on_gpu.wer * 100.0,
            on_cpu.wer * 100.0
        );
    }
    assert!(
        ran > 0,
        "NV_GPU_REQUIRE=1, but none of {only:?} is in NV_MODELS_DIR"
    );
}
