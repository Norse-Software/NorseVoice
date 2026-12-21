//! Demo analysis and Clean up: made-up findings spread over the take, loudness numbers, a
//! platform check, and "apply" as one edit step on the take (preview first, D17.29). The answers
//! have the service's shape: Tighten pauses lists the stretches it would cut, targets use the
//! service's ids (`youtube-voice`, `youtube`, `podcast`, `acx`, `ebu-r128`) and texts, Fix pops
//! takes a list of ids, Reduce breaths and Fix pops are one step that cuts and silences nothing (as
//! the service's level changes), Room tone fills as one step, and mouth clicks are never cut.

use super::studio::{Handled, StudioDemo, frames};
use super::{studio_mixer, studio_takes};
use nv_ipc::{
    Event, MixerParamValue, ProcessingCancelRequest, ProcessingJobEvent, ProcessingJobResponse,
    ProcessingJobSpec, ProcessingJobStatus, ProcessingKind, ProcessingStartRequest,
    ProcessingState, ProcessingStatusRequest, ProcessingStatusResponse, Request, Response,
    StudioAnalysisKind, StudioAnalysisResult, StudioCaller, StudioEditOp, StudioFinding,
    StudioLoudnessStats, StudioNewMarker, StudioRoomToneInfo, StudioSilenceFill, StudioTargetCheck,
    StudioTargetCheckItem, TakeVersions, TrackVersionInfo, VersionInfo,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;

pub(super) static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

/// Findings `every` seconds, `len` seconds long, over a take of `secs` seconds.
fn spread(prefix: &str, secs: f64, every: f64, len: f64, detail: &str) -> Vec<StudioFinding> {
    let mut out = Vec::new();
    let mut at = every * 0.6;
    while at + len < secs && out.len() < 200 {
        out.push(StudioFinding {
            id: format!("{prefix}{}", out.len() + 1),
            from_frame: frames(at),
            to_frame: frames(at + len),
            strength_db: Some(-30.0 - (out.len() % 5) as f32 * 2.0),
            detail: detail.to_owned(),
        });
        at += every;
    }
    out
}

fn loudness() -> StudioLoudnessStats {
    StudioLoudnessStats {
        lufs_i: -17.8,
        lufs_s_max: -14.2,
        lufs_m_max: -11.9,
        lra: 6.4,
        true_peak_dbtp: -2.3,
        rms_db: -21.5,
        noise_floor_db: -66.0,
    }
}

fn check(target: &str) -> Result<StudioTargetCheck, String> {
    let item = |name: &str, passed: bool, measured: &str, target: &str| StudioTargetCheckItem {
        name: name.into(),
        passed,
        measured: measured.into(),
        target: target.into(),
    };
    let items = match target {
        "youtube-voice" | "podcast" => vec![
            item(
                "Integrated loudness",
                false,
                "-17.8 LUFS",
                "-16.0 LUFS (\u{00b1}1.0)",
            ),
            item("True peak", true, "-2.3 dBTP", "<= -1.0 dBTP"),
        ],
        "youtube" => vec![
            item(
                "Integrated loudness",
                false,
                "-17.8 LUFS",
                "-14.0 LUFS (\u{00b1}1.0)",
            ),
            item("True peak", true, "-2.3 dBTP", "<= -1.0 dBTP"),
        ],
        "acx" => vec![
            item("RMS", true, "-21.5 dBFS", "-23.0 to -18.0 dBFS"),
            item("Peak", false, "-2.3 dBFS", "<= -3.0 dBFS"),
            item("Noise floor", true, "-66.0 dBFS", "<= -60.0 dBFS"),
        ],
        "ebu-r128" => vec![
            item(
                "Integrated loudness",
                false,
                "-17.8 LUFS",
                "-23.0 LUFS (\u{00b1}0.5)",
            ),
            item("True peak", true, "-2.3 dBTP", "<= -1.0 dBTP"),
        ],
        other => {
            return Err(format!(
                "Unknown loudness target {other:?}. Valid targets: youtube-voice, youtube, \
                 podcast, acx, ebu-r128."
            ));
        }
    };
    Ok(StudioTargetCheck {
        target: target.into(),
        passed: items.iter().all(|i| i.passed),
        items,
    })
}

fn result(take: &str) -> StudioAnalysisResult {
    StudioAnalysisResult {
        take: take.into(),
        findings: Vec::new(),
        loudness: None,
        target_check: None,
        suggested_params: Vec::new(),
        applied: None,
    }
}

fn analyse(
    s: &mut StudioDemo,
    take: String,
    kind: StudioAnalysisKind,
    by: StudioCaller,
    expect: Option<u64>,
) -> Result<Response, String> {
    let t = s
        .takes
        .get(&take)
        .ok_or_else(|| format!("There is no take called {take}."))?;
    let secs = t.detail.summary.duration_secs;
    let first_track = t
        .detail
        .summary
        .tracks
        .first()
        .map(|x| x.name.clone())
        .unwrap_or_default();
    let mut r = result(&take);
    // The edit a non-preview run applies, as (label, ops).
    let mut apply: Option<(&str, Vec<StudioEditOp>)> = None;
    // Reduce breaths and Fix pops are level changes in the service's edit list. The IPC edit
    // state has no level changes yet, so the demo stands in with a step that changes nothing it
    // shows (the first track's shift, set to what it is): like the service, the app gets one
    // undoable step back, and nothing is cut or silenced.
    let current_shift = t
        .detail
        .edits
        .shifts
        .iter()
        .find(|x| x.track == first_track)
        .map_or(0, |x| x.samples);
    let level_step = || {
        vec![StudioEditOp::Shift {
            track: first_track.clone(),
            samples: current_shift,
        }]
    };
    let silence = |f: &[StudioFinding], fill| -> Vec<StudioEditOp> {
        f.iter()
            .map(|x| StudioEditOp::Silence {
                track: first_track.clone(),
                from: x.from_frame,
                to: x.to_frame,
                fill,
            })
            .collect()
    };
    match kind {
        StudioAnalysisKind::Silences { .. } => {
            r.findings = spread("sil", secs, 45.0, 2.4, "Quiet stretch");
        }
        StudioAnalysisKind::TightenPauses {
            longer_than_s,
            to_s,
            preview,
            ..
        } => {
            // Like the service: each finding is the stretch that would be cut, with half the
            // new length kept on each side of it.
            let pause = f64::from((longer_than_s + 0.8).max(to_s + 0.1));
            let keep = f64::from(to_s);
            r.findings = spread("tp", secs, 60.0, pause, "")
                .into_iter()
                .map(|mut f| {
                    f.from_frame += frames(keep / 2.0);
                    f.to_frame -= frames(keep / 2.0);
                    f.detail = format!(
                        "Cut {:.2}s of {pause:.2}s pause (keeping {keep:.2}s)",
                        pause - keep
                    );
                    f
                })
                .collect();
            if !preview {
                let ops = r
                    .findings
                    .iter()
                    .map(|f| StudioEditOp::Cut {
                        from: f.from_frame,
                        to: f.to_frame,
                        why: "pace".into(),
                    })
                    .collect();
                apply = Some(("Tighten pauses", ops));
            }
        }
        StudioAnalysisKind::Breaths { .. } => {
            r.findings = spread("br", secs, 9.0, 0.35, "Breath");
        }
        StudioAnalysisKind::ReduceBreaths {
            db,
            preview,
            skip_ids,
        } => {
            if !(-20.0..=-3.0).contains(&db) {
                return Err(format!(
                    "Breaths can be lowered by 3 to 20 dB, not {}.",
                    -db
                ));
            }
            let detail = if preview {
                format!("Breath (preview {db:+.1} dB)")
            } else {
                format!("Breath (lowered {db:+.1} dB in the edit list)")
            };
            r.findings = spread("br", secs, 9.0, 0.35, &detail);
            if !skip_ids.is_empty() {
                r.findings.retain(|f| !skip_ids.contains(&f.id));
            }
            if !preview && !r.findings.is_empty() {
                apply = Some(("Reduce breaths", level_step()));
            }
        }
        StudioAnalysisKind::Pops { .. } => {
            r.findings = spread("pop", secs, 140.0, 0.04, "Pop");
        }
        StudioAnalysisKind::FixPops { ids, preview } => {
            let detail = if preview {
                "Plosive pop (preview)"
            } else {
                "Plosive pop (softened -10.0 dB in the edit list)"
            };
            r.findings = spread("pop", secs, 140.0, 0.04, detail);
            if let Some(ids) = ids {
                r.findings.retain(|f| ids.contains(&f.id));
            }
            if !preview && !r.findings.is_empty() {
                apply = Some(("Fix pops", level_step()));
            }
        }
        StudioAnalysisKind::Clicks { .. } => {
            r.findings = spread("click", secs, 75.0, 0.01, "Mouth click");
        }
        StudioAnalysisKind::RoomTone {
            capture_from,
            on,
            capture_only,
        } => {
            if let Some(from) = capture_from
                && from >= t.detail.summary.frames
            {
                return Err(format!(
                    "capture_from frame {from} is past end of take ({} frames).",
                    t.detail.summary.frames
                ));
            }
            let edits = &t.detail.edits;
            let had_capture = t.detail.room_tone.as_ref().is_some_and(|rt| rt.captured);
            let do_capture = capture_from.is_some() || capture_only || (on && !had_capture);
            let mut captured_at: Option<(u64, f32)> = None;
            if do_capture {
                let from = capture_from.unwrap_or(frames(1.0));
                captured_at = Some((from, -66.0));
                r.findings.push(StudioFinding {
                    id: "rt-capture".into(),
                    from_frame: from,
                    to_frame: from + frames(if capture_from.is_some() { 10.0 } else { 2.0 }),
                    strength_db: Some(-66.0),
                    detail: "Captured room tone (RMS -66.0 dBFS, peak -58.2 dBFS)".into(),
                });
            }
            if capture_only {
                let filled_spans = edits
                    .silences
                    .iter()
                    .filter(|x| x.fill == StudioSilenceFill::RoomTone)
                    .count();
                let t_mut = s.takes.get_mut(&take)?;
                t_mut.detail.room_tone = Some(StudioRoomToneInfo {
                    captured: true,
                    from_frame: captured_at.map(|(f, _)| f),
                    level_db: captured_at.map(|(_, db)| db),
                    filled_spans,
                });
                return Ok(Response::StudioAnalysis { result: r });
            }
            let mut ops = Vec::new();
            if on {
                // Digital silences become room tone, and quiet stretches no cut covers are
                // filled.
                for x in edits
                    .silences
                    .iter()
                    .filter(|x| x.fill == StudioSilenceFill::Digital)
                {
                    ops.push(StudioEditOp::RemoveSilence { id: x.id.clone() });
                    ops.push(StudioEditOp::Silence {
                        track: x.track.clone(),
                        from: x.from,
                        to: x.to,
                        fill: StudioSilenceFill::RoomTone,
                    });
                }
                let covered = |a: u64, b: u64| {
                    edits.cuts.iter().any(|c| c.from < b && a < c.to)
                        || edits.silences.iter().any(|x| x.from < b && a < x.to)
                };
                let quiet = spread("rt", secs, 45.0, 2.4, "Filled silence with room tone");
                for f in quiet.iter().filter(|f| !covered(f.from_frame, f.to_frame)) {
                    ops.extend(silence(
                        std::slice::from_ref(f),
                        StudioSilenceFill::RoomTone,
                    ));
                    r.findings.push(f.clone());
                }
            } else {
                for x in edits
                    .silences
                    .iter()
                    .filter(|x| x.fill == StudioSilenceFill::RoomTone)
                {
                    ops.push(StudioEditOp::RemoveSilence { id: x.id.clone() });
                }
            }
            if !ops.is_empty() {
                let label = if on {
                    "Fill room tone"
                } else {
                    "Remove room tone"
                };
                apply = Some((label, ops));
            }
            if let Some((label, ops)) = apply.take() {
                let applied = s.takes.edit(&take, label, by, expect, &ops)?;
                studio_takes::edited(s, take.clone(), applied.clone());
                r.applied = Some(applied);
            }
            let t_mut = s.takes.get_mut(&take)?;
            let prev = t_mut.detail.room_tone.clone().unwrap_or_default();
            let filled_spans = t_mut
                .detail
                .edits
                .silences
                .iter()
                .filter(|x| x.fill == StudioSilenceFill::RoomTone)
                .count();
            t_mut.detail.room_tone = Some(StudioRoomToneInfo {
                captured: prev.captured || captured_at.is_some(),
                from_frame: captured_at.map(|(f, _)| f).or(prev.from_frame),
                level_db: captured_at.map(|(_, db)| db).or(prev.level_db),
                filled_spans,
            });
            return Ok(Response::StudioAnalysis { result: r });
        }
        StudioAnalysisKind::CleanLineGaps {
            pause_ms,
            preview,
            skip_ids,
        } => {
            // Like the service: one gap per line change (a second around it), the middle cut so
            // `pause_ms` is left, all of it room tone; refused without teleprompter lines.
            let mut changes: Vec<u64> = t
                .detail
                .line_takes
                .iter()
                .flat_map(|g| g.takes.iter().map(|x| x.from_frame))
                .filter(|&f| f > 0)
                .collect();
            if changes.is_empty() && t.detail.line_takes.is_empty() {
                return Err(
                    "This take has no teleprompter lines, so there are no line changes \
                     to clean. Tighten pauses shortens long pauses in any recording."
                        .into(),
                );
            }
            changes.sort_unstable();
            changes.dedup();
            let keep = frames(f64::from(pause_ms) / 1000.0);
            let mut ops = Vec::new();
            let mut removed = 0u64;
            for (i, &at) in changes.iter().enumerate() {
                let from = at.saturating_sub(frames(0.4));
                let to = at + frames(0.6);
                let id = format!("g{}", i + 1);
                let cut = (to - from).saturating_sub(keep);
                r.findings.push(StudioFinding {
                    id: id.clone(),
                    from_frame: from,
                    to_frame: to,
                    strength_db: None,
                    detail: format!(
                        "Line {} \u{2192} line {}: 1.00 s becomes {:.2} s of room tone",
                        i + 1,
                        i + 2,
                        (to - from - cut) as f64 / 48_000.0
                    ),
                });
                if skip_ids.contains(&id) {
                    continue;
                }
                removed += cut;
                ops.push(StudioEditOp::Silence {
                    track: first_track.clone(),
                    from,
                    to,
                    fill: StudioSilenceFill::RoomTone,
                });
                if cut > 0 {
                    let a = from + (keep / 2);
                    ops.push(StudioEditOp::Cut {
                        from: a,
                        to: a + cut,
                        why: "line-gap".into(),
                    });
                }
            }
            let n = changes.len() - skip_ids.len().min(changes.len());
            r.findings.push(StudioFinding {
                id: nv_ipc::LINE_GAPS_SUMMARY_ID.into(),
                from_frame: 0,
                to_frame: 0,
                strength_db: None,
                detail: format!(
                    "{n} {}, {:.1} s removed (pause {:.2} s)",
                    if n == 1 { "gap" } else { "gaps" },
                    removed as f64 / 48_000.0,
                    f64::from(pause_ms) / 1000.0
                ),
            });
            if !preview && !ops.is_empty() {
                apply = Some(("Clean gaps between lines", ops));
            }
        }
        StudioAnalysisKind::Loudness { .. } => r.loudness = Some(loudness()),
        StudioAnalysisKind::CheckTarget { target, .. } => {
            r.loudness = Some(loudness());
            r.target_check = Some(check(&target)?);
        }
        StudioAnalysisKind::MatchVoice { reference_take } => {
            if s.takes.get(&reference_take).is_none() {
                return Err(format!(
                    "There is no take called {reference_take} to match."
                ));
            }
            // The service's set: Voice EQ on, the four named controls, and the level.
            r.suggested_params = [
                ("voice-eq.enabled", 1.0),
                ("voice-eq.warmth", 1.5),
                ("voice-eq.mud-cut", -1.0),
                ("voice-eq.presence", -2.0),
                ("voice-eq.air", 1.0),
                ("trim.gain", 0.8),
            ]
            .into_iter()
            .map(|(id, value)| MixerParamValue {
                id: id.into(),
                value,
            })
            .collect();
        }
    }
    if let Some((label, ops)) = apply {
        let applied = s.takes.edit(&take, label, by, expect, &ops)?;
        studio_takes::edited(s, take, applied.clone());
        r.applied = Some(applied);
    }
    Ok(Response::StudioAnalysis { result: r })
}

/// Answers analysis requests, plus Clean up's async jobs and batch helpers when not handled
/// upstream.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    match req {
        Request::StudioAnalyse {
            take,
            kind,
            by,
            expect_version,
        } => Handled::Done(analyse(s, take, kind, by, expect_version)),
        Request::StudioAnalyseStart { take, kind, by } => {
            Handled::Done(analyse_start(s, take, kind, by))
        }
        Request::StudioAnalyseCancel { job_id } => {
            s.emit(Event::StudioAnalysisDone {
                job_id: job_id.clone(),
                take: String::new(),
                result: None,
                error: None,
                cancelled: true,
            });
            Handled::Done(Ok(Response::StudioAnalysisJob {
                job_id,
                fraction: 1.0,
            }))
        }
        Request::StudioMixerSetMany {
            channel,
            params,
            label: _,
            by,
        } => Handled::Done(mixer_set_many(s, channel, params, by)),
        Request::StudioAddTakeMarkers {
            take,
            markers,
            label,
            by,
        } => Handled::Done(add_take_markers(s, take, markers, label, by)),
        Request::ProcessingStart(r) => {
            if matches!(r.job, ProcessingJobSpec::Transcribe { .. }) {
                Handled::Pass(Request::ProcessingStart(r))
            } else {
                Handled::Done(processing_start(s, r))
            }
        }
        Request::ProcessingCancel(r) => {
            let owned = {
                let guard = demo_enhance().lock().unwrap();
                guard
                    .get(&demo_key(s))
                    .is_some_and(|st| st.jobs.iter().any(|j| j.id == r.job))
            };
            if owned {
                Handled::Done(processing_cancel(s, r))
            } else {
                Handled::Pass(Request::ProcessingCancel(r))
            }
        }
        Request::ProcessingStatus(r) => Handled::Done(processing_status(s, r)),
        other => Handled::Pass(other),
    }
}

