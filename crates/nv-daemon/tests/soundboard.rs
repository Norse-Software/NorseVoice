//! Integration tests for SB4 soundboard IPC/lease/RustGuard/D17.33 agent gate and L3 loopback IPC.

use nv_daemon::audio::EngineConfig;
use nv_daemon::autopause::LogindTarget;
use nv_daemon::service::Service;
use nv_daemon::soundboard::{SOUNDBOARD_IDLE_SHUTDOWN, SoundboardConfig};
use nv_daemon::studio::StudioConfig;
use nv_guard::{SOUNDBOARD_FAILURES, Sentinel};
use nv_ipc::{
    Client, Event, LoopbackState, Request, Response, SoundboardPlayMode, StudioCaller,
    StudioTransportState,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DAEMON_BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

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
            "norse-voice-engine binary missing"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
    }
    bin
}

fn write_test_wav(path: &Path, duration_ms: u64) {
    write_tone_wav(path, duration_ms, 0);
}

fn write_tone_wav(path: &Path, duration_ms: u64, amplitude: i16) {
    let rate: u32 = 48_000;
    let channels: u16 = 2;
    let bits: u16 = 16;
    let frames = ((u128::from(rate) * u128::from(duration_ms)) / 1_000).max(1) as u32;
    let data_bytes = frames * u32::from(channels) * u32::from(bits / 8);
    let byte_rate = rate * u32::from(channels) * u32::from(bits / 8);
    let block_align = channels * (bits / 8);

    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let s = if amplitude == 0 {
            0i16
        } else {
            let phase = 2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / f64::from(rate);
            (phase.sin() * f64::from(amplitude)) as i16
        };
        buf.extend_from_slice(&s.to_le_bytes());
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

struct SbEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    home: PathBuf,
    clips_src: PathBuf,
    outside: PathBuf,
}

impl SbEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("home");
        let clips_src = home.join("Audio");
        let outside = root.join("outside");
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "config/norse-voice/soundboard/banks",
            "data/norse-voice/soundboard/clips",
            "state",
            "music/Norse Voice",
            "usb",
            "home/Audio",
            "outside",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            socket: root.join("run/norse-voice/daemon.sock"),
            home,
            clips_src,
            outside,
            tmp,
        }
    }

    fn start(&self, args: &[&str]) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(DAEMON_BIN);
        cmd.args(args)
            .arg("--usb-root")
            .arg(root.join("usb"))
            .arg("--no-hardware")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", &self.home)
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
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("norse-voiced exited early: {status}");
            }
            std::thread::sleep(Duration::from_millis(20));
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

fn eventually(limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    pred()
}

fn threads_of(pid: u32) -> Vec<String> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("comm")).ok())
        .map(|s| s.trim().to_owned())
        .collect()
}

#[test]
fn idle_shutdown_constant_is_5_seconds() {
    assert_eq!(SOUNDBOARD_IDLE_SHUTDOWN, Duration::from_secs(5));
}

#[test]
fn playback_lease_starts_engine_without_capture_nodes_and_closes_after_idle() {
    let Some(engine_bin) = require_engine() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let banks_dir = tmp.path().join("banks");
    let clips_dir = tmp.path().join("clips");
    let rec_dir = tmp.path().join("recordings");
    fs::create_dir_all(&rec_dir).unwrap();

    let clip_file = tmp.path().join("sting.wav");
    write_test_wav(&clip_file, 200);

    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-lease").start_detached();
    let svc = Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig {
            program: Some(engine_bin),
            fake: Some("signal=silence,channels=2".into()),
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
        idle_shutdown: Duration::from_millis(120),
    });
    let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);

    // 1. At rest: 0 leases, engine not running, 0 nv-sb-idle threads.
    assert!(!svc.engine_running());
    assert_eq!(svc.playback_leases(), 0);
    // The other tests are threads of this process too, so theirs get time to end.
    assert!(eventually(Duration::from_secs(10), || !threads_of(
        std::process::id()
    )
    .iter()
    .any(|t| t == "nv-sb-idle")));

    // 2. Opening Soundboard tab starts engine with playback-only lease (0 capture nodes).
    let Response::SoundboardStatus { status } = svc.handle(Request::SoundboardOpenSurface {
        open: true,
        surface: Some("tab".into()),
    }) else {
        panic!("expected SoundboardStatus");
    };
    assert!(status.surface_open);
    assert!(status.lease_active);
    assert!(status.available);
    assert!(!status.allow_agent_soundboard, "D17.33 false by default");
    assert!(svc.engine_running());
    assert_eq!(svc.playback_leases(), 1);

    let Response::AudioStatus { status: ast } = svc.handle(Request::AudioStatus) else {
        panic!("expected AudioStatus");
    };
    assert!(ast.running);
    assert!(
        ast.nodes.is_empty(),
        "playback-only lease must open 0 capture nodes: {:?}",
        ast.nodes
    );

    // 3. Opening popout too, then closing tab keeps lease alive while popout is open.
    let _ = svc.handle(Request::SoundboardOpenSurface {
        open: true,
        surface: Some("popout".into()),
    });
    let Response::SoundboardStatus { status: after_tab } =
        svc.handle(Request::SoundboardOpenSurface {
            open: false,
            surface: Some("tab".into()),
        })
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(after_tab.surface_open);
    assert!(after_tab.lease_active);
    assert!(svc.engine_running());

    // 4. Closing popout schedules idle shutdown; engine closes once idle_shutdown elapses.
    let Response::SoundboardStatus { status: closing } =
        svc.handle(Request::SoundboardOpenSurface {
            open: false,
            surface: Some("popout".into()),
        })
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(!closing.surface_open);
    assert!(closing.lease_active);

    assert!(
        eventually(Duration::from_secs(3), || {
            !svc.engine_running() && svc.playback_leases() == 0
        }),
        "engine should stop after idle shutdown"
    );
    let Response::SoundboardStatus { status: idle } = svc.handle(Request::SoundboardStatus) else {
        panic!("expected SoundboardStatus");
    };
    assert!(!idle.lease_active);
    assert!(!idle.surface_open);
    assert!(eventually(Duration::from_secs(10), || !threads_of(
        std::process::id()
    )
    .iter()
    .any(|t| t == "nv-sb-idle")));

    // 5. While recording is active, closing Soundboard surface does NOT stop the engine.
    let Response::StudioTransport { status: rec } = svc.handle(Request::StudioStart {
        name: Some("Rec with SB".into()),
        sources: vec![dev_id],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }) else {
        panic!("expected StudioStart");
    };
    assert_eq!(rec.state, StudioTransportState::Recording);
    let _ = svc.handle(Request::SoundboardLease { active: true });
    let _ = svc.handle(Request::SoundboardLease { active: false });
    assert!(eventually(Duration::from_secs(2), || svc.playback_leases() == 0));
    assert!(
        svc.engine_running(),
        "recording lease must keep engine running after soundboard idle shutdown"
    );

    let _ = svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    });
    assert!(eventually(Duration::from_secs(3), || !svc.engine_running()));
    svc.stop_soundboard();
    svc.stop_studio();
    svc.stop_audio();
}

