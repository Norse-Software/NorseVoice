//! "Apply voice effect…" in the worker (VX7): sample-exact timing, the same sound as the live
//! path, the mix, a voice recorded on two tracks, previews and cancel. Made-up audio only.

use nv_dsp::{
    Chain, ChainSettings, LimiterParams, Stage, VoiceEffect, VoiceFx, VoiceFxParams,
    VoiceFxSettings, db_to_lin,
};
use nv_ipc::PreviewRange;
use nv_ipc::worker::{FailKind, FromWorker, ToWorker, VoiceFxJob, VoiceFxMix, VoiceFxVoice};
use nv_models::ModelManager;
use nv_worker::{WorkerConfig, serve};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const RATE: u32 = 48_000;

fn write(path: &Path, channels: u16, samples: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for s in samples {
        w.write_sample(*s).unwrap();
    }
    w.finalize().unwrap();
}

fn read(path: &Path) -> Vec<f32> {
    hound::WavReader::open(path)
        .unwrap()
        .samples::<f32>()
        .map(Result::unwrap)
        .collect()
}

fn voice(secs: f32, seed: u32) -> Vec<f32> {
    let mut seed = seed;
    (0..(secs * RATE as f32) as usize)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
            0.1 * (i as f32 * 0.02).sin() + 0.1 * noise
        })
        .collect()
}

struct Fixture {
    _dir: tempfile::TempDir,
    take: PathBuf,
    scratch: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (take, scratch) = (dir.path().join("take"), dir.path().join("scratch"));
        std::fs::create_dir_all(&take).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        Fixture {
            _dir: dir,
            take,
            scratch,
        }
    }

    fn voice(&self, name: &str, samples: &[f32], fx: bool) -> VoiceFxVoice {
        let raw = self.take.join(name);
        write(&raw, 1, samples);
        VoiceFxVoice {
            input: raw.clone(),
            raw,
            chain: None,
            output: fx.then(|| self.scratch.join(name)),
            gain_db: 0.0,
            pan: 0.0,
        }
    }

    fn mix(&self, frames: usize) -> VoiceFxMix {
        let recorded = self.take.join("Mix.wav");
        write(&recorded, 2, &vec![0.0; frames * 2]);
        VoiceFxMix {
            recorded,
            soundboard: None,
            output: self.scratch.join("Mix.wav"),
            fader_db: 0.0,
            limiter: None,
        }
    }

    fn job(
        &self,
        params: VoiceFxParams,
        voices: Vec<VoiceFxVoice>,
        mix: Option<VoiceFxMix>,
    ) -> VoiceFxJob {
        VoiceFxJob {
            job: 1,
            take_dir: self.take.clone(),
            scratch: self.scratch.clone(),
            params: serde_json::to_value(params).unwrap(),
            voices,
            mix,
            preview: None,
        }
    }
}

/// Runs the job; `cancel` as soon as it makes progress.
fn run(job: VoiceFxJob, cancel: bool) -> FromWorker {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let models = tempfile::tempdir().unwrap();
    let cfg = WorkerConfig {
        models: Arc::new(ModelManager::new(models.path())),
        idle: Duration::from_millis(100),
        fake: true,
        sandbox_jobs: false,
        download_only: false,
        sandbox_status: "none: in-process test".into(),
    };
    let worker = std::thread::spawn(move || serve(theirs, cfg));
    let mut w = ours.try_clone().unwrap();
    let mut say = |m: &ToWorker| {
        let mut line = serde_json::to_string(m).unwrap();
        line.push('\n');
        w.write_all(line.as_bytes()).unwrap();
    };
    say(&ToWorker::VoiceFx(job));
    let r = BufReader::new(ours);
    let mut end = None;
    for line in r.lines() {
        let m: FromWorker = serde_json::from_str(&line.unwrap()).unwrap();
        match m {
            FromWorker::Progress { .. } if cancel => {
                say(&ToWorker::Cancel { job: 1 });
            }
            FromWorker::Done { .. } | FromWorker::Failed { .. } => {
                end = Some(m);
                break;
            }
            _ => {}
        }
    }
    say(&ToWorker::Shutdown);
    let _ = worker.join().unwrap();
    end.expect("the worker hung up")
}

