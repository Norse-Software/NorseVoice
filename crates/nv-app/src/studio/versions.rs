//! Track version state, loudness-matched A/B audition, and per-track `"Original"` | `"Enhanced"`
//! selectors for Enhance in Clean up (research 06 §7.1–7.2, phase E3).
//!
//! No service calls live here: panels mutate [`EnhanceUi`] for window-local choices or push
//! [`StudioAction::Enhance`] for [`requests`] to translate into IPC requests. Zero idle repaints.

use super::state::{StudioAction, StudioView};
use super::waveform::Axis;
use crate::look::{Palette, RADIUS_SM};
use crate::look_pro::{self, Weight, size, space};
use crate::widgets;
use eframe::egui::{Align2, Color32, CornerRadius, Rect, Role, Sense, Ui, WidgetInfo, pos2, vec2};
use nv_ipc::{
    Event, MAX_PREVIEW_SECS, PlaybackState, PlaybackStatus, PreviewRange, ProcessingCancelRequest,
    ProcessingGpuStatus, ProcessingJobSpec, ProcessingJobStatus, ProcessingKind,
    ProcessingStartRequest, ProcessingState, ProcessingStatusRequest, ProcessingWorkerStatus,
    Request, Response, StudioCaller, StudioTransportState, TakeVersions, TrackVersionInfo,
    VOICE_FX_VERSION,
};
use std::collections::BTreeMap;

/// Default Enhance blend strength (70%, research 06 §7.1).
pub const DEFAULT_ENHANCE_STRENGTH: f32 = 0.7;
/// Default `"Preview 10 s"` window length in seconds.
pub const DEFAULT_PREVIEW_SECS: f64 = 10.0;

/// Completed 10 s preview metadata for the shown take.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewReady {
    /// Take id.
    pub take: String,
    /// First raw frame of the preview window.
    pub from_frame: u64,
    /// Exclusive end raw frame of the preview window.
    pub to_frame: u64,
    /// Measured `(original_lufs, enhanced_lufs)` when available.
    pub lufs_pair: Option<(f64, f64)>,
}

/// Active Enhance or Preview job as tracked by the Enhance panel.
#[derive(Clone, Debug, PartialEq)]
pub struct EnhanceJobUi {
    /// Service job id (`None` until `ProcessingJob` response arrives).
    pub job_id: Option<String>,
    /// Take id.
    pub take: String,
    /// True for `"Preview 10 s"`, false for full `"Enhance take"`.
    pub preview: bool,
    /// Current state.
    pub state: ProcessingState,
    /// Progress `0.0..=1.0`, when known.
    pub fraction: Option<f32>,
    /// Processed audio seconds.
    pub done_s: f64,
    /// Total audio seconds.
    pub total_s: f64,
    /// Estimated seconds remaining.
    pub eta_s: Option<f64>,
    /// Execution backend (`"cpu"` or `"vulkan"`).
    pub backend: Option<String>,
    /// Device label from the worker (`"CPU (6 threads)"`, `"GPU (Vulkan, ...)"`).
    pub device: Option<String>,
    /// Status note (e.g. `"Waiting for the recording to finish"`).
    pub note: Option<String>,
    /// Preview frame span when `preview` is true.
    pub preview_range: Option<PreviewRange>,
}

/// Window-local and cached service state for Enhance voice & track versions.
#[derive(Clone, Debug)]
pub struct EnhanceUi {
    /// Blend strength `0.0..=1.0` (`0%` = original, `100%` = full enhanced).
    pub strength: f32,
    /// A/B audition toggle: `false` = Original (A), `true` = Enhanced (B).
    pub ab_enhanced: bool,
    /// Loudness-matched A/B toggle (attenuates the louder side to match LUFS).
    pub loudness_matched: bool,
    /// Active Enhance/Preview job, if any.
    pub job: Option<EnhanceJobUi>,
    /// Latest GPU probe & availability status from `ProcessingStatus`.
    pub gpu: Option<ProcessingGpuStatus>,
    /// Latest worker status from `ProcessingStatus`.
    pub worker: Option<ProcessingWorkerStatus>,
    /// Cached `<take>/versions.toml` per take id.
    pub versions: BTreeMap<String, TakeVersions>,
    /// Latest completed preview on a take.
    pub preview: Option<PreviewReady>,
    /// Take id for which preview playback was requested.
    pub asked_preview_play: Option<String>,
    /// Take id for which preview playback is currently active.
    pub playing_preview: Option<String>,
    /// Latest completion, cancellation, or error note `(text, is_success)`.
    pub note: Option<(String, bool)>,
    /// Take id for which `ProcessingStatus` was already requested.
    pub status_asked_for: Option<String>,
    /// True while a `ChooseVersion` call is in flight.
    pub pending_choose: bool,
}