#[derive(Default)]
pub(super) struct DemoEnhanceState {
    jobs: Vec<ProcessingJobStatus>,
    pub(super) versions: BTreeMap<String, TakeVersions>,
    listen_enhanced: bool,
    listen_take: Option<String>,
    listen_strength: f32,
    listen_warning: Option<String>,
}

static DEMO_ENHANCE: OnceLock<Mutex<HashMap<(ThreadId, usize), DemoEnhanceState>>> =
    OnceLock::new();

pub(super) fn demo_enhance() -> &'static Mutex<HashMap<(ThreadId, usize), DemoEnhanceState>> {
    DEMO_ENHANCE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn demo_key(s: &StudioDemo) -> (ThreadId, usize) {
    (std::thread::current().id(), s as *const StudioDemo as usize)
}

fn demo_voice_tracks(t: &super::studio_takes::DemoTake) -> Vec<String> {
    t.detail
        .summary
        .tracks
        .iter()
        .filter(|x| x.file != "Soundboard.wav" && x.name != "Soundboard")
        .map(|x| x.file.clone())
        .collect()
}

pub(super) fn build_demo_versions(
    take_id: &str,
    voice: &[String],
    existing: Option<&TakeVersions>,
) -> TakeVersions {
    let tracks = voice
        .iter()
        .map(|file| {
            existing
                .and_then(|tv| tv.tracks.iter().find(|t| t.file == *file))
                .cloned()
                .unwrap_or_else(|| TrackVersionInfo {
                    file: file.clone(),
                    selected: "original".into(),
                    versions: Vec::new(),
                })
        })
        .collect();
    TakeVersions {
        take: take_id.to_owned(),
        tracks,
    }
}

