//! Zero-cost-at-idle verification tests for Recording Studio features in `nv-daemon` (CONTRIBUTING.md).
//!
//! Inspects `/proc/<pid>/task` (thread names and counts) and `/proc` child processes, alongside
//! `Service::studio_active_export_workers()`, `nv_clean::active_clean_jobs()`, and
//! `nv_record::peaks::active_rebuilds()`, BEFORE, DURING, and AFTER:
//! 1. Audio engine & recording (`norse-voice-engine` + `nv-record`).
//! 2. Background export jobs (`StudioExportStart` & `StudioExportCancel`).
//! 3. Clean up jobs (`nv_clean::spawn_clean_job`).
//! 4. Background peaks rebuild (`nv_record::peaks::PeakRebuild::spawn`).
//! 5. Logind sleep inhibitor (`autopause` with `NV_LOGIND_BUS` on a private `dbus-daemon`).

use nv_clean::{
    AudioBuf, CancelToken, CleanAudioInput, CleanError, CleanJob, active_clean_jobs,
    spawn_clean_job, spawn_clean_job_with_interval,
};
use nv_daemon::audio::EngineConfig;
use nv_daemon::autopause::LogindTarget;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_guard::Sentinel;
use nv_ipc::{
    Client, ExportJobState, ExportWhat, PauseOrigin, Request, Response, ResumeMode, StudioCaller,
    StudioTransportState,
};
use nv_record::peaks::{PeakRebuild, Pyramid, active_rebuilds};
use nv_record::{CivilTime, ManualClock, SampleFormat, Take, TakeOptions, TrackSpec};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const DAEMON_BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");
const FAKE_AUDIO_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";

/// Serializes in-process tests that inspect `/proc/self/task` and global job counters.
static IN_PROC_LOCK: Mutex<()> = Mutex::new(());

fn lock_in_proc() -> std::sync::MutexGuard<'static, ()> {
    IN_PROC_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn find_engine() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1) {
            for candidate in [
                dir.join(nv_audio::ENGINE_BINARY),
                dir.join("debug").join(nv_audio::ENGINE_BINARY),
                dir.join("release").join(nv_audio::ENGINE_BINARY),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(t) = std::env::var_os("CARGO_TARGET_DIR") {
        let t = PathBuf::from(t);
        for candidate in [
            t.join("debug").join(nv_audio::ENGINE_BINARY),
            t.join("release").join(nv_audio::ENGINE_BINARY),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Returns direct child `(pid, comm)` entries of `pid` from `/proc` (including zombies).
fn children_of(pid: u32) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head.split_once('(').map(|x| x.1).unwrap_or("").to_owned();
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if ppid == Some(pid) {
            found.push((child, comm));
        }
    }
    found
}

/// Sorted thread `comm` names for `pid` from `/proc/<pid>/task/*/comm`.
fn threads_of(pid: u32) -> Vec<String> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|c| c.trim().to_owned())
        .collect();
    names.sort();
    names
}

fn self_threads() -> Vec<String> {
    threads_of(std::process::id())
}

fn has_thread_prefix(threads: &[String], prefix: &str) -> bool {
    threads.iter().any(|t| t.starts_with(prefix))
}

fn has_any_studio_worker_thread(threads: &[String]) -> bool {
    const PREFIXES: &[&str] = &[
        "nv-engine",
        "nv-record",
        "nv-playback",
        "nv-export",
        "nv-clean",
        "nv-peaks-rebuil",
        "nv-sleep",
    ];
    threads
        .iter()
        .any(|t| PREFIXES.iter().any(|p| t.starts_with(p)))
}

fn eventually(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    ok()
}

fn sine_stereo(frames: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let s = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin();
        out.push(s);
        out.push(s);
    }
    out
}

