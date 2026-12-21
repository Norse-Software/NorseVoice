use nv_dsp::{
    LoudnessTarget as DspTarget, Preset as DspPreset, Scale as DspScale, Slot as DspSlot,
    StageId as DspStage, Unit as DspUnit, all_params,
};
use nv_ipc::{
    AudioStatus, AutoPauseConfig, AutoPauseNote, BluetoothProfile, Client, Event,
    ExportConflictPolicy, ExportFileOutcome, ExportFormatSpec, ExportFrameRange, ExportJobState,
    ExportJobStatus, ExportLoudnessReport, ExportPresetSummary, ExportStage, ExportTrackSelection,
    ExportWhat, LineTake, LineTakesGroup, LoopbackResult, LoopbackState, MeterPoint,
    MixerChannelMeters, MixerChannelState, MixerGainReduction, MixerParam, MixerParamValue,
    MixerScale, MixerSlot, MixerStage, MixerState, MixerUnit, MonitorMode, MonitorStatus,
    OutputInfo, OutputKind, PauseOrigin, PendingAction, PendingConfirmation, PendingState,
    PlaybackState, PlaybackStatus, PrompterMode, PrompterState, Request, Response, ResumeMode,
    SoundboardActivePad, SoundboardBank, SoundboardClipRef, SoundboardClipStorage,
    SoundboardLoudness, SoundboardLoudnessBasis, SoundboardPad, SoundboardPadTint,
    SoundboardPlayMode, SoundboardStatus, StudioAnalysisJobState, StudioAnalysisJobStatus,
    StudioAnalysisKind, StudioAnalysisResult, StudioCaller, StudioCut, StudioEarlySpeech,
    StudioEditApplied, StudioEditOp, StudioEditState, StudioEditStep, StudioFinding, StudioGain,
    StudioLoudnessStats, StudioLoudnessTarget, StudioMarker, StudioMarkerKind, StudioNewMarker,
    StudioPart, StudioPause, StudioRoomToneInfo, StudioScript, StudioScriptLine,
    StudioScriptSection, StudioScriptSegment, StudioSilenceEntry, StudioSilenceFill, StudioStatus,
    StudioTakeDetail, StudioTakeState, StudioTakeSummary, StudioTargetCheck, StudioTargetCheckItem,
    StudioTrackInfo, StudioTrackShift, StudioTransportState, TransmitterState, VERSION,
    VoicePresetSummary, WaveformBin, recv, send,
};
use std::io::{self, BufReader};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

fn round_trip_request(req: &Request, expected_op: &str) {
    let mut buf = Vec::new();
    send(&mut buf, req).unwrap();
    assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
    let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(val["op"].as_str(), Some(expected_op), "wire: {val}");
    let back: Request = recv(&mut &buf[..]).unwrap().unwrap();
    assert_eq!(&back, req);
}

fn round_trip_response(resp: &Response, expected_ok: &str) {
    let mut buf = Vec::new();
    send(&mut buf, resp).unwrap();
    assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
    let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(val["ok"].as_str(), Some(expected_ok), "wire: {val}");
    let back: Response = recv(&mut &buf[..]).unwrap().unwrap();
    assert_eq!(&back, resp);
}

fn round_trip_event(ev: &Event, expected_event: &str) {
    let mut buf = Vec::new();
    send(&mut buf, ev).unwrap();
    assert_eq!(buf.iter().filter(|b| **b == b'\n').count(), 1);
    let val: serde_json::Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(val["event"].as_str(), Some(expected_event), "wire: {val}");
    let back: Event = recv(&mut &buf[..]).unwrap().unwrap();
    assert_eq!(&back, ev);
}

fn sample_pending(id: &str, action: PendingAction, state: PendingState) -> PendingConfirmation {
    PendingConfirmation {
        id: id.into(),
        action,
        requested_by: StudioCaller::Agent,
        client: "mcp".into(),
        summary: "The assistant asks to start recording \"Episode 13\".".into(),
        created_at: "2026-12-13T09:15:00".into(),
        expires_in_secs: Some(60),
        state,
    }
}

fn sample_status() -> StudioStatus {
    StudioStatus {
        state: StudioTransportState::Paused,
        take_id: Some("2026-12-13_09-15-00_episode-13".into()),
        take_name: Some("Episode 13".into()),
        take_dir: Some(PathBuf::from("recordings/episode-13")),
        rate: 48_000,
        position_frames: 48_000 * 120,
        position_secs: 120.0,
        paused_secs: Some(15),
        paused_by: Some(PauseOrigin::Assistant),
        stopped_by: Some(PauseOrigin::You),
        count_in_left_secs: Some(2.5),
        auto_pause: Some(AutoPauseNote {
            reason: "transmitter_dropout".into(),
            message: "TX1 dropped out at 00:02:00. Press P to resume.".into(),
        }),
        pause_count: 1,
        disk_free_bytes: Some(100_000_000_000),
        disk_left_secs: Some(280_000),
        sound_lost_secs: Some(1.5),
        sources: vec!["usb-3-2".into(), "pw:alsa_input.usb-mic".into()],
        transmitters: vec![
            TransmitterState {
                id: "tx1".into(),
                connected: true,
                battery_pct: Some(85),
                muted: None,
            },
            TransmitterState {
                id: "tx2".into(),
                connected: false,
                battery_pct: None,
                muted: None,
            },
        ],
        lufs_m: Some(-18.2),
        lufs_s: Some(-17.9),
        lufs_i: Some(-18.4),
        auto_pause_config: AutoPauseConfig {
            tx_dropout: true,
            silence_secs: Some(30),
            script_end: true,
        },
        allow_agent_mixer_during_recording: false,
        pending: vec![sample_pending(
            "p-1",
            PendingAction::ResumeRecording {
                mode: ResumeMode::PickUp,
                pick_up_from: Some(48_000 * 115),
                preroll_secs: 2.5,
            },
            PendingState::Pending,
        )],
        last_trashed_take: Some(nv_ipc::TrashedTakeSummary {
            id: "2026-12-13_09-00-00_old".into(),
            name: "Old take".into(),
            trash_path: PathBuf::from("/tmp/Trash/files/2026-12-13_09-00-00_old"),
            trash_entry: "2026-12-13_09-00-00_old".into(),
            deleted_at: "2026-12-14T12:00:00".into(),
        }),
    }
}

fn sample_take_summary() -> StudioTakeSummary {
    StudioTakeSummary {
        id: "2026-12-13_09-15-00_episode-13".into(),
        name: "Episode 13".into(),
        path: PathBuf::from("recordings/episode-13"),
        started_iso: "2026-12-13T09:15:00".into(),
        stopped_iso: Some("2026-12-13T09:20:00".into()),
        rate: 48_000,
        frames: 48_000 * 300,
        duration_secs: 300.0,
        edited_frames: 48_000 * 280,
        edited_duration_secs: 280.0,
        channels: 2,
        tracks: vec![StudioTrackInfo {
            name: "PodMic USB".into(),
            file: "podmic.wav".into(),
            channels: 1,
            sample_format: "i24".into(),
            frames: 48_000 * 300,
            size_bytes: 43_200_044,
            exists: true,
        }],
        state: StudioTakeState::Complete,
        size_bytes: 86_400_500,
        marker_count: 3,
        pause_count: 1,
        has_edits: true,
        edits_version: Some(4),
    }
}

fn sample_edit_state() -> StudioEditState {
    StudioEditState {
        version: 4,
        edited_frames: 48_000 * 280,
        cuts: vec![StudioCut {
            id: "c1".into(),
            from: 48_000 * 10,
            to: 48_000 * 30,
            why: "retake".into(),
            by: StudioCaller::User,
            step: 1,
        }],
        silences: vec![StudioSilenceEntry {
            id: "s1".into(),
            track: "PodMic USB".into(),
            from: 48_000 * 40,
            to: 48_000 * 42,
            fill: StudioSilenceFill::RoomTone,
        }],
        shifts: vec![StudioTrackShift {
            track: "TX1".into(),
            samples: -128,
        }],
        parts: vec![
            StudioPart {
                at: 0,
                name: "Intro".into(),
                plays_at: None,
            },
            StudioPart {
                at: 48_000 * 60,
                name: "Main".into(),
                plays_at: None,
            },
        ],
        gains: vec![StudioGain {
            id: "g1".into(),
            track: None,
            from_frame: 48_000 * 50,
            to_frame: 48_000 * 51,
            gain_db: -10.0,
            fade_ms: 20,
            why: "breath".into(),
        }],
    }
}

fn map_stage(s: DspStage) -> MixerStage {
    match s {
        DspStage::Trim => MixerStage::Trim,
        DspStage::HighPass => MixerStage::HighPass,
        DspStage::PopGuard => MixerStage::PopGuard,
        DspStage::NoiseReduction => MixerStage::NoiseReduction,
        DspStage::Gate => MixerStage::Gate,
        DspStage::Compressor => MixerStage::Compressor,
        DspStage::DeEsser => MixerStage::DeEsser,
        DspStage::VoiceEq => MixerStage::VoiceEq,
        DspStage::Body => MixerStage::Body,
        DspStage::Shine => MixerStage::Shine,
        DspStage::MixLimiter => MixerStage::MixLimiter,
    }
}

