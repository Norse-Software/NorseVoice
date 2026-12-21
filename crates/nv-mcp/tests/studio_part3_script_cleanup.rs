//! Tests for Part 3 Studio Script, Teleprompter, Line Takes, Clean-up, Loudness, and
//! Match-Voice MCP tools (D17.17, D17.19, D17.29).
//!
//! Uses a mock Unix socket IPC daemon (recording every received `Request`) to verify exact
//! protocol messages, `$HOME` non-hidden path safety for `load_script`, recording/pause locks,
//! preview vs write rate limiting, `reduce_breaths` `db` bounds (`-20..=-3`), `find_clicks`
//! read-only marker-only enforcement, `check_target` variants, and `choose_line_take`.

use nv_ipc::{
    LineTake, LineTakesGroup, MixerParamValue, PrompterMode, PrompterState, Request, Response,
    StudioAnalysisJobState, StudioAnalysisJobStatus, StudioAnalysisKind, StudioAnalysisResult,
    StudioCaller, StudioEditApplied, StudioFinding, StudioLoudnessStats, StudioScript,
    StudioScriptLine, StudioScriptSection, StudioStatus, StudioTakeDetail, StudioTakeState,
    StudioTakeSummary, StudioTargetCheck, StudioTargetCheckItem, StudioTransportState, recv, send,
};
use nv_mcp::{NorseVoiceMcp, tool_list};
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Default)]
struct MockState {
    transport: StudioTransportState,
    script: Option<StudioScript>,
    prompter: PrompterState,
    requests: Vec<Request>,
    next_step: u64,
    next_version: u64,
    next_job: u64,
    room_tone_captured: bool,
}

struct MockStudioDaemon {
    dir: PathBuf,
    home: PathBuf,
    socket: PathBuf,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockStudioDaemon {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-part3-mock-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let state = Arc::new(Mutex::new(MockState {
            transport: StudioTransportState::Stopped,
            script: None,
            prompter: PrompterState {
                loaded: false,
                mode: PrompterMode::Manual,
                wpm: 150,
                learned_wpm: None,
                line_index: 0,
                line_id: None,
                word_index: 0,
                current_take_no: 1,
                waiting_for_manual_pause: true,
                voice_active: true,
                follow_state: nv_ipc::FollowState::VoiceOnly,
                follow_on_cpu: false,
                visible: true,
                missing_only: false,
                retake_chapter: None,
            },
            requests: Vec::new(),
            next_step: 10,
            next_version: 1,
            next_job: 1,
            room_tone_captured: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let handle = {
            let state = Arc::clone(&state);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut w = stream.try_clone().unwrap();
                    let mut r = BufReader::new(stream);
                    let Ok(Some(Request::Hello { version, .. })) = recv::<Request>(&mut r) else {
                        continue;
                    };
                    let _ = send(
                        &mut w,
                        &Response::Hello {
                            version,
                            experimental: Default::default(),
                        },
                    );
                    while let Ok(Some(req)) = recv::<Request>(&mut r) {
                        let resp = handle_mock_request(&state, req);
                        if send(&mut w, &resp).is_err() {
                            break;
                        }
                    }
                }
            })
        };

        Self {
            dir,
            home,
            socket,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_home_dir(Some(self.socket.clone()), self.home.clone())
    }

    fn set_transport(&self, transport: StudioTransportState) {
        self.state.lock().unwrap().transport = transport;
    }

    fn take_requests(&self) -> Vec<Request> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }
}