fn processing_start(s: &mut StudioDemo, r: ProcessingStartRequest) -> Result<Response, String> {
    match r.job {
        ProcessingJobSpec::ChooseVersion {
            take,
            track,
            version,
            strength,
        } => demo_choose_version(
            s,
            &take,
            track.as_deref(),
            version.as_deref(),
            strength,
            r.by,
        ),
        ProcessingJobSpec::PreviewAudition {
            take,
            enhanced,
            strength,
            ..
        } => {
            if !(strength.is_finite() && (0.0..=1.0).contains(&strength)) {
                return Err("strength must be between 0 and 1.".into());
            }
            Ok(Response::ProcessingJob(ProcessingJobResponse {
                job: ProcessingJobStatus {
                    id: "preview-audition".into(),
                    kind: ProcessingKind::PreviewAudition,
                    take,
                    tracks: Vec::new(),
                    model: String::new(),
                    by: r.by,
                    state: ProcessingState::Completed,
                    progress: 1.0,
                    done_s: 0.0,
                    total_s: 0.0,
                    eta_s: None,
                    backend: Some("cpu".into()),
                    device: Some("CPU (4 threads)".into()),
                    preview: true,
                    strength: Some(strength),
                    outputs: Vec::new(),
                    version: Some(if enhanced { "enhanced" } else { "original" }.into()),
                    versions: None,
                    lufs_pair: None,
                    error: None,
                    note: None,
                },
            }))
        }
        ProcessingJobSpec::Enhance {
            take,
            track,
            strength,
            preview,
            model,
        } => {
            let t = s
                .takes
                .get(&take)
                .ok_or_else(|| format!("There is no take called {take}."))?;
            if let Some(st) = strength
                && !(st.is_finite() && (0.0..=1.0).contains(&st))
            {
                return Err("strength must be between 0 and 1.".into());
            }
            if s.transport.is_open() && s.transport.take_id() == Some(take.as_str()) {
                return Err(format!(
                    "Take \"{take}\" is being recorded now; process it after the recording stops."
                ));
            }
            let voice = demo_voice_tracks(t);
            let tracks = match track {
                Some(want) => {
                    let found = t
                        .detail
                        .summary
                        .tracks
                        .iter()
                        .find(|tr| tr.file == want || tr.name.eq_ignore_ascii_case(&want))
                        .ok_or_else(|| format!("Take \"{take}\" has no track \"{want}\"."))?;
                    vec![found.file.clone()]
                }
                None => voice.clone(),
            };
            let total_s = match preview {
                Some(p) => {
                    p.to_frame.saturating_sub(p.from_frame) as f64
                        / f64::from(t.detail.summary.rate.max(1))
                }
                None => t.detail.summary.duration_secs,
            };
            let id = format!("job-{}", NEXT_JOB.fetch_add(1, Ordering::Relaxed));
            let model_id = model.unwrap_or_else(|| "deepfilternet3".into());
            let eff_strength = strength.unwrap_or(1.0);

            if s.transport.is_open() {
                let job = ProcessingJobStatus {
                    id,
                    kind: ProcessingKind::Enhance,
                    take,
                    tracks,
                    model: model_id,
                    by: r.by,
                    state: ProcessingState::WaitingForRecording,
                    progress: 0.0,
                    done_s: 0.0,
                    total_s,
                    eta_s: None,
                    backend: None,
                    device: None,
                    preview: preview.is_some(),
                    strength: Some(eff_strength),
                    outputs: Vec::new(),
                    version: None,
                    versions: None,
                    lufs_pair: None,
                    error: None,
                    note: Some("Waiting for the recording to finish".into()),
                };
                demo_enhance()
                    .lock()
                    .unwrap()
                    .entry(demo_key(s))
                    .or_default()
                    .jobs
                    .push(job.clone());
                s.emit(Event::ProcessingProgress(ProcessingJobEvent {
                    job: Box::new(job.clone()),
                }));
                return Ok(Response::ProcessingJob(ProcessingJobResponse { job }));
            }

            let versions = if preview.is_none() {
                let mut guard = demo_enhance().lock().unwrap();
                let st = guard.entry(demo_key(s)).or_default();
                let mut tv = build_demo_versions(&take, &voice, st.versions.get(&take));
                for tr in &tracks {
                    if let Some(entry) = tv.tracks.iter_mut().find(|x| x.file == *tr) {
                        let stem = tr.strip_suffix(".wav").unwrap_or(tr);
                        entry.versions.retain(|v| v.id != "enhanced");
                        entry.versions.push(VersionInfo {
                            id: "enhanced".into(),
                            file: format!("enhanced/{stem}.enhanced.wav"),
                            model: model_id.clone(),
                            strength: eff_strength,
                            by: if r.by == StudioCaller::Agent {
                                "assistant"
                            } else {
                                "you"
                            }
                            .into(),
                            created_unix: 1_765_622_400,
                            voice_fx: None,
                        });
                    }
                }
                st.versions.insert(take.clone(), tv.clone());
                Some(tv)
            } else {
                None
            };

            let lufs_pair = preview.map(|_| (-17.8, -17.0));
            let done_job = ProcessingJobStatus {
                id: id.clone(),
                kind: ProcessingKind::Enhance,
                take,
                tracks,
                model: model_id,
                by: r.by,
                state: ProcessingState::Completed,
                progress: 1.0,
                done_s: total_s,
                total_s,
                eta_s: None,
                backend: Some("cpu".into()),
                device: Some("CPU (4 threads)".into()),
                preview: preview.is_some(),
                strength: Some(eff_strength),
                outputs: Vec::new(),
                version: preview.is_none().then(|| "enhanced".into()),
                versions,
                lufs_pair,
                error: None,
                note: None,
            };
            demo_enhance()
                .lock()
                .unwrap()
                .entry(demo_key(s))
                .or_default()
                .jobs
                .push(done_job.clone());
            s.emit(Event::ProcessingDone(ProcessingJobEvent {
                job: Box::new(done_job.clone()),
            }));
            Ok(Response::ProcessingJob(ProcessingJobResponse {
                job: done_job,
            }))
        }
        ProcessingJobSpec::VoiceFx(_) => {
            Err("Voice effects are answered in demo/apply_fx.rs.".into())
        }
        ProcessingJobSpec::Transcribe { .. } => {
            Err("Transcription is not available in --demo.".into())
        }
        ProcessingJobSpec::ListenEnhanced {
            take,
            enabled,
            strength,
        } => {
            if r.by == StudioCaller::Agent {
                return Err("Refused: the assistant cannot toggle live Listen enhanced.".into());
            }
            if let Some(st) = strength
                && !(st.is_finite() && (0.0..=1.0).contains(&st))
            {
                return Err("strength must be between 0 and 1.".into());
            }
            let tracks = if enabled {
                let t = s
                    .takes
                    .get(&take)
                    .ok_or_else(|| format!("There is no take called {take}."))?;
                if s.transport.is_open() && s.transport.take_id() == Some(take.as_str()) {
                    return Err(format!(
                        "Take \"{take}\" is being recorded now; stop the recording first."
                    ));
                }
                demo_voice_tracks(t)
            } else {
                Vec::new()
            };
            let mut guard = demo_enhance().lock().unwrap();
            let st = guard.entry(demo_key(s)).or_default();
            let eff_strength = strength
                .unwrap_or(if st.listen_strength > 0.0 {
                    st.listen_strength
                } else {
                    0.7
                })
                .clamp(0.0, 1.0);
            st.listen_enhanced = enabled;
            st.listen_take = enabled.then(|| take.clone());
            st.listen_strength = eff_strength;
            st.listen_warning = None;
            drop(guard);

            let job = ProcessingJobStatus {
                id: "listen-enhanced".into(),
                kind: ProcessingKind::ListenEnhanced,
                take: take.clone(),
                tracks,
                model: "deepfilternet3".into(),
                by: r.by,
                state: ProcessingState::Completed,
                progress: if enabled { 1.0 } else { 0.0 },
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: Some("cpu".into()),
                device: Some("CPU (4 threads)".into()),
                preview: false,
                strength: Some(eff_strength),
                outputs: Vec::new(),
                version: Some(if enabled { "enhanced" } else { "original" }.into()),
                versions: None,
                lufs_pair: None,
                error: None,
                note: None,
            };
            s.emit(Event::ProcessingProgress(ProcessingJobEvent {
                job: Box::new(job.clone()),
            }));
            Ok(Response::ProcessingJob(ProcessingJobResponse { job }))
        }
    }
}