fn map_unit(u: DspUnit) -> MixerUnit {
    match u {
        DspUnit::Db => MixerUnit::Db,
        DspUnit::Dbfs => MixerUnit::Dbfs,
        DspUnit::Hz => MixerUnit::Hz,
        DspUnit::Ms => MixerUnit::Ms,
        DspUnit::Percent => MixerUnit::Percent,
        DspUnit::Ratio => MixerUnit::Ratio,
        DspUnit::Q => MixerUnit::Q,
        DspUnit::DbPerOctave => MixerUnit::DbPerOctave,
        DspUnit::Switch => MixerUnit::Switch,
    }
}

fn map_scale(s: DspScale) -> MixerScale {
    match s {
        DspScale::Linear => MixerScale::Linear,
        DspScale::Log => MixerScale::Log,
    }
}

fn map_target(t: DspTarget) -> StudioLoudnessTarget {
    match t {
        DspTarget::FollowExport => StudioLoudnessTarget::FollowExport,
        DspTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        } => StudioLoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        },
        DspTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        } => StudioLoudnessTarget::Rms {
            rms_db,
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
        },
    }
}

#[test]
fn protocol_version_is_4() {
    assert_eq!(VERSION, 4);
}

#[test]
fn all_studio_requests_round_trip() {
    let requests = [
        (Request::StudioStatus, "studio-status"),
        (
            Request::StudioStart {
                name: Some("Episode 13".into()),
                sources: vec!["usb-3-2".into()],
                count_in_secs: Some(3.0),
                by: StudioCaller::User,
                confirm_token: Some("tok-1".into()),
            },
            "studio-start",
        ),
        (
            Request::StudioRequestStart {
                name: Some("Episode 13".into()),
                sources: vec!["pw:alsa_input.usb-mic".into()],
                count_in_secs: None,
            },
            "studio-request-start",
        ),
        (
            Request::StudioPause {
                by: StudioCaller::Agent,
                reason: Some("silence".into()),
            },
            "studio-pause",
        ),
        (
            Request::StudioResume {
                mode: ResumeMode::PickUp,
                pick_up_from: Some(96_000),
                preroll_secs: 3.0,
                by: StudioCaller::User,
                confirm_token: Some("tok-2".into()),
            },
            "studio-resume",
        ),
        (
            Request::StudioRequestResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
            },
            "studio-request-resume",
        ),
        (
            Request::StudioStop {
                by: StudioCaller::Agent,
            },
            "studio-stop",
        ),
        (
            Request::StudioContinueTake {
                take: "take-1".into(),
                allow_edited: true,
                by: StudioCaller::User,
                confirm_token: None,
            },
            "studio-continue-take",
        ),
        (
            Request::StudioRequestContinueTake {
                take: "take-1".into(),
                allow_edited: false,
            },
            "studio-request-continue-take",
        ),
        (
            Request::StudioRecordMarker {
                label: Some("Retake this".into()),
                kind: StudioMarkerKind::Mistake,
                by: StudioCaller::User,
            },
            "studio-record-marker",
        ),
        (
            Request::StudioSetAutoPause {
                config: AutoPauseConfig {
                    tx_dropout: true,
                    silence_secs: Some(45),
                    script_end: true,
                },
            },
            "studio-set-auto-pause",
        ),
        (Request::StudioListTakes, "studio-list-takes"),
        (
            Request::StudioGetTake {
                take: "take-1".into(),
            },
            "studio-get-take",
        ),
        (
            Request::StudioRecoverTake {
                take: "take-1".into(),
            },
            "studio-recover-take",
        ),
        (
            Request::StudioTrashTake {
                take: "take-1".into(),
                permanent: false,
            },
            "studio-trash-take",
        ),
        (
            Request::StudioTrashTake {
                take: "take-1".into(),
                permanent: true,
            },
            "studio-trash-take",
        ),
        (
            Request::StudioRestoreTake {
                take: "take-1".into(),
                trash_entry: Some("take-1.2".into()),
            },
            "studio-restore-take",
        ),
        (
            Request::StudioGetWaveform {
                take: "take-1".into(),
                track: "TX1".into(),
                from_frame: 0,
                to_frame: 480_000,
                points: 1000,
            },
            "studio-get-waveform",
        ),
        (
            Request::StudioAddTakeMarker {
                take: "take-1".into(),
                at_frame: 24_000,
                label: Some("Click".into()),
                kind: StudioMarkerKind::User,
                by: StudioCaller::Agent,
            },
            "studio-add-take-marker",
        ),
        (
            Request::StudioRemoveTakeMarker {
                take: "take-1".into(),
                id: "m1".into(),
                by: StudioCaller::Agent,
            },
            "studio-remove-take-marker",
        ),
        (Request::StudioPendingList, "studio-pending-list"),
        (
            Request::StudioConfirmPending {
                id: "p-1".into(),
                confirm_token: Some("tok-3".into()),
            },
            "studio-confirm-pending",
        ),
        (
            Request::StudioRejectPending {
                id: "p-1".into(),
                reason: Some("Not ready yet".into()),
            },
            "studio-reject-pending",
        ),
        (
            Request::StudioEditApply {
                take: "take-1".into(),
                ops: vec![
                    StudioEditOp::Cut {
                        from: 1000,
                        to: 2000,
                        why: "silence-agent".into(),
                    },
                    StudioEditOp::Restore { id: "c1".into() },
                    StudioEditOp::RestoreRange {
                        from: 3000,
                        to: 4000,
                    },
                    StudioEditOp::Split {
                        at: 48_000,
                        name: "Part 2".into(),
                    },
                    StudioEditOp::RemovePart { at: 96_000 },
                    StudioEditOp::RenamePart {
                        at: 0,
                        name: "Intro".into(),
                    },
                    StudioEditOp::Silence {
                        track: "TX1".into(),
                        from: 5000,
                        to: 6000,
                        fill: StudioSilenceFill::RoomTone,
                    },
                    StudioEditOp::RemoveSilence { id: "s1".into() },
                    StudioEditOp::Shift {
                        track: "TX2".into(),
                        samples: -64,
                    },
                ],
                by: StudioCaller::Agent,
                label: "Clean up batch".into(),
                expect_version: Some(4),
            },
            "studio-edit-apply",
        ),
        (
            Request::StudioEditUndo {
                take: "take-1".into(),
                by: Some(StudioCaller::Agent),
                expect_version: Some(5),
            },
            "studio-edit-undo",
        ),
        (
            Request::StudioEditRedo {
                take: "take-1".into(),
                expect_version: None,
            },
            "studio-edit-redo",
        ),
        (
            Request::StudioEditHistory {
                take: "take-1".into(),
            },
            "studio-edit-history",
        ),
        (
            Request::StudioEditRevertAgentSince {
                take: "take-1".into(),
                since_step: 3,
                expect_version: Some(7),
            },
            "studio-edit-revert-agent-since",
        ),
        (Request::StudioMixerGet, "studio-mixer-get"),
        (
            Request::StudioMixerMeters { seconds: Some(5) },
            "studio-mixer-meters",
        ),
        (
            Request::StudioMixerSet {
                channel: "usb-3-2".into(),
                param: "voice-eq.presence".into(),
                value: 2.0,
                by: StudioCaller::Agent,
            },
            "studio-mixer-set",
        ),
        (
            Request::StudioMixerSetStage {
                channel: "usb-3-2".into(),
                stage: MixerStage::DeEsser,
                enabled: true,
                by: StudioCaller::User,
            },
            "studio-mixer-set-stage",
        ),
        (
            Request::StudioMixerSetControl {
                channel: "usb-3-2".into(),
                fader_db: Some(-1.5),
                pan: Some(0.0),
                mute: Some(false),
                solo: Some(true),
                by: StudioCaller::User,
            },
            "studio-mixer-set-control",
        ),
        (
            Request::StudioMixerSelectAb {
                channel: "usb-3-2".into(),
                slot: MixerSlot::B,
                by: StudioCaller::User,
            },
            "studio-mixer-select-ab",
        ),
        (
            Request::StudioMixerUndo {
                by: Some(StudioCaller::Agent),
            },
            "studio-mixer-undo",
        ),
        (Request::StudioMixerRedo, "studio-mixer-redo"),
        (
            Request::StudioSetAgentMixerInRecording { allow: true },
            "studio-set-agent-mixer-in-recording",
        ),
        (Request::StudioVoicePresets, "studio-voice-presets"),
        (
            Request::StudioApplyVoicePreset {
                channel: "usb-3-2".into(),
                preset: "youtube-narration".into(),
                by: StudioCaller::Agent,
            },
            "studio-apply-voice-preset",
        ),
        (
            Request::StudioSaveVoicePreset {
                channel: "usb-3-2".into(),
                name: "My Voice".into(),
                create_only: true,
                by: StudioCaller::Agent,
                values: None,
            },
            "studio-save-voice-preset",
        ),
        (
            Request::StudioSaveVoicePreset {
                channel: "".into(),
                name: "Explicit Voice".into(),
                create_only: true,
                by: StudioCaller::User,
                values: Some(vec![MixerParamValue {
                    id: "voice-eq.presence".into(),
                    value: 2.5,
                }]),
            },
            "studio-save-voice-preset",
        ),
        (
            Request::StudioRestoreVoicePreset {
                id: "my-voice".into(),
            },
            "studio-restore-voice-preset",
        ),
        (
            Request::StudioMixerCompare {
                channel: "usb-3-2".into(),
                on: true,
            },
            "studio-mixer-compare",
        ),
        (
            Request::StudioMixerListen {
                channel: "usb-3-2".into(),
                stage: Some(MixerStage::Gate),
            },
            "studio-mixer-listen",
        ),
        (
            Request::StudioMixerCopyAb {
                channel: "usb-3-2".into(),
                from: MixerSlot::A,
                by: StudioCaller::User,
            },
            "studio-mixer-copy-ab",
        ),
        (
            Request::StudioScrub {
                take: "take-1".into(),
                frame: 24_000,
                speed: -1.5,
            },
            "studio-scrub",
        ),
        (
            Request::StudioRenameVoicePreset {
                id: "my-voice".into(),
                name: "Main Narration".into(),
            },
            "studio-rename-voice-preset",
        ),
        (
            Request::StudioDeleteVoicePreset {
                id: "my-voice".into(),
            },
            "studio-delete-voice-preset",
        ),
        (Request::StudioExportPresets, "studio-export-presets"),
        (
            Request::StudioExportStart {
                take: "take-1".into(),
                preset: Some("youtube-voice".into()),
                format: Some(ExportFormatSpec::Wav { bits: 24 }),
                what: ExportWhat::Parts,
                target_dir: Some(PathBuf::from("Export")),
                edited: true,
                by: StudioCaller::Agent,
                base_name: Some("episode-13".into()),
                conflict: Some(ExportConflictPolicy::KeepBoth),
                tracks: Some(ExportTrackSelection::Mix),
                range: Some(ExportFrameRange {
                    from_frame: 0,
                    to_frame: 48_000,
                }),
                split_at_pauses: true,
                loudness_override: Some(StudioLoudnessTarget::FollowExport),
                chapter_timestamps: true,
                enhanced: false,
            },
            "studio-export-start",
        ),
        (
            Request::StudioExportStatus {
                job_id: "job-1".into(),
            },
            "studio-export-status",
        ),
        (
            Request::StudioExportCancel {
                job_id: "job-1".into(),
            },
            "studio-export-cancel",
        ),
        (Request::StudioExportKnownDirs, "studio-export-known-dirs"),
        (
            Request::StudioExportAllowDir {
                dir: PathBuf::from("exports"),
            },
            "studio-export-allow-dir",
        ),
        (
            Request::StudioLoadScript {
                text: Some("# Intro\nHello world.".into()),
                path: None,
                one_line_per_row: false,
                by: StudioCaller::Agent,
            },
            "studio-load-script",
        ),
        (Request::StudioGetScript, "studio-get-script"),
        (Request::StudioPrompterStatus, "studio-prompter-status"),
        (
            Request::StudioPrompterSet {
                mode: Some(PrompterMode::FollowVoice),
                wpm: Some(155),
                line: Some(2),
                visible: Some(true),
                missing_only: Some(true),
                take: Some("take-1".into()),
                by: StudioCaller::Agent,
            },
            "studio-prompter-set",
        ),
        (
            Request::StudioNextLine {
                by: StudioCaller::User,
            },
            "studio-next-line",
        ),
        (
            Request::StudioRetakeLine {
                by: StudioCaller::User,
            },
            "studio-retake-line",
        ),
        (
            Request::StudioListLineTakes {
                take: "take-1".into(),
            },
            "studio-list-line-takes",
        ),
        (
            Request::StudioSelectLineTake {
                take: "take-1".into(),
                line: "L-000000000001".into(),
                take_no: 2,
                by: StudioCaller::Agent,
                expect_version: Some(4),
            },
            "studio-select-line-take",
        ),
        (
            Request::StudioAnalyse {
                take: "take-1".into(),
                kind: StudioAnalysisKind::TightenPauses {
                    longer_than_s: 0.7,
                    to_s: 0.4,
                    keep_breaths: true,
                    preview: false,
                },
                by: StudioCaller::Agent,
                expect_version: Some(4),
            },
            "studio-analyse",
        ),
    ];

    for (req, tag) in &requests {
        round_trip_request(req, tag);
    }
}

