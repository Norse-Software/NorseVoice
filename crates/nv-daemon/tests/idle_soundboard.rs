//! Zero-cost-at-idle verification tests for Soundboard, L3 loopback, pending confirmation TTL,
//! and CountIn timers in `nv-daemon` (CONTRIBUTING.md).
//!
//! Inspects `/proc/<pid>/task/*/comm` (thread names and counts) and `/proc` child processes
//! BEFORE, DURING, and AFTER each operation to verify complete return to the idle baseline:
//! 1. Soundboard open/play/stop + 5 s idle lease expiry (without any microphone).
//! 2. L3 acoustic loopback measurement completion and cancellation (both in-daemon fake backend
//!    and engine-backed playback lease path).
//! 3. Pending confirmation rejection/expiry, `CountIn` timer teardown, and dropping `Service`
//!    while `nv-pending-ttl`, `nv-count-in`, and `nv-sb-idle` are active.

use nv_daemon::audio::EngineConfig;
use nv_daemon::autopause::LogindTarget;
use nv_daemon::service::Service;
use nv_daemon::soundboard::{SOUNDBOARD_IDLE_SHUTDOWN, SoundboardConfig};
use nv_daemon::studio::StudioConfig;
use nv_guard::Sentinel;
use nv_ipc::{
    Client, Event, LoopbackState, PendingState, Request, Response, StudioCaller,
    StudioTransportState,
};
use std::fs;
use std::io::BufReader;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DAEMON_BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");
const FAKE_AUDIO_SPEC: &str = "signal=sine,level=-20,channels=2,layout=merged";

/// Serializes tests that inspect `/proc/self/task` so parallel test threads do not alter the
/// process-wide thread baseline mid-assertion.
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