#[test]
fn corrupt_clip_marks_pad_unavailable_trips_only_soundboard_and_preserves_recording() {
    let Some(engine_bin) = require_engine() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let banks_dir = tmp.path().join("banks");
    let clips_dir = tmp.path().join("clips");
    let rec_dir = tmp.path().join("recordings");
    fs::create_dir_all(&rec_dir).unwrap();

    let good_wav = tmp.path().join("good.wav");
    write_tone_wav(&good_wav, 300, 6_000);
    let corrupt_import = tmp.path().join("corrupt.wav");
    fs::write(&corrupt_import, b"not a valid wav file").unwrap();
    let bad_wav = tmp.path().join("bad.wav");
    write_tone_wav(&bad_wav, 300, 6_000);

    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-fault").start_detached();
    let svc = Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig {
            program: Some(engine_bin),
            fake: Some("signal=silence,channels=2".into()),
        },
        StudioConfig {
            recordings_dir: Some(rec_dir),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        },
    );
    svc.configure_soundboard(SoundboardConfig {
        banks_dir: Some(banks_dir.clone()),
        clips_dir: Some(clips_dir.clone()),
        idle_shutdown: Duration::from_millis(120),
    });
    let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);

    // Default board initialized on disk with "bank-1" and "test-tone" (SB2).
    let Response::SoundboardList {
        banks: init_banks, ..
    } = svc.handle(Request::SoundboardList { bank_id: None })
    else {
        panic!("expected SoundboardList");
    };
    assert_eq!(init_banks.len(), 1);
    assert_eq!(init_banks[0].id, "bank-1");
    assert_eq!(init_banks[0].pads.len(), 1);
    assert_eq!(init_banks[0].pads[0].id, "test-tone");
    assert!(banks_dir.join("bank-1/bank.toml").is_file());

    // Importing a corrupt file is rejected cleanly without crashing or adding a broken pad.
    assert!(matches!(
        svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: corrupt_import,
            pad_id: Some("corrupt".into()),
            slot: Some(3),
            label: Some("Corrupt".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));

    // Import good (copied with LUFS normalization) and bad (linked, then corrupted on disk).
    let Response::SoundboardPad {
        pad: good_imported, ..
    } = svc.handle(Request::SoundboardImportClip {
        bank_id: "bank-1".into(),
        source_path: good_wav,
        pad_id: Some("good".into()),
        slot: Some(1),
        label: Some("Good".into()),
        link_only: false,
        normalize: Some(true),
        by: StudioCaller::User,
    })
    else {
        panic!("expected good SoundboardPad");
    };
    assert!(good_imported.loudness.is_some());
    assert_eq!(
        good_imported.loudness.as_ref().map(|l| l.target_lufs),
        Some(-18.0)
    );
    assert!(matches!(
        svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: bad_wav.clone(),
            pad_id: Some("bad".into()),
            slot: Some(2),
            label: Some("Bad".into()),
            link_only: true,
            normalize: Some(true),
            by: StudioCaller::User,
        }),
        Response::SoundboardPad { .. }
    ));
    // Now corrupt the linked clip on disk.
    fs::write(&bad_wav, b"not a valid wav file").unwrap();

    // Start recording.
    assert!(matches!(
        svc.handle(Request::StudioStart {
            name: Some("Fault Isolation".into()),
            sources: vec![dev_id],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }),
        Response::StudioTransport { .. }
    ));

    // Trip soundboard breaker with 3 failures on the corrupt clip.
    for attempt in 1..=SOUNDBOARD_FAILURES {
        let resp = svc.handle(Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "bad".into(),
            cue_only: false,
            by: StudioCaller::User,
        });
        assert!(
            matches!(resp, Response::Error { .. }),
            "corrupt clip attempt {attempt} must fail cleanly: {resp:?}"
        );
    }

    // Pad is marked unavailable and audio.soundboard breaker is tripped.
    let Response::SoundboardList { banks, status } =
        svc.handle(Request::SoundboardList { bank_id: None })
    else {
        panic!("expected SoundboardList");
    };
    assert!(!status.available);
    assert!(status.reason.is_some());
    let bad_pad = banks[0].pads.iter().find(|p| p.id == "bad").unwrap();
    assert!(bad_pad.unavailable_reason.is_some());
    let good_pad = banks[0].pads.iter().find(|p| p.id == "good").unwrap();
    assert!(good_pad.unavailable_reason.is_none());

    // Even while audio.soundboard is tripped, good play is refused, stop_all is allowed,
    // and recording + engine + audio.meter remain 100% healthy!
    assert!(matches!(
        svc.handle(Request::SoundboardPlay {
            bank_id: None,
            pad_id: "good".into(),
            cue_only: false,
            by: StudioCaller::User,
        }),
        Response::Error { .. }
    ));
    assert!(matches!(
        svc.handle(Request::SoundboardStopAll {
            fade_ms: None,
            by: StudioCaller::User,
        }),
        Response::SoundboardStatus { .. }
    ));
    let Response::StudioStatus { status: rec_st } = svc.handle(Request::StudioStatus) else {
        panic!("expected StudioStatus");
    };
    assert_eq!(rec_st.state, StudioTransportState::Recording);
    assert!(svc.engine_running());
    let Response::AudioStatus { status: ast } = svc.handle(Request::AudioStatus) else {
        panic!("expected AudioStatus");
    };
    assert!(ast.available && ast.running);

    // Manual retry restores soundboard so good pad plays again.
    let Response::SoundboardStatus { status: retried } = svc.handle(Request::SoundboardRetry)
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(retried.available);
    assert!(matches!(
        svc.handle(Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "good".into(),
            cue_only: false,
            by: StudioCaller::User,
        }),
        Response::SoundboardStatus { .. }
    ));

    let _ = svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    });
    svc.stop_soundboard();
    svc.stop_studio();
    svc.stop_audio();
}

