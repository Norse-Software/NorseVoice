//! Clean up on its own: what Find and Apply send for every tool, what waits while a take is
//! open, Cancel, the answers, and the outlines for the tracks. The drawer in the whole window is
//! tested in `app/studio_cleanup_tests.rs`.

use super::model::{apply_blocked, capture_blocked, find_blocked, match_values, play_blocked};
use super::*;
use nv_ipc::{
    Event, MixerChannelState, MixerParam, MixerParamValue, MixerScale, MixerSlot, MixerStage,
    MixerUnit, PlaybackState, PlaybackStatus, Request, Response, StudioAnalysisKind,
    StudioAnalysisResult, StudioCaller, StudioCut, StudioEditApplied, StudioEditOp,
    StudioEditState, StudioFinding, StudioRoomToneInfo, StudioTakeDetail, StudioTakeState,
    StudioTakeSummary, StudioTrackInfo, StudioTransportState,
};
use std::path::PathBuf;

const RATE: u32 = 48_000;

fn summary(id: &str) -> StudioTakeSummary {
    StudioTakeSummary {
        id: id.into(),
        name: id.into(),
        path: PathBuf::from(id),
        started_iso: "2026-12-13T10:00:00".into(),
        stopped_iso: Some("2026-12-13T10:10:00".into()),
        rate: RATE,
        frames: 600 * u64::from(RATE),
        duration_secs: 600.0,
        edited_frames: 600 * u64::from(RATE),
        edited_duration_secs: 600.0,
        channels: 1,
        tracks: vec![StudioTrackInfo {
            name: "Voice".into(),
            file: "Voice.wav".into(),
            channels: 1,
            sample_format: "i24".into(),
            frames: 600 * u64::from(RATE),
            size_bytes: 1,
            exists: true,
        }],
        state: StudioTakeState::Complete,
        size_bytes: 1,
        marker_count: 0,
        pause_count: 0,
        has_edits: false,
        edits_version: Some(3),
    }
}

/// A view showing take `t1` (edit version 3), with `t2` in the list.
fn view() -> StudioView {
    StudioView {
        take: Some(StudioTakeDetail {
            summary: summary("t1"),
            markers: Vec::new(),
            pauses: Vec::new(),
            edits: StudioEditState {
                version: 3,
                ..StudioEditState::default()
            },
            script_parts: Vec::new(),
            line_takes: Vec::new(),
            room_tone: None,
            early_speech: None,
        }),
        takes: vec![summary("t1"), summary("t2")],
        ..StudioView::default()
    }
}

fn finding(id: &str, from_s: f64, to_s: f64) -> StudioFinding {
    StudioFinding {
        id: id.into(),
        from_frame: (from_s * f64::from(RATE)) as u64,
        to_frame: (to_s * f64::from(RATE)) as u64,
        strength_db: None,
        detail: String::new(),
    }
}

fn found(findings: Vec<StudioFinding>) -> Found {
    Found {
        take: "t1".into(),
        version: Some(3),
        findings,
        ..Found::default()
    }
}

fn analysis_result(take: &str, findings: Vec<StudioFinding>) -> StudioAnalysisResult {
    StudioAnalysisResult {
        take: take.into(),
        findings,
        loudness: None,
        target_check: None,
        suggested_params: Vec::new(),
        applied: None,
    }
}

fn result(take: &str, findings: Vec<StudioFinding>) -> Response {
    Response::StudioAnalysis {
        result: analysis_result(take, findings),
    }
}

fn find(v: &mut StudioView, tool: Tool) -> Vec<Request> {
    requests(v, CleanupAction::Find(tool))
}

fn apply(v: &mut StudioView, tool: Tool) -> Vec<Request> {
    requests(v, CleanupAction::Apply(tool))
}

fn start_kind_of(reqs: &[Request]) -> StudioAnalysisKind {
    match reqs {
        [
            Request::StudioAnalyseStart {
                kind,
                by: StudioCaller::User,
                ..
            },
        ] => kind.clone(),
        other => panic!("one async analysis as the person, not {other:?}"),
    }
}

fn kind_of(reqs: &[Request]) -> StudioAnalysisKind {
    match reqs {
        [
            Request::StudioAnalyse {
                kind,
                by: StudioCaller::User,
                ..
            },
        ] => kind.clone(),
        other => panic!("one analysis as the person, not {other:?}"),
    }
}