fn seed_stereo_take(rec_dir: &Path, folder: &str, name: &str, frames: usize) -> PathBuf {
    let dir = rec_dir.join(folder);
    let mut t = Take::create(TakeOptions::new(
        dir.clone(),
        name,
        48_000,
        CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 10,
            minute: 0,
            second: 0,
        },
        vec![TrackSpec {
            name: "Mix".into(),
            file_name: "Mix.wav".into(),
            sample_format: SampleFormat::Float32,
            channels: 2,
        }],
    ))
    .unwrap();
    t.write(0, &sine_stereo(frames)).unwrap();
    t.set_stopped("2026-12-13T10:00:05", None);
    t.finish().unwrap();
    dir
}

struct DaemonEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    recordings: PathBuf,
    exports: PathBuf,
}

impl DaemonEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "state",
            "music/Norse Voice",
            "exports",
            "usb",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            socket: root.join("run/norse-voice/daemon.sock"),
            recordings: root.join("music/Norse Voice"),
            exports: root.join("exports"),
            tmp,
        }
    }

    fn start_daemon(&self, engine_bin: Option<&Path>, logind_bus: &str) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(DAEMON_BIN);
        cmd.args(["--sim", "wireless-micro", "--no-hardware"])
            .arg("--usb-root")
            .arg(root.join("usb"));
        if let Some(engine) = engine_bin {
            cmd.arg("--engine")
                .arg(engine)
                .arg("--audio-fake")
                .arg(FAKE_AUDIO_SPEC);
        }
        cmd.env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", root)
            .env("NV_LOGIND_BUS", logind_bus)
            .env_remove("RUSTGUARD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let child = cmd.spawn().unwrap();
        let mut d = RunningDaemon {
            child,
            socket: self.socket.clone(),
        };
        d.wait_ready();
        d
    }
}

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("norse-voiced did not start listening");
    }

    fn client(&self, name: &str) -> Client {
        Client::connect_to(&self.socket, name).unwrap()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Debug)]
struct InhibitRecord {
    peer_read: Arc<Mutex<Option<std::io::PipeReader>>>,
}