#[test]
fn all_studio_responses_and_events_round_trip() {
    let status = sample_status();
    let take_summary = sample_take_summary();
    let edit_state = sample_edit_state();
    let marker = StudioMarker {
        id: "m1".into(),
        frame: 12_000,
        kind: StudioMarkerKind::User,
        label: "Check".into(),
        by: Some(StudioCaller::User),
    };
    let applied = StudioEditApplied {
        version: 5,
        step: 2,
        by: StudioCaller::Agent,
        label: "Tighten pauses".into(),
        edited_frames: 48_000 * 275,
    };
    let pending = sample_pending(
        "p-1",
        PendingAction::StartRecording {
            name: Some("Episode 13".into()),
            sources: vec!["usb-3-2".into()],
            count_in_secs: Some(3.0),
        },
        PendingState::Pending,
    );
    let step = StudioEditStep {
        id: 2,
        by: StudioCaller::Agent,
        label: "Tighten pauses".into(),
        time: "2026-12-13T09:22:00".into(),
        change_count: 3,
        tool: Some("tighten-pauses".into()),
        reverted: false,
    };
    let mixer_state = MixerState {
        channels: vec![MixerChannelState {
            one_voice: false,
            channel: "usb-3-2".into(),
            label: "PodMic USB".into(),
            slot: MixerSlot::A,
            preset: Some("youtube-narration".into()),
            preset_edited: false,
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            software_processing_allowed: false,
            latency_ms: 0.0,
            compare: true,
            listen_stage: Some(MixerStage::Compressor),
            params: vec![],
        }],
        mix_params: vec![],
        mix_fader_db: 0.0,
        allow_agent_during_recording: false,
        can_undo: true,
        can_redo: false,
        cpu_pct: Some(12.5),
    };
    let voice_preset = VoicePresetSummary {
        id: "youtube-narration".into(),
        name: "YouTube narration".into(),
        style: "In the style of the narrator of a video".into(),
        builtin: true,
        target: StudioLoudnessTarget::Lufs {
            integrated_lufs: -16.0,
            mono_lufs: None,
            tolerance_lu: 1.0,
            true_peak_max_db: -1.0,
        },
        params: vec![MixerParamValue {
            id: "voice-eq.presence".into(),
            value: 2.0,
        }],
    };
    let job = ExportJobStatus {
        job_id: "job-1".into(),
        take: "take-1".into(),
        preset: Some("youtube-voice".into()),
        format: Some(ExportFormatSpec::Mp3 { kbps: 192 }),
        what: ExportWhat::Parts,
        target_dir: PathBuf::from("Export"),
        edited: true,
        state: ExportJobState::Done,
        stage: Some(ExportStage::Finishing),
        fraction: 1.0,
        files_planned: vec![PathBuf::from("Export/01-intro.mp3")],
        files: vec![ExportFileOutcome {
            path: PathBuf::from("Export/01-intro.mp3"),
            part_name: Some("Intro".into()),
            bytes: 1_234_567,
            sample_rate: 48_000,
            channels: 1,
            frames: 48_000 * 60,
            loudness: Some(ExportLoudnessReport {
                measured_lufs: -19.5,
                measured_true_peak_dbtp: -3.2,
                target_lufs: -16.0,
                ceiling_dbtp: -1.0,
                change_db: 3.5,
                limited: false,
                result_lufs: -16.1,
                result_true_peak_dbtp: -1.2,
                meets_target: true,
            }),
        }],
        chapter_timestamps_file: None,
        error: None,
    };
    let script = StudioScript {
        title: Some("Episode 13".into()),
        path: Some(PathBuf::from("scripts/ep13.md")),
        sections: vec![StudioScriptSection {
            index: 0,
            level: 1,
            title: "Intro".into(),
            first_line: Some(0),
        }],
        lines: vec![StudioScriptLine {
            id: "L-000000000001".into(),
            index: 0,
            section_index: Some(0),
            section: Some("Intro".into()),
            speaker: None,
            text: "Hello world.".into(),
            word_count: 2,
            notes: vec!["smile".into()],
            has_manual_pause: false,
            segments: vec![
                StudioScriptSegment::Text {
                    text: "Hello ".into(),
                },
                StudioScriptSegment::Emphasis {
                    text: "world".into(),
                },
                StudioScriptSegment::BreathPause,
            ],
        }],
        total_words: 2,
        estimated_secs: 0.8,
    };
    let prompter = PrompterState {
        loaded: true,
        mode: PrompterMode::FollowVoice,
        wpm: 150,
        learned_wpm: Some(148),
        line_index: 0,
        line_id: Some("L-000000000001".into()),
        word_index: 1,
        current_take_no: 2,
        waiting_for_manual_pause: false,
        voice_active: true,
        follow_state: nv_ipc::FollowState::Following,
        follow_on_cpu: true,
        visible: true,
        missing_only: false,
        retake_chapter: None,
    };
    let line_takes = vec![LineTakesGroup {
        line_id: "L-000000000001".into(),
        line_index: 0,
        text: "Hello world.".into(),
        takes: vec![
            LineTake {
                take_no: 1,
                from_frame: 0,
                to_frame: 48_000,
                duration_secs: 1.0,
                chosen: false,
            },
            LineTake {
                take_no: 2,
                from_frame: 50_000,
                to_frame: 98_000,
                duration_secs: 1.0,
                chosen: true,
            },
        ],
    }];

    let responses = [
        (
            Response::StudioStatus {
                status: status.clone(),
            },
            "studio-status",
        ),
        (
            Response::StudioTransport {
                status: status.clone(),
            },
            "studio-transport",
        ),
        (
            Response::StudioPending {
                pending: pending.clone(),
            },
            "studio-pending",
        ),
        (
            Response::StudioPendingList {
                pending: vec![pending.clone()],
            },
            "studio-pending-list",
        ),
        (
            Response::StudioPendingResolved {
                pending: PendingConfirmation {
                    state: PendingState::Confirmed,
                    ..pending.clone()
                },
                status: Some(status.clone()),
            },
            "studio-pending-resolved",
        ),
        (
            Response::StudioMarkerAdded {
                marker: marker.clone(),
            },
            "studio-marker-added",
        ),
        (
            Response::StudioTakes {
                takes: vec![take_summary.clone()],
            },
            "studio-takes",
        ),
        (
            Response::StudioTake {
                take: StudioTakeDetail {
                    summary: take_summary.clone(),
                    markers: vec![marker.clone()],
                    pauses: vec![StudioPause {
                        at_frame: 48_000,
                        wall_start: "2026-12-13T09:16:00".into(),
                        wall_end: Some("2026-12-13T09:16:15".into()),
                        seconds: Some(15),
                        by: PauseOrigin::You,
                        reason: "user".into(),
                    }],
                    edits: edit_state.clone(),
                    script_parts: Vec::new(),
                    line_takes: line_takes.clone(),
                    room_tone: Some(StudioRoomToneInfo {
                        captured: true,
                        from_frame: Some(48_000),
                        level_db: Some(-58.5),
                        filled_spans: 2,
                    }),
                    early_speech: Some(StudioEarlySpeech {
                        cut_id: "c1".into(),
                        from: 0,
                        to: 144_000,
                        speech_from: 96_000,
                        track: "PodMic USB".into(),
                    }),
                },
            },
            "studio-take",
        ),
        (
            Response::StudioTakeRemoved {
                take: "take-1".into(),
                trash_path: Some(PathBuf::from("/tmp/Trash/files/take-1")),
                trash_entry: Some("take-1".into()),
                permanent: false,
            },
            "studio-take-removed",
        ),
        (
            Response::StudioTrashUnavailable {
                take: "take-1".into(),
                reason: "Trash directory is read-only.".into(),
            },
            "studio-trash-unavailable",
        ),
        (
            Response::StudioWaveform {
                take: "take-1".into(),
                track: "TX1".into(),
                from_frame: 0,
                to_frame: 48_000,
                bins: vec![WaveformBin {
                    min: -0.5,
                    max: 0.6,
                    rms: 0.2,
                }],
            },
            "studio-waveform",
        ),
        (
            Response::StudioEditApplied {
                take: "take-1".into(),
                applied: applied.clone(),
            },
            "studio-edit-applied",
        ),
        (
            Response::StudioEditHistory {
                take: "take-1".into(),
                version: 5,
                cursor: 1,
                steps: vec![step.clone()],
                state: edit_state,
            },
            "studio-edit-history",
        ),
        (
            Response::StudioMixerState {
                state: mixer_state.clone(),
            },
            "studio-mixer-state",
        ),
        (
            Response::StudioMixerMeters {
                channels: vec![MixerChannelMeters {
                    channel: "usb-3-2".into(),
                    peak_db: -6.0,
                    rms_db: -18.0,
                    lufs_m: Some(-16.5),
                    lufs_s: Some(-17.0),
                    lufs_i: Some(-17.5),
                    noise_floor_db: Some(-64.0),
                    voice_activity_pct: Some(72.0),
                    reduction: MixerGainReduction {
                        pop_guard_db: 0.0,
                        gate_db: -2.0,
                        compressor_db: -3.5,
                        de_esser_db: -1.5,
                        mix_limiter_db: -1.8,
                    },
                }],
            },
            "studio-mixer-meters",
        ),
        (
            Response::StudioMixerParamSet {
                channel: "usb-3-2".into(),
                param: "voice-eq.presence".into(),
                value: 2.0,
                step_id: Some(9),
            },
            "studio-mixer-param-set",
        ),
        (
            Response::StudioMixerAbChanged {
                channel: "usb-3-2".into(),
                slot: MixerSlot::B,
            },
            "studio-mixer-ab-changed",
        ),
        (
            Response::StudioVoicePresets {
                presets: vec![voice_preset.clone()],
            },
            "studio-voice-presets",
        ),
        (
            Response::StudioVoicePresetSaved {
                preset: voice_preset,
            },
            "studio-voice-preset-saved",
        ),
        (
            Response::StudioVoicePresetDeleted {
                id: "custom-1".into(),
            },
            "studio-voice-preset-deleted",
        ),
        (
            Response::StudioExportPresets {
                presets: vec![ExportPresetSummary {
                    id: "youtube-voice".into(),
                    name: "YouTube voice (video editor)".into(),
                    format: "WAV".into(),
                    extension: "wav".into(),
                    lossy: false,
                    needs_ffmpeg: false,
                    available: true,
                    per_track: false,
                    target_lufs_stereo: Some(-16.0),
                    target_lufs_mono: Some(-16.0),
                    ceiling_dbtp: Some(-1.0),
                    settings_summary: vec![("Format".into(), "WAV 24-bit".into())],
                }],
            },
            "studio-export-presets",
        ),
        (
            Response::StudioExportJob { job: job.clone() },
            "studio-export-job",
        ),
        (
            Response::StudioExportDirs {
                dirs: vec![PathBuf::from("Export")],
            },
            "studio-export-dirs",
        ),
        (
            Response::StudioScript {
                script: Some(script.clone()),
                prompter: prompter.clone(),
            },
            "studio-script",
        ),
        (
            Response::StudioPrompter {
                state: prompter.clone(),
            },
            "studio-prompter",
        ),
        (
            Response::StudioLineTakes {
                take: "take-1".into(),
                lines: line_takes,
            },
            "studio-line-takes",
        ),
        (
            Response::StudioAnalysis {
                result: StudioAnalysisResult {
                    take: "take-1".into(),
                    findings: vec![StudioFinding {
                        id: "f1".into(),
                        from_frame: 1000,
                        to_frame: 5000,
                        strength_db: Some(-4.5),
                        detail: "breath".into(),
                    }],
                    loudness: Some(StudioLoudnessStats {
                        lufs_i: -16.2,
                        lufs_s_max: -14.0,
                        lufs_m_max: -12.5,
                        lra: 4.5,
                        true_peak_dbtp: -1.3,
                        rms_db: -20.1,
                        noise_floor_db: -63.0,
                    }),
                    target_check: Some(StudioTargetCheck {
                        target: "acx".into(),
                        passed: true,
                        items: vec![StudioTargetCheckItem {
                            name: "RMS".into(),
                            passed: true,
                            measured: "-20.1 dB".into(),
                            target: "-23 to -18 dB".into(),
                        }],
                    }),
                    suggested_params: vec![MixerParamValue {
                        id: "voice-eq.warmth".into(),
                        value: 1.5,
                    }],
                    applied: Some(applied),
                },
            },
            "studio-analysis",
        ),
        (
            Response::StudioAnalysisJob {
                job_id: "ana-1".into(),
                fraction: 0.25,
            },
            "studio-analysis-job",
        ),
        (
            Response::StudioAnalysisStatus {
                status: Box::new(StudioAnalysisJobStatus {
                    job_id: "ana-1".into(),
                    take: "t1".into(),
                    state: StudioAnalysisJobState::Done,
                    fraction: 1.0,
                    result: Some(StudioAnalysisResult {
                        take: "t1".into(),
                        findings: Vec::new(),
                        loudness: None,
                        target_check: None,
                        suggested_params: Vec::new(),
                        applied: None,
                    }),
                    error: None,
                }),
            },
            "studio-analysis-status",
        ),
        (
            Response::StudioAnalysisStatus {
                status: Box::new(StudioAnalysisJobStatus {
                    job_id: "ana-2".into(),
                    take: "t1".into(),
                    state: StudioAnalysisJobState::Failed,
                    fraction: 0.4,
                    result: None,
                    error: Some("Could not read take".into()),
                }),
            },
            "studio-analysis-status",
        ),
    ];

    for (resp, tag) in &responses {
        round_trip_response(resp, tag);
    }

    let events = [
        (
            Event::StudioTransportChanged {
                status: Box::new(status),
            },
            "studio-transport-changed",
        ),
        (
            Event::StudioPendingChanged {
                pending: vec![pending.clone()],
            },
            "studio-pending-changed",
        ),
        (
            Event::StudioPendingResolved {
                pending: Box::new(pending),
            },
            "studio-pending-resolved",
        ),
        (
            Event::StudioTakeAdded {
                take: Box::new(take_summary.clone()),
            },
            "studio-take-added",
        ),
        (
            Event::StudioTakeChanged {
                take: Box::new(take_summary),
            },
            "studio-take-changed",
        ),
        (
            Event::StudioTakeRemoved {
                take: "take-1".into(),
            },
            "studio-take-removed",
        ),
        (
            Event::StudioMixerMeters {
                channels: vec![MixerChannelMeters {
                    channel: "usb-3-2".into(),
                    peak_db: -12.0,
                    rms_db: -18.5,
                    lufs_m: Some(-16.0),
                    lufs_s: Some(-16.5),
                    lufs_i: Some(-16.8),
                    noise_floor_db: Some(-62.0),
                    voice_activity_pct: Some(72.0),
                    reduction: MixerGainReduction::default(),
                }],
            },
            "studio-mixer-meters",
        ),
        (
            Event::StudioMarkerAdded {
                take: "take-1".into(),
                marker: Box::new(marker),
            },
            "studio-marker-added",
        ),
        (
            Event::StudioTakeEdited {
                take: "take-1".into(),
                version: 5,
                step: Box::new(step),
                edited_frames: 48_000 * 275,
            },
            "studio-take-edited",
        ),
        (
            Event::StudioMixerChanged {
                state: Box::new(mixer_state),
                by: None,
                step_id: None,
            },
            "studio-mixer-changed",
        ),
        (
            Event::StudioMixerParamChanged {
                channel: "usb-3-2".into(),
                param: "voice-eq.presence".into(),
                value: 2.0,
                by: Some(StudioCaller::Agent),
                step_id: Some(9),
            },
            "studio-mixer-param-changed",
        ),
        (
            Event::StudioPeaksGrew {
                take: "take-1".into(),
                frames: 96_000,
            },
            "studio-peaks-grew",
        ),
        (
            Event::StudioVoicePresetsChanged,
            "studio-voice-presets-changed",
        ),
        (
            Event::StudioExportProgress {
                job_id: "job-1".into(),
                stage: ExportStage::Encoding,
                fraction: 0.5,
            },
            "studio-export-progress",
        ),
        (
            Event::StudioExportDone { job: Box::new(job) },
            "studio-export-done",
        ),
        (
            Event::StudioScriptLoaded {
                script: Box::new(script),
            },
            "studio-script-loaded",
        ),
        (
            Event::StudioPrompterChanged {
                state: Box::new(prompter),
            },
            "studio-prompter-changed",
        ),
        (
            Event::StudioAnalysisProgress {
                job_id: "ana-1".into(),
                fraction: 0.5,
            },
            "studio-analysis-progress",
        ),
        (
            Event::StudioAnalysisDone {
                job_id: "ana-1".into(),
                take: "take-1".into(),
                result: None,
                error: None,
                cancelled: true,
            },
            "studio-analysis-done",
        ),
    ];

    for (ev, tag) in &events {
        round_trip_event(ev, tag);
    }
}

