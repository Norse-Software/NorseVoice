//! What is on the disk, what plays and what is exported are the same sound.
//!
//! A receiver in Merged mode sends the same voice on both channels. With a voice preset on one of
//! them the recorded tracks and the mix must still tell the same time (else the mix combs: the
//! metallic voice of December 2026). Then every track gets a sound that says where it is, and the
//! player and the exporter must leave out exactly the cut frames, and agree.

mod common;

use common::{Temp, binary};
use nv_audio::playback::EditedAudioSource;
use nv_ipc::{
    Client, ExportFormatSpec, ExportJobState, ExportWhat, Request, Response, StudioCaller,
    StudioEditOp, StudioTransportState,
};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const RATE: f64 = 48_000.0;
/// Not a divisor of any delay in the chain: 25 ms is 7.75 periods.
const HZ: f64 = 310.0;
/// The mix limiter looks this far ahead (1.5 ms), so the mix is this much later than the tracks.
const LIMITER: f64 = 72.0;

fn channel(path: &Path, c: usize) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap();
    let spec = r.spec();
    let all: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(Result::unwrap).collect(),
        hound::SampleFormat::Int => r
            .samples::<i32>()
            .map(|s| s.unwrap() as f32 / (1u32 << (spec.bits_per_sample - 1)) as f32)
            .collect(),
    };
    let n = usize::from(spec.channels);
    all.into_iter().skip(c.min(n - 1)).step_by(n).collect()
}

/// The level and the phase (in frames) of the tone over the last second.
fn tone(x: &[f32]) -> (f64, f64) {
    let from = x.len() - 48_000;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, s) in x.iter().enumerate().skip(from) {
        let a = std::f64::consts::TAU * HZ * i as f64 / RATE;
        re += f64::from(*s) * a.cos();
        im += f64::from(*s) * a.sin();
    }
    let turn = im.atan2(re) / std::f64::consts::TAU;
    (re.hypot(im) / 24_000.0, turn * RATE / HZ)
}

/// How much later `b` is than `a`, in frames, within half a period either way.
fn later(a: f64, b: f64) -> f64 {
    let period = RATE / HZ;
    let d = (b - a).rem_euclid(period);
    if d > period / 2.0 { d - period } else { d }
}

fn mark(frame: u64) -> f32 {
    0.1 + frame as f32 / 1_200_000.0
}

