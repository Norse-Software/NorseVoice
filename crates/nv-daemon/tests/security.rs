//! Socket-boundary role enforcement and D17.6 security regression tests for `norse-voiced`.

use nv_ipc::{
    Client, ExportWhat, MonitorMode, PauseOrigin, PendingState, Request, Response, ResumeMode,
    StudioCaller, StudioEditOp, StudioMarkerKind, StudioTransportState, VERSION,
};
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_norse-voiced");

struct SecurityEnv {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    home: PathBuf,
    recordings: PathBuf,
    exports: PathBuf,
    outside: PathBuf,
}

impl SecurityEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("home");
        let outside = root.join("outside");
        for sub in [
            "run",
            "config/norse-voice/profiles",
            "state",
            "music/Norse Voice",
            "exports",
            "usb",
            "home",
            "outside",
        ] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            socket: root.join("run/norse-voice/daemon.sock"),
            home,
            recordings: root.join("music/Norse Voice"),
            exports: root.join("exports"),
            outside,
            tmp,
        }
    }

    fn start(&self, args: &[&str]) -> RunningDaemon {
        let root = self.tmp.path();
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .arg("--usb-root")
            .arg(root.join("usb"))
            .arg("--no-hardware")
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_MUSIC_DIR", root.join("music"))
            .env("HOME", &self.home)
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
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_refused(resp: Response, context: &str) {
    assert!(
        matches!(resp, Response::Error { .. }),
        "expected refusal for {context}, got {resp:?}"
    );
}

fn seed_take(recordings: &Path, id: &str, name: &str) {
    let mut t = Take::create(TakeOptions::new(
        recordings.join(id),
        name,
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
    t.write(0, &vec![0.1_f32; 48_000 * 2]).unwrap();
    t.set_stopped("2026-12-13T11:00:01", None);
    t.finish().unwrap();
}

#[test]
fn mcp_cannot_spoof_user_or_call_privileged_human_only_requests() {
    let env = SecurityEnv::new();
    let take_id = "2026-12-13 1100 Security Seed";
    seed_take(&env.recordings, take_id, "Security Seed");

    let outside_script = env.outside.join("leak.txt");
    fs::write(&outside_script, "Outside home script.\n").unwrap();

    let daemon = env.start(&["--sim", "podmic-usb,wireless-micro"]);
    let mut app = daemon.client("gui");
    // Use mixed-case + whitespace to verify normalization of Hello.client.
    let mut mcp = daemon.client(" MCP ");

    // Re-Hello on the same connection cannot escalate role from "mcp" to "gui".
    assert_refused(
        mcp.call(&Request::Hello {
            version: VERSION,
            client: "gui".into(),
        })
        .unwrap(),
        "re-hello privilege escalation",
    );

    // Seed a profile and a voice preset as the human app so MCP tries deleting/overwriting them.
    assert!(matches!(
        app.call(&Request::SaveProfile {
            device: "sim-podmic-usb".into(),
            name: "Host Profile".into(),
            create_only: false,
        })
        .unwrap(),
        Response::Saved { .. }
    ));
    let Response::StudioVoicePresetSaved { preset } = app
        .call(&Request::StudioSaveVoicePreset {
            channel: "sim-wireless-micro".into(),
            name: "Host Preset".into(),
            create_only: false,
            by: StudioCaller::User,
            values: None,
        })
        .unwrap()
    else {
        panic!("expected app to save voice preset");
    };

    // Create a user edit step and a user mixer step so MCP undo spoofing can be tested.
    assert!(matches!(
        app.call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 0,
                to: 4800,
                why: "user".into(),
            }],
            by: StudioCaller::User,
            label: "User cut".into(),
            expect_version: Some(0),
        })
        .unwrap(),
        Response::StudioEditApplied { .. }
    ));
    assert!(matches!(
        app.call(&Request::StudioMixerSet {
            channel: "sim-wireless-micro".into(),
            param: "voice-eq.presence".into(),
            value: 2.0,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::StudioMixerParamSet { .. }
    ));

    // Create a pending start request from MCP so MCP tries confirming/rejecting it.
    let Response::StudioPending { pending } = mcp
        .call(&Request::StudioRequestStart {
            name: Some("Pending Take".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
        })
        .unwrap()
    else {
        panic!("expected StudioPending");
    };

    // 1. Privileged human-only requests are all refused for "mcp".
    assert_refused(
        mcp.call(&Request::StudioConfirmPending {
            id: pending.id.clone(),
            confirm_token: None,
        })
        .unwrap(),
        "mcp StudioConfirmPending",
    );
    assert_refused(
        mcp.call(&Request::StudioRejectPending {
            id: pending.id.clone(),
            reason: Some("nope".into()),
        })
        .unwrap(),
        "mcp StudioRejectPending",
    );
    assert_refused(
        mcp.call(&Request::StudioExportAllowDir {
            dir: env.exports.clone(),
        })
        .unwrap(),
        "mcp StudioExportAllowDir",
    );
    assert_refused(
        mcp.call(&Request::StudioSetAgentMixerInRecording { allow: true })
            .unwrap(),
        "mcp StudioSetAgentMixerInRecording",
    );
    assert_refused(
        mcp.call(&Request::StudioDeleteVoicePreset {
            id: preset.id.clone(),
        })
        .unwrap(),
        "mcp StudioDeleteVoicePreset",
    );
    assert_refused(
        mcp.call(&Request::StudioRenameVoicePreset {
            id: preset.id.clone(),
            name: "Renamed".into(),
        })
        .unwrap(),
        "mcp StudioRenameVoicePreset",
    );
    assert_refused(
        mcp.call(&Request::StudioTrashTake {
            take: "2026-12-13 1000 Seed Take".into(),
            permanent: false,
        })
        .unwrap(),
        "mcp StudioTrashTake",
    );
    assert_refused(
        mcp.call(&Request::StudioTrashTake {
            take: "2026-12-13 1000 Seed Take".into(),
            permanent: true,
        })
        .unwrap(),
        "mcp StudioTrashTake permanent=true",
    );
    assert_refused(
        mcp.call(&Request::StudioRestoreTake {
            take: "2026-12-13 1000 Seed Take".into(),
            trash_entry: None,
        })
        .unwrap(),
        "mcp StudioRestoreTake",
    );
    assert_refused(
        mcp.call(&Request::DeleteProfile {
            name: "Host Profile".into(),
        })
        .unwrap(),
        "mcp DeleteProfile",
    );
    assert_refused(
        mcp.call(&Request::SetDefaultProfile {
            model: "podmic-usb".into(),
            name: Some("Host Profile".into()),
        })
        .unwrap(),
        "mcp SetDefaultProfile",
    );
    assert_refused(
        mcp.call(&Request::SaveProfile {
            device: "sim-podmic-usb".into(),
            name: "Host Profile".into(),
            create_only: false,
        })
        .unwrap(),
        "mcp SaveProfile create_only=false",
    );
    assert_refused(
        mcp.call(&Request::StudioSaveVoicePreset {
            channel: "sim-wireless-micro".into(),
            name: "Host Preset".into(),
            create_only: false,
            by: StudioCaller::User,
            values: None,
        })
        .unwrap(),
        "mcp StudioSaveVoicePreset create_only=false",
    );

    // Confirm the pending request via app so we can test live recording spoofing.
    let Response::StudioPendingResolved {
        pending: resolved,
        status: Some(started),
    } = app
        .call(&Request::StudioConfirmPending {
            id: pending.id,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected app to confirm pending start");
    };
    assert_eq!(resolved.state, PendingState::Confirmed);
    assert_eq!(started.state, StudioTransportState::Recording);

    // 2. Spoofing `by: StudioCaller::User` from "mcp" is ignored and coerced to `Agent`.
    assert_refused(
        mcp.call(&Request::StudioStart {
            name: Some("Spoof".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "mcp StudioStart spoofing User",
    );
    assert_refused(
        mcp.call(&Request::StudioContinueTake {
            take: take_id.into(),
            allow_edited: true,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "mcp StudioContinueTake spoofing User",
    );

    // Mixer change during recording is blocked even when spoofing `by: StudioCaller::User`.
    assert_refused(
        mcp.call(&Request::StudioMixerSet {
            channel: "sim-wireless-micro".into(),
            param: "voice-eq.presence".into(),
            value: 3.0,
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp StudioMixerSet during recording spoofing User",
    );

    // Live marker spoofing `by: User` is stored as `Agent`.
    let Response::StudioMarkerAdded { marker } = mcp
        .call(&Request::StudioRecordMarker {
            label: Some("Spoof Marker".into()),
            kind: StudioMarkerKind::User,
            by: StudioCaller::User,
        })
        .unwrap()
    else {
        panic!("expected marker");
    };
    assert_eq!(marker.by, Some(StudioCaller::Agent));

    // Pause spoofing `by: User` is stored as `PauseOrigin::Assistant`.
    let Response::StudioTransport { status: paused } = mcp
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        })
        .unwrap()
    else {
        panic!("expected pause");
    };
    assert_eq!(paused.paused_by, Some(PauseOrigin::Assistant));

    // Resume spoofing `by: User` is refused without token.
    assert_refused(
        mcp.call(&Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "mcp StudioResume spoofing User",
    );

    assert!(matches!(
        mcp.call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::StudioTransport { .. }
    ));

    // Oversized mixer step (> 6 dB) is refused even when spoofing `by: User`.
    assert_refused(
        mcp.call(&Request::StudioMixerSet {
            channel: "sim-wireless-micro".into(),
            param: "trim.gain".into(),
            value: 12.0,
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp StudioMixerSet oversized step spoofing User",
    );

    // Undo of user steps is refused even when spoofing `by: Some(User)` or `by: None`.
    assert_refused(
        mcp.call(&Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        })
        .unwrap(),
        "mcp StudioMixerUndo spoofing User",
    );
    assert_refused(
        mcp.call(&Request::StudioMixerUndo { by: None }).unwrap(),
        "mcp StudioMixerUndo with by=None",
    );
    assert_refused(
        mcp.call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: Some(StudioCaller::User),
            expect_version: None,
        })
        .unwrap(),
        "mcp StudioEditUndo spoofing User",
    );
    assert_refused(
        mcp.call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: None,
            expect_version: None,
        })
        .unwrap(),
        "mcp StudioEditUndo with by=None",
    );

    // Edit apply spoofing `by: User` records step as `Agent`.
    let Response::StudioEditApplied { applied, .. } = mcp
        .call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 10_000,
                to: 14_800,
                why: "you".into(),
            }],
            by: StudioCaller::User,
            label: "Spoof edit".into(),
            expect_version: Some(1),
        })
        .unwrap()
    else {
        panic!("expected edit applied");
    };
    assert_eq!(applied.by, StudioCaller::Agent);

    // Export outside approved dirs spoofing `by: User` is refused.
    assert_refused(
        mcp.call(&Request::StudioExportStart {
            take: take_id.into(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: Some(env.exports.clone()),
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
        })
        .unwrap(),
        "mcp StudioExportStart outside approved dirs spoofing User",
    );

    // Loading a script outside $HOME spoofing `by: User` is refused.
    assert_refused(
        mcp.call(&Request::StudioLoadScript {
            text: None,
            path: Some(outside_script),
            one_line_per_row: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp StudioLoadScript outside HOME spoofing User",
    );

    // Export with conflict: Replace over MCP (even spoofing `by: User`) MUST be refused.
    assert_refused(
        mcp.call(&Request::StudioExportStart {
            take: take_id.into(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: None,
            edited: true,
            by: StudioCaller::User,
            base_name: None,
            conflict: Some(nv_ipc::ExportConflictPolicy::Replace),
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        })
        .unwrap(),
        "mcp StudioExportStart with conflict=Replace spoofing User",
    );
}

#[test]
fn cli_cannot_bypass_pending_confirmation_or_confirm_pending() {
    let env = SecurityEnv::new();
    let take_id = "2026-12-13 1110 CLI Seed";
    seed_take(&env.recordings, take_id, "CLI Seed");

    let daemon = env.start(&["--sim", "wireless-micro"]);
    let mut app = daemon.client("gui");
    let mut cli = daemon.client("cli");

    // CLI cannot start, resume, or continue without an approved confirmation token.
    assert_refused(
        cli.call(&Request::StudioStart {
            name: Some("CLI Bypass".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "cli StudioStart without token",
    );
    assert_refused(
        cli.call(&Request::StudioResume {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "cli StudioResume without token",
    );
    assert_refused(
        cli.call(&Request::StudioContinueTake {
            take: take_id.into(),
            allow_edited: false,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        "cli StudioContinueTake without token",
    );

    // CLI uses StudioRequestStart, then cannot confirm it itself.
    let Response::StudioPending { pending } = cli
        .call(&Request::StudioRequestStart {
            name: Some("CLI Pending".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
        })
        .unwrap()
    else {
        panic!("expected StudioPending from CLI");
    };
    assert_eq!(pending.client, "cli");

    assert_refused(
        cli.call(&Request::StudioConfirmPending {
            id: pending.id.clone(),
            confirm_token: None,
        })
        .unwrap(),
        "cli StudioConfirmPending",
    );

    // Only the app can confirm it.
    let Response::StudioPendingResolved {
        status: Some(started),
        ..
    } = app
        .call(&Request::StudioConfirmPending {
            id: pending.id,
            confirm_token: None,
        })
        .unwrap()
    else {
        panic!("expected app confirmation");
    };
    assert_eq!(started.state, StudioTransportState::Recording);
}

#[test]
fn pw_podmic_node_enforces_d17_6_over_socket() {
    let env = SecurityEnv::new();
    let daemon = env.start(&["--sim", "podmic-usb"]);
    let mut app = daemon.client("gui");

    let podmic_pw = "pw:alsa_input.usb-RODE_PodMic_USB-00.mono-fallback";
    assert_refused(
        app.call(&Request::StudioMixerSet {
            channel: podmic_pw.into(),
            param: "voice-eq.presence".into(),
            value: 2.0,
            by: StudioCaller::User,
        })
        .unwrap(),
        "pw:PodMic_USB StudioMixerSet",
    );
    assert_refused(
        app.call(&Request::StudioApplyVoicePreset {
            channel: podmic_pw.into(),
            preset: "radio".into(),
            by: StudioCaller::User,
        })
        .unwrap(),
        "pw:PodMic_USB StudioApplyVoicePreset",
    );

    let Response::StudioMixerState { state } = app.call(&Request::StudioMixerGet).unwrap() else {
        panic!("expected mixer state");
    };
    let strip = state
        .channels
        .iter()
        .find(|c| c.channel == podmic_pw)
        .expect("pw PodMic strip present");
    assert!(!strip.software_processing_allowed);
    assert!(strip.params.iter().all(|p| !p.writable));
}

fn write_test_wav(path: &Path, duration_ms: u64) {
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
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    buf.resize(44 + data_bytes as usize, 0);
    fs::write(path, buf).unwrap();
}

#[test]
fn mcp_is_refused_on_a3_audio_monitor_loopback_playback_redo_and_soundboard_privileges() {
    let env = SecurityEnv::new();
    let take_id = "2026-12-13 1120 A3 Security Seed";
    seed_take(&env.recordings, take_id, "A3 Security Seed");

    let daemon = env.start(&["--sim", "wireless-micro"]);
    let mut app = daemon.client("gui");
    let mut mcp = daemon.client("mcp");

    // Seed an undone user edit step and an undone user mixer step so MCP cannot redo them.
    assert!(matches!(
        app.call(&Request::StudioEditApply {
            take: take_id.into(),
            ops: vec![StudioEditOp::Cut {
                from: 0,
                to: 4800,
                why: "user".into(),
            }],
            by: StudioCaller::User,
            label: "User cut".into(),
            expect_version: Some(0),
        })
        .unwrap(),
        Response::StudioEditApplied { .. }
    ));
    assert!(matches!(
        app.call(&Request::StudioEditUndo {
            take: take_id.into(),
            by: Some(StudioCaller::User),
            expect_version: Some(1),
        })
        .unwrap(),
        Response::StudioEditApplied { .. }
    ));

    assert!(matches!(
        app.call(&Request::StudioMixerSet {
            channel: "sim-wireless-micro".into(),
            param: "voice-eq.presence".into(),
            value: 2.5,
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::StudioMixerParamSet { .. }
    ));
    assert!(matches!(
        app.call(&Request::StudioMixerUndo {
            by: Some(StudioCaller::User),
        })
        .unwrap(),
        Response::StudioMixerState { .. }
    ));

    // A3 and app-only requests must all be refused for "mcp".
    assert_refused(
        mcp.call(&Request::StudioPlay {
            take: take_id.into(),
            from_frame: None,
            to_frame: None,
            speed: None,
            raw: false,
        })
        .unwrap(),
        "mcp StudioPlay",
    );
    assert_refused(
        mcp.call(&Request::StudioPlayStop).unwrap(),
        "mcp StudioPlayStop",
    );
    assert_refused(
        mcp.call(&Request::StudioScrub {
            take: take_id.into(),
            frame: 0,
            speed: 1.0,
        })
        .unwrap(),
        "mcp StudioScrub",
    );
    assert_refused(
        mcp.call(&Request::StudioMixerCompare {
            channel: "sim-wireless-micro".into(),
            on: true,
        })
        .unwrap(),
        "mcp StudioMixerCompare",
    );
    assert_refused(
        mcp.call(&Request::StudioMixerListen {
            channel: "sim-wireless-micro".into(),
            stage: Some(nv_ipc::MixerStage::Gate),
        })
        .unwrap(),
        "mcp StudioMixerListen",
    );
    assert_refused(
        mcp.call(&Request::StudioRestoreVoicePreset {
            id: "host-preset".into(),
        })
        .unwrap(),
        "mcp StudioRestoreVoicePreset",
    );
    assert_refused(
        mcp.call(&Request::MonitorSet {
            device: "sim-wireless-micro".into(),
            enabled: true,
            mode: MonitorMode::Direct,
            level_db: 0.0,
            headphones_confirmed: true,
            sink: Some("speaker".into()),
            lower_delay: false,
        })
        .unwrap(),
        "mcp MonitorSet spoofing headphones_confirmed",
    );
    assert_refused(
        mcp.call(&Request::MonitorResetFeedback {
            device: "sim-wireless-micro".into(),
        })
        .unwrap(),
        "mcp MonitorResetFeedback",
    );
    assert_refused(
        mcp.call(&Request::LoopMeasure {
            device: "sim-wireless-micro".into(),
            sink: Some("speaker".into()),
            headphones_confirmed: true,
            lower_delay: false,
        })
        .unwrap(),
        "mcp LoopMeasure spoofing headphones_confirmed",
    );
    assert_refused(
        mcp.call(&Request::StudioMeasureLoopback {
            device: "sim-wireless-micro".into(),
            headphones_confirmed: true,
            sink: Some("speaker".into()),
        })
        .unwrap(),
        "mcp StudioMeasureLoopback spoofing headphones_confirmed",
    );
    assert_refused(
        mcp.call(&Request::StudioCancelLoopback).unwrap(),
        "mcp StudioCancelLoopback",
    );
    assert_refused(
        mcp.call(&Request::SoundboardSelectBank {
            bank_id: "default".into(),
        })
        .unwrap(),
        "mcp SoundboardSelectBank",
    );
    assert_refused(
        mcp.call(&Request::SoundboardOpenSurface {
            open: true,
            surface: Some("mcp-pin".into()),
        })
        .unwrap(),
        "mcp SoundboardOpenSurface",
    );
    assert_refused(
        mcp.call(&Request::SoundboardLease { active: true })
            .unwrap(),
        "mcp SoundboardLease",
    );
    assert_refused(
        mcp.call(&Request::StudioEditRedo {
            take: take_id.into(),
            expect_version: None,
        })
        .unwrap(),
        "mcp StudioEditRedo",
    );
    assert_refused(
        mcp.call(&Request::StudioMixerRedo).unwrap(),
        "mcp StudioMixerRedo",
    );
    assert_refused(
        mcp.call(&Request::StudioEditRevertAgentSince {
            take: take_id.into(),
            since_step: 1,
            expect_version: None,
        })
        .unwrap(),
        "mcp StudioEditRevertAgentSince",
    );
    assert_refused(
        mcp.call(&Request::StudioSetAutoPause {
            config: nv_ipc::AutoPauseConfig {
                tx_dropout: false,
                silence_secs: None,
                script_end: false,
            },
        })
        .unwrap(),
        "mcp StudioSetAutoPause",
    );
    assert_refused(mcp.call(&Request::AudioRetry).unwrap(), "mcp AudioRetry");

    // SoundboardUndo: refused on User step, and refused on Agent level step while virtual source is active.
    assert!(matches!(
        app.call(&Request::SoundboardCreateBank {
            name: "User Bank".into(),
            id: Some("user-bank".into()),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::SoundboardBank { .. }
    ));
    assert_refused(
        mcp.call(&Request::SoundboardUndo {
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp SoundboardUndo on User step spoofing User",
    );

    assert!(matches!(
        mcp.call(&Request::SoundboardSetLevel {
            gain_db: Some(-3.0),
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert!(matches!(
        app.call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: Some(true),
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert_refused(
        mcp.call(&Request::SoundboardSetLevel {
            gain_db: Some(-4.0),
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        })
        .unwrap(),
        "mcp SoundboardSetLevel while virtual source active",
    );
    // MCP cannot undo a level change while virtual source is active and allow_agent_soundboard == false.
    let _ = app
        .call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: Some(false),
        })
        .unwrap();
    // Put an Agent level step back on top, re-enable virtual source, then verify MCP SoundboardUndo is refused.
    assert!(matches!(
        mcp.call(&Request::SoundboardSetLevel {
            gain_db: Some(-4.0),
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert!(matches!(
        app.call(&Request::SoundboardSetLevel {
            gain_db: None,
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: Some(true),
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    // Put an Agent level step on top while recording (with allow_agent_soundboard=true), then
    // turn allow_agent_soundboard off (which does not push an undo step), and verify MCP
    // SoundboardUndo on that Agent level step is refused while recording is active.
    assert!(matches!(
        app.call(&Request::SoundboardSetAllowAgent { allow: true })
            .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert!(matches!(
        app.call(&Request::StudioStart {
            name: Some("SB Undo Gate".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap(),
        Response::StudioTransport { .. }
    ));
    assert!(matches!(
        mcp.call(&Request::SoundboardSetLevel {
            gain_db: Some(-5.0),
            mute: None,
            duck: None,
            cue_only: None,
            send_to_virtual_source: None,
        })
        .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert!(matches!(
        app.call(&Request::SoundboardSetAllowAgent { allow: false })
            .unwrap(),
        Response::SoundboardStatus { .. }
    ));
    assert_refused(
        mcp.call(&Request::SoundboardUndo {
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp SoundboardUndo on Agent level step while recording and allow_agent_soundboard=false",
    );
    assert!(matches!(
        app.call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::StudioTransport { .. }
    ));

    // Oversized fader jump (> 6 dB) on StudioMixerSetControl is refused for MCP even when spoofing User.
    assert_refused(
        mcp.call(&Request::StudioMixerSetControl {
            channel: "mix".into(),
            fader_db: Some(12.0),
            pan: None,
            mute: None,
            solo: None,
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp StudioMixerSetControl oversized master fader jump",
    );
    assert_refused(
        mcp.call(&Request::StudioMixerSetControl {
            channel: "sim-wireless-micro".into(),
            fader_db: Some(-18.0),
            pan: None,
            mute: None,
            solo: None,
            by: StudioCaller::User,
        })
        .unwrap(),
        "mcp StudioMixerSetControl oversized channel fader jump",
    );

    // Dot-prefixed take IDs (like ".trash") are refused.
    assert_refused(
        app.call(&Request::StudioGetTake {
            take: ".trash".into(),
        })
        .unwrap(),
        "StudioGetTake .trash",
    );
    assert_refused(
        app.call(&Request::StudioTrashTake {
            take: ".trash".into(),
            permanent: false,
        })
        .unwrap(),
        "StudioTrashTake .trash",
    );

    // Pending confirmation queue is bounded.
    for i in 0..32 {
        assert!(
            matches!(
                mcp.call(&Request::StudioRequestStart {
                    name: Some(format!("Pending {i}")),
                    sources: vec!["sim-wireless-micro".into()],
                    count_in_secs: None,
                })
                .unwrap(),
                Response::StudioPending { .. }
            ),
            "pending request {i} should succeed"
        );
    }
    assert_refused(
        mcp.call(&Request::StudioRequestStart {
            name: Some("Pending Overflow".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
        })
        .unwrap(),
        "pending confirmation queue overflow",
    );
}

#[test]
fn mcp_soundboard_and_script_reject_symlink_escapes_hidden_paths_and_xdg_music_outside_home() {
    let env = SecurityEnv::new();
    let clips_dir = env.home.join("Clips");
    let hidden_dir = env.home.join(".secret");
    fs::create_dir_all(&clips_dir).unwrap();
    fs::create_dir_all(&hidden_dir).unwrap();

    let visible_wav = clips_dir.join("ok.wav");
    let hidden_wav = hidden_dir.join("secret.wav");
    let outside_wav = env.outside.join("outside.wav");
    let music_outside_home_wav = env.tmp.path().join("music/outside_home.wav");
    write_test_wav(&visible_wav, 200);
    write_test_wav(&hidden_wav, 200);
    write_test_wav(&outside_wav, 200);
    write_test_wav(&music_outside_home_wav, 200);

    let escape_wav = clips_dir.join("escape.wav");
    let hidden_target_wav = clips_dir.join("to_hidden.wav");
    let from_hidden_wav = hidden_dir.join("alias.wav");
    std::os::unix::fs::symlink(&outside_wav, &escape_wav).unwrap();
    std::os::unix::fs::symlink(&hidden_wav, &hidden_target_wav).unwrap();
    std::os::unix::fs::symlink(&visible_wav, &from_hidden_wav).unwrap();

    let outside_script = env.outside.join("secret.txt");
    let escape_script = clips_dir.join("escape.txt");
    fs::write(&outside_script, "Secret script.\n").unwrap();
    std::os::unix::fs::symlink(&outside_script, &escape_script).unwrap();

    let daemon = env.start(&["--sim", "wireless-micro"]);
    let mut mcp = daemon.client("mcp");

    for (label, path) in [
        ("outside HOME", outside_wav),
        ("XDG_MUSIC_DIR outside HOME", music_outside_home_wav),
        ("symlink escaping HOME", escape_wav),
        ("symlink targeting hidden file", hidden_target_wav),
        ("symlink inside hidden dir", from_hidden_wav),
        ("traversal '..'", clips_dir.join("../outside/outside.wav")),
    ] {
        assert_refused(
            mcp.call(&Request::SoundboardImportClip {
                bank_id: "default".into(),
                source_path: path.clone(),
                pad_id: Some("bad".into()),
                slot: None,
                label: None,
                link_only: false,
                normalize: Some(true),
                by: StudioCaller::User,
            })
            .unwrap(),
            &format!("SoundboardImportClip {label}"),
        );
        assert_refused(
            mcp.call(&Request::SoundboardConfigurePad {
                bank_id: "default".into(),
                pad_id: "bad".into(),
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
                send_to_virtual_source: None,
                cue_only: None,
                audio_path: Some(path),
                link_only: false,
                by: StudioCaller::User,
            })
            .unwrap(),
            &format!("SoundboardConfigurePad {label}"),
        );
    }

    // Oversized gain_db on new pad with valid audio_path is refused cleanly without saving pad.
    assert_refused(
        mcp.call(&Request::SoundboardConfigurePad {
            bank_id: "default".into(),
            pad_id: "too-loud".into(),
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
            audio_path: Some(visible_wav),
            link_only: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        "SoundboardConfigurePad oversized gain_db",
    );

    assert_refused(
        mcp.call(&Request::StudioLoadScript {
            text: None,
            path: Some(escape_script),
            one_line_per_row: false,
            by: StudioCaller::User,
        })
        .unwrap(),
        "StudioLoadScript symlink escape",
    );
}