#[test]
fn find_sends_a_preview_and_waits_for_the_answer() {
    let mut v = view();
    let reqs = find(&mut v, Tool::Tighten);
    assert_eq!(
        reqs,
        vec![Request::StudioAnalyseStart {
            take: "t1".into(),
            kind: StudioAnalysisKind::TightenPauses {
                longer_than_s: 0.7,
                to_s: 0.4,
                keep_breaths: true,
                preview: true,
            },
            by: StudioCaller::User,
        }]
    );
    let job = v.cleanup.job.clone().expect("the tool runs");
    assert_eq!((job.tool, job.take.as_str()), (Tool::Tighten, "t1"));
    assert!(find(&mut v, Tool::Breaths).is_empty(), "one tool at a time");
    assert!(find_blocked(&v, Tool::Breaths).is_some());

    v.apply(
        Response::StudioAnalysisJob {
            job_id: "clean-1".into(),
            fraction: 0.0,
        },
        0.0,
    );
    v.cleanup.settle();
    assert_eq!(
        v.cleanup.job.as_ref().and_then(|j| j.job_id.as_deref()),
        Some("clean-1")
    );
    v.on_event(
        Event::StudioAnalysisProgress {
            job_id: "clean-1".into(),
            fraction: 0.5,
        },
        0.0,
    );
    assert_eq!(v.cleanup.job.as_ref().and_then(|j| j.fraction), Some(0.5));

    v.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-1".into(),
            take: "t1".into(),
            result: Some(Box::new(analysis_result(
                "t1",
                vec![finding("tp1", 10.0, 11.0), finding("tp2", 70.0, 72.5)],
            ))),
            error: None,
            cancelled: false,
        },
        0.0,
    );
    assert!(v.cleanup.job.is_none(), "answered");
    let f = v.cleanup.found(Tool::Tighten).expect("found");
    assert_eq!(f.findings.len(), 2);
    assert_eq!(f.version, Some(3));
    assert!((f.kept_secs(RATE) - 3.5).abs() < 1e-9, "the time saved");
    v.cleanup.refresh_marks(Some("t1"));
    assert_eq!(v.cleanup.marks.len(), 2, "the tracks get the outlines");
    v.cleanup.refresh_marks(Some("t2"));
    assert!(
        v.cleanup.marks.is_empty(),
        "only on the take they belong to"
    );
}

#[test]
fn every_tool_finds_with_its_own_kind() {
    let cases = [
        (
            Tool::RoomTone,
            StudioAnalysisKind::Silences {
                min_s: None,
                threshold_db: None,
            },
        ),
        (
            Tool::Breaths,
            StudioAnalysisKind::ReduceBreaths {
                db: -10.0,
                preview: true,
                skip_ids: Vec::new(),
            },
        ),
        (
            Tool::Pops,
            StudioAnalysisKind::FixPops {
                ids: None,
                preview: true,
            },
        ),
        (
            Tool::Clicks,
            StudioAnalysisKind::Clicks {
                from: None,
                to: None,
            },
        ),
        (
            Tool::Loudness,
            StudioAnalysisKind::CheckTarget {
                target: "youtube-voice".into(),
                edited: true,
            },
        ),
    ];
    for (tool, kind) in cases {
        let mut v = view();
        assert_eq!(start_kind_of(&find(&mut v, tool)), kind, "{tool:?}");
    }
    // Match voice needs another take.
    let mut v = view();
    assert!(find(&mut v, Tool::MatchVoice).is_empty());
    v.cleanup.reference = Some("t1".into());
    assert!(
        find(&mut v, Tool::MatchVoice).is_empty(),
        "not the take itself"
    );
    v.cleanup.reference = Some("t2".into());
    assert_eq!(
        start_kind_of(&find(&mut v, Tool::MatchVoice)),
        StudioAnalysisKind::MatchVoice {
            reference_take: "t2".into()
        }
    );
    // Every target goes out with the service's id.
    for t in Target::ALL {
        let mut v = view();
        v.cleanup.target = t;
        let StudioAnalysisKind::CheckTarget { target, .. } =
            start_kind_of(&find(&mut v, Tool::Loudness))
        else {
            panic!("a check");
        };
        assert_eq!(Target::from_id(&target), Some(t));
    }
}