impl Drop for MockStudioDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn handle_mock_request(state: &Arc<Mutex<MockState>>, req: Request) -> Response {
    let mut s = state.lock().unwrap();
    s.requests.push(req.clone());
    match req {
        Request::StudioStatus => Response::StudioStatus {
            status: StudioStatus {
                state: s.transport,
                take_id: Some("take-01".into()),
                take_name: Some("Episode 1".into()),
                rate: 48_000,
                ..StudioStatus::default()
            },
        },
        Request::StudioGetTake { take } => Response::StudioTake {
            take: StudioTakeDetail {
                summary: StudioTakeSummary {
                    id: take,
                    name: "Episode 1".into(),
                    path: PathBuf::from("take-01"),
                    started_iso: "2026-12-13T10:00:00".into(),
                    stopped_iso: Some("2026-12-13T10:01:00".into()),
                    rate: 48_000,
                    frames: 480_000,
                    duration_secs: 10.0,
                    edited_frames: 480_000,
                    edited_duration_secs: 10.0,
                    channels: 1,
                    tracks: vec![],
                    state: StudioTakeState::Complete,
                    size_bytes: 1_024_000,
                    marker_count: 0,
                    pause_count: 0,
                    has_edits: false,
                    edits_version: Some(s.next_version),
                },
                markers: vec![],
                pauses: vec![],
                edits: Default::default(),
                script_parts: Vec::new(),
                line_takes: vec![],
                room_tone: if s.room_tone_captured {
                    Some(nv_ipc::StudioRoomToneInfo {
                        captured: true,
                        from_frame: Some(24_000),
                        level_db: Some(-61.5),
                        filled_spans: 0,
                    })
                } else {
                    None
                },
                early_speech: Some(nv_ipc::StudioEarlySpeech {
                    cut_id: "c1".into(),
                    from: 0,
                    to: 144_000,
                    speech_from: 96_000,
                    track: "PodMic USB".into(),
                }),
            },
        },
        Request::StudioLoadScript { text, path, .. } => {
            let title = path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .or_else(|| Some("Inline Script".into()));
            let words = text
                .as_deref()
                .map(|t| t.split_whitespace().count())
                .unwrap_or(12);
            let script = StudioScript {
                title,
                path,
                sections: vec![StudioScriptSection {
                    index: 0,
                    level: 1,
                    title: "Intro".into(),
                    first_line: Some(0),
                }],
                lines: vec![
                    StudioScriptLine {
                        id: "L-1".into(),
                        index: 0,
                        section_index: Some(0),
                        section: Some("Intro".into()),
                        speaker: None,
                        text: "Welcome back.".into(),
                        word_count: 2,
                        notes: vec![],
                        has_manual_pause: false,
                        segments: vec![],
                    },
                    StudioScriptLine {
                        id: "L-2".into(),
                        index: 1,
                        section_index: Some(0),
                        section: Some("Intro".into()),
                        speaker: None,
                        text: "Let us begin.".into(),
                        word_count: 3,
                        notes: vec![],
                        has_manual_pause: true,
                        segments: vec![],
                    },
                ],
                total_words: words.max(5),
                estimated_secs: 4.5,
            };
            s.script = Some(script.clone());
            s.prompter.loaded = true;
            s.prompter.line_index = 0;
            s.prompter.line_id = Some("L-1".into());
            Response::StudioScript {
                script: Some(script),
                prompter: s.prompter.clone(),
            }
        }
        Request::StudioGetScript => Response::StudioScript {
            script: s.script.clone(),
            prompter: s.prompter.clone(),
        },
        Request::StudioPrompterStatus => Response::StudioPrompter {
            state: s.prompter.clone(),
        },
        Request::StudioPrompterSet {
            mode,
            wpm,
            line,
            visible,
            missing_only,
            ..
        } => {
            if let Some(m) = mode {
                s.prompter.mode = m;
            }
            if let Some(w) = wpm {
                s.prompter.wpm = w;
            }
            if let Some(l) = line {
                s.prompter.line_index = l;
                s.prompter.line_id = Some(format!("L-{}", l + 1));
            }
            if let Some(v) = visible {
                s.prompter.visible = v;
            }
            if let Some(mo) = missing_only {
                s.prompter.missing_only = mo;
            }
            Response::StudioPrompter {
                state: s.prompter.clone(),
            }
        }
        Request::StudioPrevLine { .. } => {
            if s.script.is_none() {
                return Response::Error {
                    message: "No script is loaded.".into(),
                };
            }
            s.prompter.waiting_for_manual_pause = false;
            if s.prompter.line_index > 0 {
                s.prompter.line_index -= 1;
                s.prompter.line_id = Some(format!("L-{}", s.prompter.line_index + 1));
            }
            Response::StudioPrompter {
                state: s.prompter.clone(),
            }
        }
        Request::StudioListLineTakes { take } => Response::StudioLineTakes {
            take,
            lines: vec![LineTakesGroup {
                line_id: "L-1".into(),
                line_index: 0,
                text: "Welcome back.".into(),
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
                        from_frame: 48_000,
                        to_frame: 96_000,
                        duration_secs: 1.0,
                        chosen: true,
                    },
                ],
            }],
        },
        Request::StudioSelectLineTake {
            take,
            line,
            take_no,
            by,
            ..
        } => {
            s.next_version += 1;
            s.next_step += 1;
            Response::StudioEditApplied {
                take,
                applied: StudioEditApplied {
                    version: s.next_version,
                    step: s.next_step,
                    by,
                    label: format!("Choose take {take_no} for {line}"),
                    edited_frames: 432_000,
                },
            }
        }
        Request::StudioRequestRetakeChapter {
            take,
            chapter,
            count_in_secs,
        } => Response::StudioPending {
            pending: nv_ipc::PendingConfirmation {
                id: "pend-retake".into(),
                summary: format!("The assistant asks to read chapter {chapter} again."),
                action: nv_ipc::PendingAction::RetakeChapter {
                    take,
                    chapter,
                    count_in_secs,
                },
                requested_by: StudioCaller::Agent,
                client: "mcp".into(),
                created_at: "2026-12-18T10:00:00".into(),
                expires_in_secs: Some(60),
                state: nv_ipc::PendingState::Pending,
            },
        },
        Request::StudioChooseChapterReading {
            take,
            chapter,
            reading,
            by,
            ..
        } => {
            s.next_version += 1;
            s.next_step += 1;
            Response::StudioEditApplied {
                take,
                applied: StudioEditApplied {
                    version: s.next_version,
                    step: s.next_step,
                    by,
                    label: format!("Use reading {reading} of chapter {chapter}"),
                    edited_frames: 96_000,
                },
            }
        }
        Request::StudioAnalyse { take, kind, by, .. } => {
            let result = match kind {
                StudioAnalysisKind::Silences { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![StudioFinding {
                        id: "sil-1".into(),
                        from_frame: 48_000,
                        to_frame: 120_000,
                        strength_db: Some(-62.0),
                        detail: "1.50 s silence".into(),
                    }],
                    loudness: None,
                    target_check: None,
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::TightenPauses { preview, .. } => {
                    let applied = if preview {
                        None
                    } else {
                        s.next_version += 1;
                        s.next_step += 1;
                        Some(StudioEditApplied {
                            version: s.next_version,
                            step: s.next_step,
                            by,
                            label: "Tighten pauses".into(),
                            edited_frames: 430_000,
                        })
                    };
                    StudioAnalysisResult {
                        take,
                        findings: vec![StudioFinding {
                            id: "pause-1".into(),
                            from_frame: 60_000,
                            to_frame: 108_000,
                            strength_db: Some(-60.0),
                            detail: "cut 1.00 s".into(),
                        }],
                        loudness: None,
                        target_check: None,
                        suggested_params: vec![],
                        applied,
                    }
                }
                StudioAnalysisKind::Breaths { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![StudioFinding {
                        id: "b1".into(),
                        from_frame: 24_000,
                        to_frame: 36_000,
                        strength_db: Some(-34.0),
                        detail: "breath".into(),
                    }],
                    loudness: None,
                    target_check: None,
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::ReduceBreaths {
                    db,
                    preview,
                    skip_ids,
                } => {
                    let applied = if preview {
                        None
                    } else {
                        s.next_version += 1;
                        s.next_step += 1;
                        Some(StudioEditApplied {
                            version: s.next_version,
                            step: s.next_step,
                            by,
                            label: format!("Reduce breaths ({db} dB)"),
                            edited_frames: 480_000,
                        })
                    };
                    let mut findings = vec![
                        StudioFinding {
                            id: "b1".into(),
                            from_frame: 24_000,
                            to_frame: 36_000,
                            strength_db: Some(-34.0),
                            detail: "breath".into(),
                        },
                        StudioFinding {
                            id: "b2".into(),
                            from_frame: 72_000,
                            to_frame: 84_000,
                            strength_db: Some(-36.0),
                            detail: "breath".into(),
                        },
                    ];
                    findings.retain(|f| !skip_ids.contains(&f.id));
                    StudioAnalysisResult {
                        take,
                        findings,
                        loudness: None,
                        target_check: None,
                        suggested_params: vec![],
                        applied,
                    }
                }
                StudioAnalysisKind::Pops { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![StudioFinding {
                        id: "p1".into(),
                        from_frame: 12_000,
                        to_frame: 14_400,
                        strength_db: Some(-18.0),
                        detail: "plosive".into(),
                    }],
                    loudness: None,
                    target_check: None,
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::FixPops { ids, preview } => {
                    let applied = if preview {
                        None
                    } else {
                        s.next_version += 1;
                        s.next_step += 1;
                        Some(StudioEditApplied {
                            version: s.next_version,
                            step: s.next_step,
                            by,
                            label: "Fix pops".into(),
                            edited_frames: 480_000,
                        })
                    };
                    let count = ids.as_ref().map(|v| v.len()).unwrap_or(1);
                    StudioAnalysisResult {
                        take,
                        findings: (0..count)
                            .map(|i| StudioFinding {
                                id: format!("p{}", i + 1),
                                from_frame: 12_000,
                                to_frame: 14_400,
                                strength_db: Some(-18.0),
                                detail: "plosive".into(),
                            })
                            .collect(),
                        loudness: None,
                        target_check: None,
                        suggested_params: vec![],
                        applied,
                    }
                }
                StudioAnalysisKind::Clicks { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![StudioFinding {
                        id: "k1".into(),
                        from_frame: 96_000,
                        to_frame: 96_240,
                        strength_db: Some(-28.0),
                        detail: "mouth click (marker only)".into(),
                    }],
                    loudness: None,
                    target_check: None,
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::RoomTone {
                    capture_from,
                    on,
                    capture_only,
                } => {
                    s.room_tone_captured = true;
                    let findings = vec![StudioFinding {
                        id: "rt-capture".into(),
                        from_frame: capture_from.unwrap_or(0),
                        to_frame: capture_from.unwrap_or(0) + 48_000,
                        strength_db: Some(-61.5),
                        detail: "Captured room tone".into(),
                    }];
                    let applied = if capture_only {
                        None
                    } else {
                        s.next_version += 1;
                        s.next_step += 1;
                        Some(StudioEditApplied {
                            version: s.next_version,
                            step: s.next_step,
                            by,
                            label: if on {
                                "Enable room tone".into()
                            } else {
                                "Disable room tone".into()
                            },
                            edited_frames: 480_000,
                        })
                    };
                    StudioAnalysisResult {
                        take,
                        findings,
                        loudness: None,
                        target_check: None,
                        suggested_params: vec![],
                        applied,
                    }
                }
                StudioAnalysisKind::Loudness { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![],
                    loudness: Some(StudioLoudnessStats {
                        lufs_i: -16.2,
                        lufs_s_max: -13.1,
                        lufs_m_max: -11.4,
                        lra: 4.8,
                        true_peak_dbtp: -1.4,
                        rms_db: -20.1,
                        noise_floor_db: -64.5,
                    }),
                    target_check: None,
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::CheckTarget { target, .. } => StudioAnalysisResult {
                    take,
                    findings: vec![],
                    loudness: Some(StudioLoudnessStats {
                        lufs_i: -16.0,
                        lufs_s_max: -13.0,
                        lufs_m_max: -11.5,
                        lra: 4.5,
                        true_peak_dbtp: -1.2,
                        rms_db: -20.0,
                        noise_floor_db: -63.0,
                    }),
                    target_check: Some(StudioTargetCheck {
                        target,
                        passed: true,
                        items: vec![StudioTargetCheckItem {
                            name: "Integrated loudness".into(),
                            passed: true,
                            measured: "-16.0 LUFS".into(),
                            target: "-16.0 LUFS +/- 1.0".into(),
                        }],
                    }),
                    suggested_params: vec![],
                    applied: None,
                },
                StudioAnalysisKind::CleanLineGaps {
                    preview, pause_ms, ..
                } => {
                    let applied = (!preview).then(|| {
                        s.next_version += 1;
                        s.next_step += 1;
                        StudioEditApplied {
                            version: s.next_version,
                            step: s.next_step,
                            by,
                            label: "Clean gaps between lines".into(),
                            edited_frames: 400_000,
                        }
                    });
                    let finding = |id: &str, from_frame, to_frame, detail: String| StudioFinding {
                        id: id.into(),
                        from_frame,
                        to_frame,
                        strength_db: None,
                        detail,
                    };
                    StudioAnalysisResult {
                        take,
                        findings: vec![
                            finding("g1", 96_000, 192_000, "Line 1 \u{2192} line 2".into()),
                            finding("u1", 300_000, 300_000, "Speech runs across".into()),
                            finding(
                                nv_ipc::LINE_GAPS_SUMMARY_ID,
                                0,
                                0,
                                format!("1 gap, 1.5 s removed (pause {pause_ms} ms)"),
                            ),
                        ],
                        loudness: None,
                        target_check: None,
                        suggested_params: vec![],
                        applied,
                    }
                }
                StudioAnalysisKind::MatchVoice { .. } => StudioAnalysisResult {
                    take,
                    findings: vec![],
                    loudness: None,
                    target_check: None,
                    suggested_params: vec![
                        MixerParamValue {
                            id: "voice-eq.warmth".into(),
                            value: 1.5,
                        },
                        MixerParamValue {
                            id: "trim.gain".into(),
                            value: -2.0,
                        },
                    ],
                    applied: None,
                },
            };
            Response::StudioAnalysis { result }
        }
        Request::StudioAnalyseStart { .. } => {
            let job_id = format!("clean-{}", s.next_job);
            s.next_job += 1;
            Response::StudioAnalysisJob {
                job_id,
                fraction: 0.0,
            }
        }
        Request::StudioAnalyseCancel { job_id } => Response::StudioAnalysisJob {
            job_id,
            fraction: 0.5,
        },
        // clean-1 was cancelled, clean-2 (a breath preview) is done, clean-3 is still running,
        // clean-4 is a Reduce breaths that applied one step, clean-5 failed.
        Request::StudioAnalyseStatus { job_id } => {
            let done = |applied: Option<StudioEditApplied>| StudioAnalysisResult {
                take: "take-01".into(),
                findings: vec![StudioFinding {
                    id: "b1".into(),
                    from_frame: 48_000,
                    to_frame: 60_000,
                    strength_db: Some(-31.0),
                    detail: "Breath".into(),
                }],
                loudness: None,
                target_check: None,
                suggested_params: vec![],
                applied,
            };
            let status =
                |state, fraction, result, error: Option<&str>| Response::StudioAnalysisStatus {
                    status: Box::new(StudioAnalysisJobStatus {
                        job_id: job_id.clone(),
                        take: "take-01".into(),
                        state,
                        fraction,
                        result,
                        error: error.map(str::to_owned),
                    }),
                };
            match job_id.as_str() {
                "clean-1" => status(StudioAnalysisJobState::Cancelled, 0.5, None, None),
                "clean-2" => status(StudioAnalysisJobState::Done, 1.0, Some(done(None)), None),
                "clean-3" => status(StudioAnalysisJobState::Running, 0.25, None, None),
                "clean-4" => status(
                    StudioAnalysisJobState::Done,
                    1.0,
                    Some(done(Some(StudioEditApplied {
                        version: 3,
                        step: 7,
                        by: StudioCaller::Agent,
                        label: "Reduce breaths".into(),
                        edited_frames: 480_000,
                    }))),
                    None,
                ),
                "clean-5" => status(
                    StudioAnalysisJobState::Failed,
                    0.4,
                    None,
                    Some("the take could not be read"),
                ),
                other => Response::Error {
                    message: format!("There is no analysis job called {other:?}."),
                },
            }
        }
        other => Response::Error {
            message: format!("unexpected mock request: {other:?}"),
        },
    }
}

fn args(v: J) -> Map<String, J> {
    match v {
        J::Object(m) => m,
        _ => panic!("arguments must be a JSON object"),
    }
}

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let r: CallToolResult = mcp.call_tool_blocking(tool, Some(&args(a)));
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (r.is_error != Some(true), text)
}

fn ok_json(mcp: &NorseVoiceMcp, tool: &str, a: J) -> J {
    let (ok, text) = call(mcp, tool, a);
    assert!(ok, "{tool} failed: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool} returned non-JSON ({e}): {text}"))
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

#[test]
fn load_script_enforces_home_non_hidden_path_safety_and_recording_lock() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();

    let outside_dir = mock.dir.join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::create_dir_all(mock.home.join("docs")).unwrap();
    fs::create_dir_all(mock.home.join(".hidden")).unwrap();

    let visible_md = mock.home.join("docs/intro.md");
    let visible_txt = mock.home.join("script.txt");
    let hidden_dotfile = mock.home.join(".env.txt");
    let hidden_subdir = mock.home.join(".hidden/secret.md");
    let outside_txt = outside_dir.join("outside.txt");
    let non_script = mock.home.join("docs/data.json");

    fs::write(&visible_md, "# Intro\nWelcome.\n").unwrap();
    fs::write(&visible_txt, "Line one.\n").unwrap();
    fs::write(&hidden_dotfile, "hidden").unwrap();
    fs::write(&hidden_subdir, "hidden").unwrap();
    fs::write(&outside_txt, "outside").unwrap();
    fs::write(&non_script, "{}").unwrap();

    // Reject both, neither, hidden files, hidden dirs, traversal, outside $HOME, and non-script ext.
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "text": "hi", "path": visible_txt.to_str().unwrap() })
        )
        .contains("not both")
    );
    assert!(refused(&mcp, "load_script", json!({})).contains("either"));
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "path": hidden_dotfile.to_str().unwrap() })
        )
        .contains("hidden")
    );
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "path": hidden_subdir.to_str().unwrap() })
        )
        .contains("hidden")
    );
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "path": format!("{}/../outside/outside.txt", mock.home.display()) })
        )
        .contains("..")
    );
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "path": outside_txt.to_str().unwrap() })
        )
        .contains("outside $HOME")
    );
    assert!(
        refused(
            &mcp,
            "load_script",
            json!({ "path": non_script.to_str().unwrap() })
        )
        .contains(".txt or .md")
    );

    #[cfg(unix)]
    {
        let escape_link = mock.home.join("docs/escape.txt");
        std::os::unix::fs::symlink(&outside_txt, &escape_link).unwrap();
        assert!(
            refused(
                &mcp,
                "load_script",
                json!({ "path": escape_link.to_str().unwrap() })
            )
            .contains("outside $HOME")
        );
    }

    // Valid visible .md inside $HOME succeeds and forwards canonical path to StudioLoadScript.
    let loaded = ok_json(
        &mcp,
        "load_script",
        json!({ "path": visible_md.to_str().unwrap() }),
    );
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["line_count"], 2);
    assert_eq!(loaded["section_count"], 1);
    assert_eq!(loaded["estimated_secs"], 4.5);

    // Valid ~/script.txt works too.
    let loaded_tilde = ok_json(&mcp, "load_script", json!({ "path": "~/script.txt" }));
    assert_eq!(loaded_tilde["loaded"], true);

    // Inline text works too.
    let loaded_inline = ok_json(
        &mcp,
        "load_script",
        json!({ "text": "# Part 1\nHello world.", "one_line_per_row": true }),
    );
    assert_eq!(loaded_inline["loaded"], true);

    let reqs = mock.take_requests();
    let load_reqs: Vec<&Request> = reqs
        .iter()
        .filter(|r| matches!(r, Request::StudioLoadScript { .. }))
        .collect();
    assert_eq!(load_reqs.len(), 3);
    assert!(matches!(
        load_reqs[0],
        Request::StudioLoadScript {
            text: None,
            path: Some(p),
            one_line_per_row: false,
            by: StudioCaller::Agent,
        } if *p == fs::canonicalize(&visible_md).unwrap()
    ));
    assert!(matches!(
        load_reqs[2],
        Request::StudioLoadScript {
            text: Some(t),
            path: None,
            one_line_per_row: true,
            by: StudioCaller::Agent,
        } if t == "# Part 1\nHello world."
    ));

    // Blocked while recording or paused (D17.29).
    mock.set_transport(StudioTransportState::Recording);
    assert!(
        refused(&mcp, "load_script", json!({ "text": "blocked" })).contains("recording is active")
    );
    mock.set_transport(StudioTransportState::Paused);
    assert!(
        refused(&mcp, "load_script", json!({ "text": "blocked" })).contains("active or paused")
    );
}

