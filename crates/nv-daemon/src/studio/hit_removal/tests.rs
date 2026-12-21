//! "Remove from mix": spans, the fader read from the audio, the render, and the service job
//! (originals untouched, take.toml marks, undo, playback and export staging). Temp dirs only.

use super::*;
use crate::audio::EngineConfig;
use crate::studio::{LogindTarget, StudioConfig};
use nv_guard::Sentinel;
use nv_ipc::Request;
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use std::sync::Arc;

const RATE: u32 = 48_000;

fn hit(frame: u64, end: Option<u64>) -> SoundboardHit {
    SoundboardHit {
        pad: "pad-1".into(),
        bank: Some("default".into()),
        label: "Applause".into(),
        frame,
        end_frame: end,
        by: nv_record::Caller::User,
        removed: false,
    }
}

#[test]
fn spans_ring_a_little_but_never_into_the_next_hit_and_merge_when_they_touch() {
    let tail = (TAIL_SECS * f64::from(RATE)) as u64;
    let hits = vec![
        hit(1_000, Some(2_000)),
        hit(2_100, Some(3_000)),
        hit(20_000, None),
        hit(30_000, Some(31_000)),
    ];
    // The tail stops where the next hit starts.
    let s = spans(&hits, &BTreeSet::from([0]), RATE, 100_000);
    assert_eq!(
        s,
        vec![Span {
            from: 1_000,
            to: 2_100,
            hits: vec![0]
        }]
    );
    // A hit with no end runs to the next hit.
    let s = spans(&hits, &BTreeSet::from([2]), RATE, 100_000);
    assert_eq!((s[0].from, s[0].to), (20_000, 30_000));
    // The last one rings for the tail, inside the take.
    let s = spans(&hits, &BTreeSet::from([3]), RATE, 100_000);
    assert_eq!((s[0].from, s[0].to), (30_000, 31_000 + tail));
    let s = spans(&hits, &BTreeSet::from([3]), RATE, 31_500);
    assert_eq!(s[0].to, 31_500);
    // Two that touch become one span.
    let s = spans(&hits, &BTreeSet::from([0, 1]), RATE, 100_000);
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!((s[0].from, s[0].hits.clone()), (1_000, vec![0, 1]));
}

#[test]
fn the_fader_is_read_from_the_audio_and_snapped_to_0_db() {
    let sb: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    let voice: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.013).cos() * 0.2).collect();
    let dot = |a: &[f32], b: &[f32]| -> f64 {
        a.iter()
            .zip(b)
            .map(|(x, y)| f64::from(*x) * f64::from(*y))
            .sum()
    };
    let mix: Vec<f32> = voice.iter().zip(&sb).map(|(v, s)| 0.5 * (v + s)).collect();
    let g = gain_of(dot(&mix, &sb), dot(&sb, &sb)).unwrap();
    assert!((g - 0.5).abs() < 0.02, "{g}");
    let mix: Vec<f32> = voice.iter().zip(&sb).map(|(v, s)| v + s).collect();
    assert_eq!(gain_of(dot(&mix, &sb), dot(&sb, &sb)), Some(1.0));
    assert_eq!(
        gain_of(1.0, 0.0),
        None,
        "a silent soundboard has nothing to take out"
    );
}

fn write_wav(path: &Path, samples: &[f32]) {
    let mut w = writer(path, 2, RATE).unwrap();
    w.write_f32(samples).unwrap();
    w.finish(&[]).unwrap();
}

fn read_all(path: &Path) -> Vec<f32> {
    let mut r = nv_export::WavReader::open(path).unwrap();
    let n = r.frames();
    read(&mut r, 0, n, "test").unwrap()
}

/// Stereo voice everywhere, a soundboard burst in `[from, to)`, mixed at `gain`.
fn synth(frames: usize, from: usize, to: usize, gain: f32) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
    let mut voice = vec![0.0f32; frames * 2];
    let mut sb = vec![0.0f32; frames * 2];
    for f in 0..frames {
        let v = (f as f32 * 0.031).sin() * 0.25;
        voice[2 * f] = v;
        voice[2 * f + 1] = v * 0.8;
        if (from..to).contains(&f) {
            let s = (f as f32 * 0.17).sin() * 0.4;
            sb[2 * f] = s;
            sb[2 * f + 1] = -s;
        }
    }
    let mix = voice.iter().zip(&sb).map(|(v, s)| gain * (v + s)).collect();
    (voice, sb, mix)
}

