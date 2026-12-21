//! "Apply voice effect…" in the service: the recorded files keep their bytes, the versions line
//! up, what was used is written down, an effect from the recording is not applied twice, a
//! cancelled job leaves nothing, and playback and export follow the choice. Made-up audio in a
//! temp folder, the worker on a thread.

use super::*;
use crate::processing::tests::{Fx, fx as fx_off, fx_voice_fx as fx, start, wait_for};
use nv_ipc::{
    ProcessingCancelRequest, ProcessingJobSpec, ProcessingJobStatus, ProcessingState, Request,
    Response, StudioCaller,
};
use nv_record::{Caller, CivilTime, SampleFormat, Take, TakeOptions, TrackSpec, VoiceFxUse};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;

const RATE: usize = 48_000;

/// A made-up voice: a buzz with harmonics that comes in syllables, with noise.
fn voice(secs: usize, hz: f32, seed: u32) -> Vec<f32> {
    let mut seed = seed;
    (0..secs * RATE)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 9) as f32 / (1u32 << 23) as f32 - 0.5;
            let t = i as f32 / RATE as f32;
            let on = (t * 3.0 * std::f32::consts::TAU).sin().max(0.0);
            let buzz: f32 = (1..12)
                .map(|h| (t * hz * h as f32 * std::f32::consts::TAU).sin() / h as f32)
                .sum();
            0.12 * on * (buzz + noise)
        })
        .collect()
}

fn track(name: &str, file: &str, channels: u16) -> TrackSpec {
    TrackSpec {
        name: name.into(),
        file_name: file.into(),
        sample_format: if channels == 1 {
            SampleFormat::Pcm24
        } else {
            SampleFormat::Float32
        },
        channels,
    }
}

/// A finished take as the recorder makes it: two raw voices, the mix and the Soundboard track.
fn take(f: &Fx, id: &str, first: &str, secs: usize) -> PathBuf {
    let dir = f.rec.join(id);
    let when = CivilTime {
        year: 2026,
        month: 12,
        day: 21,
        hour: 10,
        minute: 0,
        second: 0,
    };
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        id,
        RATE as u32,
        when,
        vec![
            track(first, "01 Host.wav", 1),
            track("Guest", "02 Guest.wav", 1),
            track("Mix", "Mix.wav", 2),
            track("Soundboard", "Soundboard.wav", 2),
        ],
    ))
    .unwrap();
    let (a, b) = (voice(secs, 110.0, 1), voice(secs, 190.0, 9));
    let sb: Vec<f32> = (0..secs * RATE * 2)
        .map(|i| 0.02 * (i as f32 * 0.01).sin())
        .collect();
    let mix: Vec<f32> = sb
        .as_chunks::<2>()
        .0
        .iter()
        .zip(a.iter().zip(&b))
        .flat_map(|(s, (a, b))| [a + b + s[0], a + b + s[1]])
        .collect();
    t.write(0, &a).unwrap();
    t.write(1, &b).unwrap();
    t.write(2, &mix).unwrap();
    t.write(3, &sb).unwrap();
    t.set_stopped("2026-12-21T10:01:00", None);
    t.finish().unwrap();
    dir
}

fn robot(take: &str) -> VoiceFxApply {
    VoiceFxApply {
        take: take.into(),
        effect: "robot".into(),
        amount: Some(70.0),
        voice_settings: true,
        ..VoiceFxApply::default()
    }
}

fn run(f: &Fx, job: VoiceFxApply) -> ProcessingJobStatus {
    let id = start(
        &f.service,
        ProcessingJobSpec::VoiceFx(job),
        StudioCaller::User,
    )
    .unwrap();
    wait_for(&f.service, &id, |j| j.state.is_final())
}

fn refused(f: &Fx, job: VoiceFxApply) -> String {
    start(
        &f.service,
        ProcessingJobSpec::VoiceFx(job),
        StudioCaller::User,
    )
    .unwrap_err()
}