#[test]
fn script_prompter_set_validation_recording_lock_and_line_takes() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();

    // get_script before loading returns loaded = false (read-only).
    let empty = ok_json(&mcp, "get_script", json!({}));
    assert_eq!(empty["loaded"], false);

    ok_json(
        &mcp,
        "load_script",
        json!({ "text": "First line.\nSecond line." }),
    );
    let script = ok_json(&mcp, "get_script", json!({}));
    assert_eq!(script["loaded"], true);
    assert_eq!(script["lines"][0]["id"], "L-1");

    // Validation errors on prompter_set do not consume write budget.
    assert!(refused(&mcp, "prompter_set", json!({})).contains("at least one"));
    assert!(
        refused(&mcp, "prompter_set", json!({ "mode": "turbo" }))
            .contains("Invalid teleprompter mode")
    );
    assert!(refused(&mcp, "prompter_set", json!({ "wpm": 89 })).contains("90 and 220"));
    assert!(refused(&mcp, "prompter_set", json!({ "wpm": 221 })).contains("90 and 220"));
    assert!(refused(&mcp, "prompter_set", json!({ "line": -1 })).contains("whole number"));
    assert!(refused(&mcp, "prompter_set", json!({ "line": 99 })).contains("out of range"));

    // Valid prompter_set when stopped/idle.
    let updated = ok_json(
        &mcp,
        "prompter_set",
        json!({ "mode": "fixed-speed", "wpm": 165, "line": 1 }),
    );
    assert_eq!(updated["mode"], "fixed-speed");
    assert_eq!(updated["wpm"], 165);
    assert_eq!(updated["line_index"], 1);
    assert_eq!(updated["line_id"], "L-2");

    // prompter_status is read-only and surfaces voice_active + waiting_for_manual_pause.
    let status = ok_json(&mcp, "prompter_status", json!({}));
    assert_eq!(status["wpm"], 165);
    assert_eq!(status["voice_active"], true);
    assert_eq!(status["waiting_for_manual_pause"], true);

    // prompter_prev_line works when idle/stopped and clears waiting_for_manual_pause.
    let prev = ok_json(&mcp, "prompter_prev_line", json!({}));
    assert_eq!(prev["line_index"], 0);
    assert_eq!(prev["line_id"], "L-1");
    assert_eq!(prev["waiting_for_manual_pause"], false);

    // In Recording/CountIn: mode and line are blocked, wpm/visible and prompter_prev_line are allowed.
    for state in [
        StudioTransportState::CountIn,
        StudioTransportState::Recording,
    ] {
        // At most 5 changes a second.
        std::thread::sleep(std::time::Duration::from_millis(1050));
        mock.set_transport(state);
        assert!(
            refused(&mcp, "prompter_set", json!({ "mode": "manual" })).contains("Stop or pause"),
            "prompter_set mode must be blocked in {state:?}"
        );
        assert!(
            refused(&mcp, "prompter_set", json!({ "line": 0 })).contains("Stop or pause"),
            "prompter_set line must be blocked in {state:?}"
        );
        let wpm_ok = ok_json(&mcp, "prompter_set", json!({ "wpm": 145 }));
        assert_eq!(wpm_ok["wpm"], 145);
        let prev = ok_json(&mcp, "prompter_prev_line", json!({}));
        assert_eq!(prev["line_index"], 0);
    }

    // While Paused: mode, wpm, line, and prompter_prev_line are all allowed!
    mock.set_transport(StudioTransportState::Paused);
    std::thread::sleep(std::time::Duration::from_millis(1050));
    let paused_set = ok_json(
        &mcp,
        "prompter_set",
        json!({ "mode": "manual", "wpm": 155, "line": 1 }),
    );
    assert_eq!(paused_set["mode"], "manual");
    assert_eq!(paused_set["wpm"], 155);
    assert_eq!(paused_set["line_index"], 1);
    let paused_prev = ok_json(&mcp, "prompter_prev_line", json!({}));
    assert_eq!(paused_prev["line_index"], 0);

    // Back to stopped: list_line_takes & choose_line_take work.
    mock.set_transport(StudioTransportState::Stopped);
    let takes = ok_json(&mcp, "list_line_takes", json!({ "take": "take-01" }));
    assert_eq!(takes["line_count"], 1);
    assert_eq!(takes["lines"][0]["takes"].as_array().unwrap().len(), 2);
    assert_eq!(takes["lines"][0]["takes"][0]["from_secs"], 0.0);
    assert_eq!(takes["lines"][0]["takes"][0]["to_secs"], 1.0);

    assert!(
        refused(
            &mcp,
            "choose_line_take",
            json!({ "take": "take-01", "line": "L-1", "take_no": 0 })
        )
        .contains("at least 1")
    );
    let chosen = ok_json(
        &mcp,
        "choose_line_take",
        json!({ "take": "take-01", "line": "L-1", "take_no": 1, "expect_version": 1 }),
    );
    assert_eq!(chosen["undoable"], true);
    assert_eq!(chosen["line"], "L-1");
    assert_eq!(chosen["take_no"], 1);
    let none = refused(&mcp, "cut_unused_takes", json!({ "take": "take-01" }));
    assert!(none.contains("no unused takes"), "{none}");

    let reqs = mock.take_requests();
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioSelectLineTake {
            take,
            line,
            take_no: 1,
            by: StudioCaller::Agent,
            expect_version: Some(1),
        } if take == "take-01" && line == "L-1"
    )));
}