#[test]
fn socket_role_enforcement_agent_gate_and_l3_loopback_work_end_to_end() {
    if require_engine().is_none() {
        return;
    }
    let env = SbEnv::new();
    let clip_wav = env.clips_src.join("applause.wav");
    write_tone_wav(&clip_wav, 5_000, 5_000);
    let outside_wav = env.outside.join("secret.wav");
    write_tone_wav(&outside_wav, 500, 5_000);

    let daemon = env.start(&[
        "--sim",
        "podmic-usb",
        "--audio-fake",
        "signal=silence,channels=2",
    ]);
    let mut app = daemon.client("gui");
    let mut mcp = daemon.client("mcp");
    let mut sub = daemon.client("gui").into_events().unwrap();

    // 1. MCP is refused on privileged soundboard controls.
    assert!(matches!(
        mcp.call(&Request::SoundboardSetAllowAgent { allow: true })
            .unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardDeleteBank {
            bank_id: "bank-1".into(),
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardRenameBank {
            bank_id: "bank-1".into(),
            name: "Hacked".into(),
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardRetry).unwrap(),
        Response::Error { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: outside_wav,
            pad_id: Some("leak".into()),
            slot: None,
            label: None,
            link_only: false,
            normalize: None,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // 2. App creates bank & imports clip; MCP can create a bank and configure pad within D6 bounds.
    assert!(matches!(
        mcp.call(&Request::SoundboardCreateBank {
            name: "MCP Bank".into(),
            id: Some("mcp-bank".into()),
            by: StudioCaller::User, // spoofed: coerced to Agent
        })
        .unwrap(),
        Response::SoundboardBank { .. }
    ));
    assert!(matches!(
        app.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: clip_wav,
            pad_id: Some("applause".into()),
            slot: Some(1),
            label: Some("Applause".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        app.call(&Request::SoundboardConfigurePad {
            bank_id: "bank-1".into(),
            pad_id: "applause".into(),
            slot: None,
            label: None,
            tint: None,
            mode: Some(SoundboardPlayMode::Loop),
            trim_start_ms: None,
            trim_end_ms: None,
            fade_in_ms: None,
            fade_out_ms: None,
            normalize: None,
            gain_db: None,
            send_to_virtual_source: None,
            cue_only: None,
            audio_path: None,
            link_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardPad { .. }
    ));
    // MCP D6 gain step check (> +/- 6 dB rejected, <= 6 dB accepted).
    assert!(matches!(
        mcp.call(&Request::SoundboardConfigurePad {
            bank_id: "bank-1".into(),
            pad_id: "applause".into(),
            slot: None,
            label: None,
            tint: None,
            mode: None,
            trim_start_ms: None,
            trim_end_ms: None,
            fade_in_ms: None,
            fade_out_ms: None,
            normalize: None,
            gain_db: Some(-12.0),
            send_to_virtual_source: None,
            cue_only: None,
            audio_path: None,
            link_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // 3. Virtual source active blocks MCP SoundboardPlay when allow_agent_soundboard == false.
    let Response::SoundboardStatus { status: vs_on } = app
        .call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: Some(true),
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(vs_on.virtual_source_active);
    assert!(!vs_on.allow_agent_soundboard);

    assert!(matches!(
        mcp.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "applause".into(),
            cue_only: false,
            by: StudioCaller::User, // spoofed: coerced to Agent
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // App plays the loop pad; MCP can ALWAYS stop it!
    let Response::SoundboardStatus { status: playing } = app
        .call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "applause".into(),
            cue_only: false,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStatus");
    };
    assert_eq!(playing.active_pads.len(), 1);
    let Response::SoundboardStatus { status: stopped } = mcp
        .call(&Request::SoundboardStop {
            pad_id: "applause".into(),
            fade_ms: Some(150),
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("MCP stop must always be allowed");
    };
    assert!(stopped.active_pads.is_empty());

    // Turn virtual source off, start recording -> MCP play still blocked until toggle enabled.
    let _ = app
        .call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: Some(false),
        })
        .unwrap();
    assert!(matches!(
        app.call(&Request::StudioStart {
            name: Some("SB Gate".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        Response::StudioTransport { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "applause".into(),
            cue_only: false,
            by: StudioCaller::Agent,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // Enabling allow_agent_soundboard allows MCP play (and forces by = Agent).
    let Response::SoundboardStatus { status: allowed } = app
        .call(&Request::SoundboardSetAllowAgent { allow: true })
        .unwrap()
    else {
        panic!("expected SoundboardStatus");
    };
    assert!(allowed.allow_agent_soundboard);
    let Response::SoundboardStatus { status: mcp_played } = mcp
        .call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "applause".into(),
            cue_only: false,
            by: StudioCaller::User, // spoofed
        })
        .unwrap()
    else {
        panic!("expected MCP play to succeed");
    };
    assert_eq!(mcp_played.active_pads.len(), 1);
    assert_eq!(mcp_played.active_pads[0].by, StudioCaller::Agent);

    // MCP StopAll is always allowed.
    let Response::SoundboardStatus {
        status: stopped_all,
    } = mcp
        .call(&Request::SoundboardStopAll {
            fade_ms: None,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected SoundboardStopAll to succeed");
    };
    assert!(stopped_all.active_pads.is_empty());
    let _ = app
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();

    // 4. L3 loopback measurement through daemon + Event::LoopbackResult.
    assert!(matches!(
        app.call(&Request::StudioMeasureLoopback {
            device: "sim-podmic-usb".into(),
            headphones_confirmed: false,
            sink: Some("speaker".into()),
        })
        .unwrap(),
        Response::Error { .. }
    ));

    let Response::StudioLoopback {
        device: lb_dev,
        state: lb_state,
        ..
    } = app
        .call(&Request::StudioMeasureLoopback {
            device: "sim-podmic-usb".into(),
            headphones_confirmed: true,
            sink: None,
        })
        .unwrap()
    else {
        panic!("expected StudioLoopback");
    };
    assert_eq!(lb_dev.as_deref(), Some("sim-podmic-usb"));
    assert_eq!(lb_state, LoopbackState::Measuring);

    let mut reader_got_loopback = None;
    let mut reader_got_sb_event = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && reader_got_loopback.is_none() {
        if let Ok(Some(ev)) = sub.next_event() {
            match ev {
                Event::LoopbackResult {
                    state: LoopbackState::Completed,
                    result: Some(res),
                    ..
                } => reader_got_loopback = Some(*res),
                Event::SoundboardChanged { .. } | Event::SoundboardState { .. } => {
                    reader_got_sb_event = true;
                }
                _ => {}
            }
        }
    }
    assert!(reader_got_sb_event, "expected soundboard subscriber events");
    let res = reader_got_loopback.expect("expected LoopbackResult::Completed event");
    assert!(
        (res.latency_ms - 19.5).abs() <= 0.1,
        "expected ~19.5 ms loopback result, got {:?}",
        res
    );

    // CancelLoopback when idle is safe and returns Cancelled.
    let Response::StudioLoopback {
        state: cancel_st, ..
    } = app.call(&Request::StudioCancelLoopback).unwrap()
    else {
        panic!("expected StudioLoopback on cancel");
    };
    assert_eq!(cancel_st, LoopbackState::Cancelled);

    // 5. Agent rate limit (> 2 SoundboardPlay/s refused) & hidden symlink clip path refused.
    let secret_dir = env.home.join(".hidden");
    fs::create_dir_all(&secret_dir).unwrap();
    let hidden_link = secret_dir.join("hidden.wav");
    std::os::unix::fs::symlink(env.clips_src.join("applause.wav"), &hidden_link).unwrap();
    assert!(matches!(
        mcp.call(&Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: hidden_link,
            pad_id: Some("hidden-link".into()),
            slot: None,
            label: None,
            link_only: false,
            normalize: None,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::Error { .. }
    ));

    // When idle (not recording, virtual source off), agent may play up to 2 times/sec; 3rd is rate-limited.
    std::thread::sleep(Duration::from_millis(1050));
    let _ = app
        .call(&Request::SoundboardSetAllowAgent { allow: false })
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            mcp.call(&Request::SoundboardPlay {
                bank_id: Some("bank-1".into()),
                pad_id: "applause".into(),
                cue_only: false,
                by: StudioCaller::Agent,
            })
            .unwrap(),
            Response::SoundboardStatus { .. }
        ));
    }
    assert!(matches!(
        mcp.call(&Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "applause".into(),
            cue_only: false,
            by: StudioCaller::Agent,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    let _ = mcp
        .call(&Request::SoundboardStopAll {
            fade_ms: None,
            by: StudioCaller::Agent,
        })
        .unwrap();
}

#[test]
fn sb2_sb3_daemon_engine_bridge_records_soundboard_wav_and_markers() {
    let Some(engine_bin) = require_engine() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let banks_dir = tmp.path().join("banks");
    let clips_dir = tmp.path().join("clips");
    let rec_dir = tmp.path().join("recordings");
    fs::create_dir_all(&rec_dir).unwrap();

    let hit_wav = tmp.path().join("hit.wav");
    write_tone_wav(&hit_wav, 800, 8_000);

    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-rec").start_detached();
    let svc = Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig {
            program: Some(engine_bin),
            fake: Some("signal=silence,channels=2".into()),
        },
        StudioConfig {
            recordings_dir: Some(rec_dir.clone()),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        },
    );
    svc.configure_soundboard(SoundboardConfig {
        banks_dir: Some(banks_dir),
        clips_dir: Some(clips_dir),
        idle_shutdown: Duration::from_millis(120),
    });
    let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);

    let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
    sub_cli
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let sub_id = svc.subscribe(&sub_srv).unwrap();
    let mut sub_reader = std::io::BufReader::new(sub_cli);
    assert_eq!(
        nv_ipc::recv::<Response>(&mut sub_reader).unwrap(),
        Some(Response::Subscribed)
    );

    // Import hit clip into default bank-1.
    let Response::SoundboardPad { pad, .. } = svc.handle(Request::SoundboardImportClip {
        bank_id: "bank-1".into(),
        source_path: hit_wav,
        pad_id: Some("hit".into()),
        slot: Some(1),
        label: Some("Hit".into()),
        link_only: false,
        normalize: Some(true),
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardPad");
    };
    assert!(pad.loudness.is_some());

    // Open Soundboard surface -> opens engine & loads bank-1.
    assert!(matches!(
        svc.handle(Request::SoundboardOpenSurface {
            open: true,
            surface: Some("tab".into()),
        }),
        Response::SoundboardStatus { .. }
    ));

    // Start recording while soundboard is open -> Soundboard.wav track included.
    let Response::StudioTransport { status: rec } = svc.handle(Request::StudioStart {
        name: Some("SB Track Test".into()),
        sources: vec![dev_id],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }) else {
        panic!("expected StudioStart");
    };
    let take_id = rec.take_id.expect("take_id");
    let take_dir = rec_dir.join(&take_id);

    // Trigger non-cue hit -> writes Soundboard.wav + MarkerKind::Soundboard.
    assert!(matches!(
        svc.handle(Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "hit".into(),
            cue_only: false,
            by: StudioCaller::User,
        }),
        Response::SoundboardStatus { .. }
    ));

    let mut saw_sb_marker = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !saw_sb_marker {
        if let Ok(Some(Event::StudioMarkerAdded { take, marker })) =
            nv_ipc::recv::<Event>(&mut sub_reader)
            && take == take_id
            && marker.kind == nv_ipc::StudioMarkerKind::Soundboard
        {
            saw_sb_marker = true;
            assert!(marker.label.contains("Hit"), "{marker:?}");
        }
    }
    assert!(
        saw_sb_marker,
        "expected Event::StudioMarkerAdded with StudioMarkerKind::Soundboard"
    );

    // Let a couple audio chunks write so Soundboard.wav has non-zero samples.
    std::thread::sleep(Duration::from_millis(180));

    // Trigger cue_only pad -> must NOT add a Soundboard marker.
    assert!(matches!(
        svc.handle(Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "test-tone".into(),
            cue_only: true,
            by: StudioCaller::User,
        }),
        Response::SoundboardStatus { .. }
    ));
    std::thread::sleep(Duration::from_millis(120));

    let _ = svc.handle(Request::SoundboardStopAll {
        fade_ms: Some(0),
        by: StudioCaller::User,
    });
    let _ = svc.handle(Request::SoundboardOpenSurface {
        open: false,
        surface: Some("tab".into()),
    });
    let _ = svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    });

    let Response::StudioTake { take: detail } =
        svc.handle(Request::StudioGetTake { take: take_id })
    else {
        panic!("expected StudioGetTake");
    };
    assert!(
        detail
            .summary
            .tracks
            .iter()
            .any(|t| t.file == nv_record::SOUNDBOARD_TRACK_FILE && t.exists),
        "expected Soundboard.wav in take tracks: {:?}",
        detail.summary.tracks
    );
    assert!(take_dir.join(nv_record::SOUNDBOARD_TRACK_FILE).is_file());
    let sb_markers: Vec<_> = detail
        .markers
        .iter()
        .filter(|m| m.kind == nv_ipc::StudioMarkerKind::Soundboard)
        .collect();
    assert_eq!(
        sb_markers.len(),
        1,
        "cue_only must not write marker: {sb_markers:?}"
    );
    assert!(sb_markers[0].label.contains("Hit"));

    svc.unsubscribe(sub_id);
    svc.stop_soundboard();
    svc.stop_studio();
    svc.stop_audio();
}

#[test]
fn l3_loopback_forwards_to_engine_when_not_fake_and_cleans_up_at_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let log_path = tmp.path().join("engine.log");
    let mock_engine = tmp.path().join("mock-engine.sh");
    let script = format!(
        r#"#!/bin/sh
LOG="{}"
echo '{{"msg":"ready","protocol":1,"backend":"pipewire","version":"1.0.0"}}'
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$LOG"
    case "$line" in
        *'"op":"open"'*)
            dev=$(printf '%s\n' "$line" | sed -n 's/.*"device":"\([^"]*\)".*/\1/p')
            printf '{{"msg":"opened","device":"%s","node":"mock-node"}}\n' "$dev"
            printf '{{"msg":"format","device":"%s","rate":48000,"channels":1}}\n' "$dev"
            ;;
        *'"op":"measure-loopback"'*)
            if ! printf '%s' "$line" | grep -q 'hang'; then
                echo '{{"msg":"loopback-result","result":{{"latency_samples":937.0,"latency_ms":19.520833,"sample_rate":48000,"snr_db":18.5,"peak_snr_db":28.0,"confidence":0.95,"actual_quantum":256,"warnings":[]}}}}'
            fi
            ;;
        *'"op":"cancel-loopback"'*)
            ;;
    esac
done
"#,
        log_path.display()
    );
    fs::write(&mock_engine, script).unwrap();
    fs::set_permissions(&mock_engine, fs::Permissions::from_mode(0o755)).unwrap();

    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-l3-fwd").start_detached();
    let sentinel = Sentinel::new(guard);
    sentinel.pipewire(true, norse_rustguard::Source::App);
    let svc = Service::with_engine(
        sentinel,
        None,
        None,
        EngineConfig {
            program: Some(mock_engine),
            fake: None,
        },
    );

    svc.assume_pipewire();

    let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
    sub_cli
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let sub_id = svc.subscribe(&sub_srv).unwrap();
    let mut sub_reader = std::io::BufReader::new(sub_cli);
    assert_eq!(
        nv_ipc::recv::<Response>(&mut sub_reader).unwrap(),
        Some(Response::Subscribed)
    );

    // 1. Standalone loopback starts short-lived engine, receives Report::LoopbackResult, then stops engine.
    let Response::StudioLoopback { device, state, .. } =
        svc.handle(Request::StudioMeasureLoopback {
            device: "pw:mock-mic".into(),
            headphones_confirmed: true,
            sink: None,
        })
    else {
        panic!("expected StudioLoopback");
    };
    assert_eq!(device.as_deref(), Some("pw:mock-mic"));
    assert_eq!(state, LoopbackState::Measuring);

    let mut completed = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && completed.is_none() {
        if let Ok(Some(Event::LoopbackResult {
            device,
            state: LoopbackState::Completed,
            result: Some(res),
            ..
        })) = nv_ipc::recv::<Event>(&mut sub_reader)
        {
            completed = Some((device, *res));
        }
    }
    let (ev_dev, res) = completed.expect("expected LoopbackResult::Completed");
    assert_eq!(ev_dev, "pw:mock-mic");
    assert!((res.latency_ms - 19.520833).abs() < 1e-3);
    assert!(eventually(Duration::from_secs(3), || {
        !svc.engine_running() && svc.playback_leases() == 0
    }));

    // 2. CancelLoopback while measuring forwards Command::CancelLoopback and shuts down short-lived engine.
    let Response::StudioLoopback { state: st2, .. } = svc.handle(Request::StudioMeasureLoopback {
        device: "pw:hang-mic".into(),
        headphones_confirmed: true,
        sink: None,
    }) else {
        panic!("expected StudioLoopback");
    };
    assert_eq!(st2, LoopbackState::Measuring);
    assert!(svc.engine_running());
    let Response::StudioLoopback {
        state: cancelled_st,
        ..
    } = svc.handle(Request::StudioCancelLoopback)
    else {
        panic!("expected StudioLoopback::Cancelled");
    };
    assert_eq!(cancelled_st, LoopbackState::Cancelled);
    assert!(eventually(Duration::from_secs(3), || {
        !svc.engine_running() && svc.playback_leases() == 0
    }));

    let logged = fs::read_to_string(&log_path).unwrap();
    assert!(logged.contains(r#""op":"measure-loopback""#), "{logged}");
    assert!(logged.contains(r#""op":"cancel-loopback""#), "{logged}");

    svc.unsubscribe(sub_id);
    svc.stop_audio();
}

#[test]
fn a3_orders_soundboard_select_bank_and_undo_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let banks_dir = tmp.path().join("banks");
    let clips_dir = tmp.path().join("clips");
    let wav_path = tmp.path().join("fx.wav");
    write_test_wav(&wav_path, 400);

    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-undo").start_detached();
    let sentinel = Sentinel::new(guard);
    let svc = Service::with_studio(
        sentinel,
        None,
        None,
        EngineConfig::default(),
        StudioConfig {
            recordings_dir: None,
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        },
    );
    svc.configure_soundboard(SoundboardConfig {
        banks_dir: Some(banks_dir),
        clips_dir: Some(clips_dir),
        idle_shutdown: Duration::from_millis(120),
    });

    // Empty undo stack returns descriptive Response::Error.
    let empty_err = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    });
    assert!(matches!(empty_err, Response::Error { .. }), "{empty_err:?}");

    // Subscribe to observe SoundboardState and SoundboardChanged events.
    let (sub_srv, sub_cli) = UnixStream::pair().unwrap();
    sub_cli
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    let sub_id = svc.subscribe(&sub_srv).unwrap();
    let mut sub_reader = std::io::BufReader::new(sub_cli);
    assert_eq!(
        nv_ipc::recv::<Response>(&mut sub_reader).unwrap(),
        Some(Response::Subscribed)
    );

    // 1. User creates bank "sfx", selects back to "bank-1", then back to "sfx".
    assert!(matches!(
        svc.handle(Request::SoundboardCreateBank {
            name: "Effects".into(),
            id: Some("sfx".into()),
            by: StudioCaller::User,
        }),
        Response::SoundboardBank { .. }
    ));
    let Response::SoundboardStatus { status } = svc.handle(Request::SoundboardSelectBank {
        bank_id: "bank-1".into(),
    }) else {
        panic!("expected SoundboardStatus");
    };
    assert_eq!(status.active_bank_id.as_deref(), Some("bank-1"));

    let missing_bank = svc.handle(Request::SoundboardSelectBank {
        bank_id: "missing".into(),
    });
    assert!(matches!(missing_bank, Response::Error { .. }));

    // 2. User renames bank, imports clip, clears pad, sets level.
    assert!(matches!(
        svc.handle(Request::SoundboardRenameBank {
            bank_id: "sfx".into(),
            name: "FX Rack".into(),
        }),
        Response::SoundboardBank { .. }
    ));
    assert!(matches!(
        svc.handle(Request::SoundboardImportClip {
            bank_id: "sfx".into(),
            source_path: wav_path.clone(),
            pad_id: Some("bell".into()),
            slot: Some(1),
            label: Some("Bell".into()),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        }),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        svc.handle(Request::SoundboardClearPad {
            bank_id: "sfx".into(),
            pad_id: "bell".into(),
            by: StudioCaller::User,
        }),
        Response::SoundboardBank { .. }
    ));
    assert!(matches!(
        svc.handle(Request::SoundboardSetLevel {
            gain_db: Some(-3.0),
            mute: Some(true),
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        }),
        Response::SoundboardStatus { .. }
    ));

    // Agent CANNOT undo when top undo step belongs to User!
    let agent_denied = svc.handle_for_client(
        Request::SoundboardUndo {
            by: StudioCaller::User, // MCP role overrides to Agent!
        },
        "mcp",
    );
    assert!(
        matches!(agent_denied, Response::Error { ref message } if message.contains("person")),
        "{agent_denied:?}"
    );

    // Agent configures an existing pad & adjusts level via MCP -> Agent CAN undo those two Agent steps.
    assert!(matches!(
        svc.handle_for_client(
            Request::SoundboardConfigurePad {
                bank_id: "bank-1".into(),
                pad_id: "test-tone".into(),
                slot: None,
                label: Some("Agent Tone".into()),
                tint: None,
                mode: Some(SoundboardPlayMode::Toggle),
                trim_start_ms: None,
                trim_end_ms: None,
                fade_in_ms: None,
                fade_out_ms: None,
                normalize: None,
                gain_db: Some(-2.0),
                send_to_virtual_source: None,
                cue_only: None,
                audio_path: None,
                link_only: false,
                by: StudioCaller::User, // overridden by MCP role
            },
            "mcp",
        ),
        Response::SoundboardPad { .. }
    ));
    let _ = wav_path;
    assert!(matches!(
        svc.handle_for_client(
            Request::SoundboardSetLevel {
                gain_db: Some(-1.0),
                mute: None,
                duck: None,
                cue_only: None,
                send_to_virtual_source: None,
            },
            "mcp",
        ),
        Response::SoundboardStatus { .. }
    ));

    // Agent undoes its level change (-1.0 -> -3.0).
    let Response::SoundboardList { status, .. } = svc.handle_for_client(
        Request::SoundboardUndo {
            by: StudioCaller::Agent,
        },
        "mcp",
    ) else {
        panic!("expected SoundboardList");
    };
    assert!((status.gain_db - (-3.0)).abs() < 1e-6);

    // Agent undoes its pad configuration ("Agent Tone" reverted back to "Test Tone").
    let Response::SoundboardList { banks, .. } = svc.handle_for_client(
        Request::SoundboardUndo {
            by: StudioCaller::Agent,
        },
        "mcp",
    ) else {
        panic!("expected SoundboardList");
    };
    let bank1 = banks.iter().find(|b| b.id == "bank-1").unwrap();
    assert_eq!(bank1.pads[0].label, "Test Tone");

    // Now top step belongs to User again -> Agent must be refused!
    let agent_denied_again = svc.handle_for_client(
        Request::SoundboardUndo {
            by: StudioCaller::Agent,
        },
        "mcp",
    );
    assert!(matches!(agent_denied_again, Response::Error { .. }));

    // User undoes remaining steps back to initial state (level -> clear pad -> import -> rename -> create).
    let Response::SoundboardList { status, .. } = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardList");
    };
    assert!((status.gain_db - 0.0).abs() < 1e-6 && !status.mute);

    let Response::SoundboardList { banks, .. } = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardList");
    };
    assert_eq!(banks.iter().find(|b| b.id == "sfx").unwrap().pads.len(), 1);

    let Response::SoundboardList { banks, .. } = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardList");
    };
    assert!(
        banks
            .iter()
            .find(|b| b.id == "sfx")
            .unwrap()
            .pads
            .is_empty()
    );

    let Response::SoundboardList { banks, .. } = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardList");
    };
    assert_eq!(
        banks.iter().find(|b| b.id == "sfx").unwrap().name,
        "Effects"
    );

    let Response::SoundboardList { banks, .. } = svc.handle(Request::SoundboardUndo {
        by: StudioCaller::User,
    }) else {
        panic!("expected SoundboardList");
    };
    assert!(!banks.iter().any(|b| b.id == "sfx"));

    // Verify events included SoundboardState and SoundboardChanged.
    let mut saw_state = false;
    let mut saw_changed = false;
    while let Ok(Some(ev)) = nv_ipc::recv::<Event>(&mut sub_reader) {
        match ev {
            Event::SoundboardState { .. } => saw_state = true,
            Event::SoundboardChanged { .. } => saw_changed = true,
            _ => {}
        }
    }
    assert!(saw_state && saw_changed);

    svc.unsubscribe(sub_id);
    svc.stop_soundboard();
}

// ---------------------------------------------------------------------------------------------
// Honesty pass (night of 19 Dec 2026): F1, F9, F16, F39, F41, F44, F45, F47 and the saved bus.
// ---------------------------------------------------------------------------------------------

struct Rig {
    svc: std::sync::Arc<Service>,
    tmp: tempfile::TempDir,
    rec_dir: PathBuf,
    dev_id: String,
}

fn rig_in(tmp: tempfile::TempDir, engine_bin: PathBuf) -> Rig {
    let rec_dir = tmp.path().join("recordings");
    fs::create_dir_all(&rec_dir).unwrap();
    let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-honesty").start_detached();
    let svc = Service::with_studio(
        Sentinel::new(guard),
        None,
        None,
        EngineConfig {
            program: Some(engine_bin),
            fake: Some("signal=silence,channels=2".into()),
        },
        StudioConfig {
            recordings_dir: Some(rec_dir.clone()),
            voice_presets_dir: None,
            export_dirs_path: None,
            logind: LogindTarget::Disabled,
        },
    );
    // banks live in <tmp>/sb/banks, so the bus settings land in <tmp>/sb/bus.toml
    svc.configure_soundboard(SoundboardConfig {
        banks_dir: Some(tmp.path().join("sb/banks")),
        clips_dir: Some(tmp.path().join("clips")),
        idle_shutdown: Duration::from_millis(120),
    });
    let dev_id = svc.add_simulated(&nv_drivers::models::PODMIC_USB);
    Rig {
        svc,
        tmp,
        rec_dir,
        dev_id,
    }
}

fn rig() -> Option<Rig> {
    let engine_bin = require_engine()?;
    Some(rig_in(tempfile::tempdir().unwrap(), engine_bin))
}

impl Rig {
    fn import(&self, wav: &Path, pad_id: Option<&str>, label: Option<&str>) -> Response {
        self.svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: wav.to_owned(),
            pad_id: pad_id.map(str::to_owned),
            slot: None,
            label: label.map(str::to_owned),
            link_only: false,
            normalize: Some(true),
            by: StudioCaller::User,
        })
    }

    fn play(&self, pad: &str) -> Response {
        self.svc.handle(Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: pad.into(),
            cue_only: false,
            by: StudioCaller::User,
        })
    }

    fn bank_pads(&self) -> Vec<nv_ipc::SoundboardPad> {
        let Response::SoundboardList { banks, .. } =
            self.svc.handle(Request::SoundboardList { bank_id: None })
        else {
            panic!("expected SoundboardList");
        };
        banks.into_iter().find(|b| b.id == "bank-1").unwrap().pads
    }

    fn start_take(&self, name: &str) -> String {
        let Response::StudioTransport { status } = self.svc.handle(Request::StudioStart {
            name: Some(name.into()),
            sources: vec![self.dev_id.clone()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        }) else {
            panic!("expected StudioTransport");
        };
        status.take_id.expect("take_id")
    }

    fn finish(&self) {
        self.svc.stop_soundboard();
        self.svc.stop_studio();
        self.svc.stop_audio();
    }
}

/// F1 (decision 27): a take started from the studio with the Soundboard tab closed still gets
/// `Soundboard.wav` once the person has sounds of their own, and a pad played after Record lands
/// in it. No surface, no GUI.
#[test]
fn f1_recording_without_a_surface_gets_soundboard_wav_when_pads_are_in_use() {
    let Some(r) = rig() else { return };
    let hit = r.tmp.path().join("hit.wav");
    write_tone_wav(&hit, 800, 8_000);
    assert!(matches!(
        r.import(&hit, Some("hit"), Some("Hit")),
        Response::SoundboardPad { .. }
    ));
    // Nothing is open and nothing plays.
    assert_eq!(r.svc.playback_leases(), 0);
    assert!(!r.svc.engine_running());

    let take_id = r.start_take("F1 no surface");
    assert!(matches!(r.play("hit"), Response::SoundboardStatus { .. }));
    std::thread::sleep(Duration::from_millis(300));
    let _ = r.svc.handle(Request::SoundboardStopAll {
        fade_ms: Some(0),
        by: StudioCaller::User,
    });
    let _ = r.svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    });

    let Response::StudioTake { take } = r.svc.handle(Request::StudioGetTake {
        take: take_id.clone(),
    }) else {
        panic!("expected StudioGetTake");
    };
    assert!(
        take.summary
            .tracks
            .iter()
            .any(|t| t.file == nv_record::SOUNDBOARD_TRACK_FILE && t.exists),
        "expected Soundboard.wav: {:?}",
        take.summary.tracks
    );
    assert!(
        r.rec_dir
            .join(&take_id)
            .join(nv_record::SOUNDBOARD_TRACK_FILE)
            .is_file()
    );
    assert_eq!(
        take.markers
            .iter()
            .filter(|m| m.kind == nv_ipc::StudioMarkerKind::Soundboard)
            .count(),
        1
    );
    r.finish();
}

/// F1: a board that only has the built-in test tone does not add a Soundboard track.
#[test]
fn f1_a_fresh_board_with_only_the_test_tone_adds_no_soundboard_track() {
    let Some(r) = rig() else { return };
    let take_id = r.start_take("F1 fresh");
    std::thread::sleep(Duration::from_millis(150));
    let _ = r.svc.handle(Request::StudioStop {
        by: StudioCaller::User,
    });
    let Response::StudioTake { take } = r.svc.handle(Request::StudioGetTake { take: take_id })
    else {
        panic!("expected StudioGetTake");
    };
    assert!(
        !take
            .summary
            .tracks
            .iter()
            .any(|t| t.file == nv_record::SOUNDBOARD_TRACK_FILE),
        "{:?}",
        take.summary.tracks
    );
    r.finish();
}

/// F39: a missing file marks only that pad, never counts towards the breaker, and `retry`
/// clears the mark once the file is back.
#[test]
fn f39_missing_file_marks_the_pad_without_switching_the_soundboard_off() {
    let Some(r) = rig() else { return };
    let gone = r.tmp.path().join("gone.wav");
    write_tone_wav(&gone, 300, 6_000);
    let good = r.tmp.path().join("good.wav");
    write_tone_wav(&good, 300, 6_000);
    assert!(matches!(
        r.svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: gone.clone(),
            pad_id: Some("gone".into()),
            slot: None,
            label: None,
            link_only: true,
            normalize: Some(true),
            by: StudioCaller::User,
        }),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        r.import(&good, Some("good"), None),
        Response::SoundboardPad { .. }
    ));
    let saved = r.tmp.path().join("gone.saved");
    fs::rename(&gone, &saved).unwrap();

    // The pad looks unavailable even before anyone presses it.
    let pad = r.bank_pads().into_iter().find(|p| p.id == "gone").unwrap();
    assert!(pad.unavailable_reason.is_some(), "{pad:?}");

    for _ in 0..=SOUNDBOARD_FAILURES + 1 {
        assert!(matches!(r.play("gone"), Response::Error { .. }));
    }
    let Response::SoundboardStatus { status } = r.svc.handle(Request::SoundboardStatus) else {
        panic!("expected SoundboardStatus");
    };
    assert!(
        status.available,
        "a missing file must not switch the soundboard off: {:?}",
        status.reason
    );
    assert!(matches!(r.play("good"), Response::SoundboardStatus { .. }));

    fs::rename(&saved, &gone).unwrap();
    let Response::SoundboardStatus { .. } = r.svc.handle(Request::SoundboardRetry) else {
        panic!("expected SoundboardStatus");
    };
    let pad = r.bank_pads().into_iter().find(|p| p.id == "gone").unwrap();
    assert!(pad.unavailable_reason.is_none(), "{pad:?}");
    r.finish();
}