impl Default for EnhanceUi {
    fn default() -> Self {
        Self {
            strength: DEFAULT_ENHANCE_STRENGTH,
            ab_enhanced: true,
            loudness_matched: true,
            job: None,
            gpu: None,
            worker: None,
            versions: BTreeMap::new(),
            preview: None,
            asked_preview_play: None,
            playing_preview: None,
            note: None,
            status_asked_for: None,
            pending_choose: false,
        }
    }
}

impl EnhanceUi {
    /// Clears unacknowledged optimistic requests that got no synchronous answer (refused).
    pub fn settle(&mut self) {
        if self.job.as_ref().is_some_and(|j| j.job_id.is_none()) {
            self.job = None;
        }
        self.pending_choose = false;
    }

    /// True if `ProcessingStatus` should be queried once for `take`.
    pub fn needs_status(&self, take: Option<&str>) -> bool {
        let Some(id) = take else { return false };
        self.status_asked_for.as_deref() != Some(id)
    }

    /// True while preview playback started from Enhance is active for `take`.
    pub fn is_preview_playing(&self, take: Option<&str>) -> bool {
        let Some(id) = take else { return false };
        self.playing_preview.as_deref() == Some(id)
    }

    /// Active Enhance job if it is not in a final state.
    pub fn active_job(&self) -> Option<&EnhanceJobUi> {
        self.job.as_ref().filter(|j| !j.state.is_final())
    }

    /// Active Enhance job for `take` if it is not in a final state.
    pub fn active_job_for(&self, take: Option<&str>) -> Option<&EnhanceJobUi> {
        let id = take?;
        self.active_job().filter(|j| j.take == id)
    }

    /// Cached version info for `take`.
    pub fn versions_for(&self, take: Option<&str>) -> Option<&TakeVersions> {
        take.and_then(|id| self.versions.get(id))
    }

    /// True if `track_file` on `take` has an `"enhanced"` version available.
    pub fn has_enhanced_track(&self, take: Option<&str>, track_file: &str) -> bool {
        self.versions_for(take)
            .and_then(|tv| tv.tracks.iter().find(|t| t.file == track_file))
            .is_some_and(|t| t.versions.iter().any(|v| v.id == "enhanced"))
    }

    /// True if any voice track of `take` has an `"enhanced"` version available.
    pub fn has_any_enhanced(&self, take: Option<&str>) -> bool {
        self.versions_for(take).is_some_and(|tv| {
            tv.tracks
                .iter()
                .any(|t| t.versions.iter().any(|v| v.id == "enhanced"))
        })
    }

    /// True if `track_file` on `take` has a version with a voice effect.
    pub fn has_voice_fx_track(&self, take: Option<&str>, track_file: &str) -> bool {
        self.versions_for(take)
            .and_then(|tv| tv.tracks.iter().find(|t| t.file == track_file))
            .is_some_and(|t| t.versions.iter().any(|v| v.id == VOICE_FX_VERSION))
    }

    /// Currently selected version (`"original"`, `"enhanced"` or `"voice-fx"`) for `track_file` on `take`.
    pub fn selected_for(&self, take: Option<&str>, track_file: &str) -> &str {
        self.versions_for(take)
            .and_then(|tv| tv.tracks.iter().find(|t| t.file == track_file))
            .map_or("original", |t| t.selected.as_str())
    }

    /// Ready preview metadata for `take`, if one matches.
    pub fn preview_for(&self, take: Option<&str>) -> Option<&PreviewReady> {
        let id = take?;
        self.preview.as_ref().filter(|p| p.take == id)
    }
}

/// Actions pushed by Enhance voice & track version controls (`cleanup/enhance.rs`, `versions.rs`).
#[derive(Clone, Debug, PartialEq)]
pub enum EnhanceAction {
    /// Quietly refresh `ProcessingStatus` (active jobs, GPU/worker status, and track versions).
    RefreshStatus,
    /// Enhance all voice tracks of the shown take into `<take>/enhanced/` and `<take>/versions.toml`.
    EnhanceTake,
    /// Enhance and play a 10 s preview around the playhead (or timeline selection).
    Preview10s,
    /// Stop active preview playback.
    StopPreview,
    /// Switch A/B audition between Original (`false`) and Enhanced (`true`).
    SetAbEnhanced(bool),
    /// Toggle loudness-matched A/B gain compensation.
    SetLoudnessMatched(bool),
    /// Update blend strength `0.0..=1.0` for playback and export.
    SetStrength(f32),
    /// Choose `"original"` or `"enhanced"` for one track in `<take>/versions.toml`.
    ChooseTrackVersion {
        /// Track file (`"Mix.wav"`).
        track: String,
        /// Version id (`"original"` or `"enhanced"`).
        version: String,
    },
    /// Cancel the running Enhance or Preview job.
    Cancel,
}

