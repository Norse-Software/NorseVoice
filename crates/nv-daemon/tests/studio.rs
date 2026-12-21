//! Integration tests for Recording Studio IPC v4 against the `norse-voiced` binary.

use nv_ipc::{
    Client, Event, ExportJobState, ExportWhat, MixerSlot, PauseOrigin, PendingState, PrompterMode,
    Request, Response, StudioAnalysisKind, StudioCaller, StudioEditOp, StudioMarkerKind,
    StudioSilenceFill, StudioTakeState, StudioTransportState,
};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use nv_script::{LineMarker, LineMarkerKind, ParseOptions, ScriptSidecar};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

struct StudioEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    recordings: PathBuf,
    exports: PathBuf,
    data: PathBuf,
}

impl StudioEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "state",
            "data",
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
            data: root.join("data"),
            tmp,
        }
    }

    fn start(&self, args: &[&str]) -> RunningDaemon {
        self.start_with_data_home(args, &self.data)
    }

    fn start_with_data_home(&self, args: &[&str], data_home: &std::path::Path) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .arg("--usb-root")
            .arg(root.join("usb"))
            .arg("--no-hardware")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_DATA_HOME", data_home)
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", root)
            .env("NV_LOGIND_BUS", "off")
            .env("NV_TRASH_NO_MOUNT", "1")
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

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn thread_count(pid: u32) -> usize {
    fs::read_dir(format!("/proc/{pid}/task"))
        .map(|rd| rd.count())
        .unwrap_or(0)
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

#[test]
fn studio_ipc_pending_mixer_takes_and_export_lifecycle() {
    let env = StudioEnv::new();

    // Seed an existing stopped take and an unfinished (crashed) take in the recordings dir.
    let take_id = "2026-12-13 1000 Seed Take";
    let take_dir = env.recordings.join(take_id);
    {
        let mut t = Take::create(TakeOptions::new(
            take_dir,
            "Seed Take",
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
        t.write(0, &sine_stereo(48_000)).unwrap();
        t.set_stopped("2026-12-13T10:00:01", None);
        t.finish().unwrap();
    }

    let crash_id = "2026-12-13 0950 Crashed";
    {
        let mut t = Take::create(TakeOptions::new(
            env.recordings.join(crash_id),
            "Crashed",
            48_000,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 9,
                minute: 50,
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
        t.write(0, &sine_stereo(4800)).unwrap();
        t.sync().unwrap();
        std::mem::forget(t);
    }

    let daemon = env.start(&["--sim", "wireless-micro"]);
    let mut c = daemon.client("test-studio");
    let mut events = daemon.client("events").into_events().unwrap();
    let stopper = events.stopper().unwrap();
    let ev_thread = std::thread::spawn(move || {
        let mut collected = Vec::new();
        while let Ok(Some(ev)) = events.next_event() {
            collected.push(ev);
        }
        collected
    });

    // 1. Pending confirmation flow over real Unix socket.
    let err_start = c
        .call(&Request::StudioStart {
            name: Some("Forbidden".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::Agent,
            confirm_token: None,
        })
        .unwrap();
    assert!(matches!(err_start, Response::Error { .. }), "{err_start:?}");

    let Response::StudioPending { pending } = c
        .call(&Request::StudioRequestStart {
            name: Some("Socket Take".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
        })
        .unwrap()
    else {
        panic!("expected StudioPending");
    };
    let Response::StudioPendingResolved {
        pending: resolved,
        status: Some(started),
    } = c
        .call(&Request::StudioConfirmPending {
            id: pending.id,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioPendingResolved");
    };
    assert_eq!(resolved.state, PendingState::Confirmed);
    assert_eq!(started.state, StudioTransportState::Recording);

    let Response::StudioMarkerAdded { marker } = c
        .call(&Request::StudioRecordMarker {
            label: Some("Intro".into()),
            kind: StudioMarkerKind::User,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected marker");
    };
    assert_eq!(marker.label, "Intro");

    let Response::StudioTransport { status: stopped } = c
        .call(&Request::StudioStop {
            by: StudioCaller::Agent,
        })
        .unwrap()
    else {
        panic!("expected stop");
    };
    assert_eq!(stopped.state, StudioTransportState::Stopped);

    // 2. Take listing, recovery, waveform, and edit list.
    let Response::StudioTakes { takes } = c.call(&Request::StudioListTakes).unwrap() else {
        panic!("expected takes");
    };
    assert_eq!(takes.len(), 3);

    let Response::StudioTake { take: recovered } = c
        .call(&Request::StudioRecoverTake {
            take: crash_id.into(),
        })
        .unwrap()
    else {
        panic!("expected recover");
    };
    assert_eq!(recovered.summary.state, StudioTakeState::Recovered);
    assert_eq!(recovered.summary.frames, 4800);

    let Response::StudioWaveform { bins, .. } = c
        .call(&Request::StudioGetWaveform {
            take: take_id.into(),
            track: "Mix".into(),
            from_frame: 0,
            to_frame: 48_000,
            points: 100,
        })
        .unwrap()
    else {
        panic!("expected waveform");
    };
    assert_eq!(bins.len(), 100);

    let Response::StudioEditApplied { applied, .. } = c
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 0,
                to: 12_000,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Trim".into(),
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected edit applied");
    };
    assert_eq!(applied.edited_frames, 36_000);

    // 3. Mixer + Voice Presets.
    let Response::StudioMixerState { state: mixer } = c.call(&Request::StudioMixerGet).unwrap()
    else {
        panic!("expected mixer state");
    };
    assert!(!mixer.channels.is_empty());

    let Response::StudioMixerAbChanged { slot, .. } = c
        .call(&Request::StudioMixerSelectAb {
            channel: "sim-wireless-micro".into(),
            slot: MixerSlot::B,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected AB change");
    };
    assert_eq!(slot, MixerSlot::B);

    let Response::StudioVoicePresetSaved { preset } = c
        .call(&Request::StudioSaveVoicePreset {
            channel: "sim-wireless-micro".into(),
            name: "Socket Preset".into(),
            create_only: true,
            by: StudioCaller::Agent,
            values: None,
        })
        .unwrap()
    else {
        panic!("expected saved voice preset");
    };

    let dup = c
        .call(&Request::StudioSaveVoicePreset {
            channel: "sim-wireless-micro".into(),
            name: "socket preset".into(),
            create_only: true,
            by: StudioCaller::Agent,
            values: None,
        })
        .unwrap();
    assert!(matches!(dup, Response::Error { .. }), "{dup:?}");

    let Response::StudioVoicePresetDeleted { id } = c
        .call(&Request::StudioDeleteVoicePreset { id: preset.id })
        .unwrap()
    else {
        panic!("expected deleted voice preset");
    };
    assert_eq!(id, "socket-preset");

    // 4. Export job + worker thread exits when done.
    let baseline_threads = thread_count(daemon.pid());
    c.call(&Request::StudioExportAllowDir {
        dir: env.exports.clone(),
    })
    .unwrap();
    let Response::StudioExportJob { job } = c
        .call(&Request::StudioExportStart {
            take: take_id.into(),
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

    let mut final_job = job.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let Response::StudioExportJob { job: st } = c
            .call(&Request::StudioExportStatus {
                job_id: job.job_id.clone(),
            })
            .unwrap()
        else {
            panic!("expected export status");
        };
        final_job = st;
        if final_job.state == ExportJobState::Done {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(final_job.state, ExportJobState::Done);
    assert_eq!(final_job.files.len(), 1);
    assert!(final_job.files[0].path.is_file());

    // Give the kernel a brief moment to reap the exited export thread, then verify no extra threads remain.
    let thread_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < thread_deadline && thread_count(daemon.pid()) > baseline_threads {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        thread_count(daemon.pid()) <= baseline_threads,
        "export worker thread leaked: {} > {}",
        thread_count(daemon.pid()),
        baseline_threads
    );

    stopper.stop();
    let evs = ev_thread.join().unwrap();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::StudioPendingChanged { .. })),
        "{evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::StudioExportDone { .. })),
        "{evs:?}"
    );
}

#[test]
fn studio_ipc_edit_batch_conflicts_revert_and_restart_persistence() {
    let env = StudioEnv::new();
    let take_id = "2026-12-13 1100 Edit Take";
    let take_dir = env.recordings.join(take_id);
    {
        let mut t = Take::create(TakeOptions::new(
            take_dir.clone(),
            "Edit Take",
            48_000,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 11,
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
        t.write(0, &sine_stereo(48_000 * 4)).unwrap();
        t.set_stopped("2026-12-13T11:00:04", None);
        t.finish().unwrap();
    }

    let daemon1 = env.start(&["--sim", "podmic-usb"]);
    let mut c1 = daemon1.client("edit-client");
    let mut events = daemon1.client("edit-events").into_events().unwrap();
    let stopper = events.stopper().unwrap();
    let ev_thread = std::thread::spawn(move || {
        let mut collected = Vec::new();
        while let Ok(Some(ev)) = events.next_event() {
            collected.push(ev);
        }
        collected
    });

    // Step 1: Agent batch applied atomically as 1 step.
    let Response::StudioEditApplied { applied: s1, .. } = c1
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![
                StudioEditOp::Cut {
                    from: 0,
                    to: 24_000,
                    why: "silence-agent".into(),
                },
                StudioEditOp::Split {
                    at: 48_000,
                    name: "Body".into(),
                },
            ],
            by: StudioCaller::Agent,
            label: "Agent batch 1".into(),
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied s1");
    };
    assert_eq!(s1.version, 1);
    assert_eq!(s1.edited_frames, 168_000);

    // Step 2: Interleaved User edit.
    let Response::StudioEditApplied { applied: s2, .. } = c1
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Silence {
                track: "Mix".into(),
                from: 60_000,
                to: 72_000,
                fill: StudioSilenceFill::Digital,
            }],
            by: StudioCaller::User,
            label: "User silence".into(),
            expect_version: Some(s1.version),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied s2");
    };
    assert_eq!(s2.version, 2);

    // Stale expect_version must return the exact version conflict message.
    let stale = c1
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 96_000,
                to: 108_000,
                why: "pace".into(),
            }],
            by: StudioCaller::Agent,
            label: "Stale".into(),
            expect_version: Some(s1.version),
        })
        .unwrap();
    assert_eq!(
        stale,
        Response::Error {
            message: "The edits changed since you read them. Read them again.".into(),
        }
    );

    // Agent undo must refuse when top step belongs to User.
    let bad_undo = c1
        .call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: Some(StudioCaller::Agent),
            expect_version: Some(s2.version),
        })
        .unwrap();
    assert!(matches!(bad_undo, Response::Error { .. }), "{bad_undo:?}");

    // Step 3: Second Agent edit after User edit.
    let Response::StudioEditApplied { applied: s3, .. } = c1
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 96_000,
                to: 120_000,
                why: "pace".into(),
            }],
            by: StudioCaller::Agent,
            label: "Agent cut 2".into(),
            expect_version: Some(s2.version),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied s3");
    };
    assert_eq!(s3.version, 3);
    assert_eq!(s3.edited_frames, 144_000);

    // Revert assistant changes since s1: reverts s1 & s3 while preserving User step s2.
    let Response::StudioEditApplied { applied: rev, .. } = c1
        .call(&Request::StudioEditRevertAgentSince {
            take: take_id.into(),
            since_step: s1.step,
            expect_version: Some(s3.version),
        })
        .unwrap()
    else {
        panic!("expected StudioEditRevertAgentSince");
    };
    assert_eq!(rev.version, 4);
    assert_eq!(rev.by, StudioCaller::User);
    assert_eq!(rev.edited_frames, 192_000);

    stopper.stop();
    let evs = ev_thread.join().unwrap();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::StudioTakeEdited { version: 4, .. })),
        "{evs:?}"
    );
    drop(c1);
    drop(daemon1);

    // Restart daemon and verify edits.toml persisted full history, undo, and redo.
    let daemon2 = env.start(&["--sim", "podmic-usb"]);
    let mut c2 = daemon2.client("edit-client-2");
    let Response::StudioEditHistory {
        version,
        cursor,
        steps,
        state,
        ..
    } = c2
        .call(&Request::StudioEditHistory {
            take: take_id.into(),
        })
        .unwrap()
    else {
        panic!("expected StudioEditHistory after restart");
    };
    assert_eq!(version, 4);
    assert_eq!(cursor, 4);
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0].change_count, 2);
    assert_eq!(steps[0].by, StudioCaller::Agent);
    assert_eq!(steps[1].by, StudioCaller::User);
    assert_eq!(steps[2].by, StudioCaller::Agent);
    assert_eq!(steps[3].by, StudioCaller::User);
    assert!(state.cuts.is_empty());
    assert!(state.parts.is_empty());
    assert_eq!(state.silences.len(), 1);
    assert!(!take_dir.join("edits.toml.tmp").exists());

    // Undo and redo the revert step after restart.
    let Response::StudioEditApplied { applied: u, .. } = c2
        .call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: None,
            expect_version: Some(4),
        })
        .unwrap()
    else {
        panic!("expected undo after restart");
    };
    assert_eq!(u.version, 5);
    assert_eq!(u.edited_frames, 144_000);

    let Response::StudioEditApplied { applied: r, .. } = c2
        .call(&Request::StudioEditRedo {
            take: take_id.into(),
            expect_version: Some(5),
        })
        .unwrap()
    else {
        panic!("expected redo after restart");
    };
    assert_eq!(r.version, 6);
    assert_eq!(r.edited_frames, 192_000);
}