fn require_engine() -> Option<PathBuf> {
    let bin = find_engine();
    if bin.is_none() {
        assert!(
            std::env::var_os("NV_IT_REQUIRE").is_none(),
            "norse-voice-engine binary missing; run cargo build --workspace --bins first"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
    }
    bin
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

fn has_any_idle_worker_thread(threads: &[String]) -> bool {
    const PREFIXES: &[&str] = &[
        "nv-engine",
        "nv-record",
        "nv-playback",
        "nv-export",
        "nv-clean",
        "nv-peaks-rebuil",
        "nv-sleep",
        "nv-sb-idle",
        "nv-loopback",
        "nv-pending-ttl",
        "nv-count-in",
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

struct DaemonEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
}

impl DaemonEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "config/norse-voice/soundboard/banks",
            "data/norse-voice/soundboard/clips",
            "state",
            "music/Norse Voice",
            "usb",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            socket: root.join("run/norse-voice/daemon.sock"),
            tmp,
        }
    }

    fn start_daemon(
        &self,
        sim: Option<&str>,
        engine_bin: Option<&Path>,
        audio_fake: Option<&str>,
    ) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(DAEMON_BIN);
        cmd.arg("--no-hardware")
            .arg("--usb-root")
            .arg(root.join("usb"));
        if let Some(models) = sim {
            cmd.arg("--sim").arg(models);
        }
        if let Some(engine) = engine_bin {
            cmd.arg("--engine").arg(engine);
        }
        if let Some(spec) = audio_fake {
            cmd.arg("--audio-fake").arg(spec);
        }
        cmd.env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", root)
            .env("NV_LOGIND_BUS", "off")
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

    fn subscribe(&self) -> BufReader<UnixStream> {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        nv_ipc::send(
            &mut stream,
            &Request::Hello {
                version: nv_ipc::VERSION,
                client: "idle-sub".into(),
            },
        )
        .unwrap();
        nv_ipc::send(&mut stream, &Request::Subscribe).unwrap();
        let mut reader = BufReader::new(stream);
        let hello = nv_ipc::recv::<Response>(&mut reader).unwrap().unwrap();
        assert!(matches!(hello, Response::Hello { .. }), "{hello:?}");
        let sub = nv_ipc::recv::<Response>(&mut reader).unwrap().unwrap();
        assert_eq!(sub, Response::Subscribed);
        reader
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn idle_soundboard_open_play_stop_and_5s_lease_expiry() {
    let _guard = lock_in_proc();
    let Some(engine_bin) = require_engine() else {
        return;
    };
    assert_eq!(SOUNDBOARD_IDLE_SHUTDOWN, Duration::from_secs(5));

    let env = DaemonEnv::new();
    // Start daemon with NO microphone at all.
    let daemon = env.start_daemon(None, Some(&engine_bin), Some("signal=silence,channels=2"));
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
        !has_any_idle_worker_thread(&idle_threads),
        "unexpected worker thread at idle: {idle_threads:?}"
    );

    let mut c = daemon.client("idle-sb-ctl");
    let Response::Devices { devices } = c.call(&Request::Devices).unwrap() else {
        panic!("expected Devices");
    };
    assert!(
        devices.is_empty(),
        "expected zero microphones connected, got {devices:?}"
    );
    let Response::AudioStatus { status: ast0 } = c.call(&Request::AudioStatus).unwrap() else {
        panic!("expected AudioStatus");
    };
    assert!(!ast0.running);
    let Response::SoundboardStatus { status: sb0 } = c.call(&Request::SoundboardStatus).unwrap()
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(!sb0.lease_active);
    assert!(!sb0.surface_open);
    assert!(sb0.active_pads.is_empty());

    // DURING 1: open Soundboard surface without any mic -> playback-only engine lease starts.
    let Response::SoundboardStatus { status: opened } = c
        .call(&Request::SoundboardOpenSurface {
            open: true,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on open");
    };
    assert!(opened.surface_open);
    assert!(opened.lease_active);
    let Response::AudioStatus { status: ast_open } = c.call(&Request::AudioStatus).unwrap() else {
        panic!("expected AudioStatus");
    };
    assert!(ast_open.running);
    assert!(
        ast_open.nodes.is_empty(),
        "playback-only lease must open 0 capture nodes: {:?}",
        ast_open.nodes
    );
    assert!(
        eventually(Duration::from_secs(3), || {
            children_of(dpid)
                .iter()
                .any(|(_, comm)| comm.starts_with("norse-voice-eng"))
                && threads_of(dpid).iter().any(|t| t == "nv-engine")
        }),
        "engine child/thread did not start for soundboard open: children={:?}, threads={:?}",
        children_of(dpid),
        threads_of(dpid)
    );
    assert!(!has_thread_prefix(&threads_of(dpid), "nv-sb-idle"));

    // DURING 2: play and stop default "test-tone" clip while surface is open.
    let Response::SoundboardStatus { status: playing } = c
        .call(&Request::SoundboardPlay {
            bank_id: None,
            pad_id: "test-tone".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on play");
    };
    assert!(playing.lease_active);
    assert!(playing.active_pads.iter().any(|p| p.pad_id == "test-tone"));

    std::thread::sleep(Duration::from_millis(60));

    let Response::SoundboardStatus { status: stopped } = c
        .call(&Request::SoundboardStop {
            pad_id: "test-tone".into(),
            fade_ms: Some(0),
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on stop");
    };
    assert!(stopped.active_pads.is_empty());
    assert!(stopped.lease_active);

    // DURING 3: close Soundboard surface -> nv-sb-idle starts 5 s grace timer.
    let closed_at = Instant::now();
    let Response::SoundboardStatus { status: closing } = c
        .call(&Request::SoundboardOpenSurface {
            open: false,
            surface: Some("tab".into()),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus on close");
    };
    assert!(!closing.surface_open);
    assert!(closing.lease_active);
    assert!(
        eventually(Duration::from_secs(2), || {
            has_thread_prefix(&threads_of(dpid), "nv-sb-idle")
        }),
        "expected nv-sb-idle timer thread while waiting for 5 s lease expiry: {:?}",
        threads_of(dpid)
    );

    // Wait for the 5 s idle lease expiry and observe lease_active == false and audio.running == false.
    assert!(
        eventually(Duration::from_secs(10), || {
            let Ok(Response::SoundboardStatus { status: sb }) = c.call(&Request::SoundboardStatus)
            else {
                return false;
            };
            let Ok(Response::AudioStatus { status: ast }) = c.call(&Request::AudioStatus) else {
                return false;
            };
            !sb.lease_active && !ast.running
        }),
        "soundboard 5 s idle lease did not expire cleanly"
    );
    assert!(
        closed_at.elapsed() >= Duration::from_secs(4),
        "lease expired too early ({:?}), expected ~5 s grace period",
        closed_at.elapsed()
    );
    drop(c);

    // AFTER: zero child processes and exact idle baseline thread count & names.
    assert!(
        eventually(Duration::from_secs(3), || {
            children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
        }),
        "daemon did not return to idle baseline after 5 s soundboard expiry: children={:?}, threads={:?} (expected {idle_threads:?})",
        children_of(dpid),
        threads_of(dpid)
    );
    assert!(!has_any_idle_worker_thread(&threads_of(dpid)));
}

#[test]
fn idle_loopback_completion_and_cancellation() {
    let _guard = lock_in_proc();
    let Some(engine_bin) = require_engine() else {
        return;
    };

    // Part A: Fake-backend L3 loopback via out-of-process daemon (`nv-loopback` + `nv-loopback-wait`).
    {
        let env = DaemonEnv::new();
        let daemon = env.start_daemon(
            Some("wireless-micro"),
            Some(&engine_bin),
            Some(FAKE_AUDIO_SPEC),
        );
        let dpid = daemon.pid();

        std::thread::sleep(Duration::from_millis(150));
        let idle_threads = threads_of(dpid);
        assert!(children_of(dpid).is_empty());
        assert!(!has_any_idle_worker_thread(&idle_threads));

        // 1. StudioMeasureLoopback to completion.
        let mut sub = daemon.subscribe();
        let mut c = daemon.client("idle-lb-complete");
        let Response::StudioLoopback { state, .. } = c
            .call(&Request::StudioMeasureLoopback {
                device: "sim-wireless-micro".into(),
                headphones_confirmed: true,
                sink: None,
            })
            .unwrap()
        else {
            panic!("expected StudioLoopback");
        };
        assert_eq!(state, LoopbackState::Measuring);

        let mut completed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(Event::LoopbackResult {
                state: LoopbackState::Completed,
                result: Some(_),
                ..
            })) = nv_ipc::recv::<Event>(&mut sub)
            {
                completed = true;
                break;
            }
        }
        assert!(completed, "expected Event::LoopbackResult::Completed");
        drop(c);
        drop(sub);

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "daemon did not return to idle baseline after StudioMeasureLoopback completion: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );
        assert!(!has_any_idle_worker_thread(&threads_of(dpid)));

        // 2. Synchronous LoopMeasure to completion.
        let mut c2 = daemon.client("idle-lb-sync");
        let Response::LoopMeasured { latency_ms, .. } = c2
            .call(&Request::LoopMeasure {
                device: "sim-wireless-micro".into(),
                sink: None,
                headphones_confirmed: true,
                lower_delay: false,
            })
            .unwrap()
        else {
            panic!("expected LoopMeasured");
        };
        assert!(latency_ms > 0.0, "expected positive latency_ms");
        drop(c2);

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "daemon did not return to idle baseline after LoopMeasure: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );

        // 3. StudioMeasureLoopback followed by StudioCancelLoopback.
        let mut c3 = daemon.client("idle-lb-cancel");
        let Response::StudioLoopback { state: st3, .. } = c3
            .call(&Request::StudioMeasureLoopback {
                device: "sim-wireless-micro".into(),
                headphones_confirmed: true,
                sink: None,
            })
            .unwrap()
        else {
            panic!("expected StudioLoopback");
        };
        assert_eq!(st3, LoopbackState::Measuring);
        let Response::StudioLoopback {
            state: cancelled, ..
        } = c3.call(&Request::StudioCancelLoopback).unwrap()
        else {
            panic!("expected StudioLoopback::Cancelled");
        };
        assert_eq!(cancelled, LoopbackState::Cancelled);
        drop(c3);

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "daemon did not return to idle baseline after StudioCancelLoopback: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );
        assert!(!has_any_idle_worker_thread(&threads_of(dpid)));
    }

    // Part B: Engine-backed L3 loopback (`fake: None` path) verifying playback lease & child
    // engine shutdown on both completion and cancellation.
    {
        let env = DaemonEnv::new();
        let _pw_sock = UnixListener::bind(env.tmp.path().join("run/pipewire-0")).unwrap();
        let mock_engine = env.tmp.path().join("mock-loopback-engine.sh");
        let script = r#"#!/bin/sh
echo '{"msg":"ready","protocol":1,"backend":"pipewire","version":"1.0.0"}'
while IFS= read -r line; do
    case "$line" in
        *'"op":"measure-loopback"'*)
            if ! printf '%s' "$line" | grep -q 'hang'; then
                echo '{"msg":"loopback-result","result":{"latency_samples":937.0,"latency_ms":19.520833,"sample_rate":48000,"snr_db":18.5,"peak_snr_db":28.0,"confidence":0.95,"actual_quantum":256,"warnings":[]}}'
            fi
            ;;
        *'"op":"cancel-loopback"'*)
            ;;
    esac
done
"#;
        fs::write(&mock_engine, script).unwrap();
        fs::set_permissions(&mock_engine, fs::Permissions::from_mode(0o755)).unwrap();

        let daemon = env.start_daemon(None, Some(&mock_engine), None);
        let dpid = daemon.pid();

        std::thread::sleep(Duration::from_millis(150));
        let idle_threads = threads_of(dpid);
        assert!(children_of(dpid).is_empty());
        assert!(!has_any_idle_worker_thread(&idle_threads));

        // 1. Engine-backed completion releases loopback lease and stops engine child.
        let mut sub = daemon.subscribe();
        let mut c = daemon.client("idle-lb-eng-done");
        let Response::StudioLoopback { state, .. } = c
            .call(&Request::StudioMeasureLoopback {
                device: "pw:mock-mic".into(),
                headphones_confirmed: true,
                sink: None,
            })
            .unwrap()
        else {
            panic!("expected StudioLoopback");
        };
        assert_eq!(state, LoopbackState::Measuring);

        let mut completed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(Event::LoopbackResult {
                state: LoopbackState::Completed,
                result: Some(_),
                ..
            })) = nv_ipc::recv::<Event>(&mut sub)
            {
                completed = true;
                break;
            }
        }
        assert!(completed, "expected engine LoopbackResult::Completed");
        assert!(eventually(Duration::from_secs(3), || {
            matches!(
                c.call(&Request::AudioStatus).unwrap(),
                Response::AudioStatus { status } if !status.running
            )
        }));
        drop(c);
        drop(sub);

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "engine-backed loopback leaked after completion: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );

        // 2. Engine-backed cancellation stops active engine child and nv-engine thread.
        let mut c2 = daemon.client("idle-lb-eng-cancel");
        let Response::StudioLoopback { state: st2, .. } = c2
            .call(&Request::StudioMeasureLoopback {
                device: "pw:hang-mic".into(),
                headphones_confirmed: true,
                sink: None,
            })
            .unwrap()
        else {
            panic!("expected StudioLoopback");
        };
        assert_eq!(st2, LoopbackState::Measuring);
        assert!(
            eventually(Duration::from_secs(2), || {
                !children_of(dpid).is_empty() && threads_of(dpid).iter().any(|t| t == "nv-engine")
            }),
            "expected active engine child/thread during hang loopback"
        );

        let Response::StudioLoopback {
            state: cancelled, ..
        } = c2.call(&Request::StudioCancelLoopback).unwrap()
        else {
            panic!("expected StudioLoopback::Cancelled");
        };
        assert_eq!(cancelled, LoopbackState::Cancelled);
        let Response::AudioStatus { status: ast_after } = c2.call(&Request::AudioStatus).unwrap()
        else {
            panic!("expected AudioStatus");
        };
        assert!(!ast_after.running);
        drop(c2);

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "engine-backed loopback leaked after cancel: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );
        assert!(!has_any_idle_worker_thread(&threads_of(dpid)));
    }
}