#[test]
fn cleanup_tools_enforce_preview_vs_write_db_bounds_clicks_readonly_and_targets() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();

    // Read-only analysis tools (including preview=true and find_clicks) do NOT hit the 5 writes/sec limit.
    for _ in 0..7 {
        let clicks = ok_json(&mcp, "find_clicks", json!({ "take": "take-01" }));
        assert_eq!(clicks["markers_only"], true);
        assert_eq!(clicks["finding_count"], 1);
        assert!(clicks["findings"][0]["from_secs"].is_f64());
        assert!(clicks["findings"][0]["to_secs"].is_f64());
        let clicks_note = clicks["note"].as_str().unwrap();
        assert!(clicks_note.contains("add_marker"), "{clicks_note}");
        assert!(!clicks_note.contains("edit_batch"), "{clicks_note}");
        assert!(clicks.get("applied").is_none());

        let silences = ok_json(&mcp, "find_silences", json!({ "take": "take-01" }));
        assert_eq!(silences["findings"][0]["from_secs"], 1.0);
        assert_eq!(silences["findings"][0]["to_secs"], 2.5);

        let preview_tp = ok_json(
            &mcp,
            "tighten_pauses",
            json!({ "take": "take-01", "longer_than_s": 0.8, "to_s": 0.4, "preview": true }),
        );
        assert_eq!(preview_tp["preview"], true);
        assert_eq!(preview_tp["applied"], J::Null);
        assert_eq!(preview_tp["undoable"], false);
        assert!(preview_tp["findings"][0]["from_secs"].is_f64());

        let preview_rb = ok_json(
            &mcp,
            "reduce_breaths",
            json!({ "take": "take-01", "db": -12.0, "preview": true }),
        );
        assert_eq!(preview_rb["preview"], true);
        assert_eq!(preview_rb["applied"], J::Null);

        let preview_fp = ok_json(
            &mcp,
            "fix_pops",
            json!({ "take": "take-01", "preview": true }),
        );
        assert_eq!(preview_fp["preview"], true);
        assert_eq!(preview_fp["applied"], J::Null);
    }

    // Check reduce_breaths db bounds (-20.0..=-3.0).
    for bad_db in [-20.5, -2.5, 0.0, 4.0] {
        assert!(
            refused(
                &mcp,
                "reduce_breaths",
                json!({ "take": "take-01", "db": bad_db })
            )
            .contains("-20 and -3"),
            "db={bad_db} should be refused"
        );
    }
    assert_eq!(
        ok_json(
            &mcp,
            "reduce_breaths",
            json!({ "take": "take-01", "db": -20.0, "preview": true })
        )["db"],
        -20.0
    );
    assert_eq!(
        ok_json(
            &mcp,
            "reduce_breaths",
            json!({ "take": "take-01", "db": -3.0, "preview": true })
        )["db"],
        -3.0
    );

    // tighten_pauses rejects to_s >= longer_than_s.
    assert!(
        refused(
            &mcp,
            "tighten_pauses",
            json!({ "take": "take-01", "longer_than_s": 0.5, "to_s": 0.5 })
        )
        .contains("strictly less")
    );

    // find_breaths & find_pops support seconds (converted via StudioGetTake rate) and reject inverted range.
    let breaths = ok_json(
        &mcp,
        "find_breaths",
        json!({ "take": "take-01", "from": 0.5, "to": "00:02.000" }),
    );
    assert_eq!(breaths["finding_count"], 1);
    assert_eq!(breaths["findings"][0]["from_secs"], 0.5);
    assert!(
        refused(
            &mcp,
            "find_pops",
            json!({ "take": "take-01", "from": 2.0, "to": 1.0 })
        )
        .contains("before end")
    );

    // fix_pops rejects empty ids array.
    assert!(refused(&mcp, "fix_pops", json!({ "take": "take-01", "ids": [] })).contains("empty"));

    // All 5 check_target variants succeed and unknown targets are refused.
    for target in ["youtube-voice", "youtube", "podcast", "acx", "ebu-r128"] {
        let checked = ok_json(
            &mcp,
            "check_target",
            json!({ "take": "take-01", "target": target }),
        );
        assert_eq!(checked["target"], target);
        assert_eq!(checked["target_check"]["passed"], true);
    }
    assert!(
        refused(
            &mcp,
            "check_target",
            json!({ "take": "take-01", "target": "tidal" })
        )
        .contains("Unknown target")
    );

    // measure_loudness and match_voice are read-only.
    let loud = ok_json(
        &mcp,
        "measure_loudness",
        json!({ "take": "take-01", "edited": false }),
    );
    assert_eq!(loud["edited"], false);
    assert_eq!(loud["loudness"]["lufs_i"], -16.2);

    let mv = ok_json(
        &mcp,
        "match_voice",
        json!({ "take": "take-01", "reference_take": "ref-01" }),
    );
    assert_eq!(mv["reference_take"], "ref-01");
    assert_eq!(mv["suggested_params"].as_array().unwrap().len(), 2);

    // Applying tighten_pauses, reduce_breaths, fix_pops, and fill_room_tone consumes writes (5/sec cap).
    let applied_tp = ok_json(
        &mcp,
        "tighten_pauses",
        json!({ "take": "take-01", "longer_than_s": 0.8, "to_s": 0.4 }),
    );
    assert_eq!(applied_tp["preview"], false);
    assert_eq!(applied_tp["undoable"], true);

    let applied_rb = ok_json(
        &mcp,
        "reduce_breaths",
        json!({ "take": "take-01", "db": -10.0 }),
    );
    assert_eq!(applied_rb["undoable"], true);

    let applied_fp = ok_json(
        &mcp,
        "fix_pops",
        json!({ "take": "take-01", "ids": ["p1"] }),
    );
    assert_eq!(applied_fp["undoable"], true);

    let applied_rt1 = ok_json(
        &mcp,
        "fill_room_tone",
        json!({ "take": "take-01", "on": true }),
    );
    assert_eq!(applied_rt1["undoable"], true);

    let applied_rt2 = ok_json(
        &mcp,
        "fill_room_tone",
        json!({ "take": "take-01", "on": false }),
    );
    assert_eq!(applied_rt2["undoable"], true);

    // 6th write within 1s hits rate limit.
    assert!(
        refused(
            &mcp,
            "fill_room_tone",
            json!({ "take": "take-01", "on": true })
        )
        .contains("at most 5 changes per second")
    );

    // Fresh MCP instance verifies recording lock blocks mutating clean-up writes.
    let mcp2 = mock.mcp();
    mock.set_transport(StudioTransportState::Recording);
    assert!(
        refused(
            &mcp2,
            "tighten_pauses",
            json!({ "take": "take-01", "longer_than_s": 0.8, "to_s": 0.4 })
        )
        .contains("active or paused")
    );
    assert!(
        refused(
            &mcp2,
            "fill_room_tone",
            json!({ "take": "take-01", "on": true })
        )
        .contains("active or paused")
    );
    // Read-only preview & find_clicks still work cleanly during recording.
    assert_eq!(
        ok_json(&mcp2, "find_clicks", json!({ "take": "take-01" }))["markers_only"],
        true
    );
    assert_eq!(
        ok_json(&mcp2, "find_silences", json!({ "take": "take-01" }))["finding_count"],
        1
    );

    let reqs = mock.take_requests();
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyse {
            kind: StudioAnalysisKind::Breaths {
                from: Some(24_000),
                to: Some(96_000),
            },
            ..
        }
    )));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyse {
            kind: StudioAnalysisKind::FixPops {
                ids: Some(ids),
                preview: false,
            },
            ..
        } if ids == &vec!["p1".to_string()]
    )));
}