fn demo_choose_version(
    s: &mut StudioDemo,
    take: &str,
    track: Option<&str>,
    version: Option<&str>,
    strength: Option<f32>,
    by: StudioCaller,
) -> Result<Response, String> {
    let t = s
        .takes
        .get(take)
        .ok_or_else(|| format!("There is no take called {take}."))?;
    let voice = demo_voice_tracks(t);

    if version.is_none() && strength.is_none() {
        let guard = demo_enhance().lock().unwrap();
        let tv = build_demo_versions(
            take,
            &voice,
            guard.get(&demo_key(s)).and_then(|st| st.versions.get(take)),
        );
        return Ok(Response::ProcessingJob(ProcessingJobResponse {
            job: ProcessingJobStatus {
                id: "versions".into(),
                kind: ProcessingKind::ChooseVersion,
                take: take.to_owned(),
                tracks: voice,
                model: String::new(),
                by,
                state: ProcessingState::Completed,
                progress: 1.0,
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: None,
                device: None,
                preview: false,
                strength: None,
                outputs: Vec::new(),
                version: None,
                versions: Some(tv),
                lufs_pair: None,
                error: None,
                note: None,
            },
        }));
    }

    if s.transport.is_open() && s.transport.take_id() == Some(take) {
        return Err(format!(
            "Take \"{take}\" is recording or paused; stop the recording before choosing a version."
        ));
    }
    if let Some(st) = strength
        && !(st.is_finite() && (0.0..=1.0).contains(&st))
    {
        return Err("strength must be between 0 and 1.".into());
    }
    if let Some(v) = version
        && !matches!(v, "original" | "enhanced" | "voice-fx")
    {
        return Err(format!(
            "Unknown version \"{v}\"; choose \"original\" or \"enhanced\"."
        ));
    }
    let targets = match track {
        Some(want) => {
            let found = t
                .detail
                .summary
                .tracks
                .iter()
                .find(|tr| tr.file == want || tr.name.eq_ignore_ascii_case(want))
                .ok_or_else(|| format!("Take \"{take}\" has no track \"{want}\"."))?;
            vec![found.file.clone()]
        }
        None => voice.clone(),
    };

    let mut guard = demo_enhance().lock().unwrap();
    let st = guard.entry(demo_key(s)).or_default();
    let mut tv = build_demo_versions(take, &voice, st.versions.get(take));
    if version == Some("enhanced")
        && !targets.iter().any(|tr| {
            tv.tracks
                .iter()
                .find(|x| x.file == *tr)
                .is_some_and(|x| x.versions.iter().any(|v| v.id == "enhanced"))
        })
    {
        return Err(format!(
            "Take \"{take}\" has no enhanced version yet. Run Enhance take first."
        ));
    }

    let has = |e: &TrackVersionInfo, id: &str| e.versions.iter().any(|v| v.id == id);
    let mut changed = Vec::new();
    for tr in &targets {
        let Some(entry) = tv.tracks.iter_mut().find(|x| x.file == *tr) else {
            continue;
        };
        let has_enh = entry.versions.iter().any(|v| v.id == "enhanced");
        if version == Some("enhanced") && !has_enh {
            continue;
        }
        if version.is_none() && strength.is_some() && !has_enh {
            continue;
        }
        if version == Some("voice-fx") && !has(entry, "voice-fx") {
            continue;
        }
        if let Some(v) = version {
            entry.selected = v.to_owned();
        }
        if let Some(str_val) = strength
            && let Some(enh) = entry.versions.iter_mut().find(|v| v.id == "enhanced")
        {
            enh.strength = str_val;
        }
        changed.push(tr.clone());
    }
    if changed.is_empty() {
        return Err(format!(
            "Take \"{take}\" has no enhanced version to update yet."
        ));
    }
    st.versions.insert(take.to_owned(), tv.clone());
    drop(guard);

    let job = ProcessingJobStatus {
        id: "versions".into(),
        kind: ProcessingKind::ChooseVersion,
        take: take.to_owned(),
        tracks: changed,
        model: String::new(),
        by,
        state: ProcessingState::Completed,
        progress: 1.0,
        done_s: 0.0,
        total_s: 0.0,
        eta_s: None,
        backend: None,
        device: None,
        preview: false,
        strength,
        outputs: Vec::new(),
        version: version.map(str::to_owned),
        versions: Some(tv),
        lufs_pair: None,
        error: None,
        note: None,
    };
    s.emit(Event::ProcessingDone(ProcessingJobEvent {
        job: Box::new(job.clone()),
    }));
    Ok(Response::ProcessingJob(ProcessingJobResponse { job }))
}