impl EnhanceAction {
    /// Human-readable description for "Couldn't …" error banners.
    pub fn doing(&self) -> &'static str {
        match self {
            EnhanceAction::RefreshStatus => "read processing status",
            EnhanceAction::EnhanceTake => "enhance the take",
            EnhanceAction::Preview10s => "preview enhanced audio",
            EnhanceAction::StopPreview => "stop preview playback",
            EnhanceAction::SetAbEnhanced(_) => "switch A/B audition",
            EnhanceAction::SetLoudnessMatched(_) => "toggle loudness matching",
            EnhanceAction::SetStrength(_) => "set enhance strength",
            EnhanceAction::ChooseTrackVersion { .. } => "choose track version",
            EnhanceAction::Cancel => "cancel enhance",
        }
    }

    /// True when failures should not interrupt the user with a banner.
    pub fn quiet(&self) -> bool {
        matches!(self, EnhanceAction::RefreshStatus)
    }
}

#[cfg(test)]
/// Computes attenuation gains `(orig_gain_db, enh_gain_db)` in `[-24.0, 0.0]` so that Original
/// and Enhanced match in integrated LUFS within ±0.1 LUFS without ever boosting above 0 dB.
pub fn loudness_match_gains_db(original_lufs: f64, enhanced_lufs: f64) -> (f32, f32) {
    if !(original_lufs.is_finite() && enhanced_lufs.is_finite())
        || original_lufs <= -70.0
        || enhanced_lufs <= -70.0
    {
        return (0.0, 0.0);
    }
    if enhanced_lufs > original_lufs {
        let cut = ((original_lufs - enhanced_lufs) as f32).clamp(-24.0, 0.0);
        (0.0, cut)
    } else if original_lufs > enhanced_lufs {
        let cut = ((enhanced_lufs - original_lufs) as f32).clamp(-24.0, 0.0);
        (cut, 0.0)
    } else {
        (0.0, 0.0)
    }
}

/// The gain in dB the service puts on one side of the A/B audition when the loudness is matched:
/// the same rule as `preview_ab_gain_db` in the service. The enhanced side is as loud as the
/// original plus `strength` of the difference, so the number scales with Strength. Never boosts,
/// never below -24 dB; 0 when either loudness is silent or unmeasurable.
pub fn ab_match_gain_db(
    original_lufs: f64,
    enhanced_lufs: f64,
    strength: f32,
    enhanced: bool,
) -> f32 {
    if !(original_lufs.is_finite() && enhanced_lufs.is_finite())
        || original_lufs <= -70.0
        || enhanced_lufs <= -70.0
    {
        return 0.0;
    }
    let s = if strength.is_nan() {
        0.0
    } else {
        f64::from(strength.clamp(0.0, 1.0))
    };
    let effective = original_lufs + (enhanced_lufs - original_lufs) * s;
    if enhanced && effective > original_lufs {
        ((original_lufs - effective) as f32).clamp(-24.0, 0.0)
    } else if !enhanced && original_lufs > effective {
        ((effective - original_lufs) as f32).clamp(-24.0, 0.0)
    } else {
        0.0
    }
}

/// Computes the raw `[from_frame, to_frame)` preview window: the active timeline selection (clamped
/// to [`MAX_PREVIEW_SECS`]), or 10 s centered around the playhead.
pub fn preview_range(view: &StudioView) -> Option<PreviewRange> {
    let take = view.take.as_ref()?;
    let rate = f64::from(take.summary.rate.max(1));
    let tracks_max = take
        .summary
        .tracks
        .iter()
        .map(|t| t.frames)
        .max()
        .unwrap_or(0);
    let total = take.summary.frames.max(tracks_max);
    if total == 0 {
        return None;
    }
    let max_frames = (MAX_PREVIEW_SECS * rate).round() as u64;
    if let Some(sel) = &view.selection
        && sel.to > sel.from
    {
        let from = sel.from.min(total.saturating_sub(1));
        let to = sel.to.min(total).min(from.saturating_add(max_frames));
        return (to > from).then_some(PreviewRange {
            from_frame: from,
            to_frame: to,
        });
    }
    let span = (DEFAULT_PREVIEW_SECS * rate).round() as u64;
    let span = span.min(total).max(1);
    let half = span / 2;
    let head = view.timeline.playhead.min(total);
    let mut from = head.saturating_sub(half);
    if from.saturating_add(span) > total {
        from = total.saturating_sub(span);
    }
    let to = from.saturating_add(span).min(total);
    (to > from).then_some(PreviewRange {
        from_frame: from,
        to_frame: to,
    })
}