#[test]
fn tighten_pauses_applies_the_shown_cuts_as_one_batch() {
    let mut v = view();
    let mut f = found(vec![
        finding("tp1", 10.0, 11.0),
        finding("tp2", 70.0, 72.5),
        finding("tp3", 130.0, 131.0),
    ]);
    f.skipped.insert("tp2".into());
    v.cleanup.set_found(Tool::Tighten, Some(f));
    let reqs = apply(&mut v, Tool::Tighten);
    let [
        Request::StudioEditApply {
            take,
            ops,
            by,
            label,
            expect_version,
        },
    ] = reqs.as_slice()
    else {
        panic!("one edit batch, not {reqs:?}");
    };
    assert_eq!(take, "t1");
    assert_eq!(*by, StudioCaller::User);
    assert_eq!(label, "Tighten pauses", "the step is named after the tool");
    assert_eq!(*expect_version, Some(3));
    assert_eq!(ops.len(), 2, "the skipped one is left");
    assert!(
        ops.iter()
            .all(|o| matches!(o, StudioEditOp::Cut { why, .. } if why == "pace"))
    );
    assert_eq!(v.cleanup.applying, Some((Tool::Tighten, 2)));

    // The answer: one step, a note, and what was found is used up.
    v.apply(
        Response::StudioEditApplied {
            take: "t1".into(),
            applied: StudioEditApplied {
                version: 4,
                step: 9,
                by: StudioCaller::User,
                label: "Tighten pauses".into(),
                edited_frames: 1,
            },
        },
        0.0,
    );
    assert!(v.cleanup.applying.is_none());
    assert!(v.cleanup.found(Tool::Tighten).is_none());
    let note = v.cleanup.note.clone().expect("a note");
    assert!(note.done);
    assert_eq!(
        note.text,
        "Applied as one step: Tighten pauses (2 cuts). Undo takes it back."
    );
}

#[test]
fn mouth_clicks_only_become_markers_in_one_step() {
    let mut v = view();
    let mut f = found(vec![
        finding("c1", 5.0, 5.004),
        finding("c2", 50.0, 50.004),
        finding("c3", 90.0, 90.004),
    ]);
    f.skipped.insert("c3".into());
    v.cleanup.set_found(Tool::Clicks, Some(f));
    let reqs = apply(&mut v, Tool::Clicks);
    let [
        Request::StudioAddTakeMarkers {
            take,
            markers,
            label,
            by,
        },
    ] = reqs.as_slice()
    else {
        panic!("one marker batch (D17.29), not {reqs:?}");
    };
    assert_eq!(take, "t1");
    assert_eq!(label.as_deref(), Some("Mouth clicks"));
    assert_eq!(*by, StudioCaller::User);
    assert_eq!(markers.len(), 2);
    assert!(markers.iter().all(|m| m.label == "Mouth click"));
    assert_eq!(v.cleanup.applying, Some((Tool::Clicks, 2)));

    v.apply(
        Response::StudioEditApplied {
            take: "t1".into(),
            applied: StudioEditApplied {
                version: 4,
                step: 10,
                by: StudioCaller::User,
                label: "Mouth clicks".into(),
                edited_frames: 600 * u64::from(RATE),
            },
        },
        0.0,
    );
    assert!(v.cleanup.applying.is_none());
    assert!(v.cleanup.found(Tool::Clicks).is_none());
    let note = v.cleanup.note.clone().expect("a note");
    assert!(note.done);
    assert_eq!(
        note.text,
        "Applied as one step: Mouth clicks (2 markers). Undo takes it back."
    );
}

#[test]
fn the_other_tools_apply_through_the_service_as_one_step() {
    let mut v = view();
    let mut f = found(vec![finding("p1", 5.0, 5.04), finding("p2", 50.0, 50.04)]);
    f.skipped.insert("p2".into());
    v.cleanup.set_found(Tool::Pops, Some(f));
    assert_eq!(
        kind_of(&apply(&mut v, Tool::Pops)),
        StudioAnalysisKind::FixPops {
            ids: Some(vec!["p1".into()]),
            preview: false,
        },
        "only the kept pops"
    );

    v.cleanup
        .set_found(Tool::Breaths, Some(found(vec![finding("b1", 3.0, 3.3)])));
    v.cleanup.breath_db = 12.0;
    assert_eq!(
        kind_of(&apply(&mut v, Tool::Breaths)),
        StudioAnalysisKind::ReduceBreaths {
            db: -12.0,
            preview: false,
            skip_ids: Vec::new(),
        }
    );

    // Room tone fills even when no quiet stretch was found, from the selection when there is one.
    v.cleanup.set_found(Tool::RoomTone, Some(found(Vec::new())));
    v.cleanup.capture_from = Some(96_000);
    assert_eq!(
        kind_of(&apply(&mut v, Tool::RoomTone)),
        StudioAnalysisKind::RoomTone {
            capture_from: Some(96_000),
            on: true,
            capture_only: false,
        }
    );

    // The loudness check changes nothing.
    v.cleanup.set_found(Tool::Loudness, Some(found(Vec::new())));
    assert!(apply(&mut v, Tool::Loudness).is_empty());
}