#[test]
fn render_takes_the_hit_out_and_copies_the_rest_as_it_is() {
    let tmp = tempfile::tempdir().unwrap();
    for gain in [1.0f32, 0.5] {
        let d = &tmp.path().join(format!("g{gain}"));
        fs::create_dir_all(d).unwrap();
        let (voice, sb, mix) = synth(100_000, 30_000, 50_000, gain);
        write_wav(&d.join("Mix.wav"), &mix);
        write_wav(&d.join("Soundboard.wav"), &sb);
        let span = Span {
            from: 30_000,
            to: 50_000,
            hits: vec![0],
        };
        let mut seen = Vec::new();
        let res = render(
            &d.join("Mix.wav"),
            &d.join("Soundboard.wav"),
            &d.join("Mix.v1.wav"),
            &d.join("Soundboard.v1.wav"),
            &[span],
            &[],
            &mut |f| seen.push(f),
        )
        .unwrap();
        assert!(!res[0].silent && !res[0].near_limit, "{res:?}");
        assert!((res[0].gain - gain).abs() < 0.02, "{res:?}");
        assert!(seen.windows(2).all(|w| w[0] <= w[1]) && *seen.last().unwrap() >= 0.99);

        let out = read_all(&d.join("Mix.v1.wav"));
        assert_eq!(out.len(), mix.len());
        // Outside the span: the very same samples.
        assert_eq!(out[..60_000], mix[..60_000]);
        assert_eq!(out[100_000..], mix[100_000..]);
        // Inside: the voices as they were mixed, without the hit.
        let worst = (60_000..100_000)
            .map(|i| (out[i] - gain * voice[i]).abs())
            .fold(0.0f32, f32::max);
        let limit = if gain == 1.0 { 1e-6 } else { 0.02 };
        assert!(worst < limit, "gain {gain}: residual {worst}");

        let sb_out = read_all(&d.join("Soundboard.v1.wav"));
        assert!(sb_out[60_000..100_000].iter().all(|&s| s == 0.0));
        assert_eq!(sb_out[..60_000], sb[..60_000]);
        // The recordings are not touched.
        assert_eq!(read_all(&d.join("Mix.wav")), mix);
        assert_eq!(read_all(&d.join("Soundboard.wav")), sb);
    }
}

#[test]
fn a_loud_mix_is_flagged_as_maybe_limited() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let (_, sb, mut mix) = synth(20_000, 5_000, 10_000, 1.0);
    for s in &mut mix[10_000..20_000] {
        *s = s.signum() * 0.95;
    }
    write_wav(&d.join("Mix.wav"), &mix);
    write_wav(&d.join("Soundboard.wav"), &sb);
    let res = render(
        &d.join("Mix.wav"),
        &d.join("Soundboard.wav"),
        &d.join("a.wav"),
        &d.join("b.wav"),
        &[Span {
            from: 5_000,
            to: 10_000,
            hits: vec![0],
        }],
        &[],
        &mut |_| {},
    )
    .unwrap();
    assert!(res[0].near_limit, "{res:?}");
}

// --- the service ---------------------------------------------------------------------------

struct Harness {
    _tmp: tempfile::TempDir,
    svc: Arc<Service>,
    rec_dir: PathBuf,
}

fn harness() -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let rec_dir = tmp.path().join("recordings");
    fs::create_dir_all(&rec_dir).unwrap();
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-hits-test").start_detached();
    let cfg = StudioConfig {
        recordings_dir: Some(rec_dir.clone()),
        voice_presets_dir: Some(tmp.path().join("voice-presets")),
        export_dirs_path: Some(tmp.path().join("state/export-dirs.toml")),
        logind: LogindTarget::Disabled,
    };
    let svc = Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig::default(),
        cfg,
    );
    Harness {
        _tmp: tmp,
        svc,
        rec_dir,
    }
}

