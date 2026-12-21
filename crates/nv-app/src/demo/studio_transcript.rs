//! Demo transcripts and transcription jobs (`--demo` and tests): `Episode 13` starts with a
//! realistic transcript whose timestamps match its seeded takes and retake cut (so struck words,
//! fillers, low-confidence words, and voiced gaps show immediately); other takes start without a
//! transcript so the "Transcribe" flow can be driven through `Request::ProcessingStart` and
//! `Event::ProcessingDone`.

use super::studio::{Handled, StudioDemo};
use nv_ipc::{
    Event, ProcessingJobEvent, ProcessingJobResponse, ProcessingJobSpec, ProcessingJobStatus,
    ProcessingKind, ProcessingStartRequest, ProcessingState, ProcessingStatus,
    ProcessingStatusRequest, ProcessingStatusResponse, ProcessingWorkerStatus, Request, Response,
    StudioTakeState,
};

/// Demo transcription jobs kept so `ProcessingStatus` and `ProcessingCancel` behave like the
/// service.
#[derive(Default)]
pub(super) struct TranscriptDemo {
    pub(super) jobs: Vec<ProcessingJobStatus>,
    next_job: u64,
}

/// Handles transcription requests (`ProcessingStart(Transcribe)` and matching status/cancel).
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    match req {
        Request::ProcessingStart(ProcessingStartRequest {
            job:
                ProcessingJobSpec::Transcribe {
                    take,
                    track,
                    model,
                    language,
                },
            by,
        }) => {
            if let Some(lang) = language.as_deref()
                && !matches!(lang, "auto" | "nb" | "en")
            {
                return Handled::Done(Err(format!(
                    "Unknown language \"{lang}\"; use auto, nb or en."
                )));
            }
            let live = s.transport.take_id().is_some_and(|id| id == take) && s.transport.is_open();
            let t = match s.takes.get(&take) {
                Some(t) => t,
                None => return Handled::Done(Err(format!("There is no take called {take}."))),
            };
            if live || t.detail.summary.state == StudioTakeState::Recording {
                return Handled::Done(Err(
                    "Stop the recording before transcribing this take.".into()
                ));
            }
            let chosen_track = match track {
                Some(tr) => match t
                    .detail
                    .summary
                    .tracks
                    .iter()
                    .find(|x| x.name == tr || x.file == tr)
                {
                    Some(x) => x.file.clone(),
                    None => {
                        return Handled::Done(Err(format!(
                            "Take \"{take}\" has no track called \"{tr}\"."
                        )));
                    }
                },
                None => t
                    .detail
                    .summary
                    .tracks
                    .first()
                    .map(|x| x.file.clone())
                    .unwrap_or_else(|| "Mix.wav".into()),
            };
            let dur = t.detail.summary.duration_secs;
            let out_path = t.detail.summary.path.join(nv_ipc::worker::TRANSCRIPT_FILE);
            s.transcript.next_job += 1;
            let id = format!("job-{}", s.transcript.next_job);
            let status = ProcessingJobStatus {
                id,
                kind: ProcessingKind::Transcribe,
                take: take.clone(),
                tracks: vec![chosen_track],
                model: model.unwrap_or_else(|| "whisper-small".into()),
                by,
                state: ProcessingState::Completed,
                progress: 1.0,
                done_s: dur,
                total_s: dur,
                eta_s: Some(0.0),
                backend: Some("cpu".into()),
                device: Some("CPU (demo)".into()),
                preview: false,
                strength: None,
                outputs: vec![out_path],
                version: None,
                lufs_pair: None,
                versions: None,
                error: None,
                note: None,
            };
            s.transcript.jobs.push(status.clone());
            s.emit(Event::ProcessingDone(ProcessingJobEvent {
                job: Box::new(status.clone()),
            }));
            Handled::Done(Ok(Response::ProcessingJob(ProcessingJobResponse {
                job: status,
            })))
        }
        Request::ProcessingCancel(r) => {
            if let Some(j) = s.transcript.jobs.iter().find(|j| j.id == r.job) {
                return Handled::Done(Err(format!("{} has already finished.", j.id)));
            }
            Handled::Pass(Request::ProcessingCancel(r))
        }
        Request::ProcessingStatus(ProcessingStatusRequest { job }) => {
            if let Some(id) = &job {
                let found: Vec<ProcessingJobStatus> = s
                    .transcript
                    .jobs
                    .iter()
                    .filter(|j| &j.id == id)
                    .cloned()
                    .collect();
                if found.is_empty() {
                    return Handled::Pass(Request::ProcessingStatus(ProcessingStatusRequest {
                        job,
                    }));
                }
                return Handled::Done(Ok(Response::Processing(ProcessingStatusResponse {
                    status: status_with(found),
                })));
            }
            Handled::Done(Ok(Response::Processing(ProcessingStatusResponse {
                status: status_with(s.transcript.jobs.clone()),
            })))
        }
        other => Handled::Pass(other),
    }
}

fn status_with(mut jobs: Vec<ProcessingJobStatus>) -> ProcessingStatus {
    jobs.reverse();
    ProcessingStatus {
        jobs,
        worker: ProcessingWorkerStatus {
            running: false,
            available: true,
            ..ProcessingWorkerStatus::default()
        },
        ..ProcessingStatus::default()
    }
}

/// Built-in demo transcript JSON for a demo take whose path is virtual (`Norse Voice/<id>`).
///
/// `Episode 13` always has a transcript matching its seeded line takes and `24.0..29.5` retake
/// cut; other takes get one once transcribed via `ProcessingStart(Transcribe)`.
pub(crate) fn demo_transcript_json(
    take_id: &str,
    rate: u32,
    duration: f64,
    transcribed: bool,
) -> Option<String> {
    if take_id == "2026-12-13_1004_episode-13" {
        return Some(episode_13_json(rate, duration));
    }
    if transcribed {
        return Some(generated_json(take_id, rate, duration));
    }
    None
}