#[test]
fn idle_pending_and_count_in_timers_teardown() {
    let _guard = lock_in_proc();
    let Some(engine_bin) = require_engine() else {
        return;
    };

    // Part A: Out-of-process daemon checks for pending rejection (`nv-pending-ttl`) and
    // `CountIn` stop (`nv-count-in`).
    {
        let env = DaemonEnv::new();
        let daemon = env.start_daemon(
            Some("wireless-micro"),
            Some(&engine_bin),
            Some(FAKE_AUDIO_SPEC),
        );
        let dpid = daemon.pid();

        std::thread::sleep(Duration::from_millis(150));
        let idle_threads = threads_of(dpid);
        assert!(children_of(dpid).is_empty());
        assert!(!has_any_idle_worker_thread(&idle_threads));

        // 1. StudioRequestStart spawns nv-pending-ttl; StudioRejectPending tears it down immediately.
        let mut c = daemon.client("idle-pending-ctl");
        let Response::StudioPending { pending } = c
            .call(&Request::StudioRequestStart {
                name: Some("Pending Reject".into()),
                sources: vec!["sim-wireless-micro".into()],
                count_in_secs: None,
            })
            .unwrap()
        else {
            panic!("expected StudioPending");
        };
        assert_eq!(pending.state, PendingState::Pending);
        assert!(
            eventually(Duration::from_secs(2), || {
                has_thread_prefix(&threads_of(dpid), "nv-pending-ttl")
            }),
            "expected nv-pending-ttl while pending: {:?}",
            threads_of(dpid)
        );

        let Response::StudioPendingResolved {
            pending: resolved, ..
        } = c
            .call(&Request::StudioRejectPending {
                id: pending.id,
                reason: Some("rejected in idle test".into()),
            })
            .unwrap()
        else {
            panic!("expected StudioPendingResolved");
        };
        assert_eq!(resolved.state, PendingState::Rejected);
        drop(c);

        assert!(
            eventually(Duration::from_secs(2), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "nv-pending-ttl did not exit cleanly after rejection: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );
        assert!(!has_any_idle_worker_thread(&threads_of(dpid)));

        // 2. CountIn spawns nv-count-in; StudioStop tears down nv-count-in and engine cleanly.
        let mut c2 = daemon.client("idle-countin-ctl");
        let Response::StudioTransport { status: counting } = c2
            .call(&Request::StudioStart {
                name: Some("CountIn Cancel".into()),
                sources: vec!["sim-wireless-micro".into()],
                count_in_secs: Some(4.0),
                by: StudioCaller::User,
                confirm_token: None,
            })
            .unwrap()
        else {
            panic!("expected StudioTransport::CountIn");
        };
        assert_eq!(counting.state, StudioTransportState::CountIn);
        assert!(
            eventually(Duration::from_secs(2), || {
                has_thread_prefix(&threads_of(dpid), "nv-count-in")
                    && threads_of(dpid).iter().any(|t| t == "nv-engine")
                    && !children_of(dpid).is_empty()
            }),
            "expected nv-count-in, nv-engine, and engine child during CountIn: children={:?}, threads={:?}",
            children_of(dpid),
            threads_of(dpid)
        );

        let Response::StudioTransport { status: stopped } = c2
            .call(&Request::StudioStop {
                by: StudioCaller::User,
            })
            .unwrap()
        else {
            panic!("expected StudioTransport::Stopped");
        };
        assert_eq!(stopped.state, StudioTransportState::Stopped);
        drop(c2);

        assert!(
            eventually(Duration::from_secs(5), || {
                children_of(dpid).is_empty() && threads_of(dpid) == idle_threads
            }),
            "nv-count-in or engine leaked after StudioStop: children={:?}, threads={:?} (expected {idle_threads:?})",
            children_of(dpid),
            threads_of(dpid)
        );
        assert!(!has_any_idle_worker_thread(&threads_of(dpid)));
    }

    // Part B: In-process Service checks for automatic pending TTL expiry and dropping `Service`
    // directly while `nv-pending-ttl`, `nv-count-in`, and `nv-sb-idle` are all active.
    let baseline = self_threads();
    assert!(children_of(std::process::id()).is_empty());
    assert!(!has_any_idle_worker_thread(&baseline));

    // 1. Automatic pending confirmation expiry tears down nv-pending-ttl cleanly.
    {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-idle-pending-exp").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig::default(),
            StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: LogindTarget::Disabled,
            },
        );
        let dev_id = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
        svc.set_studio_pending_ttl(Duration::from_millis(120));

        let Response::StudioPending { pending } = svc.handle(Request::StudioRequestStart {
            name: Some("Pending Expire".into()),
            sources: vec![dev_id],
            count_in_secs: None,
        }) else {
            panic!("expected StudioPending");
        };
        assert_eq!(pending.state, PendingState::Pending);
        assert!(eventually(Duration::from_secs(2), || {
            has_thread_prefix(&self_threads(), "nv-pending-ttl")
        }));

        assert!(
            eventually(Duration::from_secs(3), || {
                matches!(
                    svc.handle(Request::StudioPendingList),
                    Response::StudioPendingList { pending } if pending.is_empty()
                )
            }),
            "pending confirmation did not expire"
        );
        assert!(
            eventually(Duration::from_secs(2), || {
                !has_thread_prefix(&self_threads(), "nv-pending-ttl")
            }),
            "nv-pending-ttl leaked after automatic expiry: {:?}",
            self_threads()
        );

        drop(svc);
        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(std::process::id()).is_empty() && self_threads() == baseline
            }),
            "in-process Service leaked threads after pending expiry: {:?} (expected {baseline:?})",
            self_threads()
        );
    }

    // 2. Dropping `Service` directly while `nv-pending-ttl` and `nv-count-in` are active joins
    // both timer threads immediately via `Service::drop -> Studio::shutdown` with zero leaks.
    {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        fs::create_dir_all(&rec_dir).unwrap();

        let guard = norse_rustguard::GuardBuilder::new("nv-idle-drop-studio").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig::default(),
            StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: LogindTarget::Disabled,
            },
        );
        let dev_id = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        // Activate nv-pending-ttl.
        assert!(matches!(
            svc.handle(Request::StudioRequestStart {
                name: Some("Pending On Drop".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
            }),
            Response::StudioPending { .. }
        ));

        // Activate nv-count-in.
        let Response::StudioTransport { status: counting } = svc.handle(Request::StudioStart {
            name: Some("CountIn On Drop".into()),
            sources: vec![dev_id],
            count_in_secs: Some(5.0),
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioTransport::CountIn");
        };
        assert_eq!(counting.state, StudioTransportState::CountIn);

        assert!(
            eventually(Duration::from_secs(2), || {
                let threads = self_threads();
                has_thread_prefix(&threads, "nv-pending-ttl")
                    && has_thread_prefix(&threads, "nv-count-in")
            }),
            "expected nv-pending-ttl and nv-count-in active before drop: {:?}",
            self_threads()
        );

        let drop_start = Instant::now();
        drop(svc);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "Service::drop blocked for {:?} while studio timers were active",
            drop_start.elapsed()
        );

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(std::process::id()).is_empty() && self_threads() == baseline
            }),
            "leaked threads after Service::drop with pending + CountIn: children={:?}, threads={:?} (expected {baseline:?})",
            children_of(std::process::id()),
            self_threads()
        );
        assert!(!has_any_idle_worker_thread(&self_threads()));
    }

    // 3. Shutting down `Service` while `nv-sb-idle`, `nv-pending-ttl`, and `nv-count-in` are all
    // active joins/exits all timers and the audio engine cleanly with zero leaked threads.
    {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        let banks_dir = tmp.path().join("banks");
        let clips_dir = tmp.path().join("clips");
        fs::create_dir_all(&rec_dir).unwrap();

        let guard = norse_rustguard::GuardBuilder::new("nv-idle-drop-all").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig {
                program: Some(engine_bin.clone()),
                fake: Some(FAKE_AUDIO_SPEC.into()),
            },
            StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: LogindTarget::Disabled,
            },
        );
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(banks_dir),
            clips_dir: Some(clips_dir),
            idle_shutdown: Duration::from_secs(30),
        });
        let dev_id = svc.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        // Activate nv-sb-idle.
        assert!(matches!(
            svc.handle(Request::SoundboardOpenSurface {
                open: true,
                surface: Some("tab".into()),
            }),
            Response::SoundboardStatus { .. }
        ));
        assert!(matches!(
            svc.handle(Request::SoundboardOpenSurface {
                open: false,
                surface: Some("tab".into()),
            }),
            Response::SoundboardStatus { .. }
        ));

        // Activate nv-pending-ttl.
        assert!(matches!(
            svc.handle(Request::StudioRequestStart {
                name: Some("Pending On Shutdown".into()),
                sources: vec![dev_id.clone()],
                count_in_secs: None,
            }),
            Response::StudioPending { .. }
        ));

        // Activate nv-count-in.
        let Response::StudioTransport { status: counting } = svc.handle(Request::StudioStart {
            name: Some("CountIn On Shutdown".into()),
            sources: vec![dev_id],
            count_in_secs: Some(5.0),
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioTransport::CountIn");
        };
        assert_eq!(counting.state, StudioTransportState::CountIn);

        assert!(
            eventually(Duration::from_secs(2), || {
                let threads = self_threads();
                has_thread_prefix(&threads, "nv-sb-idle")
                    && has_thread_prefix(&threads, "nv-pending-ttl")
                    && has_thread_prefix(&threads, "nv-count-in")
            }),
            "expected all three timer threads active before shutdown: {:?}",
            self_threads()
        );

        let shutdown_start = Instant::now();
        svc.stop_soundboard();
        svc.stop_studio();
        svc.stop_audio();
        drop(svc);
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(3),
            "Service shutdown blocked for {:?} while timers were active",
            shutdown_start.elapsed()
        );

        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(std::process::id()).is_empty() && self_threads() == baseline
            }),
            "leaked threads or child processes after Service shutdown: children={:?}, threads={:?} (expected {baseline:?})",
            children_of(std::process::id()),
            self_threads()
        );
        assert!(!has_any_idle_worker_thread(&self_threads()));
    }

    // 4. Bare `drop(svc)` (without calling `stop_soundboard()`) while `nv-sb-idle` is sleeping on
    // a 30 s idle deadline tears down `nv-sb-idle` immediately via `Service::drop -> Soundboard::shutdown`.
    {
        let tmp = tempfile::tempdir().unwrap();
        let rec_dir = tmp.path().join("recordings");
        let banks_dir = tmp.path().join("banks");
        let clips_dir = tmp.path().join("clips");
        fs::create_dir_all(&rec_dir).unwrap();

        let guard = norse_rustguard::GuardBuilder::new("nv-idle-drop-sb").start_detached();
        let svc = Service::with_studio(
            Sentinel::new(guard),
            None,
            None,
            EngineConfig {
                program: Some(engine_bin.clone()),
                fake: Some(FAKE_AUDIO_SPEC.into()),
            },
            StudioConfig {
                recordings_dir: Some(rec_dir),
                voice_presets_dir: None,
                export_dirs_path: None,
                logind: LogindTarget::Disabled,
            },
        );
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(banks_dir),
            clips_dir: Some(clips_dir),
            idle_shutdown: Duration::from_secs(30),
        });

        assert!(matches!(
            svc.handle(Request::SoundboardOpenSurface {
                open: true,
                surface: Some("tab".into()),
            }),
            Response::SoundboardStatus { .. }
        ));
        assert!(matches!(
            svc.handle(Request::SoundboardOpenSurface {
                open: false,
                surface: Some("tab".into()),
            }),
            Response::SoundboardStatus { .. }
        ));
        assert!(
            eventually(Duration::from_secs(2), || {
                has_thread_prefix(&self_threads(), "nv-sb-idle")
            }),
            "expected nv-sb-idle active before bare drop(svc): {:?}",
            self_threads()
        );

        svc.stop_audio();
        let drop_start = Instant::now();
        drop(svc);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "Service::drop blocked for {:?} while nv-sb-idle was sleeping (Arc<Service> cycle?)",
            drop_start.elapsed()
        );
        assert!(
            eventually(Duration::from_secs(3), || {
                children_of(std::process::id()).is_empty() && self_threads() == baseline
            }),
            "leaked threads after bare drop(svc) with active nv-sb-idle: children={:?}, threads={:?} (expected {baseline:?})",
            children_of(std::process::id()),
            self_threads()
        );
        assert!(!has_any_idle_worker_thread(&self_threads()));
    }
}