fn param(id: &str, min: f32, max: f32, writable: bool) -> MixerParam {
    MixerParam {
        id: id.into(),
        stage: MixerStage::VoiceEq,
        key: id.rsplit('.').next().unwrap().into(),
        label: id.into(),
        unit: MixerUnit::Db,
        min,
        max,
        step: 0.1,
        default: 0.0,
        scale: MixerScale::Linear,
        stepped: false,
        simple: true,
        value: 0.0,
        writable,
        max_step_per_call: None,
    }
}

fn channel(id: &str, software: bool, params: Vec<MixerParam>) -> MixerChannelState {
    MixerChannelState {
        one_voice: false,
        channel: id.into(),
        label: id.into(),
        slot: MixerSlot::A,
        preset: None,
        preset_edited: false,
        fader_db: 0.0,
        pan: 0.0,
        mute: false,
        solo: false,
        software_processing_allowed: software,
        latency_ms: 0.0,
        compare: false,
        listen_stage: None,
        params,
    }
}

#[test]
fn match_voice_sets_the_strip_never_a_podmic_and_within_range() {
    let mut v = view();
    v.mixer.channels = vec![
        channel("podmic", false, Vec::new()),
        channel(
            "tx1",
            true,
            vec![
                param("voice-eq.warmth", -6.0, 6.0, true),
                param("voice-eq.presence", -6.0, 6.0, true),
                param("voice-eq.air", -6.0, 6.0, false),
            ],
        ),
    ];
    // Asking for the PodMic USB still lands on a strip that takes software EQ (D17.6).
    v.cleanup.strip = Some("podmic".into());
    let mut f = found(Vec::new());
    f.suggested = vec![
        MixerParamValue {
            id: "voice-eq.warmth".into(),
            value: 9.0,
        },
        MixerParamValue {
            id: "voice-eq.presence".into(),
            value: -2.0,
        },
        MixerParamValue {
            id: "voice-eq.air".into(),
            value: 1.0,
        },
        MixerParamValue {
            id: "body.amount".into(),
            value: 10.0,
        },
    ];
    assert_eq!(
        match_values(&v, &f),
        vec![
            ("voice-eq.warmth".to_owned(), 6.0),
            ("voice-eq.presence".to_owned(), -2.0)
        ],
        "held to the range; locked and missing values left out"
    );
    v.cleanup.set_found(Tool::MatchVoice, Some(f));
    let reqs = apply(&mut v, Tool::MatchVoice);
    let [
        Request::StudioMixerSetMany {
            channel,
            params,
            label,
            by,
        },
    ] = reqs.as_slice()
    else {
        panic!("one mixer batch, not {reqs:?}");
    };
    assert_eq!(channel, "tx1");
    assert_eq!(label.as_deref(), Some("Match voice"));
    assert_eq!(*by, StudioCaller::User);
    assert_eq!(
        params,
        &[
            MixerParamValue {
                id: "voice-eq.warmth".into(),
                value: 6.0,
            },
            MixerParamValue {
                id: "voice-eq.presence".into(),
                value: -2.0,
            },
        ]
    );
    v.apply(
        Response::StudioMixerState {
            state: v.mixer.clone(),
        },
        0.0,
    );
    assert!(v.cleanup.applying.is_none());
    assert!(v.cleanup.found(Tool::MatchVoice).is_none());
    let note = v.cleanup.note.as_ref().expect("a note");
    assert!(note.done);
    assert!(note.text.contains("as one step"));

    // No strip that takes software EQ: nothing to apply, and why.
    v.cleanup
        .set_found(Tool::MatchVoice, Some(found(Vec::new())));
    v.mixer.channels.truncate(1);
    assert_eq!(
        apply_blocked(&v, Tool::MatchVoice).as_deref(),
        Some("No strip here takes software EQ.")
    );
}