fn episode_13_json(rate: u32, duration: f64) -> String {
    // Words align with Episode 13's line takes (20.0..23.5, 24.0..29.5 cut as retake,
    // 29.5..33.4, 34.0..37.9) so struck words, fillers, low-p words, and gaps all show.
    let entries: &[(&str, f64, f64, f32, u32, bool)] = &[
        ("Plug", 20.05, 20.42, 0.95, 0, false),
        ("the", 20.42, 20.68, 0.96, 0, false),
        ("mic", 20.68, 21.12, 0.92, 0, false),
        ("into", 21.12, 21.55, 0.94, 0, false),
        ("a", 21.55, 21.75, 0.97, 0, false),
        ("USB", 21.75, 22.35, 0.91, 0, false),
        ("port.", 22.35, 23.10, 0.93, 0, false),
        // Inside the seeded 24.0..29.5 retake cut -> rendered with strikethrough.
        ("Then", 24.15, 24.65, 0.90, 1, false),
        ("open", 24.65, 25.25, 0.89, 1, false),
        ("Norse", 25.25, 26.00, 0.91, 1, false),
        ("Voice", 26.00, 26.75, 0.92, 1, false),
        ("and", 26.75, 27.25, 0.94, 1, false),
        ("pick", 27.25, 27.95, 0.88, 1, false),
        ("the", 27.95, 28.35, 0.95, 1, false),
        ("tab.", 28.35, 29.10, 0.90, 1, false),
        // Kept again from 29.5s onward.
        ("Then,", 29.60, 30.05, 0.93, 2, false),
        ("um,", 30.05, 30.42, 0.84, 2, true),
        ("open", 30.42, 30.88, 0.92, 2, false),
        ("Norse", 30.88, 31.32, 0.90, 2, false),
        ("Voice", 31.32, 31.78, 0.91, 2, false),
        ("and", 31.78, 32.08, 0.95, 2, false),
        ("pick", 32.08, 32.45, 0.89, 2, false),
        ("the", 32.45, 32.68, 0.96, 2, false),
        ("Recording", 32.68, 33.02, 0.42, 2, false),
        ("studio", 33.02, 33.25, 0.88, 2, false),
        ("tab.", 33.25, 33.42, 0.92, 2, false),
        // Voiced gap between word 25 (33.42) and word 26 (34.05).
        ("It", 34.05, 34.32, 0.95, 3, false),
        ("shows", 34.32, 34.75, 0.93, 3, false),
        ("the", 34.75, 34.98, 0.96, 3, false),
        ("mixer", 34.98, 35.42, 0.46, 3, false),
        ("at", 35.42, 35.68, 0.94, 3, false),
        ("the", 35.68, 35.92, 0.95, 3, false),
        ("top", 35.92, 36.35, 0.91, 3, false),
        ("uh,", 36.35, 36.75, 0.81, 3, true),
        ("and", 36.75, 37.05, 0.94, 3, false),
        ("your", 37.05, 37.38, 0.92, 3, false),
        ("takes", 37.38, 37.70, 0.91, 3, false),
        ("below.", 37.70, 38.10, 0.93, 3, false),
    ];
    build_json(
        "2026-12-13_1004_episode-13",
        "PodMic USB.wav",
        "en",
        rate,
        duration,
        entries,
        &[(0, 33.55, 33.88, 25)],
    )
}

fn generated_json(take_id: &str, rate: u32, duration: f64) -> String {
    let entries: &[(&str, f64, f64, f32, u32, bool)] = &[
        ("Welcome", 0.50, 1.05, 0.94, 0, false),
        ("back", 1.05, 1.45, 0.92, 0, false),
        ("um", 1.45, 1.85, 0.85, 0, true),
        ("to", 1.85, 2.10, 0.96, 0, false),
        ("the", 2.10, 2.35, 0.95, 0, false),
        ("studio", 2.35, 2.95, 0.90, 0, false),
        ("check.", 2.95, 3.55, 0.44, 0, false),
    ];
    build_json(
        take_id,
        "PodMic USB.wav",
        "en",
        rate,
        duration,
        entries,
        &[],
    )
}

fn build_json(
    take: &str,
    track: &str,
    language: &str,
    rate: u32,
    duration: f64,
    entries: &[(&str, f64, f64, f32, u32, bool)],
    gaps: &[(u32, f64, f64, u32)],
) -> String {
    let words = entries
        .iter()
        .enumerate()
        .map(
            |(i, &(text, start, end, p, segment, filler))| nv_ipc::TranscriptWord {
                id: i as u32,
                text: text.to_owned(),
                start,
                end,
                raw_start: start,
                raw_end: end,
                p,
                segment,
                filler,
                low: p < 0.5,
            },
        )
        .collect();
    let gaps = gaps
        .iter()
        .map(|&(id, start, end, after)| nv_ipc::TranscriptGap {
            id,
            start,
            end,
            after,
            kind: "possible-filler".to_owned(),
        })
        .collect();
    nv_ipc::TranscriptDoc {
        schema: nv_ipc::TRANSCRIPT_SCHEMA,
        take: take.to_owned(),
        track: track.to_owned(),
        language: language.to_owned(),
        model: nv_ipc::TranscriptModelRef {
            id: "whisper-small".to_owned(),
            sha256: "0".repeat(64),
        },
        device: "cpu".to_owned(),
        rate: rate.max(1),
        duration,
        words,
        segments: Vec::new(),
        gaps,
    }
    .to_json()
}