fn choose(f: &Fx, take: &str, version: &str) -> Result<String, String> {
    start(
        &f.service,
        ProcessingJobSpec::ChooseVersion {
            take: take.into(),
            track: None,
            version: Some(version.into()),
            strength: None,
        },
        StudioCaller::User,
    )
}

/// The SHA-256 of every recorded file.
fn sums(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    ["01 Host.wav", "02 Guest.wav", "Mix.wav", "Soundboard.wav"]
        .into_iter()
        .map(|n| {
            let hash = Sha256::digest(fs::read(dir.join(n)).unwrap());
            (n.to_owned(), hash.to_vec())
        })
        .collect()
}

/// The samples of one channel, from -1 to 1.
fn samples(path: &Path) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap();
    let ch = usize::from(r.spec().channels);
    match r.spec().sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(Result::unwrap).step_by(ch).collect(),
        hound::SampleFormat::Int => r
            .samples::<i32>()
            .map(|s| s.unwrap() as f32 / (1 << 23) as f32)
            .step_by(ch)
            .collect(),
    }
}

/// How many samples `b` is later than `a`, where they are most alike.
fn lag(a: &[f32], b: &[f32]) -> i64 {
    let max = 2_000i64;
    (-max..=max)
        .map(|l| {
            let sum: f64 = (max as usize..a.len() - max as usize)
                .step_by(3)
                .map(|i| f64::from(a[i]) * f64::from(b[(i as i64 + l) as usize]))
                .sum();
            (l, sum)
        })
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .unwrap()
        .0
}

#[test]
fn the_version_lines_up_the_recording_keeps_its_bytes_and_what_was_used_is_written_down() {
    let f = fx();
    let dir = take(&f, "take-a", "Host", 3);
    let before = sums(&dir);
    let j = run(&f, robot("take-a"));
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert_eq!(j.version.as_deref(), Some("voice-fx"));
    assert_eq!(j.tracks, ["01 Host.wav", "02 Guest.wav", "Mix.wav"]);
    assert!(j.note.as_deref().unwrap().contains("raw tracks"), "{j:?}");
    assert_eq!(sums(&dir), before, "the recorded files are never written");

    for (raw, version) in [
        ("01 Host.wav", "voice-fx/01 Host.voice-fx.wav"),
        ("02 Guest.wav", "voice-fx/02 Guest.voice-fx.wav"),
        ("Mix.wav", "voice-fx/Mix.voice-fx.wav"),
    ] {
        let (a, b) = (samples(&dir.join(raw)), samples(&dir.join(version)));
        assert_eq!(a.len(), b.len(), "{raw}: the same length");
        let change: f32 = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).sum();
        assert!(change / a.len() as f32 > 0.005, "{raw} is changed");
    }

    let v = VersionsFile::load(&dir).unwrap();
    assert!(v.tracks.iter().all(|t| t.selected == "original"));
    let entry = |file: &str| {
        let t = v.tracks.iter().find(|t| t.file == file).unwrap();
        t.versions[0].clone()
    };
    let host = entry("01 Host.wav");
    assert_eq!(
        (host.id.as_str(), host.by.as_str(), host.file.as_str()),
        ("voice-fx", "you", "voice-fx/01 Host.voice-fx.wav")
    );
    let a = host.voice_fx.unwrap();
    assert_eq!((a.effect.as_str(), a.name.as_str()), ("robot", "Robot"));
    assert_eq!(a.amount, Some(70.0));
    assert!(a.applied_afterwards && !a.voice_settings);
    assert_eq!(a.tracks, ["01 Host.wav"]);
    let robot_70 = params_map(&VoiceEffect::Robot.params_at(70.0), false);
    assert_eq!(a.params, robot_70);
    assert_eq!(
        entry("Mix.wav").voice_fx.unwrap().tracks,
        ["01 Host.wav", "02 Guest.wav"]
    );
    // The job's scratch folder is gone.
    assert!(!f.rec.join(nv_ipc::worker::SCRATCH_DIR).join(&j.id).exists());
}