#[test]
fn nv_dsp_metadata_and_presets_align_with_ipc_types() {
    let mut channel_params = Vec::new();
    let mut mix_params = Vec::new();

    for info in all_params() {
        let stage = map_stage(info.stage);
        let unit = map_unit(info.unit);
        let scale = map_scale(info.scale);

        assert_eq!(
            serde_json::to_value(info.stage).unwrap(),
            serde_json::to_value(stage).unwrap()
        );
        assert_eq!(
            serde_json::to_value(info.unit).unwrap(),
            serde_json::to_value(unit).unwrap()
        );
        assert_eq!(
            serde_json::to_value(info.scale).unwrap(),
            serde_json::to_value(scale).unwrap()
        );

        let max_step = if info.stepped {
            None
        } else {
            let ten_pct = (info.max - info.min) * 0.1;
            Some(match info.unit {
                DspUnit::Db | DspUnit::Dbfs => ten_pct.min(6.0),
                _ => ten_pct,
            })
        };

        let param = MixerParam {
            id: info.id.into(),
            stage,
            key: info.key.into(),
            label: info.label.into(),
            unit,
            min: info.min,
            max: info.max,
            step: info.step,
            default: info.default,
            scale,
            stepped: info.stepped,
            simple: info.simple,
            value: info.default,
            writable: true,
            max_step_per_call: max_step,
        };

        if info.stage == DspStage::MixLimiter {
            mix_params.push(param);
        } else {
            channel_params.push(param);
        }
    }

    assert!(!channel_params.is_empty());
    assert_eq!(mix_params.len(), 3);

    let map_slot = |s: DspSlot| match s {
        DspSlot::A => MixerSlot::A,
        DspSlot::B => MixerSlot::B,
    };
    assert_eq!(serde_json::to_value(map_slot(DspSlot::A)).unwrap(), "a");
    assert_eq!(serde_json::to_value(map_slot(DspSlot::B)).unwrap(), "b");

    let state = MixerState {
        channels: vec![MixerChannelState {
            one_voice: false,
            channel: "pw:alsa_input.usb-mic".into(),
            label: "USB Mic".into(),
            slot: MixerSlot::A,
            preset: Some(DspPreset::PodcastHost.id().into()),
            preset_edited: false,
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            software_processing_allowed: true,
            latency_ms: 25.0,
            compare: false,
            listen_stage: None,
            params: channel_params,
        }],
        mix_params,
        mix_fader_db: 0.0,
        allow_agent_during_recording: false,
        can_undo: false,
        can_redo: false,
        cpu_pct: None,
    };

    let json = serde_json::to_string(&state).unwrap();
    let back: MixerState = serde_json::from_str(&json).unwrap();
    assert_eq!(back, state);

    for preset in DspPreset::ALL {
        let vp = preset.to_voice_preset();
        let ipc_target = map_target(vp.target);
        assert_eq!(
            serde_json::to_value(vp.target).unwrap(),
            serde_json::to_value(ipc_target).unwrap()
        );
    }
}