#[test]
fn studio_ipc_clean_up_and_script_prompter_line_takes_leave_no_threads() {
    let env = StudioEnv::new();
    let rate = 48_000u32;

    // Seed a take with speech + long pause + speech for StudioAnalyse.
    let take_id = "2026-12-13 1300 Analyse Take";
    let take_dir = env.recordings.join(take_id);
    let voiced = |secs: f64, tilt: f32| -> Vec<f32> {
        let n = (secs * f64::from(rate)).round() as usize;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let s = 0.14 * (2.0 * std::f32::consts::PI * 160.0 * t).sin()
                + 0.10 * (2.0 * std::f32::consts::PI * 320.0 * t).sin()
                + 0.07 * tilt * (2.0 * std::f32::consts::PI * 640.0 * t).sin()
                + 0.05 * tilt * (2.0 * std::f32::consts::PI * 1280.0 * t).sin();
            out.push(s);
            out.push(s);
        }
        out
    };
    {
        let mut samples = Vec::new();
        samples.extend(voiced(1.0, 1.0));
        let pause_n = (1.6 * f64::from(rate)).round() as usize;
        for i in 0..pause_n {
            let sign = if (i % 2) == 0 { 1.0 } else { -1.0 };
            let v = 0.0005 * sign;
            samples.push(v);
            samples.push(v);
        }
        samples.extend(voiced(1.0, 1.0));
        let mut t = Take::create(TakeOptions::new(
            take_dir.clone(),
            "Analyse Take",
            rate,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 13,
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
        t.write(0, &samples).unwrap();
        t.set_stopped("2026-12-13T13:00:04", None);
        t.finish().unwrap();
    }

    // Seed a second take with ScriptSidecar and LineMarkers for line-take listing & selection.
    let scripted_id = "2026-12-13 1310 Scripted Take";
    let scripted_dir = env.recordings.join(scripted_id);
    let sidecar_script_md = "# Intro\nFirst line here.\nSecond line here.\n";
    let sidecar = ScriptSidecar::import_text_into_take_dir(
        sidecar_script_md,
        ParseOptions::markdown(),
        Some("Scripted Take".into()),
        &scripted_dir,
    )
    .unwrap();
    let line0_id = sidecar.script.lines[0].id.0.clone();
    {
        let mut t = Take::create(TakeOptions::new(
            scripted_dir.clone(),
            "Scripted Take",
            rate,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 13,
                minute: 10,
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
        t.write(0, &voiced(3.0, 1.8)).unwrap();
        let m1 =
            LineMarker::for_script_line(0, LineMarkerKind::LineStart, &sidecar.script.lines[0], 1)
                .to_record_marker();
        let m2 = LineMarker::for_script_line(
            48_000,
            LineMarkerKind::RetakeLine,
            &sidecar.script.lines[0],
            2,
        )
        .to_record_marker();
        let m3 = LineMarker::for_script_line(
            96_000,
            LineMarkerKind::LineStart,
            &sidecar.script.lines[1],
            1,
        )
        .to_record_marker();
        t.add_marker(m1.frame, m1.kind, &m1.label).unwrap();
        t.add_marker(m2.frame, m2.kind, &m2.label).unwrap();
        t.add_marker(m3.frame, m3.kind, &m3.label).unwrap();
        t.set_stopped("2026-12-13T13:10:03", None);
        t.finish().unwrap();
    }

    // Write a visible script file inside env.tmp (which is HOME for the daemon).
    let home_script = env.tmp.path().join("episode.md");
    fs::write(&home_script, sidecar_script_md).unwrap();
    let hidden_script = env.tmp.path().join(".secret.md");
    fs::write(&hidden_script, sidecar_script_md).unwrap();

    let daemon = env.start(&["--sim", "podmic-usb"]);
    let mut c = daemon.client("studio-b6");
    let baseline_threads = thread_count(daemon.pid());

    // 1. StudioAnalyse over Unix socket: Silences, TightenPauses, Clicks, Loudness, CheckTarget, MatchVoice, RoomTone.
    let Response::StudioAnalysis { result: sil } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::Silences {
                min_s: Some(0.5),
                threshold_db: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for Silences");
    };
    assert_eq!(sil.findings.len(), 1);

    let Response::StudioAnalysis { result: tp } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::TightenPauses {
                longer_than_s: 0.7,
                to_s: 0.4,
                keep_breaths: true,
                preview: false,
            },
            by: StudioCaller::Agent,
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for TightenPauses");
    };
    assert_eq!(tp.applied.as_ref().map(|a| a.version), Some(1));

    // Undo TightenPauses before RoomTone so the 1.6 s silence is uncovered.
    let Response::StudioEditApplied {
        applied: tp_undo, ..
    } = c
        .call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: Some(StudioCaller::Agent),
            expect_version: Some(1),
        })
        .unwrap()
    else {
        panic!("expected StudioEditUndo");
    };
    assert_eq!(tp_undo.version, 2);

    let Response::StudioAnalysis { result: clicks } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::Clicks {
                from: None,
                to: None,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for Clicks");
    };
    assert!(clicks.applied.is_none());

    let Response::StudioAnalysis { result: chk } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::CheckTarget {
                target: "youtube-voice".into(),
                edited: true,
            },
            by: StudioCaller::Agent,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for CheckTarget");
    };
    assert!(chk.loudness.is_some());
    assert!(chk.target_check.is_some());

    let Response::StudioAnalysis { result: mv } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::MatchVoice {
                reference_take: scripted_id.into(),
            },
            by: StudioCaller::Agent,
            expect_version: None,
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for MatchVoice");
    };
    assert!(!mv.suggested_params.is_empty());

    let Response::StudioAnalysis { result: rt } = c
        .call(&Request::StudioAnalyse {
            take: take_id.into(),
            kind: StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: true,
                capture_only: false,
            },
            by: StudioCaller::Agent,
            expect_version: Some(2),
        })
        .unwrap()
    else {
        panic!("expected StudioAnalysis for RoomTone");
    };
    assert_eq!(rt.applied.as_ref().map(|a| a.version), Some(3));
    assert!(take_dir.join("room-tone.wav").is_file());

    // 2. Script loading & prompter over Unix socket (reject hidden path, accept visible under HOME).
    let hidden_err = c
        .call(&Request::StudioLoadScript {
            text: None,
            path: Some(hidden_script),
            one_line_per_row: false,
            by: StudioCaller::Agent,
        })
        .unwrap();
    assert!(
        matches!(hidden_err, Response::Error { .. }),
        "{hidden_err:?}"
    );

    let Response::StudioScript {
        script: Some(loaded),
        prompter,
    } = c
        .call(&Request::StudioLoadScript {
            text: None,
            path: Some(home_script),
            one_line_per_row: false,
            by: StudioCaller::Agent,
        })
        .unwrap()
    else {
        panic!("expected StudioScript");
    };
    assert_eq!(loaded.lines.len(), 2);
    assert!(prompter.loaded);

    let Response::StudioPrompter { state: pset } = c
        .call(&Request::StudioPrompterSet {
            mode: Some(PrompterMode::FollowVoice),
            wpm: Some(160),
            line: Some(0),
            visible: Some(true),
            missing_only: None,
            take: None,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected StudioPrompter");
    };
    assert_eq!(pset.mode, PrompterMode::FollowVoice);

    // Start recording, test end-of-script auto-pause via StudioNextLine.
    c.call(&Request::StudioStart {
        name: Some("LiveScript".into()),
        sources: vec!["sim-podmic-usb".into()],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    })
    .unwrap();
    c.call(&Request::StudioNextLine {
        by: StudioCaller::User,
    })
    .unwrap();
    c.call(&Request::StudioNextLine {
        by: StudioCaller::User,
    })
    .unwrap();
    let Response::StudioStatus { status: paused } = c.call(&Request::StudioStatus).unwrap() else {
        panic!("expected StudioStatus");
    };
    assert_eq!(paused.state, StudioTransportState::Paused);
    assert_eq!(paused.paused_by, Some(PauseOrigin::Auto));
    c.call(&Request::StudioStop {
        by: StudioCaller::User,
    })
    .unwrap();

    // 3. StudioGetTake line_takes + StudioListLineTakes + StudioSelectLineTake on seeded scripted take.
    let Response::StudioTake { take: detail } = c
        .call(&Request::StudioGetTake {
            take: scripted_id.into(),
        })
        .unwrap()
    else {
        panic!("expected StudioTake");
    };
    assert_eq!(detail.line_takes.len(), 2);
    assert_eq!(detail.line_takes[0].takes.len(), 2);

    let Response::StudioLineTakes { lines, .. } = c
        .call(&Request::StudioListLineTakes {
            take: scripted_id.into(),
        })
        .unwrap()
    else {
        panic!("expected StudioLineTakes");
    };
    assert_eq!(lines, detail.line_takes);

    let Response::StudioEditApplied { applied: sel, .. } = c
        .call(&Request::StudioSelectLineTake {
            take: scripted_id.into(),
            line: line0_id,
            take_no: 1,
            by: StudioCaller::User,
            expect_version: Some(0),
        })
        .unwrap()
    else {
        panic!("expected StudioEditApplied");
    };
    assert_eq!(sel.version, 1);
    assert_eq!(sel.edited_frames, 96_000);

    // Verify no clean-up worker threads leaked at idle.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && thread_count(daemon.pid()) > baseline_threads {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        thread_count(daemon.pid()) <= baseline_threads,
        "clean-up or studio worker thread leaked: {} > {}",
        thread_count(daemon.pid()),
        baseline_threads
    );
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
            "norse-voice-engine binary missing"
        );
        eprintln!("SKIPPED: norse-voice-engine binary not found");
    }
    bin
}

