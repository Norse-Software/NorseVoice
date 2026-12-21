//! "Apply voice effect…" in `--demo` (VX7): a job that is done at once. Only the version list
//! changes; nothing is written or heard. The effects are the Live tab's (`voice_fx.rs`).

use super::studio::StudioDemo;
use super::studio_cleanup::{NEXT_JOB, build_demo_versions, demo_enhance, demo_key};
use nv_ipc::{
    Event, ProcessingJobEvent, ProcessingJobResponse, ProcessingJobStatus, ProcessingKind,
    ProcessingState, Response, StudioCaller, VOICE_FX_VERSION, VersionInfo, VoiceFxApplied,
    VoiceFxApply,
};
use std::sync::atomic::Ordering;

/// Answers the job. `effect` is what the demo calls the effect asked for (its name).
pub(super) fn apply(
    s: &mut StudioDemo,
    a: VoiceFxApply,
    by: StudioCaller,
    effect: Option<String>,
) -> Result<Response, String> {
    let t = s
        .takes
        .get(&a.take)
        .ok_or_else(|| format!("There is no take called {}.", a.take))?;
    if s.transport.is_open() && s.transport.take_id() == Some(a.take.as_str()) {
        return Err(format!(
            "Take \"{}\" is being recorded now; process it after the recording stops.",
            a.take
        ));
    }
    let effect = effect.ok_or_else(|| format!("No voice effect called {:?}.", a.effect))?;
    let all: Vec<String> = t
        .detail
        .summary
        .tracks
        .iter()
        .filter(|x| x.name != "Soundboard")
        .map(|x| x.file.clone())
        .collect();
    let voices: Vec<String> = all
        .iter()
        .filter(|f| *f != "Mix.wav" && (a.tracks.is_empty() || a.tracks.contains(f)))
        .cloned()
        .collect();
    let mut tracks = voices.clone();
    tracks.push("Mix.wav".into());
    let secs = t.detail.summary.duration_secs;
    let amount = a.amount.unwrap_or(50.0);
    let versions = a.preview.is_none().then(|| {
        let mut guard = demo_enhance().lock().unwrap();
        let st = guard.entry(demo_key(s)).or_default();
        let mut tv = build_demo_versions(&a.take, &all, st.versions.get(&a.take));
        for e in tv.tracks.iter_mut().filter(|e| tracks.contains(&e.file)) {
            let stem = e.file.trim_end_matches(".wav").to_owned();
            e.versions.retain(|v| v.id != VOICE_FX_VERSION);
            e.versions.push(VersionInfo {
                id: VOICE_FX_VERSION.into(),
                file: format!("voice-fx/{stem}.voice-fx.wav"),
                model: VOICE_FX_VERSION.into(),
                strength: 1.0,
                by: "you".into(),
                created_unix: 1_765_622_400,
                voice_fx: Some(VoiceFxApplied {
                    effect: a.effect.clone(),
                    name: effect.clone(),
                    amount: Some(amount),
                    applied_afterwards: true,
                    voice_settings: a.voice_settings,
                    tracks: voices.clone(),
                    ..VoiceFxApplied::default()
                }),
            });
            if a.select {
                e.selected = VOICE_FX_VERSION.into();
            }
        }
        st.versions.insert(a.take.clone(), tv.clone());
        tv
    });
    let job = ProcessingJobStatus {
        id: format!("job-{}", NEXT_JOB.fetch_add(1, Ordering::Relaxed)),
        kind: ProcessingKind::VoiceFx,
        take: a.take,
        tracks,
        model: VOICE_FX_VERSION.into(),
        by,
        state: ProcessingState::Completed,
        progress: 1.0,
        done_s: secs,
        total_s: secs,
        eta_s: None,
        backend: Some("cpu".into()),
        device: Some("CPU".into()),
        preview: a.preview.is_some(),
        strength: None,
        outputs: Vec::new(),
        version: a.preview.is_none().then(|| VOICE_FX_VERSION.into()),
        versions,
        lufs_pair: None,
        error: None,
        note: a.preview.is_none().then(|| {
            format!(
                "The mix was put together again from the raw tracks, {}.",
                if a.voice_settings {
                    "with the voice settings the mixer has now"
                } else {
                    "without the mixer's voice settings"
                }
            )
        }),
    };
    s.emit(Event::ProcessingDone(ProcessingJobEvent {
        job: Box::new(job.clone()),
    }));
    Ok(Response::ProcessingJob(ProcessingJobResponse { job }))
}