/// Why `"Enhance take"` cannot run right now, or `None`.
pub fn enhance_blocked(view: &StudioView) -> Option<String> {
    let Some(take) = view.take.as_ref() else {
        return Some("Open a take first.".into());
    };
    if matches!(
        view.status.state,
        StudioTransportState::Recording
            | StudioTransportState::CountIn
            | StudioTransportState::Paused
    ) && view.status.take_id.as_deref() == Some(take.summary.id.as_str())
    {
        return Some("Stop the recording before enhancing this take.".into());
    }
    if view.enhance.active_job().is_some() {
        return Some("An Enhance job is already running.".into());
    }
    if voice_tracks(view).is_empty() {
        return Some("This take has no voice track to enhance.".into());
    }
    None
}

/// Why `"Preview 10 s"` cannot start right now, or `None`.
pub fn preview_blocked(view: &StudioView) -> Option<String> {
    let Some(take) = view.take.as_ref() else {
        return Some("Open a take first.".into());
    };
    if matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    ) {
        return Some("Preview waits while recording. Pause or stop first.".into());
    }
    if view.enhance.is_preview_playing(Some(&take.summary.id)) {
        return None;
    }
    if view.enhance.active_job().is_some() {
        return Some("An Enhance job is already running.".into());
    }
    if preview_range(view).is_none() {
        return Some("Nothing to preview in this take.".into());
    }
    None
}

/// Why switching track versions (`"Original"` | `"Enhanced"`) is blocked, or `None`.
pub fn version_switch_blocked(view: &StudioView) -> Option<String> {
    if view.take.is_none() {
        return Some("Open a take first.".into());
    }
    if matches!(
        view.status.state,
        StudioTransportState::Recording
            | StudioTransportState::CountIn
            | StudioTransportState::Paused
    ) {
        return Some("Stop the recording before switching track versions.".into());
    }
    None
}

/// Formats the CPU/GPU status line from [`EnhanceUi`] (research 06 §7.2, never advertising missing
/// GPUs and never using `"AI"` wording).
pub fn active_device_line(view: &StudioView) -> String {
    let shown = view.shown_take();
    if let Some(job) = view.enhance.active_job_for(shown) {
        if job.state == ProcessingState::WaitingForRecording {
            return job
                .note
                .clone()
                .unwrap_or_else(|| "Waiting for the recording to finish".into());
        }
        let dev = job
            .device
            .as_deref()
            .or(match job.backend.as_deref() {
                Some("vulkan") => Some("GPU (Vulkan)"),
                Some("cpu") => Some("CPU"),
                _ => None,
            })
            .unwrap_or("CPU");
        return match job.eta_s.filter(|e| e.is_finite() && *e >= 0.5) {
            Some(eta) => format!("Runs on {dev}, about {} s left", eta.round() as u64),
            None => format!("Runs on {dev}"),
        };
    }
    if let Some(gpu) = view.enhance.gpu.as_ref()
        && gpu.available
        && let Some(dev) = gpu.device.as_deref()
    {
        return format!("Enhance runs on the CPU. Transcripts use the GPU ({dev}).");
    }
    if let Some(worker) = view.enhance.worker.as_ref()
        && let Some(dev) = worker.device.as_deref()
    {
        return format!("Runs on {dev}");
    }
    "Runs on CPU".into()
}

/// Voice tracks of the shown take (excluding the Soundboard track).
pub fn voice_tracks(view: &StudioView) -> Vec<(&str, &str)> {
    let Some(take) = view.take.as_ref() else {
        return Vec::new();
    };
    take.summary
        .tracks
        .iter()
        .filter(|t| t.file != "Soundboard.wav" && t.name != "Soundboard")
        .map(|t| (t.file.as_str(), t.name.as_str()))
        .collect()
}