#[test]
fn apply_waits_for_a_stopped_take_and_a_fresh_find() {
    let mut v = view();
    assert_eq!(
        apply_blocked(&v, Tool::Tighten).as_deref(),
        Some("Press Find first.")
    );
    v.cleanup
        .set_found(Tool::Tighten, Some(found(vec![finding("tp1", 1.0, 2.0)])));
    assert_eq!(apply_blocked(&v, Tool::Tighten), None);

    v.status.state = StudioTransportState::Paused;
    assert!(
        find_blocked(&v, Tool::Tighten).is_none(),
        "Find works while paused"
    );
    assert_eq!(
        apply_blocked(&v, Tool::Tighten).as_deref(),
        Some("Stop the recording to apply. Find works while paused.")
    );
    assert!(apply(&mut v, Tool::Tighten).is_empty());

    v.status.state = StudioTransportState::Recording;
    assert!(
        find_blocked(&v, Tool::Tighten).is_some(),
        "nothing while recording"
    );
    assert!(find(&mut v, Tool::Tighten).is_empty());

    v.status.state = StudioTransportState::Stopped;
    v.take.as_mut().unwrap().edits.version = 4;
    assert_eq!(
        apply_blocked(&v, Tool::Tighten).as_deref(),
        Some("The take changed since Find. Press Find again.")
    );

    let mut v = view();
    let mut f = found(vec![finding("tp1", 1.0, 2.0)]);
    f.skipped.insert("tp1".into());
    v.cleanup.set_found(Tool::Tighten, Some(f));
    assert_eq!(
        apply_blocked(&v, Tool::Tighten).as_deref(),
        Some("Every one is skipped.")
    );
    v.cleanup.to_ms = 800.0;
    assert!(
        find_blocked(&v, Tool::Tighten)
            .unwrap()
            .starts_with("The new length must be shorter"),
        "0.8 s can't be the new length of pauses over 0.7 s"
    );
}

#[test]
fn cancel_sends_cancel_request_and_late_or_failed_events_are_handled() {
    let mut v = view();
    v.cleanup.start_service_job("t1", 0.4);
    v.cleanup.settle();
    assert!(v.cleanup.job.is_some());
    assert_eq!(
        requests(&mut v, CleanupAction::Cancel),
        vec![Request::StudioAnalyseCancel {
            job_id: "clean-1".into(),
        }]
    );
    assert!(v.cleanup.job.is_none());
    let note = v.cleanup.note.clone().expect("a note");
    assert_eq!(note.text, "Cancelled. Nothing was changed.");
    assert!(!note.done);
    // A late result for the cancelled job is ignored.
    v.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-1".into(),
            take: "t1".into(),
            result: Some(Box::new(analysis_result(
                "t1",
                vec![finding("tp1", 1.0, 2.0)],
            ))),
            error: None,
            cancelled: false,
        },
        0.0,
    );
    v.apply(result("t1", vec![finding("tp1", 1.0, 2.0)]), 0.0);
    assert!(
        v.cleanup.found(Tool::Tighten).is_none(),
        "the cancelled tool's answer is not shown"
    );

    // Server-side cancellation or error clears running job and sets a note.
    v.cleanup.start_service_job("t1", 0.5);
    v.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-1".into(),
            take: "t1".into(),
            result: None,
            error: Some("Analysis failed.".into()),
            cancelled: false,
        },
        0.0,
    );
    assert!(v.cleanup.job.is_none());
    assert_eq!(
        v.cleanup.note.as_ref().map(|n| (n.done, n.text.as_str())),
        Some((false, "Analysis failed."))
    );
}

#[test]
fn a_refused_request_does_not_leave_the_tool_running() {
    let mut v = view();
    find(&mut v, Tool::Tighten);
    assert!(v.cleanup.job.is_some());
    // No answer came in the same call: the service refused, and the app said why.
    v.cleanup.settle();
    assert!(v.cleanup.job.is_none());
    assert!(
        find_blocked(&v, Tool::Tighten).is_none(),
        "Find works again"
    );
}