impl InhibitRecord {
    fn is_held(&self) -> bool {
        let mut guard = self.peer_read.lock().unwrap();
        let Some(reader) = guard.as_mut() else {
            return false;
        };
        let mut pfd = [rustix::event::PollFd::new(
            &*reader,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut pfd, Some(&rustix::time::Timespec::default())) {
            Ok(_) => !pfd[0].revents().contains(rustix::event::PollFlags::HUP),
            Err(_) => false,
        }
    }
}

struct FakeLogind {
    inhibits: Arc<Mutex<Vec<InhibitRecord>>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogind {
    fn inhibit(
        &mut self,
        _what: String,
        _who: String,
        _why: String,
        _mode: String,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let (reader, writer) =
            std::io::pipe().map_err(|e| zbus::fdo::Error::Failed(format!("pipe failed: {e}")))?;
        self.inhibits.lock().unwrap().push(InhibitRecord {
            peer_read: Arc::new(Mutex::new(Some(reader))),
        });
        Ok(zbus::zvariant::OwnedFd::from(OwnedFd::from(writer)))
    }

    #[zbus(signal)]
    async fn prepare_for_sleep(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        start: bool,
    ) -> zbus::Result<()>;
}

struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    fn start(dir: &Path) -> Option<Self> {
        let address = format!("unix:path={}", dir.join("dbus.sock").display());
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--address"])
            .arg(&address)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut bus = Self { child, address };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("dbus.sock").exists() {
            assert!(
                Instant::now() < deadline,
                "private dbus-daemon did not start"
            );
            if bus.child.try_wait().unwrap().is_some() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Some(bus)
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn idle_engine_recording_pause_resume_stop_and_continue() {
    let _guard = lock_in_proc();
    let Some(engine_bin) = find_engine() else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing; run cargo build --workspace --bins first"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
        return;
    };

    let env = DaemonEnv::new();
    let daemon = env.start_daemon(Some(&engine_bin), "off");
    let dpid = daemon.pid();

    // BEFORE: capture idle baseline before any client connects.
    std::thread::sleep(Duration::from_millis(150));
    let idle_threads = threads_of(dpid);
    assert!(
        children_of(dpid).is_empty(),
        "expected zero child processes at idle, found {:?}",
        children_of(dpid)
    );
    assert!(
        !has_any_studio_worker_thread(&idle_threads),
        "unexpected studio worker thread at idle: {idle_threads:?}"
    );

    // Meter lease opens engine and returns to exact idle baseline when closed.
    let meters = daemon
        .client("idle-meters")
        .into_meters("sim-wireless-micro", Vec::new())
        .unwrap();
    assert!(
        eventually(Duration::from_secs(3), || {
            children_of(dpid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "engine child did not start for meter lease"
    );
    assert!(threads_of(dpid).iter().any(|t| t == "nv-engine"));
    drop(meters);
    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
        }),
        "daemon did not return to idle baseline after meter lease closed: children={:?}, threads={:?} (expected {idle_threads:?})",
        children_of(dpid),
        threads_of(dpid)
    );

    // Start recording via IPC -> spawns norse-voice-engine (with nv-record) and nv-engine thread.
    let mut c = daemon.client("idle-rec-ctl");
    let Response::StudioTransport { status: started } = c
        .call(&Request::StudioStart {
            name: Some("Idle Check".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioTransport on start");
    };
    assert_eq!(started.state, StudioTransportState::Recording);
    let take_id = started.take_id.expect("take_id");

    let mut engine_pid = 0u32;
    assert!(
        eventually(Duration::from_secs(3), || {
            let kids = children_of(dpid);
            if let Some((pid, _)) = kids
                .iter()
                .find(|(_, comm)| comm.starts_with("norse-voice-eng"))
            {
                engine_pid = *pid;
                true
            } else {
                false
            }
        }),
        "norse-voice-engine child did not start for recording"
    );
    assert!(
        eventually(Duration::from_secs(3), || {
            threads_of(dpid).iter().any(|t| t == "nv-engine")
                && threads_of(engine_pid).iter().any(|t| t == "nv-record")
        }),
        "expected nv-engine in daemon ({:?}) and nv-record in engine ({:?})",
        threads_of(dpid),
        threads_of(engine_pid)
    );
    assert!(!has_thread_prefix(&threads_of(dpid), "nv-playback"));
    assert!(!has_thread_prefix(&threads_of(engine_pid), "nv-playback"));

    std::thread::sleep(Duration::from_millis(200));

    // Pause -> engine stays open for meters, no nv-playback/nv-sleep threads.
    let Response::StudioTransport { status: paused } = c
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        })
        .unwrap()
    else {
        panic!("expected pause");
    };
    assert_eq!(paused.state, StudioTransportState::Paused);
    assert!(
        children_of(dpid)
            .iter()
            .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
    );
    assert!(!has_thread_prefix(&threads_of(dpid), "nv-playback"));

    // Resume -> recording active again.
    let Response::StudioTransport { status: resumed } = c
        .call(&Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected resume");
    };
    assert_eq!(resumed.state, StudioTransportState::Recording);
    std::thread::sleep(Duration::from_millis(150));

    // Stop -> zero norse-voice-engine processes, zero nv-engine/nv-record/nv-playback threads,
    // and exact idle baseline thread count/names after client disconnects.
    let Response::StudioTransport { status: stopped } = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected stop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);
    drop(c);

    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
        }),
        "daemon did not return to exact idle baseline after Stop: children={:?}, threads={:?} (expected {idle_threads:?})",
        children_of(dpid),
        threads_of(dpid)
    );
    assert!(!has_any_studio_worker_thread(&threads_of(dpid)));

    // Continue take -> stop -> back to exact idle baseline again.
    let mut c2 = daemon.client("idle-cont-ctl");
    let Response::StudioTransport { status: cont } = c2
        .call(&Request::StudioContinueTake {
            take: take_id,
            allow_edited: false,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected continue");
    };
    assert_eq!(cont.state, StudioTransportState::Recording);
    assert!(
        eventually(Duration::from_secs(3), || {
            children_of(dpid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
        }),
        "engine child did not start for StudioContinueTake"
    );
    std::thread::sleep(Duration::from_millis(150));

    let Response::StudioTransport { status: stopped2 } = c2
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected second stop");
    };
    assert_eq!(stopped2.state, StudioTransportState::Stopped);
    drop(c2);

    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
        }),
        "daemon did not return to idle baseline after Continue+Stop: children={:?}, threads={:?}",
        children_of(dpid),
        threads_of(dpid)
    );
}