fn processing_cancel(s: &mut StudioDemo, r: ProcessingCancelRequest) -> Result<Response, String> {
    let mut guard = demo_enhance().lock().unwrap();
    let st = guard.entry(demo_key(s)).or_default();
    let Some(job) = st.jobs.iter_mut().find(|j| j.id == r.job) else {
        return Err(format!("There is no job \"{}\".", r.job));
    };
    job.state = ProcessingState::Cancelled;
    let out = job.clone();
    drop(guard);
    s.emit(Event::ProcessingFailed(ProcessingJobEvent {
        job: Box::new(out.clone()),
    }));
    Ok(Response::ProcessingJob(ProcessingJobResponse { job: out }))
}

fn processing_status(s: &mut StudioDemo, r: ProcessingStatusRequest) -> Result<Response, String> {
    let mut status = s.models.status();
    let guard = demo_enhance().lock().unwrap();
    let st = guard.get(&demo_key(s));
    let mut jobs: Vec<ProcessingJobStatus> = st
        .map(|d| {
            d.jobs
                .iter()
                .filter(|j| r.job.as_deref().is_none_or(|id| j.id == id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    jobs.extend(
        s.transcript
            .jobs
            .iter()
            .filter(|j| r.job.as_deref().is_none_or(|id| j.id == id))
            .cloned(),
    );
    let versions: Vec<TakeVersions> = if r.job.is_none() {
        st.map(|d| d.versions.values().cloned().collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    status.jobs = jobs;
    status.versions = versions;
    status.listen_enhanced = st.is_some_and(|d| d.listen_enhanced);
    status.listen_enhanced_take = st.and_then(|d| d.listen_take.clone());
    status.listen_enhanced_strength = st.filter(|d| d.listen_enhanced).map(|d| d.listen_strength);
    status.listen_enhanced_warning = st.and_then(|d| d.listen_warning.clone());
    Ok(Response::Processing(ProcessingStatusResponse { status }))
}

fn analyse_start(
    s: &mut StudioDemo,
    take: String,
    kind: StudioAnalysisKind,
    by: StudioCaller,
) -> Result<Response, String> {
    let Response::StudioAnalysis { result } = analyse(s, take.clone(), kind, by, None)? else {
        return Err("Unexpected response from analysis.".into());
    };
    let job_id = format!("clean-{}", NEXT_JOB.fetch_add(1, Ordering::Relaxed));
    s.emit(Event::StudioAnalysisProgress {
        job_id: job_id.clone(),
        fraction: 1.0,
    });
    s.emit(Event::StudioAnalysisDone {
        job_id: job_id.clone(),
        take,
        result: Some(Box::new(result)),
        error: None,
        cancelled: false,
    });
    Ok(Response::StudioAnalysisJob {
        job_id,
        fraction: 0.0,
    })
}

fn mixer_set_many(
    s: &mut StudioDemo,
    channel: String,
    params: Vec<MixerParamValue>,
    by: StudioCaller,
) -> Result<Response, String> {
    if params.is_empty() {
        return Err("No mixer parameters were provided.".into());
    }
    let mut applied = 0usize;
    for p in params {
        match studio_mixer::handle(
            s,
            Request::StudioMixerSet {
                channel: channel.clone(),
                param: p.id,
                value: p.value,
                by,
            },
        ) {
            Handled::Done(Ok(_)) => applied += 1,
            Handled::Done(Err(e)) => {
                if by == StudioCaller::User {
                    for _ in 0..applied {
                        let _ = studio_mixer::handle(s, Request::StudioMixerUndo { by: Some(by) });
                    }
                }
                return Err(e);
            }
            Handled::Pass(_) => return Err("The mixer did not handle StudioMixerSet.".into()),
        }
    }
    match studio_mixer::handle(s, Request::StudioMixerGet) {
        Handled::Done(Ok(Response::StudioMixerState { state })) => {
            s.emit(Event::StudioMixerChanged {
                state: Box::new(state.clone()),
                by: Some(by),
                step_id: None,
            });
            Ok(Response::StudioMixerState { state })
        }
        Handled::Done(other) => other,
        Handled::Pass(_) => Err("The mixer did not handle StudioMixerGet.".into()),
    }
}

fn add_take_markers(
    s: &mut StudioDemo,
    take: String,
    markers: Vec<StudioNewMarker>,
    label: Option<String>,
    by: StudioCaller,
) -> Result<Response, String> {
    if markers.is_empty() {
        return Err("No markers were provided.".into());
    }
    if s.transport.is_open() && s.transport.take_id() == Some(take.as_str()) {
        return Err("Stop the recording before adding markers.".into());
    }
    for m in markers {
        let marker = s.takes.add_marker(
            &take,
            m.at_frame,
            m.kind,
            Some(m.label.trim().to_owned()),
            by,
        )?;
        s.emit(Event::StudioMarkerAdded {
            take: take.clone(),
            marker: Box::new(marker),
        });
    }
    let t = s.takes.get_mut(&take)?;
    let step_label = label
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .unwrap_or("Add markers")
        .to_owned();
    // One undoable step, as the service's edit list makes it.
    let applied = t.marker_step(&step_label, by);
    Ok(studio_takes::edited(s, take, applied))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_changes_nothing_and_apply_is_one_step() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();
        let before = s.takes.get(&take).unwrap().detail.edits.clone();
        let run = |preview| Request::StudioAnalyse {
            take: take.clone(),
            kind: StudioAnalysisKind::TightenPauses {
                longer_than_s: 1.5,
                to_s: 0.6,
                keep_breaths: true,
                preview,
            },
            by: StudioCaller::User,
            expect_version: None,
        };
        let Response::StudioAnalysis { result } = s.handle(run(true)).unwrap() else {
            panic!("a result");
        };
        assert!(!result.findings.is_empty());
        assert!(result.applied.is_none());
        assert_eq!(s.takes.get(&take).unwrap().detail.edits, before);
        let Response::StudioAnalysis { result } = s.handle(run(false)).unwrap() else {
            panic!("a result");
        };
        let applied = result.applied.expect("applied");
        assert_eq!(applied.version, before.version + 1);
        assert!(
            s.takes.get(&take).unwrap().detail.summary.edited_frames < before.edited_frames,
            "tighter"
        );
    }

    fn run(s: &mut StudioDemo, take: &str, kind: StudioAnalysisKind) -> StudioAnalysisResult {
        let req = Request::StudioAnalyse {
            take: take.into(),
            kind,
            by: StudioCaller::User,
            expect_version: None,
        };
        match s.handle(req) {
            Ok(Response::StudioAnalysis { result }) => result,
            other => panic!("an analysis, not {other:?}"),
        }
    }

    #[test]
    fn pops_take_a_list_clicks_never_cut_and_room_tone_is_one_step() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();
        let all = run(
            &mut s,
            &take,
            StudioAnalysisKind::FixPops {
                ids: None,
                preview: true,
            },
        );
        assert!(all.findings.len() > 1);
        let first = all.findings[0].id.clone();
        let fixed = run(
            &mut s,
            &take,
            StudioAnalysisKind::FixPops {
                ids: Some(vec![first.clone()]),
                preview: false,
            },
        );
        assert_eq!(fixed.findings.len(), 1, "only the pops asked for");
        assert_eq!(fixed.applied.expect("one step").label, "Fix pops");

        let before = s.takes.get(&take).unwrap().detail.edits.clone();
        let clicks = run(
            &mut s,
            &take,
            StudioAnalysisKind::Clicks {
                from: None,
                to: None,
            },
        );
        assert!(!clicks.findings.is_empty() && clicks.applied.is_none());
        assert_eq!(
            s.takes.get(&take).unwrap().detail.edits,
            before,
            "never cut"
        );

        let filled = run(
            &mut s,
            &take,
            StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: true,
                capture_only: false,
            },
        );
        let applied = filled.applied.expect("one step");
        assert_eq!(applied.label, "Fill room tone");
        assert_eq!(applied.version, before.version + 1);
        assert!(filled.findings.iter().any(|f| f.id == "rt-capture"));
    }

    #[test]
    fn breaths_and_pops_apply_as_one_step_without_cutting_or_silencing() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();
        let before = s.takes.get(&take).unwrap().detail.edits.clone();
        let found = run(
            &mut s,
            &take,
            StudioAnalysisKind::ReduceBreaths {
                db: -10.0,
                preview: true,
                skip_ids: Vec::new(),
            },
        );
        assert!(found.findings.len() > 1 && found.applied.is_none());
        let skip = found.findings[0].id.clone();
        let breaths = run(
            &mut s,
            &take,
            StudioAnalysisKind::ReduceBreaths {
                db: -10.0,
                preview: false,
                skip_ids: vec![skip.clone()],
            },
        );
        let applied = breaths
            .applied
            .expect("Reduce breaths is one step, as in the service");
        assert_eq!(applied.label, "Reduce breaths");
        assert_eq!(applied.version, before.version + 1);
        assert_eq!(applied.edited_frames, before.edited_frames, "nothing cut");
        assert!(!breaths.findings.iter().any(|f| f.id == skip));
        assert!(breaths.findings[0].detail.contains("lowered -10.0 dB"));

        let pops = run(
            &mut s,
            &take,
            StudioAnalysisKind::FixPops {
                ids: None,
                preview: false,
            },
        );
        let applied = pops
            .applied
            .expect("Fix pops is one step, as in the service");
        assert_eq!(applied.label, "Fix pops");
        assert_eq!(applied.version, before.version + 2);
        let after = &s.takes.get(&take).unwrap().detail.edits;
        assert_eq!(after.cuts, before.cuts, "nothing cut");
        assert_eq!(after.silences, before.silences, "nothing silenced");
        assert_eq!(after.shifts, before.shifts, "nothing shifted");
    }

    #[test]
    fn every_target_of_the_service_is_known() {
        for id in ["youtube-voice", "youtube", "podcast", "acx", "ebu-r128"] {
            let c = check(id).expect(id);
            assert_eq!(c.target, id);
            assert!(!c.items.is_empty());
        }
        assert!(check("broadcast").is_err());
    }

    #[test]
    fn async_analyse_start_cancel_skip_breaths_and_capture_only() {
        let mut s = StudioDemo::new();
        let take = s.takes.takes[0].id().to_owned();

        // Start async breaths analysis -> StudioAnalysisJob + Progress + Done events.
        let Response::StudioAnalysisJob { job_id, fraction } = s
            .handle(Request::StudioAnalyseStart {
                take: take.clone(),
                kind: StudioAnalysisKind::Breaths {
                    from: None,
                    to: None,
                },
                by: StudioCaller::User,
            })
            .unwrap()
        else {
            panic!("expected StudioAnalysisJob");
        };
        assert_eq!(fraction, 0.0);
        let events = s.take_events();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::StudioAnalysisProgress { job_id: j, fraction } if j == &job_id && *fraction == 1.0
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::StudioAnalysisDone {
                job_id: j,
                result: Some(_),
                cancelled: false,
                ..
            } if j == &job_id
        )));

        // Cancel emits cancelled StudioAnalysisDone.
        let Response::StudioAnalysisJob { .. } = s
            .handle(Request::StudioAnalyseCancel {
                job_id: job_id.clone(),
            })
            .unwrap()
        else {
            panic!("expected StudioAnalysisJob on cancel");
        };
        let cancel_events = s.take_events();
        assert!(cancel_events.iter().any(|e| matches!(
            e,
            Event::StudioAnalysisDone {
                job_id: j,
                cancelled: true,
                result: None,
                ..
            } if j == &job_id
        )));

        // ReduceBreaths honours skip_ids.
        let all = run(
            &mut s,
            &take,
            StudioAnalysisKind::Breaths {
                from: None,
                to: None,
            },
        );
        let skip = all.findings[0].id.clone();
        let reduced = run(
            &mut s,
            &take,
            StudioAnalysisKind::ReduceBreaths {
                db: -10.0,
                preview: true,
                skip_ids: vec![skip.clone()],
            },
        );
        assert!(!reduced.findings.iter().any(|f| f.id == skip));

        // RoomTone fill, then capture_only preserves filled_spans and updates room_tone.
        let filled = run(
            &mut s,
            &take,
            StudioAnalysisKind::RoomTone {
                capture_from: None,
                on: true,
                capture_only: false,
            },
        );
        let version_after_fill = filled.applied.expect("fill applied").version;
        let spans = s
            .takes
            .get(&take)
            .unwrap()
            .detail
            .room_tone
            .as_ref()
            .unwrap()
            .filled_spans;
        assert!(spans > 0);

        let cap = run(
            &mut s,
            &take,
            StudioAnalysisKind::RoomTone {
                capture_from: Some(frames(5.0)),
                on: true,
                capture_only: true,
            },
        );
        assert!(cap.applied.is_none());
        let rt = s
            .takes
            .get(&take)
            .unwrap()
            .detail
            .room_tone
            .clone()
            .unwrap();
        assert!(rt.captured);
        assert_eq!(rt.from_frame, Some(frames(5.0)));
        assert_eq!(rt.filled_spans, spans);
        assert_eq!(
            s.takes.get(&take).unwrap().detail.edits.version,
            version_after_fill
        );
    }
}