#[test]
fn going_through_the_findings_and_skipping_one() {
    let mut v = view();
    v.cleanup.set_found(
        Tool::Tighten,
        Some(found(vec![
            finding("tp1", 10.0, 11.0),
            finding("tp2", 20.0, 21.0),
            finding("tp3", 30.0, 31.0),
        ])),
    );
    v.cleanup.step(Tool::Tighten, 1);
    assert_eq!(v.cleanup.found(Tool::Tighten).unwrap().current, Some(0));
    assert_eq!(
        v.cleanup.focus,
        Some(10 * u64::from(RATE)),
        "the tracks look there"
    );
    v.cleanup.step(Tool::Tighten, 1);
    v.cleanup.toggle_skip(Tool::Tighten);
    v.cleanup.step(Tool::Tighten, 5);
    let f = v.cleanup.found(Tool::Tighten).unwrap();
    assert_eq!(f.current, Some(2), "held at the end");
    assert!(f.is_skipped(1) && !f.is_skipped(2));
    v.cleanup.refresh_marks(Some("t1"));
    let marks: Vec<(bool, bool)> = v
        .cleanup
        .marks
        .iter()
        .map(|m| (m.skipped, m.current))
        .collect();
    assert_eq!(marks, [(false, false), (true, false), (false, true)]);
    // Breaths can be skipped one by one and their ids go into ReduceBreaths.
    v.cleanup.set_found(
        Tool::Breaths,
        Some(found(vec![
            finding("b1", 1.0, 1.3),
            finding("b2", 4.0, 4.3),
        ])),
    );
    v.cleanup.pick(Tool::Breaths, 0);
    v.cleanup.toggle_skip(Tool::Breaths);
    assert_eq!(
        v.cleanup
            .found(Tool::Breaths)
            .unwrap()
            .skipped
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["b1".to_owned()]
    );
    assert_eq!(
        kind_of(&apply(&mut v, Tool::Breaths)),
        StudioAnalysisKind::ReduceBreaths {
            db: -10.0,
            preview: false,
            skip_ids: vec!["b1".into()],
        }
    );
}

#[test]
fn capture_room_tone_preserves_fill_state_and_updates_note() {
    let mut v = view();
    v.cleanup.capture_from = Some(48_000);
    v.take.as_mut().unwrap().room_tone = Some(StudioRoomToneInfo {
        captured: false,
        from_frame: None,
        level_db: None,
        filled_spans: 2,
    });
    assert!(capture_blocked(&v).is_none());
    let reqs = requests(&mut v, CleanupAction::CaptureRoomTone);
    assert_eq!(
        start_kind_of(&reqs),
        StudioAnalysisKind::RoomTone {
            capture_from: Some(48_000),
            on: true,
            capture_only: true,
        }
    );
    assert!(v.cleanup.job.as_ref().is_some_and(|j| j.capturing));
    v.apply(
        Response::StudioAnalysisJob {
            job_id: "clean-rt".into(),
            fraction: 0.0,
        },
        0.0,
    );
    v.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-rt".into(),
            take: "t1".into(),
            result: Some(Box::new(analysis_result(
                "t1",
                vec![StudioFinding {
                    id: "rt-capture".into(),
                    from_frame: 48_000,
                    to_frame: 528_000,
                    strength_db: Some(-66.0),
                    detail: "Captured room tone (RMS -66.0 dBFS, peak -58.2 dBFS)".into(),
                }],
            ))),
            error: None,
            cancelled: false,
        },
        0.0,
    );
    assert!(v.cleanup.job.is_none());
    assert!(
        v.cleanup.found(Tool::RoomTone).is_none(),
        "capture_only does not overwrite silences list"
    );
    let note = v.cleanup.note.as_ref().expect("capture note");
    assert!(note.done);
    assert!(note.text.contains("Captured room tone"));

    // Paused take blocks capture.
    v.status.state = StudioTransportState::Paused;
    assert_eq!(
        capture_blocked(&v).as_deref(),
        Some("Stop the recording to capture room tone.")
    );
}