#[test]
fn clean_line_gaps_previews_freely_applies_as_one_write_and_waits_for_the_recording() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();
    // Previews are reads: more than five in a row are fine.
    for _ in 0..7 {
        let p = ok_json(
            &mcp,
            "clean_line_gaps",
            json!({ "take": "take-01", "preview": true }),
        );
        assert_eq!(p["preview"], true);
        assert_eq!(p["undoable"], false);
        assert!(p["note"].as_str().unwrap().contains("1 gap, 1.5 s removed"));
    }
    for bad in [100, 2000] {
        let text = refused(
            &mcp,
            "clean_line_gaps",
            json!({ "take": "take-01", "pause_ms": bad }),
        );
        assert!(text.contains("250 to 1500"), "{text}");
    }
    let applied = ok_json(
        &mcp,
        "clean_line_gaps",
        json!({ "take": "take-01", "pause_ms": 700, "skip_ids": ["g2"], "expect_version": 0 }),
    );
    assert_eq!(applied["undoable"], true);
    assert!(applied["note"].as_str().unwrap().contains("one undoable"));
    let reqs = mock.take_requests();
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyse {
            kind: StudioAnalysisKind::CleanLineGaps {
                pause_ms: 700,
                preview: false,
                skip_ids,
            },
            by: StudioCaller::Agent,
            expect_version: Some(0),
            ..
        } if skip_ids == &vec!["g2".to_string()]
    )));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyse {
            kind: StudioAnalysisKind::CleanLineGaps {
                pause_ms: 500,
                preview: true,
                ..
            },
            expect_version: None,
            ..
        }
    )));

    mock.set_transport(StudioTransportState::Recording);
    let text = refused(&mcp, "clean_line_gaps", json!({ "take": "take-01" }));
    assert!(text.contains("active or paused"), "{text}");
    ok_json(
        &mcp,
        "clean_line_gaps",
        json!({ "take": "take-01", "preview": true }),
    );
}