/// F41: "Add sound" (no pad id) never overwrites an existing pad; an explicit pad id replaces.
#[test]
fn f41_add_sound_never_overwrites_a_pad() {
    let Some(r) = rig() else { return };
    let a = r.tmp.path().join("a");
    fs::create_dir_all(&a).unwrap();
    let b = r.tmp.path().join("b");
    fs::create_dir_all(&b).unwrap();
    let wav_a = a.join("clap.wav");
    let wav_b = b.join("clap.wav");
    write_tone_wav(&wav_a, 200, 3_000);
    write_tone_wav(&wav_b, 300, 6_000);

    let Response::SoundboardPad { pad: p1, .. } = r.import(&wav_a, None, None) else {
        panic!("first import");
    };
    let Response::SoundboardPad { pad: p2, .. } = r.import(&wav_b, None, None) else {
        panic!("second import");
    };
    assert_ne!(p1.id, p2.id, "two files named clap.wav must be two pads");
    // Leaves the test tone alone: "test-tone" as a name does not replace it.
    let tone = r.tmp.path().join("test-tone.wav");
    write_tone_wav(&tone, 200, 3_000);
    let Response::SoundboardPad { pad: p3, .. } = r.import(&tone, None, None) else {
        panic!("tone import");
    };
    assert_ne!(p3.id, "test-tone");
    let ids: Vec<String> = r.bank_pads().into_iter().map(|p| p.id).collect();
    assert_eq!(ids.len(), 4, "{ids:?}");
    assert!(ids.contains(&"test-tone".to_owned()));

    // Replace clip: an explicit id keeps one pad.
    let Response::SoundboardPad { pad: p4, .. } = r.import(&wav_b, Some(&p1.id), None) else {
        panic!("replace");
    };
    assert_eq!(p4.id, p1.id);
    assert_eq!(r.bank_pads().len(), 4);
    r.finish();
}