#[test]
fn studio_mixer_meters_pushed_only_while_recording_open() {
    let Some(engine) = require_engine() else {
        return;
    };
    let env = StudioEnv::new();
    let daemon = env.start(&[
        "--sim",
        "podmic-usb",
        "--engine",
        engine.to_str().expect("utf8 engine path"),
        "--audio-fake",
        "signal=sine,level=-20,channels=2",
    ]);

    let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Event>::new()));
    let collected_bg = std::sync::Arc::clone(&collected);
    let mut events = daemon.client("ui-meters-sub").into_events().unwrap();
    let stopper = events.stopper().unwrap();
    let ev_thread = std::thread::spawn(move || {
        while let Ok(Some(ev)) = events.next_event() {
            collected_bg.lock().unwrap().push(ev);
        }
    });

    // 1. At idle (no recording open), ZERO StudioMixerMeters events may arrive.
    std::thread::sleep(Duration::from_millis(350));
    {
        let evs = collected.lock().unwrap();
        let meter_count = evs
            .iter()
            .filter(|e| matches!(e, Event::StudioMixerMeters { .. }))
            .count();
        assert_eq!(
            meter_count, 0,
            "expected 0 StudioMixerMeters while idle, got {meter_count}"
        );
    }

    // 2. Plain device meter capture (not a recording) must NOT push StudioMixerMeters on Subscribe.
    let mut app = daemon.client("ui-app");
    let meter_stream = daemon
        .client("ui-meters")
        .into_meters("sim-podmic-usb", Vec::new())
        .unwrap();
    std::thread::sleep(Duration::from_millis(350));
    {
        let evs = collected.lock().unwrap();
        let meter_count = evs
            .iter()
            .filter(|e| matches!(e, Event::StudioMixerMeters { .. }))
            .count();
        assert_eq!(
            meter_count, 0,
            "expected 0 StudioMixerMeters during plain Request::Meters, got {meter_count}"
        );
    }
    drop(meter_stream);
    std::thread::sleep(Duration::from_millis(150));
    collected.lock().unwrap().clear();

    // 3. Start recording -> ~10 Hz Event::StudioMixerMeters arrives with non-floor readings,
    //    then stops cleanly after StudioStop.
    let Response::StudioTransport { status: rec } = app
        .call(&Request::StudioStart {
            name: Some("Meter Take".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioStart");
    };
    assert_eq!(rec.state, StudioTransportState::Recording);

    let started = Instant::now();
    let rec_deadline = started + Duration::from_secs(3);
    loop {
        let count = collected
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, Event::StudioMixerMeters { .. }))
            .count();
        if count >= 4 || Instant::now() >= rec_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let elapsed_secs = started.elapsed().as_secs_f64().max(0.1);
    {
        let evs = collected.lock().unwrap();
        let meter_evs: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                Event::StudioMixerMeters { channels } => Some(channels),
                _ => None,
            })
            .collect();
        assert!(
            !meter_evs.is_empty(),
            "expected StudioMixerMeters while recording is active"
        );
        let rate_hz = meter_evs.len() as f64 / elapsed_secs;
        assert!(
            rate_hz <= 20.0,
            "StudioMixerMeters pushed too fast (~10 Hz expected): {rate_hz:.1} Hz"
        );
        let last = meter_evs.last().unwrap();
        assert!(!last.is_empty(), "expected non-empty channel meter list");
        assert!(
            last.iter()
                .any(|ch| ch.channel == "sim-podmic-usb" && ch.peak_db > -60.0),
            "expected active PodMic mixer channel above -60 dB, got {last:?}"
        );
    }

    let _ = app
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    collected.lock().unwrap().clear();
    std::thread::sleep(Duration::from_millis(350));
    {
        let evs = collected.lock().unwrap();
        let after_stop = evs
            .iter()
            .filter(|e| matches!(e, Event::StudioMixerMeters { .. }))
            .count();
        assert_eq!(
            after_stop, 0,
            "expected 0 StudioMixerMeters after recording stopped, got {after_stop}"
        );
    }

    stopper.stop();
    ev_thread.join().unwrap();
}