#[test]
fn chapter_retake_is_only_asked_for_and_readings_are_chosen_when_stopped() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();

    let asked = ok_json(
        &mcp,
        "request_retake_chapter",
        json!({ "take": "take-01", "chapter": 2, "count_in_secs": 3 }),
    );
    assert_eq!(asked["pending_id"], "pend-retake");
    assert!(asked["note"].as_str().unwrap().contains("NOT started"));
    assert!(
        refused(
            &mcp,
            "request_retake_chapter",
            json!({ "take": "take-01", "chapter": 0 })
        )
        .contains("at least 1")
    );

    // Choosing a reading waits for the recording to stop.
    mock.set_transport(StudioTransportState::Recording);
    refused(
        &mcp,
        "choose_chapter_reading",
        json!({ "take": "take-01", "chapter": 2, "reading": 1 }),
    );
    mock.set_transport(StudioTransportState::Stopped);
    let chosen = ok_json(
        &mcp,
        "choose_chapter_reading",
        json!({ "take": "take-01", "chapter": 2, "reading": 1 }),
    );
    assert_eq!(chosen["undoable"], true);
    assert_eq!(chosen["reading"], 1);

    let reqs = mock.take_requests();
    // Never the request that records without the person.
    assert!(
        !reqs
            .iter()
            .any(|r| matches!(r, Request::StudioRetakeChapter { .. }))
    );
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioRequestRetakeChapter {
            chapter: 2,
            count_in_secs: Some(c),
            ..
        } if (*c - 3.0).abs() < 1e-6
    )));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioChooseChapterReading {
            chapter: 2,
            reading: 1,
            by: StudioCaller::Agent,
            ..
        }
    )));
}