fn done(job: VoiceFxJob) -> Vec<PathBuf> {
    match run(job, false) {
        FromWorker::Done { outputs, .. } => outputs,
        other => panic!("{other:?}"),
    }
}

fn worst(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f32::max)
}

#[test]
fn every_sample_is_in_its_place() {
    let f = Fixture::new();
    let raw = voice(2.0, 1);
    let mut params = VoiceFxParams::default();
    params.set("output", -6.0).unwrap();
    let job = f.job(
        params,
        vec![f.voice("a.wav", &raw, true)],
        Some(f.mix(raw.len())),
    );
    let outputs = done(job);
    assert_eq!(outputs.len(), 2);
    let want: Vec<f32> = raw.iter().map(|s| s * db_to_lin(-6.0)).collect();
    let got = read(&outputs[0]);
    assert_eq!(got.len(), raw.len());
    assert!(worst(&got, &want) < 1e-4, "{}", worst(&got, &want));
    let mix = read(&outputs[1]);
    assert_eq!(mix.len(), raw.len() * 2);
    let left: Vec<f32> = mix.iter().copied().step_by(2).collect();
    // The strip's centre gain is the mixer's; the place in time is what is tested.
    let at = 30_000;
    let gain = left[at] / want[at];
    let want: Vec<f32> = want.iter().map(|s| s * gain).collect();
    assert!(worst(&left, &want) < 1e-3, "{}", worst(&left, &want));
}

#[test]
fn it_sounds_as_while_recording() {
    let f = Fixture::new();
    let raw = voice(3.0, 2);
    let params = VoiceEffect::PhoneCall.params_at(60.0);
    let mut chain = ChainSettings::bypass_all();
    chain.trim_db = 3.0;
    chain.high_pass.enabled = true;
    let mut v = f.voice("a.wav", &raw, true);
    v.chain = Some(serde_json::to_value(chain).unwrap());
    let got = read(&done(f.job(params, vec![v], None))[0]);

    let mut live = raw.clone();
    let (mut c, mut fx) = (
        Chain::new(RATE, &chain),
        VoiceFx::new(RATE, VoiceFxSettings::custom(params)),
    );
    for b in live.chunks_mut(256) {
        c.process(b);
        fx.process(b);
    }
    let late = c.latency() + Stage::latency(&fx);
    assert!(late >= 1200, "25 ms");
    let half = RATE as usize / 2;
    let end = raw.len() - late;
    let diff = worst(&got[half..end], &live[half + late..]);
    assert!(diff < 1e-3, "{diff}");
}

#[test]
fn a_voice_recorded_on_two_tracks_is_in_the_mix_once_with_the_effect() {
    let f = Fixture::new();
    let raw = voice(1.0, 3);
    let mut params = VoiceFxParams::default();
    params.set("output", -12.0).unwrap();
    let one = f.job(
        params,
        vec![f.voice("a.wav", &raw, true)],
        Some(f.mix(raw.len())),
    );
    let one = read(&done(one)[1]);
    let two = f.job(
        params,
        vec![f.voice("b.wav", &raw, false), f.voice("a.wav", &raw, true)],
        Some(f.mix(raw.len())),
    );
    assert_eq!(read(&done(two)[1]), one);
    // Another person is another voice.
    let other = f.job(
        params,
        vec![
            f.voice("b.wav", &voice(1.0, 77), false),
            f.voice("a.wav", &raw, true),
        ],
        Some(f.mix(raw.len())),
    );
    assert_ne!(read(&done(other)[1]), one);
}

#[test]
fn a_preview_is_that_part_of_the_whole() {
    let f = Fixture::new();
    let raw = voice(6.0, 4);
    // An echo is remembered from before the part (Phone call has a rhythm of its own).
    let params = VoiceEffect::Echo.params_at(50.0);
    let voices = vec![f.voice("a.wav", &raw, true)];
    let mut job = f.job(params, voices, Some(f.mix(raw.len())));
    let whole: Vec<Vec<f32>> = done(job.clone()).iter().map(|p| read(p)).collect();
    job.preview = Some(PreviewRange {
        from_frame: 200_000,
        to_frame: 248_000,
    });
    let part: Vec<Vec<f32>> = done(job).iter().map(|p| read(p)).collect();
    assert_eq!((part[0].len(), part[1].len()), (48_000, 96_000));
    assert!(worst(&part[0], &whole[0][200_000..]) < 1e-3);
    assert!(worst(&part[1], &whole[1][400_000..]) < 1e-3);
}