#[test]
fn the_delay_of_the_effect_is_taken_out() {
    let f = fx();
    let dir = take(&f, "take-a", "Host", 3);
    // Echo keeps the voice itself as it is, so the two can be compared.
    let j = run(
        &f,
        VoiceFxApply {
            effect: "echo".into(),
            ..robot("take-a")
        },
    );
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    for (raw, version) in [
        ("01 Host.wav", "voice-fx/01 Host.voice-fx.wav"),
        ("Mix.wav", "voice-fx/Mix.voice-fx.wav"),
    ] {
        let l = lag(&samples(&dir.join(raw)), &samples(&dir.join(version)));
        assert!(l.abs() <= 4, "{raw}: {l} samples late (25 ms is 1200)");
    }
}

#[test]
fn an_effect_from_the_recording_is_not_applied_twice() {
    let f = fx();
    let plain = take(&f, "plain", "Host", 2);
    let live = take(&f, "live", "Host", 2);
    nv_record::add_voice_fx_uses(
        &live,
        &[VoiceFxUse {
            channel: "Host".into(),
            effect: "deeper".into(),
            custom: None,
            name: "Deeper".into(),
            amount: 50,
            frame: 0,
            end_frame: None,
            latency_frames: 1200,
            by: Caller::User,
        }],
    )
    .unwrap();
    // The mix of that take has the effect in it; the raw tracks do not.
    assert_eq!(
        samples(&live.join("01 Host.wav")),
        samples(&plain.join("01 Host.wav"))
    );
    for id in ["plain", "live"] {
        assert_eq!(run(&f, robot(id)).state, ProcessingState::Completed);
    }
    for file in ["01 Host.voice-fx.wav", "Mix.voice-fx.wav"] {
        assert_eq!(
            samples(&plain.join("voice-fx").join(file)),
            samples(&live.join("voice-fx").join(file)),
            "{file} is made from the raw tracks only"
        );
    }
    // Only one voice chosen: the note says that the other has no effect now.
    let j = run(
        &f,
        VoiceFxApply {
            tracks: vec!["Guest".into()],
            ..robot("live")
        },
    );
    assert_eq!(j.tracks, ["02 Guest.wav", "Mix.wav"]);
    let v = VersionsFile::load(&live).unwrap();
    let mix = v.tracks.iter().find(|t| t.file == "Mix.wav").unwrap();
    assert_eq!(
        mix.versions[0].voice_fx.as_ref().unwrap().tracks,
        ["01 Host.wav", "02 Guest.wav"],
        "Host keeps the version made before"
    );
    fs::remove_dir_all(live.join("voice-fx")).unwrap();
    fs::remove_file(live.join("versions.toml")).unwrap();
    let j = run(
        &f,
        VoiceFxApply {
            tracks: vec!["Guest".into()],
            ..robot("live")
        },
    );
    let note = j.note.unwrap();
    assert!(note.contains("Host has no effect"), "{note}");
    assert!(note.contains("while recording"), "{note}");
}

#[test]
fn a_cancelled_job_leaves_nothing_behind() {
    let f = fx();
    let dir = take(&f, "long", "Host", 40);
    let before = sums(&dir);
    let id = start(
        &f.service,
        ProcessingJobSpec::VoiceFx(robot("long")),
        StudioCaller::User,
    )
    .unwrap();
    wait_for(&f.service, &id, |j| j.progress > 0.0 || j.state.is_final());
    let r = f
        .service
        .handle(Request::ProcessingCancel(ProcessingCancelRequest {
            job: id.clone(),
            by: StudioCaller::User,
        }));
    assert!(matches!(r, Response::ProcessingJob(_)), "{r:?}");
    let j = wait_for(&f.service, &id, |j| j.state.is_final());
    assert_eq!(j.state, ProcessingState::Cancelled, "{j:?}");
    assert!(!dir.join("voice-fx").exists());
    assert!(!dir.join("versions.toml").exists());
    assert!(!f.rec.join(nv_ipc::worker::SCRATCH_DIR).join(&id).exists());
    assert_eq!(sums(&dir), before);
}