/// A stopped take with a voice, a mix and a Soundboard track, and two hits.
fn make_take(h: &Harness, id: &str) -> (PathBuf, Vec<f32>, Vec<f32>) {
    let dir = h.rec_dir.join(id);
    let tracks = vec![
        TrackSpec {
            name: "Mic".into(),
            file_name: "01 Mic.wav".into(),
            sample_format: SampleFormat::Pcm24,
            channels: 1,
        },
        TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        },
        TrackSpec {
            name: "Soundboard".into(),
            file_name: "Soundboard.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        },
    ];
    let start = CivilTime {
        year: 2026,
        month: 12,
        day: 18,
        hour: 9,
        minute: 0,
        second: 0,
    };
    let mut take =
        Take::create(TakeOptions::new(dir.clone(), "Pads", RATE, start, tracks)).unwrap();
    let frames = 96_000;
    let (voice, sb, mix) = synth(frames, 24_000, 36_000, 1.0);
    let mono: Vec<f32> = voice.iter().step_by(2).copied().collect();
    take.write(0, &mono).unwrap();
    take.write(1, &mix).unwrap();
    take.write(2, &sb).unwrap();
    take.set_stopped("2026-12-18T09:00:02", None);
    take.finish().unwrap();
    nv_record::add_soundboard_hits(
        &dir,
        &[hit(24_000, Some(36_000)), hit(60_000, Some(60_100))],
    )
    .unwrap();
    (dir, mix, sb)
}

fn edit(h: &Harness, take: &str, remove: Vec<u32>, restore: Vec<u32>, undo: bool) -> Response {
    h.svc.handle(Request::StudioSoundboardHitsEdit {
        take: take.into(),
        remove,
        restore,
        undo,
        wait: true,
        by: StudioCaller::User,
    })
}

fn hits_of(h: &Harness, take: &str) -> (Vec<nv_ipc::StudioSoundboardHit>, bool) {
    match h
        .svc
        .handle(Request::StudioListSoundboardHits { take: take.into() })
    {
        Response::StudioSoundboardHits { hits, can_undo, .. } => (hits, can_undo),
        other => panic!("{other:?}"),
    }
}

#[test]
fn remove_restore_and_undo_make_versions_and_never_touch_the_recording() {
    let h = harness();
    let (dir, mix, sb) = make_take(&h, "take-1");
    let mix_bytes = fs::read(dir.join("Mix.wav")).unwrap();
    let sb_bytes = fs::read(dir.join("Soundboard.wav")).unwrap();

    let r = edit(&h, "take-1", vec![0], vec![], false);
    let Response::StudioSoundboardHitsJob {
        done: true,
        note: Some(note),
        ..
    } = &r
    else {
        panic!("{r:?}");
    };
    assert!(note.contains("taken out exactly"), "{note}");
    let (hits, can_undo) = hits_of(&h, "take-1");
    assert!(hits[0].removed && !hits[1].removed && can_undo, "{hits:?}");
    let text = fs::read_to_string(dir.join(nv_record::JOURNAL_FILE)).unwrap();
    assert!(text.contains("removed = true"), "{text}");

    // The version is used for playback, the recording is the same.
    let a = active(&dir).expect("a version without the hit");
    let v = a.for_track("Mix.wav").unwrap().to_owned();
    let out = read_all(&v);
    assert!(
        out[48_000..72_000].iter().all(|s| s.abs() < 0.3),
        "the burst is gone"
    );
    assert_eq!(out[..48_000], mix[..48_000]);
    assert_eq!(fs::read(dir.join("Mix.wav")).unwrap(), mix_bytes);
    assert_eq!(fs::read(dir.join("Soundboard.wav")).unwrap(), sb_bytes);
    let staged = super::super::stage_playback_take_dir("take-1", &dir, None).unwrap();
    assert_ne!(staged, dir);
    assert_eq!(
        fs::canonicalize(staged.join("Mix.wav")).unwrap(),
        fs::canonicalize(&v).unwrap()
    );
    assert_eq!(
        fs::canonicalize(staged.join("01 Mic.wav")).unwrap(),
        fs::canonicalize(dir.join("01 Mic.wav")).unwrap()
    );
    let export = super::super::prepare_hits_export_take_dir(&dir, "t1")
        .unwrap()
        .expect("Edited export is staged");
    assert_eq!(read_all(&export.dir().join("Mix.wav")), out);
    drop(export);

    // Restore: back to the recording, no version left on disk, and still undoable.
    let r = edit(&h, "take-1", vec![], vec![0], false);
    assert!(
        matches!(r, Response::StudioSoundboardHitsJob { done: true, .. }),
        "{r:?}"
    );
    assert!(active(&dir).is_none());
    assert!(!v.exists(), "the old version is cleaned up");
    let (hits, can_undo) = hits_of(&h, "take-1");
    assert!(hits.iter().all(|h| !h.removed) && can_undo);
    assert_eq!(
        super::super::stage_playback_take_dir("take-1", &dir, None).unwrap(),
        dir
    );

    // Undo the restore: hit 1 is out again; undo once more: none.
    let r = edit(&h, "take-1", vec![], vec![], true);
    assert!(
        matches!(r, Response::StudioSoundboardHitsJob { done: true, .. }),
        "{r:?}"
    );
    assert!(hits_of(&h, "take-1").0[0].removed);
    assert_eq!(
        read_all(active(&dir).unwrap().for_track("Mix.wav").unwrap()),
        out
    );
    let sb_v = read_all(active(&dir).unwrap().for_track("Soundboard.wav").unwrap());
    assert!(sb_v[48_000..72_000].iter().all(|&s| s == 0.0));
    assert_eq!(sb_v[..48_000], sb[..48_000]);
    edit(&h, "take-1", vec![], vec![], true);
    let (hits, can_undo) = hits_of(&h, "take-1");
    assert!(hits.iter().all(|h| !h.removed) && !can_undo);
    assert!(active(&dir).is_none());
    assert_eq!(fs::read(dir.join("Mix.wav")).unwrap(), mix_bytes);
}