/// Translates [`EnhanceAction`] into IPC requests.
pub fn requests(view: &mut StudioView, action: EnhanceAction) -> Vec<Request> {
    let shown = view.shown_take().map(str::to_owned);
    match action {
        EnhanceAction::RefreshStatus => {
            view.enhance.status_asked_for = shown;
            vec![Request::ProcessingStatus(ProcessingStatusRequest::default())]
        }
        EnhanceAction::EnhanceTake => {
            if enhance_blocked(view).is_some() {
                return Vec::new();
            }
            let Some(take) = shown else {
                return Vec::new();
            };
            let strength = view.enhance.strength.clamp(0.0, 1.0);
            view.enhance.note = None;
            view.enhance.job = Some(EnhanceJobUi {
                job_id: None,
                take: take.clone(),
                preview: false,
                state: ProcessingState::Queued,
                fraction: Some(0.0),
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: None,
                device: None,
                note: None,
                preview_range: None,
            });
            vec![Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::Enhance {
                    take,
                    track: None,
                    strength: Some(strength),
                    preview: None,
                    model: None,
                },
                by: StudioCaller::User,
            })]
        }
        EnhanceAction::Preview10s => {
            if preview_blocked(view).is_some() {
                return Vec::new();
            }
            let Some(take) = shown else {
                return Vec::new();
            };
            let Some(range) = preview_range(view) else {
                return Vec::new();
            };
            let strength = view.enhance.strength.clamp(0.0, 1.0);
            view.enhance.ab_enhanced = true;
            view.enhance.note = None;
            view.enhance.job = Some(EnhanceJobUi {
                job_id: None,
                take: take.clone(),
                preview: true,
                state: ProcessingState::Queued,
                fraction: Some(0.0),
                done_s: 0.0,
                total_s: 0.0,
                eta_s: None,
                backend: None,
                device: None,
                note: None,
                preview_range: Some(range),
            });
            vec![Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::Enhance {
                    take,
                    track: None,
                    strength: Some(strength),
                    preview: Some(range),
                    model: None,
                },
                by: StudioCaller::User,
            })]
        }
        EnhanceAction::StopPreview => {
            view.enhance.asked_preview_play = None;
            view.enhance.playing_preview = None;
            vec![Request::StudioPlayStop]
        }
        EnhanceAction::SetAbEnhanced(on) => {
            view.enhance.ab_enhanced = on;
            let Some(take) = shown else {
                return Vec::new();
            };
            let mut out = Vec::new();
            let has_preview = view.enhance.preview_for(Some(&take)).is_some();
            if has_preview {
                out.push(Request::ProcessingStart(ProcessingStartRequest {
                    job: ProcessingJobSpec::PreviewAudition {
                        take: take.clone(),
                        enhanced: on,
                        strength: view.enhance.strength.clamp(0.0, 1.0),
                        loudness_matched: view.enhance.loudness_matched,
                    },
                    by: StudioCaller::User,
                }));
            } else if view.enhance.has_any_enhanced(Some(&take))
                && version_switch_blocked(view).is_none()
            {
                view.enhance.pending_choose = true;
                out.push(Request::ProcessingStart(ProcessingStartRequest {
                    job: ProcessingJobSpec::ChooseVersion {
                        take: take.clone(),
                        track: None,
                        version: Some(if on { "enhanced" } else { "original" }.into()),
                        strength: Some(view.enhance.strength.clamp(0.0, 1.0)),
                    },
                    by: StudioCaller::User,
                }));
            }
            if view.enhance.is_preview_playing(Some(&take))
                && let Some(play_req) = play_preview_request(view, &take)
            {
                view.enhance.asked_preview_play = Some(take);
                out.push(play_req);
            }
            out
        }
        EnhanceAction::SetLoudnessMatched(on) => {
            view.enhance.loudness_matched = on;
            let Some(take) = shown else {
                return Vec::new();
            };
            let mut out = Vec::new();
            if view.enhance.preview_for(Some(&take)).is_some() {
                out.push(Request::ProcessingStart(ProcessingStartRequest {
                    job: ProcessingJobSpec::PreviewAudition {
                        take: take.clone(),
                        enhanced: view.enhance.ab_enhanced,
                        strength: view.enhance.strength.clamp(0.0, 1.0),
                        loudness_matched: on,
                    },
                    by: StudioCaller::User,
                }));
                if view.enhance.is_preview_playing(Some(&take))
                    && let Some(play_req) = play_preview_request(view, &take)
                {
                    view.enhance.asked_preview_play = Some(take);
                    out.push(play_req);
                }
            }
            out
        }
        EnhanceAction::SetStrength(s) => {
            let s = if s.is_finite() {
                s.clamp(0.0, 1.0)
            } else {
                DEFAULT_ENHANCE_STRENGTH
            };
            view.enhance.strength = s;
            let Some(take) = shown else {
                return Vec::new();
            };
            let mut out = Vec::new();
            if view.enhance.preview_for(Some(&take)).is_some() {
                out.push(Request::ProcessingStart(ProcessingStartRequest {
                    job: ProcessingJobSpec::PreviewAudition {
                        take: take.clone(),
                        enhanced: view.enhance.ab_enhanced,
                        strength: s,
                        loudness_matched: view.enhance.loudness_matched,
                    },
                    by: StudioCaller::User,
                }));
            }
            // While "Listen enhanced" is on, Strength only changes what you hear; it is saved
            // in `versions.toml` when the person keeps the enhanced version (F8).
            if !view.listen_enhanced
                && view.enhance.has_any_enhanced(Some(&take))
                && version_switch_blocked(view).is_none()
            {
                view.enhance.pending_choose = true;
                out.push(Request::ProcessingStart(ProcessingStartRequest {
                    job: ProcessingJobSpec::ChooseVersion {
                        take,
                        track: None,
                        version: None,
                        strength: Some(s),
                    },
                    by: StudioCaller::User,
                }));
            }
            out
        }
        EnhanceAction::ChooseTrackVersion { track, version } => {
            if version_switch_blocked(view).is_some() {
                return Vec::new();
            }
            let Some(take) = shown else {
                return Vec::new();
            };
            view.enhance.pending_choose = true;
            view.enhance.note = None;
            let strength =
                (version != VOICE_FX_VERSION).then(|| view.enhance.strength.clamp(0.0, 1.0));
            vec![Request::ProcessingStart(ProcessingStartRequest {
                job: ProcessingJobSpec::ChooseVersion {
                    take,
                    track: Some(track),
                    version: Some(version),
                    strength,
                },
                by: StudioCaller::User,
            })]
        }
        EnhanceAction::Cancel => {
            let Some(job) = view.enhance.job.take() else {
                return Vec::new();
            };
            view.enhance.note = Some(("Cancelled. Nothing was changed.".into(), false));
            let Some(id) = job.job_id else {
                return Vec::new();
            };
            vec![Request::ProcessingCancel(ProcessingCancelRequest {
                job: id,
                by: StudioCaller::User,
            })]
        }
    }
}