/// Puts [`mark`] in place of the sound, and leaves the rest of the file as it was written.
fn rewrite(path: &Path) {
    let spec = hound::WavReader::open(path).unwrap().spec();
    let mut b = std::fs::read(path).unwrap();
    let mut at = 12;
    while &b[at..at + 4] != b"data" {
        let n = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        at += 8 + n + n % 2;
    }
    let bytes = usize::from(spec.bits_per_sample / 8);
    for (i, s) in b[at + 8..].chunks_exact_mut(bytes).enumerate() {
        let v = mark((i / usize::from(spec.channels)) as u64);
        match spec.sample_format {
            hound::SampleFormat::Float => s.copy_from_slice(&v.to_le_bytes()),
            hound::SampleFormat::Int => {
                let whole = (1u32 << (spec.bits_per_sample - 1)) as f32;
                s.copy_from_slice(&((v * whole) as i32).to_le_bytes()[..bytes]);
            }
        }
    }
    std::fs::write(path, b).unwrap();
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A receiver with the fake engine; everything it writes is below `temp`.
fn start(daemon: &Path, engine: &Path, temp: &Temp) -> Child {
    let mut c = Command::new(daemon);
    temp.apply_env(&mut c);
    c.args(["--sim", "wireless-micro", "--no-hardware", "--socket"])
        .arg(temp.socket())
        .arg("--usb-root")
        .arg(temp.0.join("usb"))
        .arg("--engine")
        .arg(engine)
        .arg("--audio-fake")
        .arg(format!(
            "signal=sine,hz={HZ},level=-20,channels=2,layout=merged"
        ))
        .env("XDG_DATA_HOME", temp.0.join("data"))
        .env("XDG_MUSIC_DIR", temp.0.join("music"))
        .env("NV_LOGIND_BUS", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start norse-voiced")
}

#[test]
fn a_merged_receiver_with_one_preset_is_recorded_played_and_exported_in_step() {
    let (Some(daemon), Some(engine)) = (binary("norse-voiced"), binary("norse-voice-engine"))
    else {
        return;
    };
    let temp = Temp::new();
    let _service = Service(start(&daemon, &engine, &temp));
    let deadline = Instant::now() + Duration::from_secs(20);
    while Client::connect_to(&temp.socket(), "probe").is_err() {
        assert!(Instant::now() < deadline, "norse-voiced did not answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut c = Client::connect_to(&temp.socket(), "trial-sound").unwrap();
    let mut ask = |r: Request| c.call(&r).unwrap();

    let source = "sim-wireless-micro";
    let Response::StudioTransport { status } = ask(Request::StudioStart {
        name: Some("Trial".into()),
        sources: vec![source.into()],
        count_in_secs: Some(1.0),
        by: StudioCaller::User,
        confirm_token: None,
    }) else {
        panic!("no recording");
    };
    let (take, dir) = (status.take_id.unwrap(), status.take_dir.unwrap());
    assert!(dir.starts_with(&temp.0), "{}", dir.display());
    let Response::StudioMixerState { state } = ask(Request::StudioMixerGet) else {
        panic!("no mixer");
    };
    let strips: Vec<String> = state.channels.iter().map(|c| c.channel.clone()).collect();
    let strip = strips
        .iter()
        .find(|c| c.contains("wireless"))
        .unwrap_or_else(|| panic!("{strips:?}"));
    let r = ask(Request::StudioApplyVoicePreset {
        channel: strip.clone(),
        preset: "youtube-narration".into(),
        by: StudioCaller::User,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let Response::StudioStatus { status } = ask(Request::StudioStatus) else {
            panic!("no status");
        };
        if status.state == StudioTransportState::Recording && status.position_frames >= 240_000 {
            break;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    ask(Request::StudioStop {
        by: StudioCaller::User,
    });
    let Response::StudioTake { take: t } = ask(Request::StudioGetTake { take: take.clone() })
    else {
        panic!("no take");
    };

    // In step: the tracks among themselves, and the mix behind them by its limiter alone.
    let (mut raw, mut mix) = (Vec::new(), None);
    for track in &t.summary.tracks {
        let x = channel(&dir.join(&track.file), 0);
        assert_eq!(x.len() as u64, t.summary.frames, "{}", track.name);
        let (level, at) = tone(&x);
        eprintln!("{}: level {level:.4}, at {at:.1}", track.name);
        assert!(level > 0.02, "{} is silent", track.name);
        if track.name == "Mix" {
            mix = Some(at);
        } else {
            raw.push((track.name.clone(), at));
        }
    }
    let mix = mix.expect("a mix");
    for (name, at) in &raw {
        assert!(later(raw[0].1, *at).abs() < 1.0, "{name} is not in step");
        let lag = later(*at, mix);
        assert!(
            (lag - LIMITER).abs() < 8.0,
            "the mix is {lag:.1} behind {name}"
        );
    }

    // A sound that says where it is, and cuts: over the count-in, in the middle, over a seam.
    for track in &t.summary.tracks {
        rewrite(&dir.join(&track.file));
    }
    let cut = |from, to| StudioEditOp::Cut {
        from,
        to,
        why: "you".into(),
    };
    let r = ask(Request::StudioEditApply {
        take: take.clone(),
        ops: vec![
            cut(40_000, 60_001),
            cut(100_000, 112_345),
            cut(110_000, 130_007),
        ],
        by: StudioCaller::User,
        label: "Cuts".into(),
        expect_version: Some(t.edits.version),
    });
    let Response::StudioEditApplied { applied, .. } = r else {
        panic!("{r:?}");
    };
    let gone = [(0, 60_001), (100_000, 130_007)];
    let kept: Vec<u64> = (0..t.summary.frames)
        .filter(|f| !gone.iter().any(|(a, b)| a <= f && f < b))
        .collect();
    assert_eq!(applied.edited_frames, kept.len() as u64);

    let Response::StudioExportJob { mut job } = ask(Request::StudioExportStart {
        take,
        preset: None,
        format: Some(ExportFormatSpec::Wav { bits: 32 }),
        what: ExportWhat::Mix,
        target_dir: None,
        edited: true,
        by: StudioCaller::User,
        base_name: None,
        conflict: None,
        tracks: None,
        range: None,
        split_at_pauses: false,
        loudness_override: None,
        chapter_timestamps: false,
        enhanced: false,
    }) else {
        panic!("no export");
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while job.state != ExportJobState::Done {
        assert_ne!(job.state, ExportJobState::Failed, "{:?}", job.error);
        assert!(Instant::now() < deadline, "the export did not finish");
        std::thread::sleep(Duration::from_millis(20));
        let Response::StudioExportJob { job: now } = ask(Request::StudioExportStatus {
            job_id: job.job_id.clone(),
        }) else {
            panic!("no such job");
        };
        job = now;
    }
    let exported = channel(&job.files[0].path, 0);
    assert_eq!(exported.len(), kept.len());

    let mut source = EditedAudioSource::open_take(&dir, &[], 0, None, 10.0).unwrap();
    let mut played = vec![0.0f32; kept.len() * 2];
    let (mut at, step) = (0, 4_096);
    while at < kept.len() {
        let n = source
            .render_edited_range(at as u64, step, &mut played[at * 2..])
            .unwrap();
        assert!(n > 0, "it ends at {at}");
        at += n;
    }
    let seam = kept.iter().position(|f| *f >= 130_007).unwrap();
    for (i, want) in kept.iter().enumerate() {
        // 10 ms of blend around each seam and end.
        if [0, seam, kept.len()].iter().any(|s| i.abs_diff(*s) <= 480) {
            continue;
        }
        let want = mark(*want);
        for (what, got) in [("exported", exported[i]), ("played", played[i * 2])] {
            assert!(
                (got - want).abs() < 4e-7,
                "{what} {got}, not {want}, at {i}"
            );
        }
    }
}
