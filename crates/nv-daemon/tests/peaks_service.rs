//! The service's waveform overviews (ytelse F1, F5): answers from memory, a missing or crashed
//! overview is built again once in the background, long ranges never read the raw audio on a
//! request, clients are told when the overview is ready, and no thread is left at idle.

use nv_daemon::audio::EngineConfig;
use nv_daemon::autopause::LogindTarget;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_guard::Sentinel;
use nv_ipc::{Event, Request, Response, WaveformBin};
use nv_record::peaks::{PeakWriter, Pyramid, active_rebuilds, peaks_path};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use std::fs;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The tests look at `/proc/self/task` and a global counter: one at a time.
static LOCK: Mutex<()> = Mutex::new(());

/// Longer than the service reads from the audio itself (2^20 frames).
const LONG: usize = 1_300_000;

fn service(rec_dir: &Path) -> Arc<Service> {
    let guard = norse_rustguard::GuardBuilder::new("nv-peaks-service-test").start_detached();
    Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig::default(),
        StudioConfig {
            recordings_dir: Some(rec_dir.to_path_buf()),
            voice_presets_dir: Some(rec_dir.join("../voice-presets")),
            export_dirs_path: Some(rec_dir.join("../export-dirs.toml")),
            logind: LogindTarget::Disabled,
        },
    )
}

fn signal(frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| ((i as f32) * 0.003).sin() * (0.1 + 0.4 * ((i / 48_000) % 3) as f32 / 2.0))
        .collect()
}

/// A mono take with one track `TX1`; `finish` false leaves it as after a crash.
fn make_take(rec_dir: &Path, id: &str, frames: usize, finish: bool) -> PathBuf {
    let dir = rec_dir.join(id);
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        id,
        48_000,
        CivilTime::from_unix_utc(1_800_000_000),
        vec![TrackSpec {
            name: "TX1".into(),
            file_name: "01 TX1.wav".into(),
            sample_format: SampleFormat::Pcm24,
            channels: 1,
        }],
    ))
    .unwrap();
    for block in signal(frames).chunks(1 << 16) {
        t.write(0, block).unwrap();
    }
    if finish {
        t.set_stopped("2026-12-19T01:00:00", None);
        t.finish().unwrap();
    } else {
        t.flush().unwrap();
    }
    let _ = fs::remove_file(peaks_path(&dir, "01 TX1.wav"));
    dir
}

fn waveform(
    svc: &Service,
    take: &str,
    from: u64,
    to: u64,
    points: u32,
) -> (u64, u64, Vec<WaveformBin>) {
    match svc.handle(Request::StudioGetWaveform {
        take: take.into(),
        track: "TX1".into(),
        from_frame: from,
        to_frame: to,
        points,
    }) {
        Response::StudioWaveform {
            from_frame,
            to_frame,
            bins,
            ..
        } => (from_frame, to_frame, bins),
        other => panic!("expected StudioWaveform, got {other:?}"),
    }
}

fn wait_peaks_ready(events: &mut BufReader<UnixStream>, take: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(60);
    events
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    while Instant::now() < deadline {
        if let Ok(Some(Event::StudioPeaksGrew { take: t, frames })) = nv_ipc::recv::<Event>(events)
            && t == take
        {
            return frames;
        }
    }
    panic!("no StudioPeaksGrew for {take}");
}

fn rebuild_threads() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .filter(|c| c.trim().starts_with("nv-peaks-rebuil"))
        .count()
}

fn idle_again() {
    let deadline = Instant::now() + Duration::from_secs(5);
    while (rebuild_threads() > 0 || active_rebuilds() > 0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rebuild_threads(), 0, "a rebuild thread was left at idle");
    assert_eq!(active_rebuilds(), 0);
}

#[test]
fn a_missing_overview_is_built_once_in_the_background_and_announced() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let rec = tmp.path().join("recordings");
    fs::create_dir_all(&rec).unwrap();
    let id = "2026-12-19 0100 Old";
    let dir = make_take(&rec, id, LONG, true);
    let pk = peaks_path(&dir, "01 TX1.wav");
    let svc = service(&rec);
    let (a, b) = UnixStream::pair().unwrap();
    svc.subscribe(&a).unwrap();
    let mut events = BufReader::new(b);
    assert_eq!(rebuild_threads(), 0);

    // The whole take: no overview, too long to read on a request. Empty, honest answer.
    let (from, to, bins) = waveform(&svc, id, 0, LONG as u64, 1000);
    assert_eq!((from, to), (0, 0));
    assert!(bins.is_empty());
    // A short range is read from the audio meanwhile (bounded).
    let (_, to, bins) = waveform(&svc, id, 48_000, 148_000, 500);
    assert_eq!(to, 148_000);
    assert_eq!(bins.len(), 500);
    assert!(bins.iter().any(|b| b.max > 0.05));

    // Told when ready; the file is in place, complete, as long as the audio.
    assert_eq!(wait_peaks_ready(&mut events, id), LONG as u64);
    let pyr = Pyramid::read(&pk).unwrap();
    assert!(pyr.complete);
    assert_eq!(pyr.frames, LONG as u64);
    idle_again();

    // Now from the overview, the same answer from memory and from a fresh read.
    let first = waveform(&svc, id, 0, LONG as u64, 1000);
    assert_eq!(first.1, LONG as u64);
    assert_eq!(first.2.len(), 1000);
    let again = waveform(&svc, id, 0, LONG as u64, 1000);
    assert_eq!(first, again);
    let fresh = service(&rec);
    assert_eq!(waveform(&fresh, id, 0, LONG as u64, 1000), first);
    drop(fresh);
    // Built once: a second look starts nothing.
    assert_eq!(rebuild_threads(), 0);
    drop(svc);
    idle_again();
}