/// F44: a looping pad stops when triggered again, from any route.
#[test]
fn f44_a_loop_stops_when_triggered_again() {
    let Some(r) = rig() else { return };
    let wav = r.tmp.path().join("bed.wav");
    write_tone_wav(&wav, 1_500, 3_000);
    assert!(matches!(
        r.import(&wav, Some("bed"), None),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        r.svc.handle(Request::SoundboardConfigurePad {
            bank_id: "bank-1".into(),
            pad_id: "bed".into(),
            slot: None,
            label: None,
            tint: None,
            mode: Some(SoundboardPlayMode::Loop),
            trim_start_ms: None,
            trim_end_ms: None,
            fade_in_ms: None,
            fade_out_ms: None,
            normalize: None,
            gain_db: None,
            send_to_virtual_source: None,
            cue_only: None,
            audio_path: None,
            link_only: false,
            by: StudioCaller::User,
        }),
        Response::SoundboardPad { .. }
    ));
    let Response::SoundboardStatus { status } = r.play("bed") else {
        panic!("first press");
    };
    assert_eq!(status.active_pads.len(), 1);
    let Response::SoundboardStatus { status } = r.svc.handle_for_client(
        Request::SoundboardPlay {
            bank_id: Some("bank-1".into()),
            pad_id: "bed".into(),
            cue_only: false,
            by: StudioCaller::User,
        },
        "cli",
    ) else {
        panic!("second press");
    };
    assert!(status.active_pads.is_empty(), "{:?}", status.active_pads);
    r.finish();
}