#[test]
fn bad_requests_are_refused_and_change_nothing() {
    let h = harness();
    let (dir, _, _) = make_take(&h, "take-2");
    for (remove, restore, undo, want) in [
        (vec![5], vec![], false, "no soundboard hit 6"),
        (vec![], vec![], false, "which hits"),
        (vec![0], vec![0], false, "both"),
        (vec![], vec![], true, "no earlier version"),
        (vec![0], vec![], true, "on its own"),
    ] {
        match edit(&h, "take-2", remove, restore, undo) {
            Response::Error { message } => assert!(message.contains(want), "{message}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(!dir.join(DIR).exists());
    assert!(hits_of(&h, "take-2").0.iter().all(|h| !h.removed));

    // A take without a Soundboard track cannot have a hit taken out.
    let j = Journal::read(&dir).unwrap();
    let mut j2 = j.clone();
    j2.tracks.retain(|t| t.name != "Soundboard");
    j2.write(&dir).unwrap();
    match edit(&h, "take-2", vec![0], vec![], false) {
        Response::Error { message } => {
            assert!(message.contains("no Soundboard track"), "{message}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_job_runs_in_the_background_with_progress_and_a_done_event() {
    let h = harness();
    make_take(&h, "take-3");
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    theirs
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    h.svc.subscribe(&ours).unwrap();
    let mut reader = std::io::BufReader::new(theirs);
    assert_eq!(
        nv_ipc::recv::<Response>(&mut reader).unwrap().unwrap(),
        Response::Subscribed
    );
    let r = h.svc.handle(Request::StudioSoundboardHitsEdit {
        take: "take-3".into(),
        remove: vec![1],
        restore: vec![],
        undo: false,
        wait: false,
        by: StudioCaller::User,
    });
    let Response::StudioSoundboardHitsJob {
        job_id,
        done: false,
        ..
    } = r
    else {
        panic!("{r:?}");
    };
    let (mut progress, mut done) = (false, None);
    while done.is_none() {
        match nv_ipc::recv::<Event>(&mut reader).unwrap().unwrap() {
            Event::StudioSoundboardHitsProgress { job_id: j, .. } if j == job_id => progress = true,
            Event::StudioSoundboardHitsDone {
                job_id: j,
                error,
                note,
                ..
            } if j == job_id => done = Some((error, note)),
            _ => {}
        }
    }
    let (error, note) = done.unwrap();
    assert!(progress);
    assert!(error.is_none(), "{error:?}");
    assert!(note.unwrap().contains("hit 2"));
    assert!(hits_of(&h, "take-3").0[1].removed);
}

#[test]
fn a_sound_played_at_the_same_time_is_named_in_the_note() {
    let h = harness();
    let (dir, _, _) = make_take(&h, "take-4");
    // A third pad over the end of the first one.
    nv_record::add_soundboard_hits(&dir, &[hit(30_000, Some(40_000))]).unwrap();
    let r = edit(&h, "take-4", vec![0], vec![], false);
    let Response::StudioSoundboardHitsJob {
        note: Some(note), ..
    } = &r
    else {
        panic!("{r:?}");
    };
    assert!(
        note.contains("hit 3 (Applause) played at the same time"),
        "{note}"
    );
    assert!(
        !note.contains("hit 2"),
        "the later, separate hit is not named: {note}"
    );
}