fn play_preview_request(view: &StudioView, take_id: &str) -> Option<Request> {
    let p = view.enhance.preview_for(Some(take_id))?;
    let range = PreviewRange {
        from_frame: p.from_frame,
        to_frame: p.to_frame,
    };
    play_range_request(view, take_id, range)
}

/// Plays raw frames `p` of the take, at their place in the edited timeline.
pub(super) fn play_range_request(
    view: &StudioView,
    take_id: &str,
    p: PreviewRange,
) -> Option<Request> {
    let take = view.take.as_ref().filter(|t| t.summary.id == take_id)?;
    let tracks_max = take
        .summary
        .tracks
        .iter()
        .map(|t| t.frames)
        .max()
        .unwrap_or(0);
    let total = take.summary.frames.max(tracks_max);
    let axis = Axis::for_take(&take.edits, total, true);
    let len = axis.len();
    let from_ed = (axis.to_axis(p.from_frame as f64).round() as u64).min(len);
    let mut to_ed = (axis.to_axis(p.to_frame as f64).round() as u64).min(len);
    if to_ed <= from_ed {
        to_ed = len;
    }
    (to_ed > from_ed).then(|| Request::StudioPlay {
        take: take_id.to_owned(),
        from_frame: Some(from_ed),
        to_frame: Some(to_ed),
        speed: None,
        raw: false,
    })
}

fn on_playback(ui: &mut EnhanceUi, state: &PlaybackState) {
    match state.state {
        PlaybackStatus::Playing | PlaybackStatus::Paused => {
            if let Some(take) = ui.asked_preview_play.take() {
                ui.playing_preview = Some(take);
            }
        }
        PlaybackStatus::Stopped => {
            ui.playing_preview = None;
            ui.asked_preview_play = None;
        }
    }
}