/// F45: replacing the clip of a trimmed pad with a shorter one resets the trim, with no
/// misleading error.
#[test]
fn f45_replace_clip_with_a_shorter_one_resets_the_trim() {
    let Some(r) = rig() else { return };
    let long = r.tmp.path().join("long.wav");
    let short = r.tmp.path().join("short.wav");
    write_tone_wav(&long, 2_000, 3_000);
    write_tone_wav(&short, 400, 3_000);
    assert!(matches!(
        r.import(&long, Some("clip"), None),
        Response::SoundboardPad { .. }
    ));
    let configure = |trim_start: Option<u64>, trim_end: Option<u64>, audio: Option<PathBuf>| {
        r.svc.handle(Request::SoundboardConfigurePad {
            bank_id: "bank-1".into(),
            pad_id: "clip".into(),
            slot: None,
            label: None,
            tint: None,
            mode: None,
            trim_start_ms: trim_start,
            trim_end_ms: trim_end,
            fade_in_ms: None,
            fade_out_ms: None,
            normalize: None,
            gain_db: None,
            send_to_virtual_source: None,
            cue_only: None,
            audio_path: audio,
            link_only: false,
            by: StudioCaller::User,
        })
    };
    assert!(matches!(
        configure(Some(500), Some(1_800), None),
        Response::SoundboardPad { .. }
    ));
    // Through "Replace clip" (import with the pad id) ...
    let Response::SoundboardPad { pad, .. } = r.import(&short, Some("clip"), None) else {
        panic!("replace via import must work");
    };
    assert_eq!(pad.trim_start_ms, 0);
    assert_eq!(pad.trim_end_ms, None);
    // ... and through configure with audio_path.
    assert!(matches!(
        r.import(&long, Some("clip"), None),
        Response::SoundboardPad { .. }
    ));
    assert!(matches!(
        configure(Some(500), Some(1_800), None),
        Response::SoundboardPad { .. }
    ));
    let Response::SoundboardPad { pad, .. } = configure(None, None, Some(short.clone())) else {
        panic!("replace via configure must work");
    };
    assert_eq!(pad.trim_start_ms, 0);
    assert_eq!(pad.trim_end_ms, None);
    r.finish();
}