#[test]
fn defaults_aliases_and_error_handling() {
    // Caller aliases ("user"/"you", "agent"/"assistant") deserialize cleanly and serialize canonically.
    let u: StudioCaller = serde_json::from_str(r#""user""#).unwrap();
    assert_eq!(u, StudioCaller::User);
    assert_eq!(serde_json::to_string(&u).unwrap(), r#""you""#);

    let a: StudioCaller = serde_json::from_str(r#""agent""#).unwrap();
    assert_eq!(a, StudioCaller::Agent);
    assert_eq!(serde_json::to_string(&a).unwrap(), r#""assistant""#);

    // Optional fields default cleanly on minimal JSON payloads.
    let req: Request = serde_json::from_str(r#"{"op":"studio-export-start","take":"t1"}"#).unwrap();
    assert_eq!(
        req,
        Request::StudioExportStart {
            take: "t1".into(),
            preset: None,
            format: None,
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
        }
    );

    let pause_req: Request = serde_json::from_str(r#"{"op":"studio-pause"}"#).unwrap();
    assert_eq!(
        pause_req,
        Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        }
    );

    let status: StudioStatus = serde_json::from_str("{}").unwrap();
    assert_eq!(status, StudioStatus::default());

    // Malformed payloads or unknown tags return InvalidData, never panic.
    let err = recv::<Request>(&mut BufReader::new(&b"{\"op\":\"unknown-v99\"}\n"[..])).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let err = recv::<Response>(&mut BufReader::new(&b"{not json\n"[..])).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let err =
        recv::<Event>(&mut BufReader::new(&b"{\"event\":\"studio-status\"}\n"[..])).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn pending_actions_all_variants_round_trip() {
    let actions = [
        PendingAction::StartRecording {
            name: None,
            sources: vec![],
            count_in_secs: None,
        },
        PendingAction::ResumeRecording {
            mode: ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
        },
        PendingAction::ContinueTake {
            take: "t1".into(),
            allow_edited: true,
        },
        PendingAction::OverwriteVoicePreset {
            id: "my-voice".into(),
            name: "My Voice".into(),
        },
        PendingAction::TrashTake { take: "t1".into() },
    ];
    for action in actions {
        let p = sample_pending("p-x", action, PendingState::Rejected);
        let s = serde_json::to_string(&p).unwrap();
        let back: PendingConfirmation = serde_json::from_str(&s).unwrap();
        assert_eq!(back, p);
    }
}

#[test]
fn analysis_kinds_all_variants_round_trip() {
    let kinds = [
        StudioAnalysisKind::Silences {
            min_s: Some(0.5),
            threshold_db: Some(-48.0),
        },
        StudioAnalysisKind::TightenPauses {
            longer_than_s: 0.8,
            to_s: 0.4,
            keep_breaths: true,
            preview: true,
        },
        StudioAnalysisKind::Breaths {
            from: Some(0),
            to: Some(48_000),
        },
        StudioAnalysisKind::ReduceBreaths {
            db: -10.0,
            preview: false,
            skip_ids: vec!["breath-1".into()],
        },
        StudioAnalysisKind::Pops {
            from: None,
            to: None,
        },
        StudioAnalysisKind::FixPops {
            ids: Some(vec!["pop-1".into()]),
            preview: false,
        },
        StudioAnalysisKind::Clicks {
            from: None,
            to: None,
        },
        StudioAnalysisKind::RoomTone {
            capture_from: Some(48_000),
            on: true,
            capture_only: false,
        },
        StudioAnalysisKind::Loudness {
            from: None,
            to: None,
            edited: true,
        },
        StudioAnalysisKind::CheckTarget {
            target: "youtube-voice".into(),
            edited: true,
        },
        StudioAnalysisKind::MatchVoice {
            reference_take: "ref-1".into(),
        },
    ];
    for kind in kinds {
        round_trip_request(
            &Request::StudioAnalyse {
                take: "t1".into(),
                kind: kind.clone(),
                by: StudioCaller::Agent,
                expect_version: Some(1),
            },
            "studio-analyse",
        );
        round_trip_request(
            &Request::StudioAnalyseStart {
                take: "t1".into(),
                kind,
                by: StudioCaller::User,
            },
            "studio-analyse-start",
        );
    }
    round_trip_request(
        &Request::StudioAnalyseCancel {
            job_id: "ana-1".into(),
        },
        "studio-analyse-cancel",
    );
    round_trip_request(
        &Request::StudioAnalyseStatus {
            job_id: "ana-1".into(),
        },
        "studio-analyse-status",
    );
    round_trip_request(
        &Request::StudioPrevLine {
            by: StudioCaller::User,
        },
        "studio-prev-line",
    );
    round_trip_request(
        &Request::StudioAddTakeMarkers {
            take: "t1".into(),
            markers: vec![StudioNewMarker {
                at_frame: 24_000,
                label: "pop".into(),
                kind: StudioMarkerKind::User,
            }],
            label: Some("Assistant".into()),
            by: StudioCaller::Agent,
        },
        "studio-add-take-markers",
    );
    round_trip_request(
        &Request::StudioMixerSetMany {
            channel: "usb-3-2".into(),
            params: vec![MixerParamValue {
                id: "compressor.threshold_db".into(),
                value: -18.0,
            }],
            label: Some("Tighten".into()),
            by: StudioCaller::User,
        },
        "studio-mixer-set-many",
    );
}

#[test]
fn unix_socket_v4_studio_handshake_and_calls() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nv-ipc-v4-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = TempDir(dir.clone());
    let sock = dir.join("daemon.sock");

    let listener = UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        let hello: Request = recv(&mut r).unwrap().unwrap();
        assert_eq!(
            hello,
            Request::Hello {
                version: 4,
                client: "mcp".into()
            }
        );
        send(
            &mut w,
            &Response::Hello {
                version: 4,
                experimental: Default::default(),
            },
        )
        .unwrap();

        let req1: Request = recv(&mut r).unwrap().unwrap();
        assert!(matches!(req1, Request::StudioRequestStart { .. }));
        let pending = sample_pending(
            "p-99",
            PendingAction::StartRecording {
                name: Some("Ep 1".into()),
                sources: vec!["usb-3-2".into()],
                count_in_secs: None,
            },
            PendingState::Pending,
        );
        send(&mut w, &Response::StudioPending { pending }).unwrap();

        let req2: Request = recv(&mut r).unwrap().unwrap();
        assert_eq!(req2, Request::StudioStatus);
        send(
            &mut w,
            &Response::StudioStatus {
                status: sample_status(),
            },
        )
        .unwrap();
    });

    let mut client = Client::connect_to(&sock, "mcp").unwrap();
    let resp1 = client
        .call(&Request::StudioRequestStart {
            name: Some("Ep 1".into()),
            sources: vec!["usb-3-2".into()],
            count_in_secs: None,
        })
        .unwrap();
    assert!(matches!(resp1, Response::StudioPending { .. }));

    let resp2 = client.call(&Request::StudioStatus).unwrap();
    assert!(matches!(resp2, Response::StudioStatus { .. }));

    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn monitor_status_and_playback_state_events_and_audio_status_round_trip() {
    let monitor_bt = MonitorStatus {
        device: "sim-podmic-usb".into(),
        enabled: true,
        mode: MonitorMode::ProcessedLowLatency,
        level_db: -18.5,
        headphones_confirmed: true,
        feedback_tripped: false,
        latency_ms: Some(185.5),
        output: Some(OutputInfo {
            sink_name: Some("bluez_output.11_22_33.a2dp-sink".into()),
            description: Some("WH-1000XM5".into()),
            kind: OutputKind::Headphones,
            port_name: Some("headphone-output".into()),
            is_bluetooth: true,
            bluetooth_profile: Some(BluetoothProfile::A2dp),
            is_default: true,
            latency_ms: Some(180),
            warnings: vec!["Bluetooth output (A2DP) adds latency".into()],
        }),
        warnings: vec!["Bluetooth output (A2DP) adds latency".into()],
        blocked_reason: None,
        requested_quantum: Some(128),
        actual_quantum: Some(256),
        realtime_priority: Some(true),
        lower_delay_available: Some(true),
    };
    round_trip_event(
        &Event::MonitorStatus {
            status: Box::new(monitor_bt.clone()),
        },
        "monitor-status",
    );

    let monitor_blocked = MonitorStatus {
        device: "usb-3-2".into(),
        enabled: false,
        mode: MonitorMode::Direct,
        level_db: -20.0,
        headphones_confirmed: false,
        feedback_tripped: true,
        latency_ms: None,
        output: Some(OutputInfo {
            sink_name: Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into()),
            description: None,
            kind: OutputKind::Speaker,
            port_name: None,
            is_bluetooth: false,
            bluetooth_profile: None,
            is_default: false,
            latency_ms: None,
            warnings: vec!["Output appears to be speakers".into()],
        }),
        warnings: vec!["Listening stopped: feedback".into()],
        blocked_reason: Some("Confirm headphones first".into()),
        requested_quantum: Some(256),
        actual_quantum: None,
        realtime_priority: Some(false),
        lower_delay_available: Some(false),
    };
    round_trip_event(
        &Event::MonitorStatus {
            status: Box::new(monitor_blocked),
        },
        "monitor-status",
    );

    let playback_playing = PlaybackState {
        state: PlaybackStatus::Playing,
        dir: Some(PathBuf::from("recordings/episode-13")),
        frame: 48_000,
        total_frames: 240_000,
        rate: 48_000,
        range_from: Some(48_000),
        range_to: Some(240_000),
        raw: false,
        error: None,
        warnings: vec!["Bluetooth latency".into()],
    };
    round_trip_event(
        &Event::PlaybackState {
            state: Box::new(playback_playing.clone()),
        },
        "playback-state",
    );

    for status in [PlaybackStatus::Paused, PlaybackStatus::Stopped] {
        round_trip_event(
            &Event::PlaybackState {
                state: Box::new(PlaybackState {
                    state: status,
                    dir: None,
                    frame: 0,
                    total_frames: 0,
                    rate: 48_000,
                    range_from: None,
                    range_to: None,
                    raw: false,
                    error: (status == PlaybackStatus::Stopped).then(|| "Output closed".into()),
                    warnings: vec![],
                }),
            },
            "playback-state",
        );
    }

    // AudioStatus carries cached monitors & playback additively, while empty omits them.
    let minimal = AudioStatus {
        running: true,
        available: true,
        ..AudioStatus::default()
    };
    let wire_min = serde_json::to_string(&minimal).unwrap();
    assert!(!wire_min.contains("monitors"), "{wire_min}");
    assert!(!wire_min.contains("playback"), "{wire_min}");
    assert_eq!(
        serde_json::from_str::<AudioStatus>(&wire_min).unwrap(),
        minimal
    );

    let rich = AudioStatus {
        running: true,
        available: true,
        reason: None,
        backend: Some("fake".into()),
        pipewire_version: Some("1.0.0".into()),
        rate: Some(48_000),
        nodes: vec![],
        output: Some(OutputKind::Headphones),
        crashes: 0,
        monitors: vec![monitor_bt],
        playback: Some(Box::new(playback_playing)),
        loop_measure: true,
    };
    round_trip_response(
        &Response::AudioStatus {
            status: rich.clone(),
        },
        "audio-status",
    );
    round_trip_event(&Event::AudioChanged { status: rich }, "audio-changed");
}

#[test]
fn l3_loopback_requests_responses_and_events_round_trip() {
    round_trip_request(
        &Request::StudioMeasureLoopback {
            device: "sim-podmic-usb".into(),
            headphones_confirmed: true,
            sink: Some("alsa_output.test".into()),
        },
        "studio-measure-loopback",
    );
    round_trip_request(
        &Request::StudioMeasureLoopback {
            device: "pw:usb-mic".into(),
            headphones_confirmed: false,
            sink: None,
        },
        "studio-measure-loopback",
    );
    round_trip_request(&Request::StudioCancelLoopback, "studio-cancel-loopback");

    let lb_result = LoopbackResult {
        latency_samples: 937.25,
        latency_ms: 19.526,
        sample_rate: 48_000,
        snr_db: -10.1,
        peak_snr_db: 24.5,
        confidence: 0.72,
        actual_quantum: Some(256),
        warnings: vec!["Bluetooth output adds latency".into()],
    };

    round_trip_response(
        &Response::StudioLoopback {
            device: Some("sim-podmic-usb".into()),
            state: LoopbackState::Measuring,
            result: None,
            error: None,
        },
        "studio-loopback",
    );
    round_trip_response(
        &Response::StudioLoopback {
            device: Some("sim-podmic-usb".into()),
            state: LoopbackState::Completed,
            result: Some(lb_result.clone()),
            error: None,
        },
        "studio-loopback",
    );
    round_trip_response(
        &Response::StudioLoopback {
            device: None,
            state: LoopbackState::Cancelled,
            result: None,
            error: None,
        },
        "studio-loopback",
    );

    round_trip_event(
        &Event::LoopbackResult {
            device: "sim-podmic-usb".into(),
            state: LoopbackState::Completed,
            result: Some(Box::new(lb_result)),
            error: None,
        },
        "loopback-result",
    );
    round_trip_event(
        &Event::LoopbackResult {
            device: "sim-podmic-usb".into(),
            state: LoopbackState::Failed,
            result: None,
            error: Some("Confirm headphones first.".into()),
        },
        "loopback-result",
    );
}

#[test]
fn sb4_soundboard_requests_responses_and_events_round_trip() {
    let pad = SoundboardPad {
        id: "intro".into(),
        label: "Intro".into(),
        slot: Some(0),
        tint: Some(SoundboardPadTint::Accent),
        mode: SoundboardPlayMode::Toggle,
        trim_start_ms: 25,
        trim_end_ms: Some(4_500),
        fade_in_ms: 5,
        fade_out_ms: 150,
        normalize: true,
        gain_db: -1.5,
        send_to_virtual_source: true,
        cue_only: false,
        clip: SoundboardClipRef {
            path: "clips/intro.wav".into(),
            storage: SoundboardClipStorage::Copied,
            original_name: Some("intro.wav".into()),
            sha256: Some("0".repeat(64)),
            duration_ms: Some(5_000),
        },
        loudness: Some(SoundboardLoudness {
            duration_ms: 4_475,
            integrated_lufs: Some(-18.2),
            max_momentary_lufs: Some(-16.1),
            true_peak_dbtp: Some(-2.4),
            basis: SoundboardLoudnessBasis::Integrated,
            target_lufs: -18.0,
            ceiling_dbtp: -1.0,
            computed_gain_db: 0.2,
            gain_capped: false,
            ceiling_limited: false,
        }),
        playing: true,
        voice_fx: None,
        unavailable_reason: None,
        waveform: vec![(-0.25, 0.25), (-0.5, 0.5)],
    };
    let bank = SoundboardBank {
        id: "podcast".into(),
        name: "Podcast".into(),
        index: 0,
        pads: vec![pad.clone()],
    };
    let status = SoundboardStatus {
        gain_db: -3.0,
        mute: false,
        duck: true,
        cue_only: false,
        send_to_virtual_source: true,
        virtual_source_active: false,
        allow_agent_soundboard: false,
        surface_open: true,
        lease_active: true,
        available: true,
        reason: None,
        active_bank_id: Some("podcast".into()),
        active_pads: vec![SoundboardActivePad {
            bank_id: "podcast".into(),
            pad_id: "intro".into(),
            label: "Intro".into(),
            cue_only: false,
            position_ms: 250,
            duration_ms: Some(4_475),
            remaining_ms: Some(4_225),
            by: StudioCaller::User,
        }],
        recording_soundboard: true,
    };

    let requests = [
        (
            Request::SoundboardList {
                bank_id: Some("podcast".into()),
            },
            "soundboard-list",
        ),
        (
            Request::SoundboardCreateBank {
                name: "Podcast".into(),
                id: Some("podcast".into()),
                by: StudioCaller::Agent,
            },
            "soundboard-create-bank",
        ),
        (
            Request::SoundboardRenameBank {
                bank_id: "podcast".into(),
                name: "Show".into(),
            },
            "soundboard-rename-bank",
        ),
        (
            Request::SoundboardDeleteBank {
                bank_id: "podcast".into(),
            },
            "soundboard-delete-bank",
        ),
        (
            Request::SoundboardConfigurePad {
                bank_id: "podcast".into(),
                pad_id: "intro".into(),
                slot: Some(0),
                label: Some("Intro".into()),
                tint: Some(SoundboardPadTint::Accent),
                mode: Some(SoundboardPlayMode::Toggle),
                trim_start_ms: Some(25),
                trim_end_ms: Some(4_500),
                fade_in_ms: Some(5),
                fade_out_ms: Some(150),
                normalize: Some(true),
                gain_db: Some(-1.5),
                send_to_virtual_source: Some(true),
                cue_only: Some(false),
                audio_path: Some(PathBuf::from("/tmp/intro.wav")),
                link_only: false,
                by: StudioCaller::Agent,
            },
            "soundboard-configure-pad",
        ),
        (
            Request::SoundboardImportClip {
                bank_id: "podcast".into(),
                source_path: PathBuf::from("/tmp/intro.wav"),
                pad_id: Some("intro".into()),
                slot: Some(0),
                label: Some("Intro".into()),
                link_only: false,
                normalize: Some(true),
                by: StudioCaller::User,
            },
            "soundboard-import-clip",
        ),
        (
            Request::SoundboardClearPad {
                bank_id: "podcast".into(),
                pad_id: "intro".into(),
                by: StudioCaller::User,
            },
            "soundboard-clear-pad",
        ),
        (
            Request::SoundboardPlay {
                bank_id: Some("podcast".into()),
                pad_id: "intro".into(),
                cue_only: true,
                by: StudioCaller::Agent,
            },
            "soundboard-play",
        ),
        (
            Request::SoundboardStop {
                pad_id: "intro".into(),
                fade_ms: Some(150),
                by: StudioCaller::Agent,
            },
            "soundboard-stop",
        ),
        (
            Request::SoundboardStopAll {
                fade_ms: Some(150),
                by: StudioCaller::User,
            },
            "soundboard-stop-all",
        ),
        (
            Request::SoundboardSetLevel {
                gain_db: Some(-3.0),
                mute: Some(false),
                duck: Some(true),
                cue_only: Some(false),
                send_to_virtual_source: Some(true),
            },
            "soundboard-set-level",
        ),
        (Request::SoundboardStatus, "soundboard-status"),
        (
            Request::SoundboardOpenSurface {
                open: true,
                surface: Some("tab".into()),
            },
            "soundboard-open-surface",
        ),
        (
            Request::SoundboardLease { active: true },
            "soundboard-lease",
        ),
        (
            Request::SoundboardSetAllowAgent { allow: true },
            "soundboard-set-allow-agent",
        ),
        (Request::SoundboardRetry, "soundboard-retry"),
    ];
    for (req, op) in requests {
        round_trip_request(&req, op);
    }

    round_trip_response(
        &Response::SoundboardList {
            banks: vec![bank.clone()],
            status: status.clone(),
        },
        "soundboard-list",
    );
    round_trip_response(
        &Response::SoundboardBank { bank: bank.clone() },
        "soundboard-bank",
    );
    round_trip_response(
        &Response::SoundboardBankDeleted {
            bank_id: "podcast".into(),
        },
        "soundboard-bank-deleted",
    );
    round_trip_response(
        &Response::SoundboardPad {
            bank_id: "podcast".into(),
            pad,
        },
        "soundboard-pad",
    );
    round_trip_response(
        &Response::SoundboardStatus {
            status: status.clone(),
        },
        "soundboard-status",
    );

    round_trip_event(
        &Event::SoundboardChanged {
            banks: vec![bank],
            status: Box::new(status.clone()),
        },
        "soundboard-changed",
    );
    round_trip_event(
        &Event::SoundboardState {
            status: Box::new(status.clone()),
        },
        "soundboard-state",
    );
    round_trip_event(
        &Event::SoundboardPadFinished {
            bank_id: "podcast".into(),
            pad_id: "intro".into(),
            status: Box::new(status),
        },
        "soundboard-pad-finished",
    );

    // StudioMarkerKind::Soundboard wire name & round-trip.
    let sb_marker = StudioMarker {
        id: "m-sb".into(),
        frame: 48_000,
        kind: StudioMarkerKind::Soundboard,
        label: "Bank 1: Test Tone".into(),
        by: None,
    };
    let wire = serde_json::to_string(&sb_marker).unwrap();
    assert!(wire.contains(r#""kind":"soundboard""#), "{wire}");
    assert_eq!(
        serde_json::from_str::<StudioMarker>(&wire).unwrap(),
        sb_marker
    );
}

#[test]
fn a3_orders_requests_and_responses_round_trip() {
    let requests = [
        (
            Request::StudioPlay {
                take: "take-01".into(),
                from_frame: Some(48_000),
                to_frame: Some(240_000),
                speed: Some(-2.0),
                raw: true,
            },
            "studio-play",
        ),
        (Request::StudioPlayStop, "studio-play-stop"),
        (
            Request::MonitorSet {
                device: "sim-podmic-usb".into(),
                enabled: true,
                mode: MonitorMode::ProcessedLowLatency,
                level_db: -18.0,
                headphones_confirmed: true,
                sink: Some("alsa_output.test".into()),
                lower_delay: true,
            },
            "monitor-set",
        ),
        (
            Request::MonitorResetFeedback {
                device: "sim-podmic-usb".into(),
            },
            "monitor-reset-feedback",
        ),
        (
            Request::LoopMeasure {
                device: "sim-podmic-usb".into(),
                sink: Some("alsa_output.test".into()),
                headphones_confirmed: true,
                lower_delay: true,
            },
            "loop-measure",
        ),
        (
            Request::SoundboardSelectBank {
                bank_id: "sfx".into(),
            },
            "soundboard-select-bank",
        ),
        (
            Request::SoundboardUndo {
                by: StudioCaller::Agent,
            },
            "soundboard-undo",
        ),
    ];
    for (req, op) in requests {
        round_trip_request(&req, op);
    }

    round_trip_response(
        &Response::LoopMeasured {
            latency_ms: 19.52,
            sample_rate: 48_000,
            actual_quantum: Some(128),
            confidence: 0.96,
            peak_snr_db: 28.4,
            warnings: vec![],
        },
        "loop-measured",
    );
    round_trip_response(
        &Response::MonitorStatus {
            status: MonitorStatus {
                device: "sim-podmic-usb".into(),
                enabled: true,
                mode: MonitorMode::Direct,
                level_db: -20.0,
                headphones_confirmed: true,
                feedback_tripped: false,
                latency_ms: Some(5.3),
                output: None,
                warnings: vec![],
                blocked_reason: None,
                requested_quantum: Some(256),
                actual_quantum: Some(256),
                realtime_priority: Some(true),
                lower_delay_available: Some(true),
            },
        },
        "monitor-status",
    );
    round_trip_response(
        &Response::PlaybackState {
            state: PlaybackState {
                state: PlaybackStatus::Playing,
                dir: Some(PathBuf::from("take-01")),
                frame: 48_000,
                total_frames: 240_000,
                rate: 48_000,
                range_from: Some(48_000),
                range_to: Some(240_000),
                raw: false,
                error: None,
                warnings: vec![],
            },
        },
        "playback-state",
    );

    // Older StudioStatus JSON without stopped_by/count_in_left_secs still deserializes cleanly.
    let minimal: StudioStatus = serde_json::from_str(r#"{"state":"idle"}"#).unwrap();
    assert_eq!(minimal.stopped_by, None);
    assert_eq!(minimal.count_in_left_secs, None);
}

#[test]
fn a5_ipc_extensions_round_trip_and_accept_older_json() {
    // 1. MonitorStatus quantum/RT fields + backward-compatible deserialization.
    let old_mon: MonitorStatus = serde_json::from_str(
        r#"{"device":"d","enabled":true,"mode":"direct","level_db":-20.0,"headphones_confirmed":true,"feedback_tripped":false}"#,
    )
    .unwrap();
    assert_eq!(old_mon.requested_quantum, None);
    assert_eq!(old_mon.actual_quantum, None);
    assert_eq!(old_mon.realtime_priority, None);
    assert_eq!(old_mon.lower_delay_available, None);

    // 2. AudioStatus::loop_measure defaults false on old JSON and round-trips when true.
    let old_audio: AudioStatus =
        serde_json::from_str(r#"{"running":false,"available":true}"#).unwrap();
    assert!(!old_audio.loop_measure);

    // 3. MeterPoint::true_peak_db omits when None, serializes when Some, defaults None on old JSON.
    let mp = MeterPoint {
        id: "in.1".into(),
        peak_db: -6.0,
        true_peak_db: Some(-5.8),
        rms_db: -12.0,
        lufs_m: None,
        lufs_s: None,
        clip: false,
    };
    let wire_mp = serde_json::to_string(&mp).unwrap();
    assert!(wire_mp.contains("\"true_peak_db\":-5.8"), "{wire_mp}");
    assert_eq!(serde_json::from_str::<MeterPoint>(&wire_mp).unwrap(), mp);
    let old_mp: MeterPoint =
        serde_json::from_str(r#"{"id":"in.1","peak_db":-6.0,"rms_db":-12.0}"#).unwrap();
    assert_eq!(old_mp.true_peak_db, None);

    // 4. StudioExportStart new fields round-trip and old JSON without them defaults cleanly.
    let old_export_req: Request =
        serde_json::from_str(r#"{"op":"studio-export-start","take":"t1","what":"mix"}"#).unwrap();
    assert!(matches!(
        old_export_req,
        Request::StudioExportStart {
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            ..
        }
    ));

    for tracks in [
        ExportTrackSelection::Mix,
        ExportTrackSelection::Sum(vec!["TX1".into(), "TX2".into()]),
        ExportTrackSelection::Track("TX1".into()),
        ExportTrackSelection::PerTrack(vec!["TX2".into()]),
    ] {
        round_trip_request(
            &Request::StudioExportStart {
                take: "t1".into(),
                preset: Some("youtube-voice-wav".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: None,
                edited: true,
                by: StudioCaller::User,
                base_name: Some("Custom Name".into()),
                conflict: Some(ExportConflictPolicy::Replace),
                tracks: Some(tracks),
                range: Some(ExportFrameRange {
                    from_frame: 100,
                    to_frame: 48_100,
                }),
                split_at_pauses: true,
                loudness_override: Some(StudioLoudnessTarget::Lufs {
                    integrated_lufs: -14.0,
                    mono_lufs: Some(-16.0),
                    tolerance_lu: 0.5,
                    true_peak_max_db: -1.0,
                }),
                chapter_timestamps: true,
                enhanced: false,
            },
            "studio-export-start",
        );
    }

    // 5. ExportJobStatus::files_planned defaults empty on old JSON and round-trips when populated.
    let old_job: ExportJobStatus = serde_json::from_str(
        r#"{"job_id":"j1","take":"t1","what":"mix","target_dir":"Export","state":"running"}"#,
    )
    .unwrap();
    assert!(old_job.files_planned.is_empty());
    assert!(old_job.chapter_timestamps_file.is_none());

    // 6. StudioTrashTake, StudioTakeRemoved, and StudioStatus::last_trashed_take keep wire compatibility.
    let old_trash_req: Request =
        serde_json::from_str(r#"{"op":"studio-trash-take","take":"t1"}"#).unwrap();
    assert_eq!(
        old_trash_req,
        Request::StudioTrashTake {
            take: "t1".into(),
            permanent: false,
        }
    );
    let old_removed_resp: Response =
        serde_json::from_str(r#"{"ok":"studio-take-removed","take":"t1"}"#).unwrap();
    assert_eq!(
        old_removed_resp,
        Response::StudioTakeRemoved {
            take: "t1".into(),
            trash_path: None,
            trash_entry: None,
            permanent: false,
        }
    );
    let old_status: StudioStatus = serde_json::from_str(r#"{"state":"idle"}"#).unwrap();
    assert_eq!(old_status.last_trashed_take, None);
}

#[test]
fn unused_takes_leave_out_the_chosen_and_what_is_cut() {
    let take = |from_frame, to_frame, chosen| nv_ipc::LineTake {
        take_no: 1,
        from_frame,
        to_frame,
        duration_secs: 0.0,
        chosen,
    };
    let line = |takes: Vec<nv_ipc::LineTake>| nv_ipc::LineTakesGroup {
        line_id: "L-1".into(),
        line_index: 0,
        text: String::new(),
        takes,
    };
    let lines = [
        line(vec![
            take(0, 100, false),
            take(100, 200, false),
            take(200, 300, true),
        ]),
        line(vec![take(300, 400, true)]),
        // Rejected or never chosen: nothing says which to keep.
        line(vec![take(400, 500, false)]),
        line(vec![
            take(500, 600, false),
            take(600, 600, false),
            take(700, 800, true),
        ]),
    ];
    let found = nv_ipc::UnusedTakes::find(&lines, &[]);
    assert_eq!(
        (found.takes, &found.ranges[..]),
        (3, &[(0, 200), (500, 600)][..])
    );
    assert_eq!(found.label(), "Cut 3 unused takes");
    let found = nv_ipc::UnusedTakes::find(&lines, &[(540, 560), (0, 100)]);
    let left = [(100, 200), (500, 540), (560, 600)];
    assert_eq!((found.takes, &found.ranges[..]), (2, &left[..]));
    let found = nv_ipc::UnusedTakes::find(&lines, &left[..]);
    assert_eq!(
        (found.takes, &found.ranges[..]),
        (2, &[(0, 100), (540, 560)][..])
    );
}

#[test]
fn soundboard_hits_edit_round_trips_and_old_answers_still_read() {
    round_trip_request(
        &Request::StudioSoundboardHitsEdit {
            take: "t1".into(),
            remove: vec![0, 2],
            restore: vec![],
            undo: false,
            wait: true,
            by: StudioCaller::Agent,
        },
        "studio-soundboard-hits-edit",
    );
    // Only the take is required: an undo-less, empty request reads with defaults.
    let req: Request =
        serde_json::from_str(r#"{"op":"studio-soundboard-hits-edit","take":"t1","undo":true}"#)
            .unwrap();
    assert_eq!(
        req,
        Request::StudioSoundboardHitsEdit {
            take: "t1".into(),
            remove: vec![],
            restore: vec![],
            undo: true,
            wait: false,
            by: StudioCaller::User,
        }
    );
    round_trip_response(
        &Response::StudioSoundboardHitsJob {
            job_id: "hits-1".into(),
            take: "t1".into(),
            done: true,
            note: Some("taken out exactly".into()),
        },
        "studio-soundboard-hits-job",
    );
    round_trip_event(
        &Event::StudioSoundboardHitsProgress {
            job_id: "hits-1".into(),
            take: "t1".into(),
            fraction: 0.5,
        },
        "studio-soundboard-hits-progress",
    );
    round_trip_event(
        &Event::StudioSoundboardHitsDone {
            job_id: "hits-1".into(),
            take: "t1".into(),
            error: None,
            note: Some("done".into()),
        },
        "studio-soundboard-hits-done",
    );
    // A list from a service without "Remove from mix" reads as nothing removed.
    let old = r#"{"ok":"studio-soundboard-hits","take":"t1","rate":48000,"hits":[
        {"pad":"p","label":"Applause","from_frame":10,"by":"you"}]}"#;
    let Response::StudioSoundboardHits { hits, can_undo, .. } =
        serde_json::from_str::<Response>(old).unwrap()
    else {
        panic!("not a hits list");
    };
    assert!(!hits[0].removed && !can_undo);
}