fn apply_job_status(view: &mut StudioView, job: &ProcessingJobStatus, follow: &mut Vec<Request>) {
    let fallback_range = preview_range(view);
    let ui = &mut view.enhance;
    if let Some(tv) = &job.versions {
        ui.versions.insert(tv.take.clone(), tv.clone());
    }
    match job.kind {
        ProcessingKind::ChooseVersion => {
            ui.pending_choose = false;
            if let Some(v) = &job.version {
                ui.ab_enhanced = v == "enhanced";
            }
        }
        ProcessingKind::PreviewAudition => {}
        ProcessingKind::Enhance => match job.state {
            ProcessingState::Queued
            | ProcessingState::WaitingForRecording
            | ProcessingState::Running => {
                let prev_range = ui.job.as_ref().and_then(|j| j.preview_range);
                ui.job = Some(EnhanceJobUi {
                    job_id: Some(job.id.clone()),
                    take: job.take.clone(),
                    preview: job.preview,
                    state: job.state,
                    fraction: Some(job.progress),
                    done_s: job.done_s,
                    total_s: job.total_s,
                    eta_s: job.eta_s,
                    backend: job.backend.clone(),
                    device: job.device.clone(),
                    note: job.note.clone(),
                    preview_range: prev_range,
                });
            }
            ProcessingState::Completed => {
                let prev_range = ui
                    .job
                    .take_if(|j| j.job_id.as_deref() == Some(job.id.as_str()) || j.job_id.is_none())
                    .and_then(|j| j.preview_range);
                if job.preview {
                    let range = prev_range.or(fallback_range).unwrap_or(PreviewRange {
                        from_frame: 0,
                        to_frame: 0,
                    });
                    ui.preview = Some(PreviewReady {
                        take: job.take.clone(),
                        from_frame: range.from_frame,
                        to_frame: range.to_frame,
                        lufs_pair: job.lufs_pair,
                    });
                    ui.note = Some((
                        "Preview ready (10 s). Switch A | B to compare.".into(),
                        true,
                    ));
                    if let Some(play_req) = play_preview_request(view, &job.take) {
                        view.enhance.asked_preview_play = Some(job.take.clone());
                        follow.push(play_req);
                    }
                } else {
                    ui.note = Some((
                        "Enhanced version ready. Original kept untouched.".into(),
                        true,
                    ));
                }
            }
            ProcessingState::Cancelled => {
                ui.job
                    .take_if(|j| j.job_id.as_deref() == Some(job.id.as_str()));
                ui.note = Some(("Cancelled. Nothing was changed.".into(), false));
            }
            ProcessingState::Failed => {
                ui.job
                    .take_if(|j| j.job_id.as_deref() == Some(job.id.as_str()));
                let msg = job
                    .error
                    .clone()
                    .unwrap_or_else(|| "Enhance could not finish.".into());
                ui.note = Some((msg, false));
            }
        },
        // "Apply voice effect…" has its own dialog (`apply_fx.rs`).
        ProcessingKind::Transcribe | ProcessingKind::ListenEnhanced | ProcessingKind::VoiceFx => {}
    }
}

/// Processes a service [`Response`] for [`EnhanceUi`]; returns follow-up requests (such as
/// starting preview playback when a preview Enhance job completes synchronously).
pub fn heard(view: &mut StudioView, resp: &Response) -> Vec<Request> {
    let mut follow = Vec::new();
    match resp {
        Response::Processing(r) => {
            view.enhance.gpu = Some(r.status.gpu.clone());
            view.enhance.worker = Some(r.status.worker.clone());
            for tv in &r.status.versions {
                view.enhance.versions.insert(tv.take.clone(), tv.clone());
            }
            for j in &r.status.jobs {
                if j.kind == ProcessingKind::Enhance && !j.state.is_final() {
                    apply_job_status(view, j, &mut follow);
                    break;
                }
            }
        }
        Response::ProcessingJob(r) => {
            apply_job_status(view, &r.job, &mut follow);
        }
        Response::PlaybackState { state } => on_playback(&mut view.enhance, state),
        _ => {}
    }
    follow
}

/// Processes a service [`Event`] for [`EnhanceUi`]; returns follow-up requests (such as
/// starting preview playback when an async preview Enhance job finishes).
pub fn heard_event(view: &mut StudioView, ev: &Event) -> Vec<Request> {
    let mut follow = Vec::new();
    match ev {
        Event::ProcessingProgress(e) | Event::ProcessingDone(e) | Event::ProcessingFailed(e) => {
            apply_job_status(view, &e.job, &mut follow);
        }
        Event::PlaybackState { state } => on_playback(&mut view.enhance, state),
        Event::StudioTransportChanged { status } => {
            if matches!(
                status.state,
                StudioTransportState::Recording | StudioTransportState::CountIn
            ) {
                view.enhance.playing_preview = None;
                view.enhance.asked_preview_play = None;
            }
            if let Some(job) = view.enhance.job.as_mut()
                && job.state == ProcessingState::WaitingForRecording
                && !matches!(
                    status.state,
                    StudioTransportState::Recording
                        | StudioTransportState::CountIn
                        | StudioTransportState::Paused
                )
            {
                job.state = ProcessingState::Queued;
                job.note = None;
            }
        }
        _ => {}
    }
    follow
}

// ---- Per-track "Original" | "Enhanced" version selector UI ----------------------------------

/// Draws the per-track `"Original"` | `"Enhanced"` version selectors for all voice tracks of the
/// shown take.
pub fn versions_section(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    actions: &mut Vec<StudioAction>,
) {
    let Some(take_id) = view.shown_take() else {
        return;
    };
    let tracks: Vec<(String, String)> = voice_tracks(view)
        .into_iter()
        .map(|(f, n)| (f.to_owned(), n.to_owned()))
        .collect();
    if tracks.is_empty() {
        return;
    }
    ui.add_space(space::XS);
    ui.label(
        eframe::egui::RichText::new("Track version")
            .font(look_pro::font(ui.ctx(), Weight::Medium, size::SMALL))
            .color(pal.text_dim),
    );
    let switch_blocked = version_switch_blocked(view);
    for (file, name) in tracks {
        track_version_selector(
            ui,
            view,
            pal,
            take_id,
            &file,
            &name,
            switch_blocked.as_deref(),
            actions,
        );
    }
}