#[test]
fn studio_trash_take_moves_to_trash_and_emits_event() {
    let env = StudioEnv::new();
    let take_id = "2026-12-13 1500 Trash Take";
    let take_dir = env.recordings.join(take_id);
    {
        let mut t = Take::create(TakeOptions::new(
            take_dir.clone(),
            "Trash Take",
            48_000,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 15,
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
        t.write(0, &sine_stereo(24_000)).unwrap();
        t.set_stopped("2026-12-13T15:00:01", None);
        t.finish().unwrap();
    }

    let daemon = env.start(&["--sim", "podmic-usb"]);
    let mut c = daemon.client("ui-trash");
    let mut events = daemon.client("events-trash").into_events().unwrap();
    let stopper = events.stopper().unwrap();
    let ev_thread = std::thread::spawn(move || {
        let mut out = Vec::new();
        while let Ok(Some(ev)) = events.next_event() {
            out.push(ev);
        }
        out
    });

    // Cannot trash an actively recording take.
    let Response::StudioTransport { status: rec } = c
        .call(&Request::StudioStart {
            name: Some("Active Take".into()),
            sources: vec!["sim-podmic-usb".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected StudioStart");
    };
    let active_id = rec.take_id.expect("active take_id");
    assert!(matches!(
        c.call(&Request::StudioTrashTake {
            take: active_id.clone(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    // Also blocked for another stopped take while recording or paused.
    assert!(matches!(
        c.call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    let _ = c
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        })
        .unwrap();
    assert!(matches!(
        c.call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    let _ = c
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();

    // Refuses permanent=true when freedesktop Trash is available.
    assert!(matches!(
        c.call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: true,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(take_dir.is_dir());

    // Direct user StudioTrashTake moves the take to freedesktop Trash ($XDG_DATA_HOME/Trash) and emits StudioTakeRemoved.
    let Response::StudioTakeRemoved {
        take,
        trash_path,
        trash_entry,
        permanent,
    } = c
        .call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: false,
        })
        .unwrap()
    else {
        panic!("expected StudioTakeRemoved");
    };
    assert_eq!(take, take_id);
    assert!(!permanent);
    let trash_path = trash_path.expect("trash_path");
    let trash_entry = trash_entry.expect("trash_entry");
    assert!(!take_dir.exists());
    assert!(trash_path.join("take.toml").is_file());
    assert!(
        env.data
            .join("Trash/files")
            .join(&trash_entry)
            .join("take.toml")
            .is_file()
    );
    let info_file = env
        .data
        .join("Trash/info")
        .join(format!("{trash_entry}.trashinfo"));
    assert!(info_file.is_file());
    let info_text = fs::read_to_string(&info_file).unwrap();
    assert!(info_text.starts_with("[Trash Info]\n"));
    assert!(info_text.contains("DeletionDate="));

    // StudioStatus surfaces the most recently trashed take.
    let Response::StudioStatus { status: st_after } = c.call(&Request::StudioStatus).unwrap()
    else {
        panic!("expected StudioStatus");
    };
    let last_trashed = st_after
        .last_trashed_take
        .expect("expected last_trashed_take in StudioStatus");
    assert_eq!(last_trashed.id, take_id);
    assert_eq!(last_trashed.trash_entry, trash_entry);

    // Undo / Restore brings the take back cleanly with audio intact and removes .trashinfo.
    let Response::StudioTake { take: restored } = c
        .call(&Request::StudioRestoreTake {
            take: take_id.into(),
            trash_entry: Some(trash_entry.clone()),
        })
        .unwrap()
    else {
        panic!("expected StudioTake from restore");
    };
    assert_eq!(restored.summary.id, take_id);
    assert!(take_dir.join("Mix.wav").is_file());
    assert!(!info_file.exists());
    assert!(!trash_path.exists());

    // Trash again, and also trash active_id, then verify error on nonexistent take.
    let Response::StudioTakeRemoved { .. } = c
        .call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: false,
        })
        .unwrap()
    else {
        panic!("expected StudioTakeRemoved on re-trash");
    };
    let Response::StudioTakeRemoved {
        take: removed_active,
        trash_entry: active_entry,
        ..
    } = c
        .call(&Request::StudioTrashTake {
            take: active_id.clone(),
            permanent: false,
        })
        .unwrap()
    else {
        panic!("expected StudioTakeRemoved for active_id");
    };
    assert_eq!(removed_active, active_id);
    assert!(matches!(
        c.call(&Request::StudioTrashTake {
            take: active_id.clone(),
            permanent: false,
        })
        .unwrap(),
        Response::Error { .. }
    ));
    assert!(!env.recordings.join(&active_id).exists());
    assert!(
        env.data
            .join("Trash/files")
            .join(active_entry.unwrap())
            .join("take.toml")
            .is_file()
    );

    let Response::StudioTakes { takes } = c.call(&Request::StudioListTakes).unwrap() else {
        panic!("expected StudioTakes");
    };
    assert!(
        takes.is_empty(),
        "expected both trashed takes hidden, got {takes:?}"
    );

    stopper.stop();
    let evs = ev_thread.join().unwrap();
    let removed_ids: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            Event::StudioTakeRemoved { take } => Some(take.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        removed_ids.contains(&take_id),
        "expected StudioTakeRemoved for {take_id}, got {evs:?}"
    );
    assert!(
        removed_ids.contains(&active_id.as_str()),
        "expected StudioTakeRemoved for {active_id}, got {evs:?}"
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::StudioTakeAdded { take } if take.id == take_id)),
        "expected StudioTakeAdded on restore, got {evs:?}"
    );
}

#[test]
fn studio_trash_take_blocks_playback_and_handles_unavailable_trash() {
    let env = StudioEnv::new();
    let take_id = "2026-12-13 1510 Guarded Take";
    let take_dir = env.recordings.join(take_id);
    {
        let mut t = Take::create(TakeOptions::new(
            take_dir.clone(),
            "Guarded Take",
            48_000,
            CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 15,
                minute: 10,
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
        t.write(0, &sine_stereo(48_000 * 3)).unwrap();
        t.set_stopped("2026-12-13T15:10:03", None);
        t.finish().unwrap();
    }

    // 1. Playback active guard (using fake audio engine via --audio-fake when built).
    if let Some(engine) = find_engine() {
        let daemon = env.start(&[
            "--sim",
            "podmic-usb",
            "--engine",
            engine.to_str().expect("utf8 engine path"),
            "--audio-fake",
            "signal=sine,level=-20",
        ]);
        let mut c = daemon.client("ui-playback-guard");
        let Response::PlaybackState { state } = c
            .call(&Request::StudioPlay {
                take: take_id.into(),
                from_frame: Some(0),
                to_frame: None,
                speed: Some(1.0),
                raw: false,
            })
            .unwrap()
        else {
            panic!("expected PlaybackState");
        };
        assert_eq!(state.state, nv_ipc::PlaybackStatus::Playing);

        let err = c
            .call(&Request::StudioTrashTake {
                take: take_id.into(),
                permanent: false,
            })
            .unwrap();
        match err {
            Response::Error { message } => {
                assert!(
                    message.to_lowercase().contains("playback"),
                    "expected playback guard message, got {message:?}"
                );
            }
            other => panic!("expected playback guard Error, got {other:?}"),
        }
        assert!(take_dir.is_dir());

        let _ = c.call(&Request::StudioPlayStop).unwrap();
    }

    // 2. Trash unavailable -> returns StudioTrashUnavailable (never deletes), until permanent=true.
    let blocker = env.tmp.path().join("trash-blocker-file");
    fs::write(&blocker, b"not-a-directory").unwrap();
    let daemon = env.start_with_data_home(&["--sim", "podmic-usb"], &blocker);
    let mut c = daemon.client("ui-no-trash");

    let resp = c
        .call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: false,
        })
        .unwrap();
    assert!(
        matches!(resp, Response::StudioTrashUnavailable { ref take, .. } if take == take_id),
        "expected StudioTrashUnavailable, got {resp:?}"
    );
    assert!(
        take_dir.join("Mix.wav").is_file(),
        "take must remain intact when Trash is unavailable"
    );

    // Explicit permanent=true succeeds ONLY when Trash is unavailable.
    let perm = c
        .call(&Request::StudioTrashTake {
            take: take_id.into(),
            permanent: true,
        })
        .unwrap();
    assert!(
        matches!(
            perm,
            Response::StudioTakeRemoved {
                ref take,
                permanent: true,
                trash_path: None,
                trash_entry: None,
            } if take == take_id
        ),
        "expected permanent StudioTakeRemoved, got {perm:?}"
    );
    assert!(!take_dir.exists());
}