#[test]
fn finding_play_maps_to_edited_frames_and_stop_clears_playing() {
    let mut v = view();
    // Cut 2..5 s (3 s) before the finding at 10..11 s => edited position is 7..8 s.
    v.take.as_mut().unwrap().edits.cuts.push(StudioCut {
        id: "c1".into(),
        from: 2 * u64::from(RATE),
        to: 5 * u64::from(RATE),
        why: "you".into(),
        by: StudioCaller::User,
        step: 1,
    });
    v.cleanup
        .set_found(Tool::Tighten, Some(found(vec![finding("tp1", 10.0, 11.0)])));
    assert_eq!(
        play_blocked(&v, Tool::Tighten).as_deref(),
        Some("Pick one in the list first.")
    );
    v.cleanup.pick(Tool::Tighten, 0);
    assert_eq!(play_blocked(&v, Tool::Tighten), None);

    let reqs = requests(&mut v, CleanupAction::Play(Tool::Tighten));
    assert_eq!(
        reqs,
        vec![Request::StudioPlay {
            take: "t1".into(),
            from_frame: Some(6 * u64::from(RATE)),
            to_frame: Some(9 * u64::from(RATE)),
            speed: None,
            raw: false,
        }]
    );
    v.apply(
        Response::PlaybackState {
            state: PlaybackState {
                state: PlaybackStatus::Playing,
                dir: None,
                frame: 6 * u64::from(RATE),
                total_frames: 597 * u64::from(RATE),
                rate: RATE,
                range_from: None,
                range_to: None,
                raw: false,
                error: None,
                warnings: Vec::new(),
            },
        },
        0.0,
    );
    assert!(v.cleanup.is_playing(Tool::Tighten, Some("t1")));

    let stop_reqs = requests(&mut v, CleanupAction::StopPlay);
    assert_eq!(stop_reqs, vec![Request::StudioPlayStop]);
    assert!(!v.cleanup.is_playing(Tool::Tighten, Some("t1")));
}

#[test]
fn numbers_are_written_with_a_real_minus_and_plain_lengths() {
    assert_eq!(pretty("-17.8 LUFS"), "\u{2212}17.8 LUFS");
    assert_eq!(pretty("<= -1.0 dBTP"), "\u{2264} \u{2212}1.0 dBTP");
    assert_eq!(
        pretty("-23.0 to -18.0 dBFS"),
        "\u{2212}23.0 to \u{2212}18.0 dBFS"
    );
    assert_eq!(pretty("well-known"), "well-known");
    assert_eq!(span_text(0.4), "0.4 s");
    assert_eq!(span_text(72.4), "1 min 12 s");
}

/// The shown take, read with the teleprompter: two lines.
fn read_view() -> StudioView {
    let mut v = view();
    let take = |no, from_s: f64, to_s: f64| nv_ipc::LineTake {
        take_no: no,
        from_frame: (from_s * f64::from(RATE)) as u64,
        to_frame: (to_s * f64::from(RATE)) as u64,
        duration_secs: to_s - from_s,
        chosen: true,
    };
    if let Some(t) = v.take.as_mut() {
        t.line_takes = vec![
            nv_ipc::LineTakesGroup {
                line_id: "L-1".into(),
                line_index: 0,
                text: "One".into(),
                takes: vec![take(1, 0.0, 5.0)],
            },
            nv_ipc::LineTakesGroup {
                line_id: "L-2".into(),
                line_index: 1,
                text: "Two".into(),
                takes: vec![take(1, 5.0, 9.0)],
            },
        ];
    }
    v
}

fn gap_findings() -> Vec<StudioFinding> {
    let mut g1 = finding("g1", 0.0, 0.6);
    g1.detail = "Before line 1: 0.60 s becomes 0.16 s of room tone (removes 0.44 s)".into();
    let mut g2 = finding("g2", 4.2, 5.8);
    g2.detail =
        "Line 1 \u{2192} line 2: 1.60 s becomes 0.30 s of room tone (removes 1.30 s)".into();
    let mut u1 = finding("u1", 9.0, 9.0);
    u1.detail = "Speech runs across the line change; left as is.".into();
    let mut total = finding(nv_ipc::LINE_GAPS_SUMMARY_ID, 0.0, 0.0);
    total.detail = "2 gaps, 1.7 s removed (pause 0.50 s); 1 line change left as is".into();
    vec![g1, g2, u1, total]
}