/// F16 and F47: the assistant cannot route a pad to the virtual source, and the CLI cannot
/// switch the (not existing) virtual source on.
#[test]
fn f16_f47_virtual_source_cannot_be_switched_on_by_the_assistant_or_the_cli() {
    let Some(r) = rig() else { return };
    let wav = r.tmp.path().join("v.wav");
    write_tone_wav(&wav, 200, 3_000);
    assert!(matches!(
        r.import(&wav, Some("v"), None),
        Response::SoundboardPad { .. }
    ));
    let pad_request = |on: bool| Request::SoundboardConfigurePad {
        bank_id: "bank-1".into(),
        pad_id: "v".into(),
        slot: None,
        label: None,
        tint: None,
        mode: None,
        trim_start_ms: None,
        trim_end_ms: None,
        fade_in_ms: None,
        fade_out_ms: None,
        normalize: None,
        gain_db: None,
        send_to_virtual_source: Some(on),
        cue_only: None,
        audio_path: None,
        link_only: false,
        by: StudioCaller::User,
    };
    assert!(matches!(
        r.svc.handle_for_client(pad_request(true), "mcp"),
        Response::Error { .. }
    ));
    assert!(matches!(
        r.svc.handle_for_client(pad_request(false), "mcp"),
        Response::SoundboardPad { .. }
    ));
    let level = |on: bool| Request::SoundboardSetLevel {
        gain_db: None,
        mute: None,
        duck: None,
        cue_only: None,
        send_to_virtual_source: Some(on),
    };
    assert!(matches!(
        r.svc.handle_for_client(level(true), "cli"),
        Response::Error { .. }
    ));
    let Response::SoundboardStatus { status } = r.svc.handle_for_client(level(false), "cli") else {
        panic!("off is fine");
    };
    assert!(!status.send_to_virtual_source);
    r.finish();
}