#[test]
fn playback_and_export_follow_the_choice_and_original_goes_back() {
    let f = fx();
    let dir = take(&f, "take-a", "Host", 2);
    let err = choose(&f, "take-a", "voice-fx").unwrap_err();
    assert!(err.contains("voice_fx_apply"), "{err}");

    let j = run(
        &f,
        VoiceFxApply {
            select: true,
            ..robot("take-a")
        },
    );
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    let v = VersionsFile::load(&dir).unwrap();
    assert!(v.tracks.iter().all(|t| t.selected == "voice-fx"), "{v:?}");

    let version = samples(&dir.join("voice-fx/Mix.voice-fx.wav"));
    let staged = super::super::stage_playback_take_dir("take-a", &dir, None).unwrap();
    assert_ne!(staged, dir);
    assert_eq!(samples(&staged.join("Mix.wav")), version);
    let export = super::super::prepare_hits_export_take_dir(&dir, "job-t")
        .unwrap()
        .unwrap();
    assert_eq!(samples(&export.dir.join("Mix.wav")), version);
    drop(export);

    choose(&f, "take-a", "original").unwrap();
    assert!(chosen(&dir, None).unwrap().is_none());
    assert_eq!(
        super::super::stage_playback_take_dir("take-a", &dir, None).unwrap(),
        dir
    );
    choose(&f, "take-a", "voice-fx").unwrap();
    assert_eq!(chosen(&dir, None).unwrap().unwrap().tracks.len(), 3);
}

#[test]
fn a_version_that_no_longer_fits_the_take_is_not_used() {
    let f = fx();
    let dir = take(&f, "take-a", "Host", 1);
    run(
        &f,
        VoiceFxApply {
            select: true,
            ..robot("take-a")
        },
    );
    let mut v = VersionsFile::load(&dir).unwrap();
    let is_used = |v: &VersionsFile, file: &str, name: &str| {
        chosen_version(v, &dir, file, name, None).is_some()
    };
    assert!(is_used(&v, "Mix.wav", "Mix") && is_used(&v, "01 Host.wav", "Host"));
    // Other soundboard hits were taken out when it was made.
    for t in &mut v.tracks {
        t.versions[0].voice_fx.as_mut().unwrap().soundboard = "other".into();
    }
    assert!(!is_used(&v, "Mix.wav", "Mix"));
    assert!(is_used(&v, "01 Host.wav", "Host"));
    // The recording is longer now (it was continued).
    let short = dir.join("voice-fx/01 Host.voice-fx.wav");
    fs::copy(dir.join("voice-fx/Mix.voice-fx.wav"), &short).unwrap();
    let r = hound::WavReader::open(dir.join("01 Host.wav")).unwrap();
    let mut w = hound::WavWriter::create(&short, r.spec()).unwrap();
    w.write_sample(0i32).unwrap();
    w.finalize().unwrap();
    assert!(!is_used(&v, "01 Host.wav", "Host"));
}