#[test]
fn clean_gaps_previews_lists_what_is_left_and_applies_what_is_kept() {
    let mut v = view();
    assert!(
        find_blocked(&v, Tool::Gaps).is_some_and(|w| w.contains("no teleprompter lines")),
        "a take without lines says so"
    );
    assert!(find(&mut v, Tool::Gaps).is_empty());

    let mut v = read_view();
    v.cleanup.gap_ms = 700.0;
    assert_eq!(
        start_kind_of(&find(&mut v, Tool::Gaps)),
        StudioAnalysisKind::CleanLineGaps {
            pause_ms: 700,
            preview: true,
            skip_ids: Vec::new(),
        }
    );
    v.apply(
        Response::StudioAnalysisJob {
            job_id: "clean-1".into(),
            fraction: 0.0,
        },
        0.0,
    );
    v.on_event(
        Event::StudioAnalysisDone {
            job_id: "clean-1".into(),
            take: "t1".into(),
            result: Some(Box::new(analysis_result("t1", gap_findings()))),
            error: None,
            cancelled: false,
        },
        0.0,
    );
    let f = v.cleanup.found(Tool::Gaps).expect("found");
    assert_eq!(f.findings.len(), 3, "the summary is not a finding");
    assert!(
        f.summary
            .as_deref()
            .unwrap()
            .starts_with("2 gaps, 1.7 s removed")
    );
    assert!(
        f.is_left(2) && f.is_skipped(2),
        "unsure ones are left out of Apply"
    );
    assert_eq!(f.kept_count(), 2);
    assert_eq!(f.pause_ms, Some(700));

    // The unsure one can't be taken in; a gap can be skipped.
    v.cleanup.pick(Tool::Gaps, 2);
    v.cleanup.toggle_skip(Tool::Gaps);
    assert!(v.cleanup.found(Tool::Gaps).unwrap().is_skipped(2));
    v.cleanup.pick(Tool::Gaps, 0);
    v.cleanup.toggle_skip(Tool::Gaps);

    // Changing the pause after Find asks for Find again.
    v.cleanup.gap_ms = 500.0;
    assert!(apply_blocked(&v, Tool::Gaps).is_some_and(|w| w.contains("pause changed")));
    v.cleanup.gap_ms = 700.0;
    assert_eq!(apply_blocked(&v, Tool::Gaps), None);
    let reqs = apply(&mut v, Tool::Gaps);
    assert_eq!(
        kind_of(&reqs),
        StudioAnalysisKind::CleanLineGaps {
            pause_ms: 700,
            preview: false,
            skip_ids: vec!["g1".into()],
        }
    );
    assert!(matches!(
        &reqs[0],
        Request::StudioAnalyse {
            expect_version: Some(3),
            ..
        }
    ));
    let mut res = analysis_result("t1", Vec::new());
    res.applied = Some(StudioEditApplied {
        version: 4,
        step: 9,
        by: StudioCaller::User,
        label: "Clean gaps between lines".into(),
        edited_frames: 1,
    });
    v.cleanup
        .heard(&Response::StudioAnalysis { result: res }, Some(3));
    let note = v.cleanup.note.clone().expect("a note");
    assert_eq!(note.tool, Tool::Gaps);
    assert_eq!(
        note.text,
        "Applied as one step: Clean gaps between lines (1 gap). Undo takes it back."
    );
}

#[test]
fn every_line_change_left_as_is_has_nothing_to_apply() {
    let mut v = read_view();
    let mut u1 = finding("u1", 5.0, 5.0);
    u1.detail = "No speech found in line 2; left as is.".into();
    let mut f = found(vec![u1]);
    f.skipped.insert("u1".into());
    f.pause_ms = Some(500);
    v.cleanup.set_found(Tool::Gaps, Some(f));
    assert!(
        apply_blocked(&v, Tool::Gaps).is_some_and(|w| w.contains("every line change")),
        "{:?}",
        apply_blocked(&v, Tool::Gaps)
    );
    assert!(apply(&mut v, Tool::Gaps).is_empty());
}

#[test]
fn clean_gaps_now_applies_without_a_preview_and_waits_for_the_recording() {
    let mut v = view();
    assert!(
        requests(&mut v, CleanupAction::CleanGapsNow).is_empty(),
        "no lines"
    );
    let mut v = read_view();
    v.status.state = StudioTransportState::Paused;
    assert!(requests(&mut v, CleanupAction::CleanGapsNow).is_empty());
    v.status.state = StudioTransportState::Stopped;
    let reqs = requests(&mut v, CleanupAction::CleanGapsNow);
    assert_eq!(
        kind_of(&reqs),
        StudioAnalysisKind::CleanLineGaps {
            pause_ms: 500,
            preview: false,
            skip_ids: Vec::new(),
        }
    );
    assert_eq!(v.cleanup.applying, Some((Tool::Gaps, 0)));
}