#[test]
fn cancel_stops_it_and_bad_paths_are_refused() {
    let f = Fixture::new();
    let raw = voice(60.0, 5);
    let params = VoiceEffect::Deeper.params_at(50.0);
    let job = f.job(params, vec![f.voice("a.wav", &raw, true)], None);
    match run(job.clone(), true) {
        FromWorker::Failed { kind, .. } => assert_eq!(kind, FailKind::Cancelled),
        other => panic!("{other:?}"),
    }
    let mut outside = job;
    outside.voices[0].output = Some(f.take.join("a.wav"));
    assert!(matches!(run(outside, false), FromWorker::Failed { .. }));
    assert_eq!(read(&f.take.join("a.wav")), raw);
}

/// How long the job takes per minute of audio, and the most memory it needs: run it with
/// `cargo test --release -p nv-worker --test voice_fx -- --ignored --nocapture time_per_minute`.
#[test]
#[ignore = "a measurement"]
fn time_per_minute_of_audio() {
    let peak_mb = || {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        let kb = s.lines().find_map(|l| l.strip_prefix("VmHWM:"));
        let kb = kb.unwrap().trim().trim_end_matches("kB").trim();
        kb.parse::<f64>().unwrap() / 1024.0
    };
    for (rate, minutes) in [(48_000, 2u32), (44_100, 2), (96_000, 2), (48_000, 30)] {
        for effect in [VoiceEffect::Robot, VoiceEffect::Disguise] {
            let f = Fixture::new();
            let track = |name: &str, channels: u16| {
                let spec = hound::WavSpec {
                    channels,
                    sample_rate: rate,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                };
                let path = f.take.join(name);
                let mut w = hound::WavWriter::create(&path, spec).unwrap();
                for n in 0..rate * 60 * minutes {
                    // A rough voice: a buzz at 140 Hz that comes and goes.
                    let t = f64::from(n) / f64::from(rate);
                    let buzz = ((t * 140.0).fract() - 0.5) * 0.4;
                    let s = if t.fract() < 0.8 { buzz as f32 } else { 0.0 };
                    for _ in 0..channels {
                        w.write_sample(s).unwrap();
                    }
                }
                w.finalize().unwrap();
                path
            };
            let raw = track("a.wav", 1);
            let recorded = track("Mix.wav", 2);
            let job = f.job(
                effect.params_at(50.0),
                vec![VoiceFxVoice {
                    input: raw.clone(),
                    raw,
                    chain: Some(serde_json::to_value(ChainSettings::default()).unwrap()),
                    output: Some(f.scratch.join("a.wav")),
                    gain_db: 0.0,
                    pan: 0.0,
                }],
                Some(VoiceFxMix {
                    recorded,
                    soundboard: None,
                    output: f.scratch.join("Mix.wav"),
                    fader_db: 0.0,
                    limiter: Some(serde_json::to_value(LimiterParams::default()).unwrap()),
                }),
            );
            let start = std::time::Instant::now();
            done(job);
            let secs = start.elapsed().as_secs_f64();
            eprintln!(
                "{} {rate} Hz, {minutes} min: {secs:.2} s, {:.3} s per minute, peak {:.0} MB",
                effect.name(),
                secs / f64::from(minutes),
                peak_mb()
            );
        }
    }
}

/// Run it with `TMPDIR` on a file system of 3 MB, for example a `tmpfs` in `unshare -Urm`.
#[test]
#[ignore = "needs a full disk"]
fn a_full_disk_ends_the_job_with_an_error() {
    let f = Fixture::new();
    let voice = f.voice("a.wav", &voice(10.0, 1), true);
    let before = std::fs::read(&voice.raw).unwrap();
    let raw = voice.raw.clone();
    match run(f.job(VoiceFxParams::default(), vec![voice], None), false) {
        FromWorker::Failed { kind, message, .. } => {
            eprintln!("{kind:?}: {message}");
            assert_ne!(kind, FailKind::Cancelled);
        }
        other => panic!("{other:?}"),
    }
    assert!(before == std::fs::read(&raw).unwrap());
}