/// Draws a single track's `"Original"` | `"Enhanced"` version selector with globally unique
/// AccessKit radio-button labels (`"{track_name}: Original"`, `"{track_name}: Enhanced"`).
#[allow(clippy::too_many_arguments)]
pub fn track_version_selector(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    take_id: &str,
    track_file: &str,
    track_name: &str,
    switch_blocked: Option<&str>,
    actions: &mut Vec<StudioAction>,
) {
    let has_enh = view.enhance.has_enhanced_track(Some(take_id), track_file);
    let selected = view.enhance.selected_for(Some(take_id), track_file);
    // "Voice effect" shows once the track has such a version (`apply_fx.rs`).
    let has_fx = view.enhance.has_voice_fx_track(Some(take_id), track_file);
    let mut idx = match selected {
        "enhanced" if has_enh => 1,
        VOICE_FX_VERSION if has_fx => 2,
        _ => 0,
    };

    ui.horizontal(|ui| {
        let label_w = (ui.available_width() - if has_fx { 252.0 } else { 156.0 }).max(56.0);
        let (rect, _) = ui.allocate_exact_size(vec2(label_w, space::CONTROL), Sense::hover());
        let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
        let mut job =
            eframe::egui::text::LayoutJob::simple_singleline(track_name.to_owned(), font, pal.text);
        job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(rect.width());
        let galley = ui.painter().layout_job(job);
        ui.painter().galley(
            pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
            galley,
            pal.text,
        );

        let changed = version_segmented(
            ui,
            pal,
            &mut idx,
            track_name,
            switch_blocked.is_none(),
            has_enh && switch_blocked.is_none(),
            has_fx,
            switch_blocked,
        );
        if changed {
            let version = ["original", "enhanced", VOICE_FX_VERSION][idx].to_owned();
            actions.push(StudioAction::Enhance(EnhanceAction::ChooseTrackVersion {
                track: track_file.to_owned(),
                version,
            }));
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn version_segmented(
    ui: &mut Ui,
    pal: &Palette,
    selected: &mut usize,
    track_name: &str,
    orig_enabled: bool,
    enh_enabled: bool,
    has_fx: bool,
    switch_blocked: Option<&str>,
) -> bool {
    let options: &[&str] = if has_fx {
        &["Original", "Enhanced", "Voice effect"]
    } else {
        &["Original", "Enhanced"]
    };
    let font = look_pro::font(ui.ctx(), Weight::Medium, size::SMALL);
    let widths: Vec<f32> = options
        .iter()
        .map(|o| {
            ui.painter()
                .layout_no_wrap((*o).to_owned(), font.clone(), pal.text)
                .size()
                .x
                + 18.0
        })
        .collect();
    let total = vec2(widths.iter().sum::<f32>() + 4.0, space::CONTROL);
    let (outer, resp) = ui.allocate_exact_size(total, Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(RADIUS_SM), pal.well);
    let mut x = outer.left() + 2.0;
    let mut changed = false;
    for (i, (opt, w)) in options.iter().zip(&widths).enumerate() {
        let r = Rect::from_min_size(pos2(x, outer.top() + 2.0), vec2(*w, outer.height() - 4.0));
        x += w;
        let enabled = if i == 1 { enh_enabled } else { orig_enabled };
        let id = resp.id.with((track_name, i));
        let seg = ui.interact(
            r,
            id,
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if enabled && seg.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
        let on = *selected == i;
        let (bg, fg) = if on {
            (pal.accent, pal.on_accent)
        } else if seg.hovered() && enabled {
            (pal.hover, pal.text)
        } else {
            (
                Color32::TRANSPARENT,
                if enabled {
                    pal.text_dim
                } else {
                    pal.text_faint
                },
            )
        };
        ui.painter()
            .rect_filled(r, CornerRadius::same(RADIUS_SM - 2), bg);
        ui.painter()
            .text(r.center(), Align2::CENTER_CENTER, *opt, font.clone(), fg);
        widgets::focus_ring(ui, pal, r, RADIUS_SM - 2, &seg);
        let a11y_label = format!("{track_name}: {opt}");
        seg.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, on, &a11y_label));
        if !enabled {
            let reason = switch_blocked.unwrap_or("Run Enhance take first.");
            let _ = seg.on_hover_text(reason);
        }
    }
    changed
}

/// Renders an accessible `Original | Enhanced` track version state summary (`TrackVersionInfo`
/// helper for tests).
#[allow(dead_code)]
pub fn track_has_enhanced(info: &TrackVersionInfo) -> bool {
    info.versions.iter().any(|v| v.id == "enhanced")
}