#[test]
fn a_recovered_take_gets_its_overview_built_again() {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let rec = tmp.path().join("recordings");
    fs::create_dir_all(&rec).unwrap();
    let id = "2026-12-19 0110 Crashed";
    let dir = make_take(&rec, id, LONG, false);
    // The overview the crash left: flushed part way, never finished.
    let pk = peaks_path(&dir, "01 TX1.wav");
    let mut w = PeakWriter::create(&pk, 1, 48_000).unwrap();
    w.push(&signal(LONG / 2));
    w.flush().unwrap();
    drop(w);
    assert!(!Pyramid::read(&pk).unwrap().complete);

    let svc = service(&rec);
    let (a, b) = UnixStream::pair().unwrap();
    svc.subscribe(&a).unwrap();
    let mut events = BufReader::new(b);
    match svc.handle(Request::StudioRecoverTake { take: id.into() }) {
        Response::StudioTake { .. } => {}
        other => panic!("expected StudioTake, got {other:?}"),
    }
    assert!(!pk.exists(), "the cut-off overview is removed");
    let (from, to, bins) = waveform(&svc, id, 0, LONG as u64, 800);
    assert_eq!((from, to), (0, 0));
    assert!(bins.is_empty());
    assert_eq!(wait_peaks_ready(&mut events, id), LONG as u64);
    let pyr = Pyramid::read(&pk).unwrap();
    assert!(pyr.complete);
    assert_eq!(pyr.frames, LONG as u64);
    let (_, to, bins) = waveform(&svc, id, 0, LONG as u64, 800);
    assert_eq!(to, LONG as u64);
    assert_eq!(bins.len(), 800);
    drop(svc);
    idle_again();
}

fn find_engine() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().skip(1) {
        for candidate in [
            dir.join(nv_audio::ENGINE_BINARY),
            dir.join("debug").join(nv_audio::ENGINE_BINARY),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_stop(c: &mut nv_ipc::Client, req: Request) -> nv_ipc::StudioStatus {
    match c.call(&req).unwrap() {
        Response::StudioTransport { status } => status,
        other => panic!("expected StudioTransport, got {other:?}"),
    }
}

/// With the audio engine: a continued take keeps its overview, which ends up the same as one
/// built from the finished audio (the daemon no longer throws it away on Continue).
#[test]
fn a_continued_take_keeps_a_whole_overview_with_the_engine() {
    use std::os::unix::fs::PermissionsExt;
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(engine) = find_engine() else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing; run cargo build --workspace --bins first"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for sub in [
        "run",
        "config/norse-voice/profiles",
        "state",
        "music",
        "usb",
    ] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("run/norse-voice/daemon.sock");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_norse-voiced"));
    child
        .args(["--sim", "wireless-micro", "--no-hardware", "--usb-root"])
        .arg(root.join("usb"))
        .arg("--engine")
        .arg(&engine)
        .args([
            "--audio-fake",
            "signal=sine,level=-20,channels=2,layout=merged",
        ])
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_MUSIC_DIR", root.join("music"))
        .env("HOME", root)
        .env("NV_LOGIND_BUS", "off")
        .env_remove("RUSTGUARD")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _daemon = Daemon(child.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "norse-voiced did not start");
        std::thread::sleep(Duration::from_millis(15));
    }
    let mut c = nv_ipc::Client::connect_to(&socket, "peaks-continue").unwrap();
    let started = start_stop(
        &mut c,
        Request::StudioStart {
            name: Some("Peaks Continue".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: nv_ipc::StudioCaller::User,
            confirm_token: None,
        },
    );
    let take = started.take_id.clone().unwrap();
    let dir = started.take_dir.clone().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    start_stop(
        &mut c,
        Request::StudioStop {
            by: nv_ipc::StudioCaller::User,
        },
    );
    let files: Vec<String> = nv_record::Journal::read(&dir)
        .unwrap()
        .tracks
        .into_iter()
        .map(|t| t.file)
        .collect();
    assert!(!files.is_empty());
    for f in &files {
        assert!(Pyramid::read(&peaks_path(&dir, f)).unwrap().complete, "{f}");
    }
    let cont = start_stop(
        &mut c,
        Request::StudioContinueTake {
            take: take.clone(),
            allow_edited: false,
            by: nv_ipc::StudioCaller::User,
            confirm_token: None,
        },
    );
    assert_eq!(cont.state, nv_ipc::StudioTransportState::Recording);
    std::thread::sleep(Duration::from_millis(300));
    start_stop(
        &mut c,
        Request::StudioStop {
            by: nv_ipc::StudioCaller::User,
        },
    );
    for f in &files {
        let pk = peaks_path(&dir, f);
        let live = Pyramid::read(&pk).unwrap();
        let rebuilt = nv_record::peaks::rebuild_from_wav(&dir.join(f), None, &mut |_, _| true)
            .unwrap()
            .unwrap();
        assert!(live.complete, "{f}");
        assert_eq!(
            live, rebuilt,
            "{f}: the continued overview covers the whole take"
        );
    }
    // The service answers from it; nothing to build again.
    let frames = Pyramid::read(&peaks_path(&dir, &files[0])).unwrap().frames;
    let track = nv_record::Journal::read(&dir).unwrap().tracks[0]
        .name
        .clone();
    match c
        .call(&Request::StudioGetWaveform {
            take,
            track,
            from_frame: 0,
            to_frame: frames,
            points: 200,
        })
        .unwrap()
    {
        Response::StudioWaveform { to_frame, bins, .. } => {
            assert_eq!(to_frame, frames);
            assert_eq!(bins.len(), 200);
        }
        other => panic!("expected StudioWaveform, got {other:?}"),
    }
}