#[test]
fn part3_tool_annotations_enforce_read_only_guarantees() {
    let tools = tool_list();
    let check_ro = |name: &str, expected_ro: bool| {
        let t = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        let ann = t.annotations.as_ref().expect("annotations present");
        assert_eq!(ann.read_only_hint, Some(expected_ro), "tool {name}");
        assert_eq!(ann.destructive_hint, Some(false), "tool {name}");
    };

    for ro in [
        "get_script",
        "prompter_status",
        "list_line_takes",
        "find_silences",
        "find_breaths",
        "find_pops",
        "find_clicks",
        "measure_loudness",
        "check_target",
        "match_voice",
        "analyse_status",
    ] {
        check_ro(ro, true);
    }

    for rw in [
        "load_script",
        "prompter_set",
        "prompter_prev_line",
        "choose_line_take",
        "tighten_pauses",
        "clean_line_gaps",
        "reduce_breaths",
        "fix_pops",
        "fill_room_tone",
        "analyse_start",
        "analyse_cancel",
    ] {
        check_ro(rw, false);
    }
}

#[test]
fn analyse_start_cancel_skip_ids_capture_only_and_get_take_room_tone() {
    let mock = MockStudioDaemon::start();
    let mcp = mock.mcp();

    // Validation errors on analyse_start do not waste write tokens.
    assert!(
        refused(
            &mcp,
            "analyse_start",
            json!({ "take": "take-01", "kind": "unknown" })
        )
        .contains("Unknown analysis kind")
    );
    assert!(
        refused(
            &mcp,
            "analyse_start",
            json!({ "take": "take-01", "kind": "tighten-pauses", "longer_than_s": 0.4, "to_s": 0.6 })
        )
        .contains("strictly less")
    );

    // Read-only background analysis job works even while recording is active.
    mock.set_transport(StudioTransportState::Recording);
    let job1 = ok_json(
        &mcp,
        "analyse_start",
        json!({ "take": "take-01", "kind": "silences", "min_s": 0.5 }),
    );
    assert_eq!(job1["job_id"], "clean-1");
    assert_eq!(job1["fraction"], 0.0);
    assert_eq!(job1["mutating"], false);

    // Mutating background analysis job is blocked during recording.
    assert!(
        refused(
            &mcp,
            "analyse_start",
            json!({ "take": "take-01", "kind": "reduce-breaths", "db": -10.0 })
        )
        .contains("active or paused")
    );
    // Preview mode is non-mutating and allowed.
    let job2 = ok_json(
        &mcp,
        "analyse_start",
        json!({ "take": "take-01", "kind": "reduce-breaths", "db": -10.0, "preview": true, "skip_ids": ["b2"] }),
    );
    assert_eq!(job2["job_id"], "clean-2");
    assert_eq!(job2["mutating"], false);

    // Cancel job1.
    let cancelled = ok_json(&mcp, "analyse_cancel", json!({ "job": "clean-1" }));
    assert_eq!(cancelled["job_id"], "clean-1");
    assert_eq!(cancelled["fraction"], 0.5);

    // analyse_status is read-only: it works while recording and spends no write token.
    let st1 = ok_json(&mcp, "analyse_status", json!({ "job": "clean-1" }));
    assert_eq!(st1["state"], "cancelled");
    assert!(st1["note"].as_str().unwrap().contains("cancelled"));
    let st2 = ok_json(&mcp, "analyse_status", json!({ "job_id": "clean-2" }));
    assert_eq!(st2["state"], "done");
    assert_eq!(st2["take"], "take-01");
    assert_eq!(st2["finding_count"], 1);
    assert_eq!(st2["findings"][0]["id"], "b1");
    assert!(st2["applied"].is_null());
    assert!(st2["note"].as_str().unwrap().contains("not changed"));
    let st3 = ok_json(&mcp, "analyse_status", json!({ "job": "clean-3" }));
    assert_eq!(st3["state"], "running");
    assert_eq!(st3["fraction"], 0.25);
    let st4 = ok_json(&mcp, "analyse_status", json!({ "job": "clean-4" }));
    assert_eq!(st4["state"], "done");
    assert_eq!(st4["applied"]["step"], 7);
    assert_eq!(st4["applied"]["label"], "Reduce breaths");
    assert!(st4["note"].as_str().unwrap().contains("undo step 7"));
    let st5 = ok_json(&mcp, "analyse_status", json!({ "job": "clean-5" }));
    assert_eq!(st5["state"], "failed");
    assert_eq!(st5["error"], "the take could not be read");
    assert!(
        refused(&mcp, "analyse_status", json!({ "job": "clean-404" })).contains("no analysis job")
    );
    assert!(refused(&mcp, "analyse_status", json!({})).contains("job"));

    mock.set_transport(StudioTransportState::Stopped);
    std::thread::sleep(std::time::Duration::from_millis(1050));

    // reduce_breaths forwards skip_ids and filters skipped findings.
    let rb = ok_json(
        &mcp,
        "reduce_breaths",
        json!({ "take": "take-01", "db": -9.0, "skip_ids": ["b2"] }),
    );
    assert_eq!(rb["finding_count"], 1);
    assert_eq!(rb["findings"][0]["id"], "b1");
    assert_eq!(rb["skip_ids"], json!(["b2"]));

    // fill_room_tone with capture_only: true works without requiring `on` and updates room_tone.
    let cap = ok_json(
        &mcp,
        "fill_room_tone",
        json!({ "take": "take-01", "capture_from": 0.5, "capture_only": true }),
    );
    assert_eq!(cap["capture_only"], true);
    assert_eq!(cap["undoable"], false);
    assert!(cap["applied"].is_null());

    let detail = ok_json(&mcp, "get_take", json!({ "take": "take-01" }));
    assert_eq!(detail["early_speech"]["cut_id"], "c1");
    assert_eq!(detail["early_speech"]["speech_from_secs"], 2.0);
    assert_eq!(detail["early_speech"]["to_secs"], 3.0);
    assert_eq!(detail["room_tone"]["captured"], true);
    assert_eq!(detail["room_tone"]["from_frame"], 24_000);
    assert_eq!(detail["room_tone"]["from_secs"], 0.5);
    assert_eq!(detail["room_tone"]["level_db"], -61.5);

    let reqs = mock.take_requests();
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyseStart {
            kind: StudioAnalysisKind::ReduceBreaths {
                preview: true,
                skip_ids,
                ..
            },
            by: StudioCaller::Agent,
            ..
        } if skip_ids == &vec!["b2".to_string()]
    )));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyseCancel { job_id } if job_id == "clean-1"
    )));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::StudioAnalyse {
            kind: StudioAnalysisKind::RoomTone {
                capture_from: Some(24_000),
                on: false,
                capture_only: true,
            },
            ..
        }
    )));
}