/// Decision 8: level, Mute and Duck come back after a restart; "Allow the assistant" never does.
#[test]
fn bus_level_mute_and_duck_survive_a_restart_but_the_assistant_switch_does_not() {
    let Some(engine_bin) = require_engine() else {
        return;
    };
    let r = rig_in(tempfile::tempdir().unwrap(), engine_bin.clone());
    let Response::SoundboardStatus { .. } = r.svc.handle(Request::SoundboardSetLevel {
        gain_db: Some(-7.5),
        mute: Some(true),
        duck: Some(true),
        cue_only: None,
        send_to_virtual_source: None,
    }) else {
        panic!("set level");
    };
    let Response::SoundboardStatus { status } = r
        .svc
        .handle(Request::SoundboardSetAllowAgent { allow: true })
    else {
        panic!("allow");
    };
    assert!(status.allow_agent_soundboard);
    assert!(r.tmp.path().join("sb/bus.toml").is_file());
    let banks = r.tmp.path().join("sb/banks");
    let clips = r.tmp.path().join("clips");
    r.finish();

    // A new service on the same folders.
    let svc2 = Service::new(
        Sentinel::new(norse_rustguard::GuardBuilder::new("nv-daemon-sb-restart").start_detached()),
        None,
        None,
    );
    svc2.configure_soundboard(SoundboardConfig {
        banks_dir: Some(banks),
        clips_dir: Some(clips),
        idle_shutdown: Duration::from_millis(120),
    });
    let st = svc2.soundboard_status_snapshot();
    assert!((st.gain_db - -7.5).abs() < 1e-6, "{}", st.gain_db);
    assert!(st.mute && st.duck);
    assert!(
        !st.allow_agent_soundboard,
        "the assistant switch starts off"
    );
}

/// F9: a big import does not hold the soundboard lock: status answers while it decodes.
#[test]
fn f9_status_answers_while_a_big_clip_is_imported() {
    let Some(r) = rig() else { return };
    let big = r.tmp.path().join("big.wav");
    write_tone_wav(&big, 150_000, 3_000);
    let svc = std::sync::Arc::clone(&r.svc);
    let importing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = std::sync::Arc::clone(&importing);
    let handle = std::thread::spawn(move || {
        let resp = svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: big,
            pad_id: Some("big".into()),
            slot: None,
            label: None,
            link_only: true,
            normalize: Some(true),
            by: StudioCaller::User,
        });
        flag.store(false, std::sync::atomic::Ordering::SeqCst);
        resp
    });
    std::thread::sleep(Duration::from_millis(40));
    let mut worst = Duration::ZERO;
    let mut samples_while_importing = 0;
    while importing.load(std::sync::atomic::Ordering::SeqCst) {
        let t = Instant::now();
        let _ = r.svc.handle(Request::SoundboardStatus);
        let took = t.elapsed();
        if importing.load(std::sync::atomic::Ordering::SeqCst) {
            samples_while_importing += 1;
            worst = worst.max(took);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        handle.join().unwrap(),
        Response::SoundboardPad { .. }
    ));
    assert!(
        samples_while_importing > 0,
        "the import finished before status could be asked; make the clip longer"
    );
    assert!(
        worst < Duration::from_millis(250),
        "status waited {worst:?} while a clip was imported"
    );
    r.finish();
}