#[test]
fn the_voice_settings_the_mixer_has_now_shape_the_voice_and_can_be_left_out() {
    let f = fx();
    let mic = f.service.add_simulated(&nv_drivers::models::NT_USB_PLUS);
    let dir = take(&f, "take-a", &mic, 2);
    let r = f.service.handle(Request::StudioMixerSetStage {
        channel: mic.clone(),
        stage: nv_ipc::MixerStage::HighPass,
        enabled: true,
        by: StudioCaller::User,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    let (strips, ..) = f.service.strips_now(&[&mic, "Guest"]);
    assert!(
        strips[1].chain.is_none(),
        "no such channel: the plain voice"
    );
    assert!(strips[0].chain.is_some());

    let j = run(&f, robot("take-a"));
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    let shaped = samples(&dir.join("voice-fx/01 Host.voice-fx.wav"));
    let used = |dir: &Path| {
        let v = VersionsFile::load(dir).unwrap();
        v.tracks[0].versions[0].voice_fx.clone().unwrap()
    };
    assert!(used(&dir).voice_settings);

    let j = run(
        &f,
        VoiceFxApply {
            voice_settings: false,
            ..robot("take-a")
        },
    );
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert!(!used(&dir).voice_settings);
    assert_ne!(samples(&dir.join("voice-fx/01 Host.voice-fx.wav")), shaped);
}

#[test]
fn a_preview_is_not_a_version_and_goes_off() {
    let f = fx();
    let dir = take(&f, "take-a", "Host", 3);
    let j = run(
        &f,
        VoiceFxApply {
            tracks: vec!["Host".into()],
            select: true,
            preview: Some(PreviewRange {
                from_frame: 48_000,
                to_frame: 96_000,
            }),
            ..robot("take-a")
        },
    );
    assert_eq!(j.state, ProcessingState::Completed, "{j:?}");
    assert!(j.preview && j.version.is_none());
    assert!(!dir.join("versions.toml").exists() && !dir.join("voice-fx").exists());
    let preview = samples(&dir.join("enhanced/Mix.preview.wav"));
    assert_eq!(preview.len(), 48_000);
    let p = f.service.preview_audition_for("take-a").unwrap();
    assert!(p.voice_fx && p.enhanced);
    let staged = super::super::stage_playback_take_dir("take-a", &dir, Some(&p)).unwrap();
    let heard = samples(&staged.join("Mix.wav"));
    assert_eq!(heard[60_000], preview[12_000]);
    start(
        &f.service,
        ProcessingJobSpec::PreviewAudition {
            take: "take-a".into(),
            enhanced: false,
            strength: 1.0,
            loudness_matched: false,
        },
        StudioCaller::User,
    )
    .unwrap();
    assert!(f.service.preview_audition_for("take-a").is_none());
}

#[test]
fn refusals_say_what_to_do() {
    let f = fx();
    take(&f, "take-a", "Host", 1);
    for id in ["off", "custom", "no-such"] {
        let e = refused(
            &f,
            VoiceFxApply {
                effect: id.into(),
                ..robot("take-a")
            },
        );
        assert!(e.contains("robot") && e.contains("voice-fx-list"), "{e}");
    }
    for t in ["Mix", "Soundboard.wav", "Nobody"] {
        let e = refused(
            &f,
            VoiceFxApply {
                tracks: vec![t.into()],
                ..robot("take-a")
            },
        );
        assert!(e.contains("01 Host.wav"), "{e}");
    }
    let e = refused(
        &f,
        VoiceFxApply {
            amount: Some(f32::NAN),
            ..robot("take-a")
        },
    );
    assert!(e.contains("0 to 100"), "{e}");
    assert!(refused(&f, robot("nowhere")).contains("nowhere"));
}

/// Hidden (D17.58): the job is refused, by whoever asks, and nothing is made. Choosing such a
/// version does not send anyone to a tool that is not there.
#[test]
fn switched_off_the_job_is_refused_and_nothing_is_made() {
    let f = fx_off();
    let dir = take(&f, "take-a", "Host", 1);
    let before = sums(&dir);
    assert_eq!(refused(&f, robot("take-a")), nv_ipc::VOICE_FX_OFF);
    let r = f.service.handle_for_client(
        Request::ProcessingStart(nv_ipc::ProcessingStartRequest {
            job: ProcessingJobSpec::VoiceFx(robot("take-a")),
            by: StudioCaller::Agent,
        }),
        "mcp",
    );
    assert!(
        matches!(&r, Response::Error { message } if message == nv_ipc::VOICE_FX_OFF),
        "{r:?}"
    );
    let e = choose(&f, "take-a", "voice-fx").unwrap_err();
    assert!(
        e.contains("original") && !e.contains("voice_fx_apply"),
        "{e}"
    );
    assert_eq!(sums(&dir), before);
    assert!(!dir.join(VOICE_FX_DIR).exists());
}