#[test]
fn idle_export_job_completion_and_cancellation() {
    let _guard = lock_in_proc();
    // Part A: in-process Service check verifying `studio_active_export_workers() == 0`,
    // zero `nv-export*` threads in `/proc/self/task`, and zero child processes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        let export_dir = tmp.path().join("exports");
        let presets_dir = tmp.path().join("voice-presets");
        let export_dirs_path = tmp.path().join("state/export-dirs.toml");
        fs::create_dir_all(&rec_dir).unwrap();
        fs::create_dir_all(&export_dir).unwrap();

        let short_id = "2026-12-13 1000 Short Export";
        seed_stereo_take(&rec_dir, short_id, "Short Export", 48_000);
        let long_id = "2026-12-13 1005 Long Export";
        seed_stereo_take(&rec_dir, long_id, "Long Export", 48_000 * 8);

        let guard = norse_rustguard::GuardBuilder::new("nv-idle-export-test").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig::default(),
            StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: Some(presets_dir),
                export_dirs_path: Some(export_dirs_path),
                logind: LogindTarget::Disabled,
            },
        );
        svc.set_studio_clock(Arc::new(ManualClock::new(CivilTime {
            year: 2026,
            month: 12,
            day: 13,
            hour: 10,
            minute: 10,
            second: 0,
        })));

        // BEFORE: zero workers, zero nv-export threads, zero child processes.
        assert_eq!(svc.studio_active_export_workers(), 0);
        let baseline = self_threads();
        assert!(!has_thread_prefix(&baseline, "nv-export"));
        assert!(children_of(std::process::id()).is_empty());

        svc.handle(Request::StudioExportAllowDir {
            dir: export_dir.clone(),
        });

        // 1. Export completion.
        let Response::StudioExportJob { job } = svc.handle(Request::StudioExportStart {
            take: short_id.into(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(export_dir.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("expected StudioExportJob");
        };
        svc.studio_wait_exports();

        assert_eq!(svc.studio_active_export_workers(), 0);
        let Response::StudioExportJob { job: done } =
            svc.handle(Request::StudioExportStatus { job_id: job.job_id })
        else {
            panic!("expected status");
        };
        assert_eq!(done.state, ExportJobState::Done);
        assert!(
            eventually(Duration::from_secs(2), || {
                !has_thread_prefix(&self_threads(), "nv-export")
                    && self_threads().len() <= baseline.len()
            }),
            "nv-export thread leaked after completion: {:?}",
            self_threads()
        );
        assert!(children_of(std::process::id()).is_empty());

        // 2. Export mid-run cancellation.
        let Response::StudioExportJob { job: cjob } = svc.handle(Request::StudioExportStart {
            take: long_id.into(),
            preset: Some("podcast-mp3-128-mono".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(export_dir),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        }) else {
            panic!("expected StudioExportJob for cancel test");
        };
        let Response::StudioExportJob { job: cancelled } =
            svc.handle(Request::StudioExportCancel {
                job_id: cjob.job_id,
            })
        else {
            panic!("expected StudioExportCancel");
        };
        assert!(
            matches!(
                cancelled.state,
                ExportJobState::Cancelled | ExportJobState::Done
            ),
            "{cancelled:?}"
        );
        assert_eq!(svc.studio_active_export_workers(), 0);
        assert!(
            eventually(Duration::from_secs(2), || {
                !has_thread_prefix(&self_threads(), "nv-export")
                    && self_threads().len() <= baseline.len()
            }),
            "nv-export thread leaked after cancel: {:?}",
            self_threads()
        );
        assert!(children_of(std::process::id()).is_empty());

        svc.stop_studio();
        svc.stop_audio();
    }

    // Part B: out-of-process `norse-voiced` verification against `/proc/<daemon_pid>/task`.
    let env = DaemonEnv::new();
    let short_id = "2026-12-13 1020 Daemon Short";
    seed_stereo_take(&env.recordings, short_id, "Daemon Short", 48_000);
    let long_id = "2026-12-13 1025 Daemon Long";
    seed_stereo_take(&env.recordings, long_id, "Daemon Long", 48_000 * 8);

    let daemon = env.start_daemon(None, "off");
    let dpid = daemon.pid();
    std::thread::sleep(Duration::from_millis(150));
    let idle_threads = threads_of(dpid);
    assert!(children_of(dpid).is_empty());
    assert!(!has_thread_prefix(&idle_threads, "nv-export"));

    let mut c = daemon.client("idle-export-ipc");
    c.call(&Request::StudioExportAllowDir {
        dir: env.exports.clone(),
    })
    .unwrap();

    // Completion via IPC.
    let Response::StudioExportJob { job } = c
        .call(&Request::StudioExportStart {
            take: short_id.into(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(env.exports.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap()
    else {
        panic!("expected export job");
    };
    assert!(eventually(Duration::from_secs(10), || {
        let Response::StudioExportJob { job: st } = c
            .call(&Request::StudioExportStatus {
                job_id: job.job_id.clone(),
            })
            .unwrap()
        else {
            return false;
        };
        st.state == ExportJobState::Done
    }));

    // Mid-run cancellation via IPC.
    let Response::StudioExportJob { job: cjob } = c
        .call(&Request::StudioExportStart {
            take: long_id.into(),
            preset: Some("podcast-mp3-128-mono".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(env.exports.clone()),
            edited: true,
            by: StudioCaller::Agent,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap()
    else {
        panic!("expected long export job");
    };
    let Response::StudioExportJob { job: cancelled } = c
        .call(&Request::StudioExportCancel {
            job_id: cjob.job_id,
        })
        .unwrap()
    else {
        panic!("expected cancel response");
    };
    assert!(matches!(
        cancelled.state,
        ExportJobState::Cancelled | ExportJobState::Done
    ));
    drop(c);

    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
        }),
        "daemon did not return to idle baseline after export completion & cancel: children={:?}, threads={:?} (expected {idle_threads:?})",
        children_of(dpid),
        threads_of(dpid)
    );
}

#[test]
fn idle_clean_up_job_completion_and_cancellation() {
    let _guard = lock_in_proc();
    let rate = 48_000u32;

    // Build synthetic 4-second mono audio with two pauses.
    let mut samples = Vec::with_capacity(rate as usize * 4);
    for i in 0..rate as usize {
        samples.push(0.2 * (2.0 * std::f32::consts::PI * 240.0 * i as f32 / rate as f32).sin());
    }
    samples.resize(rate as usize * 2, 0.0);
    for i in 0..rate as usize {
        samples.push(0.2 * (2.0 * std::f32::consts::PI * 260.0 * i as f32 / rate as f32).sin());
    }
    samples.resize(rate as usize * 4, 0.0);
    let buf = AudioBuf::mono(rate, samples).unwrap();

    // BEFORE: zero active clean jobs and zero nv-clean* threads.
    assert_eq!(active_clean_jobs(), 0);
    let baseline = self_threads();
    assert!(!has_thread_prefix(&baseline, "nv-clean"));
    assert!(children_of(std::process::id()).is_empty());

    // 1. Run to completion with deterministic mid-run observation.
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(Some(release_rx));
    let notified = AtomicBool::new(false);

    let handle = spawn_clean_job_with_interval(
        CleanJob::TightenPauses {
            input: CleanAudioInput::buffer(buf.clone()),
            config: Default::default(),
            preview: false,
        },
        CancelToken::new(),
        Some(Box::new(move |_| {
            if !notified.swap(true, Ordering::SeqCst) {
                let _ = started_tx.send(());
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        })),
        Duration::ZERO,
    )
    .unwrap();

    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(active_clean_jobs(), 1);
    assert!(
        has_thread_prefix(&self_threads(), "nv-clean-"),
        "expected nv-clean-* worker thread while running, got {:?}",
        self_threads()
    );
    release_tx.send(()).unwrap();

    let outcome = handle.join().unwrap();
    assert_eq!(outcome.tool, nv_clean::CleanTool::TightenPauses);
    assert_eq!(active_clean_jobs(), 0);
    assert!(
        eventually(Duration::from_secs(2), || {
            !has_thread_prefix(&self_threads(), "nv-clean") && self_threads() == baseline
        }),
        "nv-clean thread leaked after completion: {:?} (expected {baseline:?})",
        self_threads()
    );

    // Also run standard `spawn_clean_job` without custom progress hook.
    let plain = spawn_clean_job(
        CleanJob::FindSilences {
            input: CleanAudioInput::buffer(buf.clone()),
            config: Default::default(),
        },
        CancelToken::new(),
        None,
    )
    .unwrap();
    let _ = plain.join().unwrap();
    assert_eq!(active_clean_jobs(), 0);
    assert!(eventually(Duration::from_secs(2), || {
        !has_thread_prefix(&self_threads(), "nv-clean") && self_threads() == baseline
    }));

    // 2. Mid-run cancellation.
    let cancel = CancelToken::new();
    let (c_started_tx, c_started_rx) = mpsc::channel::<()>();
    let (c_release_tx, c_release_rx) = mpsc::channel::<()>();
    let c_release_rx = Mutex::new(Some(c_release_rx));
    let c_notified = AtomicBool::new(false);

    let c_handle = spawn_clean_job_with_interval(
        CleanJob::TightenPauses {
            input: CleanAudioInput::buffer(buf),
            config: Default::default(),
            preview: false,
        },
        cancel,
        Some(Box::new(move |_| {
            if !c_notified.swap(true, Ordering::SeqCst) {
                let _ = c_started_tx.send(());
                if let Some(rx) = c_release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        })),
        Duration::ZERO,
    )
    .unwrap();

    c_started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(active_clean_jobs(), 1);
    assert!(has_thread_prefix(&self_threads(), "nv-clean-"));

    c_handle.cancel();
    c_release_tx.send(()).unwrap();
    let res = c_handle.join();
    assert!(matches!(res, Err(CleanError::Cancelled)), "{res:?}");

    assert_eq!(active_clean_jobs(), 0);
    assert!(
        eventually(Duration::from_secs(2), || {
            !has_thread_prefix(&self_threads(), "nv-clean") && self_threads() == baseline
        }),
        "nv-clean thread leaked after cancel: {:?} (expected {baseline:?})",
        self_threads()
    );
    assert!(children_of(std::process::id()).is_empty());
}

#[test]
fn idle_peaks_rebuild_completion_and_cancellation() {
    let _guard = lock_in_proc();
    let tmp = tempfile::tempdir().unwrap();
    let wav_dir = seed_stereo_take(tmp.path(), "take", "Peaks", 400_000);
    let wav_path = wav_dir.join("Mix.wav");
    let out_path = wav_dir.join("peaks/Mix.wav.nvpk");

    // BEFORE: zero active rebuilds and zero nv-peaks-rebuild threads.
    assert_eq!(active_rebuilds(), 0);
    let baseline = self_threads();
    assert!(!has_thread_prefix(&baseline, "nv-peaks-rebuil"));
    assert!(children_of(std::process::id()).is_empty());

    // 1. Run `PeakRebuild::spawn` to completion.
    let job = PeakRebuild::spawn(&wav_path, Some(out_path.clone())).unwrap();
    let pyramid = job.join().unwrap().unwrap();
    assert_eq!(pyramid.frames, 400_000);
    assert_eq!(Pyramid::read(&out_path).unwrap(), pyramid);
    assert_eq!(active_rebuilds(), 0);
    assert!(
        eventually(Duration::from_secs(2), || {
            !has_thread_prefix(&self_threads(), "nv-peaks-rebuil") && self_threads() == baseline
        }),
        "nv-peaks-rebuild thread leaked after completion: {:?} (expected {baseline:?})",
        self_threads()
    );

    // 2. Deterministic mid-run observation and cancellation.
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(Some(release_rx));
    let notified = AtomicBool::new(false);

    let cancel_out = wav_dir.join("peaks/cancelled.nvpk");
    let cjob = PeakRebuild::spawn_with(
        &wav_path,
        Some(cancel_out.clone()),
        Arc::new(AtomicBool::new(false)),
        Some(Box::new(move |_| {
            if !notified.swap(true, Ordering::SeqCst) {
                let _ = started_tx.send(());
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
        })),
    )
    .unwrap();

    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(active_rebuilds(), 1);
    assert!(
        has_thread_prefix(&self_threads(), "nv-peaks-rebuil"),
        "expected nv-peaks-rebuild thread while running, got {:?}",
        self_threads()
    );

    cjob.cancel();
    release_tx.send(()).unwrap();
    let cancelled = cjob.join().unwrap();
    assert!(
        cancelled.is_none(),
        "expected Ok(None) on cancelled rebuild"
    );
    assert!(!cancel_out.exists());
    assert_eq!(active_rebuilds(), 0);
    assert!(
        eventually(Duration::from_secs(2), || {
            !has_thread_prefix(&self_threads(), "nv-peaks-rebuil") && self_threads() == baseline
        }),
        "nv-peaks-rebuild thread leaked after cancel: {:?} (expected {baseline:?})",
        self_threads()
    );

    // 3. Dropping an unjoined handle cancels and cleans up immediately.
    let drop_out = wav_dir.join("peaks/dropped.nvpk");
    let dropped_job = PeakRebuild::spawn(&wav_path, Some(drop_out.clone())).unwrap();
    dropped_job.cancel();
    drop(dropped_job);
    assert_eq!(active_rebuilds(), 0);
    assert!(
        eventually(Duration::from_secs(2), || {
            !has_thread_prefix(&self_threads(), "nv-peaks-rebuil") && self_threads() == baseline
        }),
        "nv-peaks-rebuild thread leaked after drop: {:?}",
        self_threads()
    );
    assert!(children_of(std::process::id()).is_empty());
}

#[test]
fn idle_autopause_logind_sleep_inhibitor_threads() {
    let _guard = lock_in_proc();
    let Some(engine_bin) = find_engine() else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing; run cargo build --workspace --bins first"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
        return;
    };

    let env = DaemonEnv::new();
    let Some(bus) = PrivateBus::start(env.tmp.path()) else {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "dbus-daemon is required when NV_IT_REQUIRE=1"
        );
        eprintln!("SKIPPED: dbus-daemon not installed");
        return;
    };

    let inhibits: Arc<Mutex<Vec<InhibitRecord>>> = Arc::default();
    let bus_conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            FakeLogind {
                inhibits: Arc::clone(&inhibits),
            },
        )
        .unwrap()
        .build()
        .unwrap();

    let daemon = env.start_daemon(Some(&engine_bin), &bus.address);
    let dpid = daemon.pid();

    // BEFORE: zero inhibitors, zero children, zero nv-sleep / studio threads.
    std::thread::sleep(Duration::from_millis(150));
    assert!(children_of(dpid).is_empty());
    assert!(!has_any_studio_worker_thread(&threads_of(dpid)));
    assert!(inhibits.lock().unwrap().is_empty());

    let mut c = daemon.client("idle-sleep-ctl");

    // 1. Start recording -> nv-sleep thread & inhibitor FD become active.
    let Response::StudioTransport { status: s1 } = c
        .call(&Request::StudioStart {
            name: Some("Sleep Idle 1".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected start");
    };
    assert_eq!(s1.state, StudioTransportState::Recording);
    assert!(eventually(Duration::from_secs(2), || {
        threads_of(dpid).iter().any(|t| t == "nv-sleep")
            && threads_of(dpid).iter().any(|t| t == "nv-engine")
            && !children_of(dpid).is_empty()
    }));
    assert_eq!(inhibits.lock().unwrap().len(), 1);
    assert!(inhibits.lock().unwrap()[0].is_held());

    // 2. Pause -> nv-sleep vanishes completely and inhibitor FD is released.
    let Response::StudioTransport { status: paused } = c
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        })
        .unwrap()
    else {
        panic!("expected pause");
    };
    assert_eq!(paused.state, StudioTransportState::Paused);
    assert!(
        eventually(Duration::from_secs(2), || {
            !inhibits.lock().unwrap()[0].is_held()
                && !threads_of(dpid).iter().any(|t| t == "nv-sleep")
        }),
        "nv-sleep must vanish on pause, threads={:?}",
        threads_of(dpid)
    );

    // 3. Resume -> nv-sleep reappears with fresh inhibitor FD.
    let Response::StudioTransport { status: resumed } = c
        .call(&Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected resume");
    };
    assert_eq!(resumed.state, StudioTransportState::Recording);
    assert!(threads_of(dpid).iter().any(|t| t == "nv-sleep"));
    assert_eq!(inhibits.lock().unwrap().len(), 2);
    assert!(inhibits.lock().unwrap()[1].is_held());

    // 4. PrepareForSleep(true) -> auto-pauses and destroys nv-sleep immediately.
    let iface_ref = bus_conn
        .object_server()
        .interface::<_, FakeLogind>("/org/freedesktop/login1")
        .unwrap();
    zbus::block_on(FakeLogind::prepare_for_sleep(
        iface_ref.signal_emitter(),
        true,
    ))
    .unwrap();
    assert!(eventually(Duration::from_secs(5), || {
        let Response::StudioStatus { status } = c.call(&Request::StudioStatus).unwrap() else {
            return false;
        };
        status.state == StudioTransportState::Paused
            && status.paused_by == Some(PauseOrigin::Auto)
            && status
                .auto_pause
                .as_ref()
                .is_some_and(|n| n.reason == "before_sleep")
    }));
    assert!(eventually(Duration::from_secs(2), || {
        !inhibits.lock().unwrap()[1].is_held() && !threads_of(dpid).iter().any(|t| t == "nv-sleep")
    }));

    // 5. Stop -> zero children, zero studio/sleep threads, capture post-cycle baseline.
    let Response::StudioTransport { status: stopped1 } = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected stop 1");
    };
    assert_eq!(stopped1.state, StudioTransportState::Stopped);
    drop(c);

    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty() && !has_any_studio_worker_thread(&threads_of(dpid))
        }),
        "leaked threads or children after stop 1: children={:?}, threads={:?}",
        children_of(dpid),
        threads_of(dpid)
    );
    let post_cycle_1_threads = threads_of(dpid);

    // 6. Second recording -> stop cycle must not accumulate any D-Bus/sleep threads.
    let mut c2 = daemon.client("idle-sleep-ctl-2");
    let Response::StudioTransport { status: s2 } = c2
        .call(&Request::StudioStart {
            name: Some("Sleep Idle 2".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected start 2");
    };
    assert_eq!(s2.state, StudioTransportState::Recording);
    assert!(threads_of(dpid).iter().any(|t| t == "nv-sleep"));
    assert_eq!(inhibits.lock().unwrap().len(), 3);
    assert!(inhibits.lock().unwrap()[2].is_held());

    let Response::StudioTransport { status: stopped2 } = c2
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected stop 2");
    };
    assert_eq!(stopped2.state, StudioTransportState::Stopped);
    drop(c2);

    assert!(
        eventually(Duration::from_secs(5), || {
            children_of(dpid).is_empty()
                && !inhibits.lock().unwrap()[2].is_held()
                && threads_of(dpid) == post_cycle_1_threads
        }),
        "threads grew after second sleep-inhibitor cycle: {:?} (expected {post_cycle_1_threads:?})",
        threads_of(dpid)
    );
    assert!(!has_any_studio_worker_thread(&threads_of(dpid)));

    drop(bus_conn);
}
