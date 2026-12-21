//! What Clean up knows and asks for: its tools and their settings, the one tool that runs, what
//! each tool found on the shown take, and the requests for Find, Capture, Play, Apply and Cancel.
//!
//! Every tool works the same way (research 05, 5.6): **Find** runs the tool in the background on
//! the service (`StudioAnalyseStart`) as a preview and changes nothing; the findings are listed
//! and outlined on the tracks ([`CleanupUi::marks`]); **Apply** is one edit batch, so one undo
//! step, and the recording files are never changed. Mouth clicks only ever become markers
//! (D17.29). Apply waits while a take is open: the service edits only stopped takes, and Clean
//! up is for after the recording.

use super::super::waveform::Axis;
use crate::icons::Icon;
use crate::studio::state::StudioView;
use nv_ipc::{
    Event, MixerParamValue, PlaybackState, PlaybackStatus, Request, Response, StudioAnalysisKind,
    StudioCaller, StudioEditOp, StudioFinding, StudioLoudnessStats, StudioMarkerKind,
    StudioNewMarker, StudioSilenceFill, StudioTargetCheck, StudioTransportState,
};
use std::collections::BTreeSet;

/// The tools in Clean up, in the drawer's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tool {
    /// Shorten long pauses (cuts with `why = "pace"`).
    Tighten,
    /// Clean gaps between teleprompter lines (D17.47): breath and key click become a pause of
    /// room tone (cuts with `why = "line-gap"` and room tone silences).
    Gaps,
    /// Fill cuts and silences with the room's own sound.
    RoomTone,
    /// Lower breaths by a few dB, never remove them.
    Breaths,
    /// Repair plosive pops after the fact.
    Pops,
    /// Suggest Voice EQ values that make this take sound like another one.
    MatchVoice,
    /// Find mouth clicks and mark them (D17.29: markers only).
    Clicks,
    /// Check the loudness against a platform target.
    Loudness,
}

impl Tool {
    /// Every tool, in the drawer's order.
    pub const ALL: [Tool; 8] = [
        Tool::Tighten,
        Tool::Gaps,
        Tool::RoomTone,
        Tool::Breaths,
        Tool::Pops,
        Tool::MatchVoice,
        Tool::Clicks,
        Tool::Loudness,
    ];

    fn index(self) -> usize {
        self as usize
    }

    /// The tool's name, also its undo step's label where the app names the step.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Tighten => "Tighten pauses",
            Tool::Gaps => "Clean gaps between lines",
            Tool::RoomTone => "Room tone",
            Tool::Breaths => "Reduce breaths",
            Tool::Pops => "Fix pops",
            Tool::MatchVoice => "Match voice",
            Tool::Clicks => "Mouth clicks",
            Tool::Loudness => "Loudness check",
        }
    }

    /// The tool's icon (research 05, 3.7).
    pub fn icon(self) -> Icon {
        match self {
            Tool::Tighten => Icon::Tighten,
            Tool::Gaps => Icon::Teleprompter,
            Tool::RoomTone => Icon::RoomTone,
            Tool::Breaths => Icon::Breath,
            Tool::Pops => Icon::Pop,
            Tool::MatchVoice => Icon::VoiceEq,
            Tool::Clicks => Icon::Marker,
            Tool::Loudness => Icon::Loudness,
        }
    }

    /// What one finding is called, for `n` of them ("1 pause", "31 pauses").
    pub fn noun(self, n: usize) -> &'static str {
        let one = n == 1;
        match self {
            Tool::Tighten if one => "pause",
            Tool::Tighten => "pauses",
            Tool::Gaps if one => "gap",
            Tool::Gaps => "gaps",
            Tool::RoomTone if one => "quiet stretch",
            Tool::RoomTone => "quiet stretches",
            Tool::Breaths if one => "breath",
            Tool::Breaths => "breaths",
            Tool::Pops if one => "pop",
            Tool::Pops => "pops",
            Tool::Clicks if one => "mouth click",
            Tool::Clicks => "mouth clicks",
            Tool::MatchVoice | Tool::Loudness if one => "result",
            Tool::MatchVoice | Tool::Loudness => "results",
        }
    }

    /// What the progress line says while the tool runs.
    pub fn running(self) -> &'static str {
        match self {
            Tool::Tighten => "Finding pauses",
            Tool::Gaps => "Finding the gaps between lines",
            Tool::RoomTone => "Finding quiet stretches",
            Tool::Breaths => "Finding breaths",
            Tool::Pops => "Finding pops",
            Tool::MatchVoice => "Comparing the takes",
            Tool::Clicks => "Finding mouth clicks",
            Tool::Loudness => "Measuring the loudness",
        }
    }

    /// The Find button's text.
    pub fn find_label(self) -> &'static str {
        match self {
            Tool::MatchVoice => "Compare",
            Tool::Loudness => "Check",
            _ => "Find",
        }
    }

    /// The Apply button's text (`None`: the tool changes nothing).
    pub fn apply_label(self) -> Option<&'static str> {
        match self {
            Tool::Tighten | Tool::Gaps | Tool::Breaths | Tool::Pops => Some("Apply all"),
            Tool::RoomTone => Some("Fill cuts and silences"),
            Tool::MatchVoice => Some("Apply to strip"),
            Tool::Clicks => Some("Add markers"),
            Tool::Loudness => None,
        }
    }

    /// Single findings can be left out before Apply.
    pub fn can_skip(self) -> bool {
        matches!(
            self,
            Tool::Tighten | Tool::Gaps | Tool::Breaths | Tool::Pops | Tool::Clicks
        )
    }

    /// For "Couldn't …" when Find is refused.
    fn find_doing(self) -> &'static str {
        match self {
            Tool::Tighten => "find the pauses",
            Tool::Gaps => "find the gaps between lines",
            Tool::RoomTone => "find quiet stretches",
            Tool::Breaths => "find the breaths",
            Tool::Pops => "find the pops",
            Tool::MatchVoice => "compare the takes",
            Tool::Clicks => "find mouth clicks",
            Tool::Loudness => "check the loudness",
        }
    }

    /// For "Couldn't …" when Apply is refused.
    fn apply_doing(self) -> &'static str {
        match self {
            Tool::Tighten => "tighten the pauses",
            Tool::Gaps => "clean the gaps between lines",
            Tool::RoomTone => "fill with room tone",
            Tool::Breaths => "reduce the breaths",
            Tool::Pops => "fix the pops",
            Tool::MatchVoice => "apply the suggestion",
            Tool::Clicks => "add the markers",
            Tool::Loudness => "check the loudness",
        }
    }
}

/// A loudness target (research 05, 5.6; D17.29 for YouTube). The ids are the service's
/// (`nv_clean::PlatformTarget`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    /// −16 LUFS, for a video editor.
    #[default]
    YoutubeVoice,
    /// −14 LUFS, finished audio.
    Youtube,
    /// −16 LUFS stereo, −19 LUFS mono.
    Podcast,
    /// Audiobook (ACX): RMS, peak and noise floor.
    Acx,
    /// Broadcast (EBU R128): −23 LUFS.
    EbuR128,
}

impl Target {
    /// Every target, in the picker's order.
    pub const ALL: [Target; 5] = [
        Target::YoutubeVoice,
        Target::Youtube,
        Target::Podcast,
        Target::Acx,
        Target::EbuR128,
    ];

    /// The service's id (`check_target`).
    pub fn id(self) -> &'static str {
        match self {
            Target::YoutubeVoice => "youtube-voice",
            Target::Youtube => "youtube",
            Target::Podcast => "podcast",
            Target::Acx => "acx",
            Target::EbuR128 => "ebu-r128",
        }
    }

    /// The name in the picker.
    pub fn name(self) -> &'static str {
        match self {
            Target::YoutubeVoice => "YouTube voice",
            Target::Youtube => "YouTube",
            Target::Podcast => "Podcast",
            Target::Acx => "Audiobook (ACX)",
            Target::EbuR128 => "Broadcast (EBU R128)",
        }
    }

    /// What it asks for, in a few words.
    pub fn rule(self) -> &'static str {
        match self {
            Target::YoutubeVoice => "\u{2212}16 LUFS, for video editing",
            Target::Youtube => "\u{2212}14 LUFS, finished audio",
            Target::Podcast => "\u{2212}16 LUFS stereo, \u{2212}19 LUFS mono",
            Target::Acx => "RMS, peak and noise floor",
            Target::EbuR128 => "\u{2212}23 LUFS",
        }
    }

    /// The target with this service id.
    pub fn from_id(id: &str) -> Option<Target> {
        Target::ALL.into_iter().find(|t| t.id() == id)
    }
}

/// What Clean up asks for (inside [`crate::studio::StudioAction::Cleanup`]).
#[derive(Clone, Debug, PartialEq)]
pub enum CleanupAction {
    /// Run a tool as a preview on the shown take.
    Find(Tool),
    /// Capture room tone without changing cuts or silences.
    CaptureRoomTone,
    /// Apply what the tool found, as one step.
    Apply(Tool),
    /// Cancel the running analysis job.
    Cancel,
    /// Play around the current finding.
    Play(Tool),
    /// Stop playback started from Clean up.
    StopPlay,
    /// Clean the gaps between lines now, without a preview first (the export sheet's "Clean gaps
    /// between lines"): one undo step with the pause set in Clean up.
    CleanGapsNow,
}

impl CleanupAction {
    /// What it does, for "Couldn't …".
    pub fn doing(&self) -> &'static str {
        match self {
            CleanupAction::Find(t) => t.find_doing(),
            CleanupAction::CaptureRoomTone => "capture room tone",
            CleanupAction::Apply(t) => t.apply_doing(),
            CleanupAction::Cancel => "cancel the tool",
            CleanupAction::Play(_) => "play the finding",
            CleanupAction::StopPlay => "stop playback",
            CleanupAction::CleanGapsNow => "clean the gaps between lines",
        }
    }
}

/// The tool that runs (one at a time).
#[derive(Clone, Debug, PartialEq)]
pub struct CleanupJob {
    /// Which tool.
    pub tool: Tool,
    /// On which take.
    pub take: String,
    /// How far, when the service says (`None`: not known).
    pub fraction: Option<f32>,
    /// The service's job id (`None` until `StudioAnalysisJob` arrives).
    pub job_id: Option<String>,
    /// True when capturing room tone (`capture_only`), rather than Find.
    pub capturing: bool,
}

impl CleanupJob {
    /// Progress line label while the job runs.
    pub fn running(&self) -> &'static str {
        if self.capturing {
            "Capturing room tone"
        } else {
            self.tool.running()
        }
    }
}

/// What one tool found on a take.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The take.
    pub take: String,
    /// The take's edit version at Find: Apply needs the same one.
    pub version: Option<u64>,
    /// The stretches, in raw frames.
    pub findings: Vec<StudioFinding>,
    /// Ids of findings left out of Apply.
    pub skipped: BTreeSet<String>,
    /// The finding the person is looking at.
    pub current: Option<usize>,
    /// Loudness numbers (Loudness check).
    pub loudness: Option<StudioLoudnessStats>,
    /// Pass or fail per rule (Loudness check).
    pub check: Option<StudioTargetCheck>,
    /// Suggested strip values (Match voice).
    pub suggested: Vec<MixerParamValue>,
    /// The service's summary line (Clean gaps between lines: "4 gaps, 3.2 s removed").
    pub summary: Option<String>,
    /// The pause Find used, in ms (Clean gaps between lines).
    pub pause_ms: Option<u32>,
}

impl Found {
    /// The findings that Apply uses.
    pub fn kept(&self) -> impl Iterator<Item = &StudioFinding> {
        self.findings
            .iter()
            .filter(|f| !self.skipped.contains(&f.id))
    }

    /// How many Apply uses.
    pub fn kept_count(&self) -> usize {
        self.kept().count()
    }

    /// Seconds the kept stretches cover at `rate` (for Tighten pauses: the time saved).
    pub fn kept_secs(&self, rate: u32) -> f64 {
        let frames: u64 = self
            .kept()
            .map(|f| f.to_frame.saturating_sub(f.from_frame))
            .sum();
        frames as f64 / f64::from(rate.max(1))
    }

    /// Whether a finding is one the tool left as is on purpose (Clean gaps between lines: an
    /// unsure line change). It can't be taken into Apply.
    pub fn is_left(&self, i: usize) -> bool {
        self.findings.get(i).is_some_and(|f| is_left_id(&f.id))
    }

    /// Whether a finding is left out.
    pub fn is_skipped(&self, i: usize) -> bool {
        self.findings
            .get(i)
            .is_some_and(|f| self.skipped.contains(&f.id))
    }
}

/// The id of a line change Clean gaps between lines left as is (`u1`, `u2`, ...).
pub fn is_left_id(id: &str) -> bool {
    id.strip_prefix('u')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// One stretch for the tracks to outline: what the open tool found on the shown take.
#[derive(Clone, Debug, PartialEq)]
pub struct CleanupMark {
    /// The tool that found it.
    pub tool: Tool,
    /// First frame (raw time).
    pub from_frame: u64,
    /// End frame (raw time, exclusive); the same as `from_frame` for a point.
    pub to_frame: u64,
    /// Left out of Apply.
    pub skipped: bool,
    /// The one the person is looking at.
    pub current: bool,
}

/// The line under a tool after something happened (applied, cancelled).
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// The tool it is about.
    pub tool: Tool,
    /// What happened.
    pub text: String,
    /// It went well (the success colour), or it is just information.
    pub done: bool,
}

/// Clean up's state in [`StudioView::cleanup`].
#[derive(Clone, Debug)]
pub struct CleanupUi {
    /// The tool that is open in the drawer.
    pub open: Option<Tool>,
    /// The tool that runs.
    pub job: Option<CleanupJob>,
    /// What each tool found last, by [`Tool`].
    found: [Option<Found>; 8],
    /// The tool whose Apply was just sent, and how many changes it asked for.
    pub applying: Option<(Tool, usize)>,
    /// The line under a tool.
    pub note: Option<Note>,
    /// What the open tool found on the shown take, for the tracks to outline while the drawer is
    /// open (research 05, 5.6: "Find shows the hits as outlines on the timeline"). The tracks
    /// read this; Clean up keeps it up to date.
    pub marks: Vec<CleanupMark>,
    /// The frame the person jumped to in a list, for the tracks to bring into view.
    pub focus: Option<u64>,
    /// Where Room tone captures from: the start of a selection in the tracks, when the tracks
    /// set it (wave C3). `None`: the quietest part of the take, or room tone recorded first.
    pub capture_from: Option<u64>,
    /// Tighten pauses: pauses longer than this, in ms…
    pub longer_ms: f64,
    /// …become this long, in ms.
    pub to_ms: f64,
    /// Tighten pauses: leave a breath at the pause's edge.
    pub keep_breaths: bool,
    /// Clean gaps between lines: the pause left from one line's last word to the next line's
    /// first, in ms.
    pub gap_ms: f64,
    /// Reduce breaths: by this many dB (3 to 20).
    pub breath_db: f64,
    /// Loudness check: the target.
    pub target: Target,
    /// Match voice: the take to sound like.
    pub reference: Option<String>,
    /// Match voice: the strip the suggestion goes to.
    pub strip: Option<String>,
    /// Finding playback requested (`(tool, take_id, finding_id)`), waiting for `PlaybackState`.
    pub asked_play: Option<(Tool, String, String)>,
    /// Finding playback currently active (`(tool, take_id, finding_id)`).
    pub playing: Option<(Tool, String, String)>,
}

impl Default for CleanupUi {
    fn default() -> Self {
        CleanupUi {
            open: Some(Tool::Tighten),
            job: None,
            found: Default::default(),
            applying: None,
            note: None,
            marks: Vec::new(),
            focus: None,
            capture_from: None,
            // Research 05, 5.6: "Pauses longer than 0.7 s become 0.4 s"; breaths −10 dB.
            longer_ms: 700.0,
            to_ms: 400.0,
            keep_breaths: true,
            gap_ms: f64::from(nv_ipc::DEFAULT_LINE_GAP_PAUSE_MS),
            breath_db: 10.0,
            target: Target::default(),
            reference: None,
            strip: None,
            asked_play: None,
            playing: None,
        }
    }
}

/// Lowest and highest "longer than" for Tighten pauses, in ms.
pub const LONGER_MS: (f64, f64) = (200.0, 5000.0);
/// Lowest and highest "shorten to", in ms.
pub const TO_MS: (f64, f64) = (100.0, 3000.0);
/// Shortest and longest pause between lines, in ms (the service's range).
pub const GAP_MS: (f64, f64) = (
    nv_ipc::LINE_GAP_PAUSE_MS.0 as f64,
    nv_ipc::LINE_GAP_PAUSE_MS.1 as f64,
);
/// How far breaths can be lowered, in dB (the service's range).
pub const BREATH_DB: (f64, f64) = (3.0, 20.0);
/// Padding before and after a finding when playing it back, in seconds (research 05, 5.6).
pub const PLAY_PAD_SECS: f64 = 1.0;
/// The label of a mouth-click marker.
pub const CLICK_LABEL: &str = "Mouth click";
/// Match voice: the values shown (the rest, frequencies and Q, go along when applied).
pub const MATCH_SHOWN: [&str; 5] = [
    "voice-eq.warmth",
    "voice-eq.mud-cut",
    "voice-eq.presence",
    "voice-eq.air",
    "trim.gain",
];

impl CleanupUi {
    /// What `tool` found last (on any take).
    pub fn found(&self, tool: Tool) -> Option<&Found> {
        self.found[tool.index()].as_ref()
    }

    /// The same, to change skips and the current one.
    pub fn found_mut(&mut self, tool: Tool) -> Option<&mut Found> {
        self.found[tool.index()].as_mut()
    }

    /// What `tool` found on `take`.
    pub fn found_on(&self, tool: Tool, take: Option<&str>) -> Option<&Found> {
        self.found(tool).filter(|f| Some(f.take.as_str()) == take)
    }

    /// Forget a request that got no answer: IPC v4 answers in the same call, so a job without a
    /// service job id that still waits when the drawer is drawn again was refused, and the app
    /// has said why. Call once per frame, before drawing.
    pub fn settle(&mut self) {
        if self.job.as_ref().is_some_and(|j| j.job_id.is_none()) {
            self.job = None;
        }
        self.applying = None;
    }

    /// Picks one finding of `tool`: it becomes the current one, and the tracks are asked to
    /// show it.
    pub fn pick(&mut self, tool: Tool, i: usize) {
        if let Some(f) = self.found_mut(tool)
            && let Some(x) = f.findings.get(i)
        {
            let at = x.from_frame;
            f.current = Some(i);
            self.focus = Some(at);
        }
    }

    /// The previous (`-1`) or next (`1`) finding of `tool`.
    pub fn step(&mut self, tool: Tool, by: isize) {
        let Some(f) = self.found(tool) else { return };
        let n = f.findings.len();
        if n == 0 {
            return;
        }
        let i = match f.current {
            None if by < 0 => n - 1,
            None => 0,
            Some(i) => (i as isize + by).clamp(0, n as isize - 1) as usize,
        };
        self.pick(tool, i);
    }

    /// Leaves the current finding of `tool` out of Apply, or takes it back in.
    pub fn toggle_skip(&mut self, tool: Tool) {
        if !tool.can_skip() {
            return;
        }
        if let Some(f) = self.found_mut(tool)
            && let Some(id) = f
                .current
                .and_then(|i| f.findings.get(i))
                .map(|x| x.id.clone())
            && !is_left_id(&id)
            && !f.skipped.remove(&id)
        {
            f.skipped.insert(id);
        }
    }

    /// Recomputes [`CleanupUi::marks`] for the shown take.
    pub fn refresh_marks(&mut self, shown: Option<&str>) {
        self.marks.clear();
        let Some(tool) = self.open else { return };
        let Some(f) = self.found_on(tool, shown) else {
            return;
        };
        self.marks = f
            .findings
            .iter()
            .enumerate()
            .map(|(i, x)| CleanupMark {
                tool,
                from_frame: x.from_frame,
                to_frame: x.to_frame.max(x.from_frame),
                skipped: f.skipped.contains(&x.id),
                current: f.current == Some(i),
            })
            .collect();
    }

    /// True when playback started from `tool` on `take` is active.
    pub fn is_playing(&self, tool: Tool, take: Option<&str>) -> bool {
        self.playing
            .as_ref()
            .is_some_and(|(t, id, _)| *t == tool && Some(id.as_str()) == take)
    }

    fn on_playback(&mut self, state: &PlaybackState) {
        match state.state {
            PlaybackStatus::Playing | PlaybackStatus::Paused => {
                if let Some(asked) = self.asked_play.take() {
                    self.playing = Some(asked);
                }
            }
            PlaybackStatus::Stopped => {
                self.playing = None;
                self.asked_play = None;
            }
        }
    }

    /// An answer from the service, before the view takes it in. `version` is the shown take's
    /// edit version.
    pub fn heard(&mut self, resp: &Response, version: Option<u64>) {
        match resp {
            Response::StudioAnalysisJob { job_id, fraction } => {
                if let Some(job) = self.job.as_mut()
                    && job.job_id.is_none()
                {
                    job.job_id = Some(job_id.clone());
                    job.fraction = Some(*fraction);
                }
            }
            Response::StudioAnalysis { result } => {
                if let (Some((tool, n)), Some(applied)) = (self.applying, &result.applied) {
                    let mut text = applied_text(tool, &applied.label, n);
                    if let Some(c) = result.findings.iter().find(|f| f.id == "rt-capture") {
                        text = format!("{text} {}.", c.detail.trim_end_matches('.'));
                    }
                    self.finish_apply(tool, text);
                    return;
                }
                if let Some((tool, _)) = self.applying.take() {
                    self.note = Some(Note {
                        tool,
                        text: "Nothing needed changing.".into(),
                        done: false,
                    });
                    return;
                }
                let Some(job) = self.job.take_if(|j| j.take == result.take) else {
                    return;
                };
                self.apply_analysis_result(job, result, version);
            }
            Response::StudioEditApplied { applied, .. } => {
                if let Some((tool, n)) = self.applying {
                    self.finish_apply(tool, applied_text(tool, &applied.label, n));
                }
            }
            Response::StudioMixerState { .. } | Response::StudioMixerParamSet { .. } => {
                if let Some((tool @ Tool::MatchVoice, n)) = self.applying {
                    let values = if n == 1 { "value" } else { "values" };
                    let text = format!(
                        "Applied as one step: Match voice ({n} {values} on the strip). Undo takes it back."
                    );
                    self.finish_apply(tool, text);
                }
            }
            Response::PlaybackState { state } => self.on_playback(state),
            _ => {}
        }
    }

    /// An event from the service, before the view takes it in.
    pub fn heard_event(&mut self, ev: &Event, version: Option<u64>) {
        match ev {
            Event::StudioAnalysisProgress { job_id, fraction } => {
                if let Some(job) = self.job.as_mut()
                    && job.job_id.as_deref() == Some(job_id.as_str())
                {
                    job.fraction = Some(*fraction);
                }
            }
            Event::StudioAnalysisDone {
                job_id,
                take: _,
                result,
                error,
                cancelled,
            } => {
                let Some(job) = self
                    .job
                    .take_if(|j| j.job_id.as_deref() == Some(job_id.as_str()))
                else {
                    return;
                };
                if *cancelled {
                    self.note = Some(Note {
                        tool: job.tool,
                        text: "Cancelled. Nothing was changed.".into(),
                        done: false,
                    });
                } else if let Some(err) = error {
                    self.note = Some(Note {
                        tool: job.tool,
                        text: err.clone(),
                        done: false,
                    });
                } else if let Some(res) = result {
                    self.apply_analysis_result(job, res, version);
                }
            }
            Event::PlaybackState { state } => self.on_playback(state),
            Event::StudioTransportChanged { status }
                if matches!(
                    status.state,
                    StudioTransportState::Recording | StudioTransportState::CountIn
                ) =>
            {
                self.playing = None;
                self.asked_play = None;
            }
            _ => {}
        }
    }

    fn apply_analysis_result(
        &mut self,
        job: CleanupJob,
        result: &nv_ipc::StudioAnalysisResult,
        version: Option<u64>,
    ) {
        if job.capturing {
            let text = match result.findings.iter().find(|f| f.id == "rt-capture") {
                Some(c) => format!("{}.", c.detail.trim_end_matches('.')),
                None => "Captured room tone.".into(),
            };
            self.note = Some(Note {
                tool: Tool::RoomTone,
                text,
                done: true,
            });
            return;
        }
        let mut found = Found {
            take: result.take.clone(),
            version,
            findings: result.findings.clone(),
            loudness: result.loudness,
            check: result.target_check.clone(),
            suggested: result.suggested_params.clone(),
            ..Found::default()
        };
        if job.tool == Tool::Gaps {
            // The summary is a line of its own; line changes left as is are shown, never applied.
            found.summary = found
                .findings
                .iter()
                .find(|f| f.id == nv_ipc::LINE_GAPS_SUMMARY_ID)
                .map(|f| f.detail.clone());
            found
                .findings
                .retain(|f| f.id != nv_ipc::LINE_GAPS_SUMMARY_ID);
            found.skipped = found
                .findings
                .iter()
                .filter(|f| is_left_id(&f.id))
                .map(|f| f.id.clone())
                .collect();
            found.pause_ms = Some(self.gap_ms.round() as u32);
        }
        self.found[job.tool.index()] = Some(found);
    }

    fn finish_apply(&mut self, tool: Tool, text: String) {
        self.applying = None;
        // What was found is used up (or out of date): the take has changed.
        self.found[tool.index()] = None;
        self.note = Some(Note {
            tool,
            text,
            done: true,
        });
    }
}

/// "Applied as one step: Tighten pauses (31 cuts). Undo takes it back."
fn applied_text(tool: Tool, label: &str, n: usize) -> String {
    let label = if label.is_empty() { tool.name() } else { label };
    let what = match tool {
        Tool::Tighten if n == 1 => " (1 cut)".to_owned(),
        Tool::Tighten => format!(" ({n} cuts)"),
        Tool::Gaps if n == 0 => String::new(),
        Tool::Gaps if n == 1 => " (1 gap)".to_owned(),
        Tool::Gaps => format!(" ({n} gaps)"),
        Tool::Clicks if n == 1 => " (1 marker)".to_owned(),
        Tool::Clicks => format!(" ({n} markers)"),
        Tool::Breaths if n == 1 => " (1 breath lowered)".to_owned(),
        Tool::Breaths => format!(" ({n} breaths lowered)"),
        Tool::Pops if n == 1 => " (1 pop softened by 10 dB)".to_owned(),
        Tool::Pops => format!(" ({n} pops softened by 10 dB)"),
        _ => String::new(),
    };
    format!("Applied as one step: {label}{what}. Undo takes it back.")
}

/// Why Find can't run now, or `None`.
pub fn find_blocked(view: &StudioView, tool: Tool) -> Option<String> {
    let c = &view.cleanup;
    if view.take.is_none() {
        return Some("Open a take first.".into());
    }
    if matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    ) {
        return Some("Clean up works after recording. Pause or stop first.".into());
    }
    if let Some(j) = &c.job {
        return Some(if j.tool == tool {
            "It is running.".into()
        } else {
            format!("Wait for {} to finish.", j.tool.name())
        });
    }
    match tool {
        Tool::Tighten if c.to_ms >= c.longer_ms => Some(format!(
            "The new length must be shorter than {}.",
            ms_text(c.longer_ms)
        )),
        Tool::MatchVoice if reference(view).is_none() => {
            Some("Pick another take to match first.".into())
        }
        Tool::Gaps if !has_lines(view) => Some(NO_LINES.into()),
        _ => None,
    }
}

/// Why Clean gaps between lines can't work on a take read without the teleprompter.
pub const NO_LINES: &str = "This take has no teleprompter lines, so there are no line changes to \
     clean. Tighten pauses shortens long pauses in any recording.";

/// The shown take was read with the teleprompter (it has line takes).
pub fn has_lines(view: &StudioView) -> bool {
    view.take
        .as_ref()
        .is_some_and(|t| t.line_takes.iter().any(|g| !g.takes.is_empty()))
}

/// Why Capture room tone can't run now, or `None`.
pub fn capture_blocked(view: &StudioView) -> Option<String> {
    if view.take.is_none() {
        return Some("Open a take first.".into());
    }
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            return Some("Clean up works after recording. Pause or stop first.".into());
        }
        StudioTransportState::Paused => {
            return Some("Stop the recording to capture room tone.".into());
        }
        _ => {}
    }
    if view.cleanup.job.is_some() {
        return Some("Wait for the tool that is running.".into());
    }
    None
}

/// Why Play/Stop in Clean up can't run now, or `None`.
pub fn play_blocked(view: &StudioView, tool: Tool) -> Option<String> {
    if view.take.is_none() {
        return Some("Open a take first.".into());
    }
    if matches!(
        view.status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    ) {
        return Some("Playback waits while recording. Pause or stop first.".into());
    }
    if view.cleanup.is_playing(tool, view.shown_take()) {
        return None;
    }
    let has_current = view
        .cleanup
        .found_on(tool, view.shown_take())
        .and_then(|f| f.current.and_then(|i| f.findings.get(i)))
        .is_some();
    if !has_current {
        return Some("Pick one in the list first.".into());
    }
    if play_range(view, tool).is_none() {
        return Some("Nothing to play.".into());
    }
    None
}

/// Edited `[from, to)` frames around the current finding of `tool` (`PLAY_PAD_SECS` before and
/// after).
fn play_range(view: &StudioView, tool: Tool) -> Option<(u64, u64)> {
    let take = view.take.as_ref()?;
    let id = take.summary.id.as_str();
    let f = view
        .cleanup
        .found_on(tool, Some(id))
        .and_then(|found| found.current.and_then(|i| found.findings.get(i)))?;
    let tracks = take
        .summary
        .tracks
        .iter()
        .map(|t| t.frames)
        .max()
        .unwrap_or(0);
    let mut total = take.summary.frames.max(tracks);
    if view.is_live() && view.status.take_id.as_deref() == Some(id) {
        total = total.max(view.status.position_frames);
    }
    let axis = Axis::for_take(&take.edits, total, true);
    let len = axis.len();
    let pad = (PLAY_PAD_SECS * f64::from(take.summary.rate.max(1))).round() as u64;
    let a = axis.to_axis(f.from_frame as f64).round() as u64;
    let b = axis.to_axis(f.to_frame as f64).round() as u64;
    let from = a.saturating_sub(pad);
    let to = (b.max(a) + pad).min(len);
    (to > from).then_some((from, to))
}

/// Why an edit can't be made now (recording, paused, or a tool running), or `None`.
pub fn apply_now_blocked(view: &StudioView) -> Option<String> {
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            Some("Clean up works after recording. Pause or stop first.".into())
        }
        StudioTransportState::Paused => Some("Stop the recording to apply.".into()),
        _ if view.cleanup.job.is_some() => Some("Wait for the tool that is running.".into()),
        _ => None,
    }
}

/// Why Apply can't run now, or `None`.
pub fn apply_blocked(view: &StudioView, tool: Tool) -> Option<String> {
    let c = &view.cleanup;
    tool.apply_label()?;
    match view.status.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => {
            return Some("Clean up works after recording. Pause or stop first.".into());
        }
        StudioTransportState::Paused => {
            return Some("Stop the recording to apply. Find works while paused.".into());
        }
        _ => {}
    }
    if c.job.is_some() {
        return Some("Wait for the tool that is running.".into());
    }
    let shown = view.shown_take();
    let Some(found) = c.found_on(tool, shown) else {
        return Some(format!("Press {} first.", tool.find_label()));
    };
    let version = view.take.as_ref().map(|t| t.edits.version);
    if found.version != version && tool != Tool::MatchVoice {
        return Some(format!(
            "The take changed since {}. Press {} again.",
            tool.find_label(),
            tool.find_label()
        ));
    }
    match tool {
        Tool::MatchVoice => {
            if strip(view).is_none() {
                return Some("No strip here takes software EQ.".into());
            }
            if match_values(view, found).is_empty() {
                return Some("Nothing to change on this strip.".into());
            }
            None
        }
        // Room tone fills cuts and silences even when no quiet stretch was found.
        Tool::RoomTone => None,
        Tool::Gaps if found.pause_ms != Some(c.gap_ms.round() as u32) => {
            Some("The pause changed since Find. Press Find again.".into())
        }
        Tool::Gaps
            if found.kept_count() == 0
                && !found.skipped.is_empty()
                && found.skipped.iter().all(|id| is_left_id(id)) =>
        {
            Some("Nothing to clean: every line change was left as is.".into())
        }
        _ if found.findings.is_empty() => Some("Nothing was found.".into()),
        _ if found.kept_count() == 0 => Some("Every one is skipped.".into()),
        _ => None,
    }
}

/// The take Match voice compares with: the one picked, if it is still there and not the shown
/// take.
pub fn reference(view: &StudioView) -> Option<&str> {
    let shown = view.shown_take();
    view.cleanup
        .reference
        .as_deref()
        .filter(|r| Some(*r) != shown && view.takes.iter().any(|t| t.id == *r))
}

/// The strip Match voice sets: the one picked, else the first that takes software EQ (never a
/// PodMic USB, D17.6).
pub fn strip(view: &StudioView) -> Option<&nv_ipc::MixerChannelState> {
    let ok = |c: &&nv_ipc::MixerChannelState| c.software_processing_allowed;
    let channels = &view.mixer.channels;
    view.cleanup
        .strip
        .as_deref()
        .and_then(|id| channels.iter().filter(ok).find(|c| c.channel == id))
        .or_else(|| channels.iter().find(ok))
}

/// The suggested values the strip has and can take now, held to each one's range.
pub fn match_values(view: &StudioView, found: &Found) -> Vec<(String, f32)> {
    let Some(ch) = strip(view) else {
        return Vec::new();
    };
    found
        .suggested
        .iter()
        .filter_map(|s| {
            let p = ch.params.iter().find(|p| p.id == s.id && p.writable)?;
            Some((s.id.clone(), s.value.clamp(p.min, p.max)))
        })
        .collect()
}

/// `700 ms`.
pub fn ms_text(ms: f64) -> String {
    crate::look_pro::format_value(ms, crate::look_pro::Unit::Ms)
}

/// The requests for a Clean up action, after its local part. Empty when there is nothing to
/// send (no take, blocked, or nothing to apply).
pub fn requests(view: &mut StudioView, a: CleanupAction) -> Vec<Request> {
    let Some(take) = view.take.as_ref() else {
        return Vec::new();
    };
    let id = take.summary.id.clone();
    let version = Some(take.edits.version);
    let by = StudioCaller::User;
    match a {
        CleanupAction::Find(tool) => {
            if find_blocked(view, tool).is_some() {
                return Vec::new();
            }
            let c = &view.cleanup;
            let kind = match tool {
                Tool::Tighten => StudioAnalysisKind::TightenPauses {
                    longer_than_s: (c.longer_ms / 1000.0) as f32,
                    to_s: (c.to_ms / 1000.0) as f32,
                    keep_breaths: c.keep_breaths,
                    preview: true,
                },
                Tool::Gaps => StudioAnalysisKind::CleanLineGaps {
                    pause_ms: c.gap_ms.round() as u32,
                    preview: true,
                    skip_ids: Vec::new(),
                },
                Tool::RoomTone => StudioAnalysisKind::Silences {
                    min_s: None,
                    threshold_db: None,
                },
                Tool::Breaths => StudioAnalysisKind::ReduceBreaths {
                    db: -(c.breath_db as f32),
                    preview: true,
                    skip_ids: Vec::new(),
                },
                Tool::Pops => StudioAnalysisKind::FixPops {
                    ids: None,
                    preview: true,
                },
                Tool::MatchVoice => StudioAnalysisKind::MatchVoice {
                    reference_take: reference(view).unwrap_or_default().to_owned(),
                },
                Tool::Clicks => StudioAnalysisKind::Clicks {
                    from: None,
                    to: None,
                },
                Tool::Loudness => StudioAnalysisKind::CheckTarget {
                    target: c.target.id().to_owned(),
                    edited: true,
                },
            };
            let c = &mut view.cleanup;
            c.found[tool.index()] = None;
            if c.note.as_ref().is_some_and(|n| n.tool == tool) {
                c.note = None;
            }
            c.open = Some(tool);
            c.job = Some(CleanupJob {
                tool,
                take: id.clone(),
                fraction: None,
                job_id: None,
                capturing: false,
            });
            vec![Request::StudioAnalyseStart { take: id, kind, by }]
        }
        CleanupAction::CaptureRoomTone => {
            if capture_blocked(view).is_some() {
                return Vec::new();
            }
            let filled = view
                .take
                .as_ref()
                .and_then(|t| t.room_tone.as_ref())
                .map_or_else(|| room_tone_fills(view) > 0, |r| r.filled_spans > 0);
            let kind = StudioAnalysisKind::RoomTone {
                capture_from: view.cleanup.capture_from,
                on: filled,
                capture_only: true,
            };
            let c = &mut view.cleanup;
            if c.note.as_ref().is_some_and(|n| n.tool == Tool::RoomTone) {
                c.note = None;
            }
            c.open = Some(Tool::RoomTone);
            c.job = Some(CleanupJob {
                tool: Tool::RoomTone,
                take: id.clone(),
                fraction: None,
                job_id: None,
                capturing: true,
            });
            vec![Request::StudioAnalyseStart { take: id, kind, by }]
        }
        CleanupAction::Apply(tool) => {
            if apply_blocked(view, tool).is_some() {
                return Vec::new();
            }
            let Some(found) = view.cleanup.found(tool) else {
                return Vec::new();
            };
            let kept: Vec<StudioFinding> = found.kept().cloned().collect();
            let analyse = |kind| {
                vec![Request::StudioAnalyse {
                    take: id.clone(),
                    kind,
                    by,
                    expect_version: version,
                }]
            };
            let reqs = match tool {
                // The cuts as shown, minus the skipped ones: one edit batch, one step.
                Tool::Tighten => vec![Request::StudioEditApply {
                    take: id.clone(),
                    ops: kept
                        .iter()
                        .map(|f| StudioEditOp::Cut {
                            from: f.from_frame,
                            to: f.to_frame,
                            why: "pace".into(),
                        })
                        .collect(),
                    by,
                    label: Tool::Tighten.name().into(),
                    expect_version: version,
                }],
                Tool::Gaps => analyse(StudioAnalysisKind::CleanLineGaps {
                    pause_ms: found.pause_ms.unwrap_or(nv_ipc::DEFAULT_LINE_GAP_PAUSE_MS),
                    preview: false,
                    skip_ids: found
                        .skipped
                        .iter()
                        .filter(|id| !is_left_id(id))
                        .cloned()
                        .collect(),
                }),
                Tool::RoomTone => analyse(StudioAnalysisKind::RoomTone {
                    capture_from: view.cleanup.capture_from,
                    on: true,
                    capture_only: false,
                }),
                Tool::Breaths => analyse(StudioAnalysisKind::ReduceBreaths {
                    db: -(view.cleanup.breath_db as f32),
                    preview: false,
                    skip_ids: found.skipped.iter().cloned().collect(),
                }),
                Tool::Pops => analyse(StudioAnalysisKind::FixPops {
                    ids: (!found.skipped.is_empty())
                        .then(|| kept.iter().map(|f| f.id.clone()).collect()),
                    preview: false,
                }),
                Tool::MatchVoice => {
                    let channel = strip(view).map(|c| c.channel.clone()).unwrap_or_default();
                    let params: Vec<MixerParamValue> = match_values(view, found)
                        .into_iter()
                        .map(|(id, value)| MixerParamValue { id, value })
                        .collect();
                    if params.is_empty() {
                        Vec::new()
                    } else {
                        vec![Request::StudioMixerSetMany {
                            channel,
                            params,
                            label: Some(Tool::MatchVoice.name().into()),
                            by,
                        }]
                    }
                }
                // Markers only, never a cut (D17.29), as one undo step.
                Tool::Clicks => {
                    if kept.is_empty() {
                        Vec::new()
                    } else {
                        vec![Request::StudioAddTakeMarkers {
                            take: id.clone(),
                            markers: kept
                                .iter()
                                .map(|f| StudioNewMarker {
                                    at_frame: f.from_frame,
                                    label: CLICK_LABEL.into(),
                                    kind: StudioMarkerKind::User,
                                })
                                .collect(),
                            label: Some(Tool::Clicks.name().into()),
                            by,
                        }]
                    }
                }
                Tool::Loudness => Vec::new(),
            };
            let n = match tool {
                Tool::MatchVoice => match_values(view, found).len(),
                _ => kept.len(),
            };
            if !reqs.is_empty() {
                view.cleanup.applying = Some((tool, n));
            }
            reqs
        }
        CleanupAction::Cancel => {
            if let Some(job) = view.cleanup.job.take() {
                view.cleanup.note = Some(Note {
                    tool: job.tool,
                    text: "Cancelled. Nothing was changed.".into(),
                    done: false,
                });
                if let Some(job_id) = job.job_id {
                    return vec![Request::StudioAnalyseCancel { job_id }];
                }
            }
            Vec::new()
        }
        CleanupAction::Play(tool) => {
            if play_blocked(view, tool).is_some() {
                return Vec::new();
            }
            let Some((from, to)) = play_range(view, tool) else {
                return Vec::new();
            };
            let Some(finding_id) = view
                .cleanup
                .found_on(tool, Some(&id))
                .and_then(|f| f.current.and_then(|i| f.findings.get(i)))
                .map(|x| x.id.clone())
            else {
                return Vec::new();
            };
            view.cleanup.asked_play = Some((tool, id.clone(), finding_id));
            vec![Request::StudioPlay {
                take: id,
                from_frame: Some(from),
                to_frame: Some(to),
                speed: None,
                raw: false,
            }]
        }
        CleanupAction::StopPlay => {
            view.cleanup.asked_play = None;
            view.cleanup.playing = None;
            vec![Request::StudioPlayStop]
        }
        CleanupAction::CleanGapsNow => {
            if !has_lines(view) || apply_now_blocked(view).is_some() {
                return Vec::new();
            }
            let pause_ms = view.cleanup.gap_ms.round() as u32;
            view.cleanup.applying = Some((Tool::Gaps, 0));
            vec![Request::StudioAnalyse {
                take: id,
                kind: StudioAnalysisKind::CleanLineGaps {
                    pause_ms,
                    preview: false,
                    skip_ids: Vec::new(),
                },
                by,
                expect_version: version,
            }]
        }
    }
}

/// Room tone fills on the shown take (silences with room tone), for the Room tone line.
pub fn room_tone_fills(view: &StudioView) -> usize {
    view.take.as_ref().map_or(0, |t| {
        t.edits
            .silences
            .iter()
            .filter(|s| s.fill == StudioSilenceFill::RoomTone)
            .count()
    })
}

#[cfg(test)]
impl CleanupUi {
    /// Sets what a tool found (tests only).
    pub fn set_found(&mut self, tool: Tool, found: Option<Found>) {
        self.found[tool.index()] = found;
    }

    /// What the tool called `name` found (tests only, where [`Tool`] can't be named).
    pub fn found_named(&self, name: &str) -> Option<&Found> {
        let tool = Tool::ALL.into_iter().find(|t| t.name() == name)?;
        self.found(tool)
    }

    /// A background job of the open tool on the service, `fraction` done (tests only).
    pub fn start_service_job(&mut self, take: &str, fraction: f32) {
        self.job = Some(CleanupJob {
            tool: self.open.unwrap_or(Tool::Tighten),
            take: take.into(),
            fraction: Some(fraction),
            job_id: Some("clean-1".into()),
            capturing: false,
        });
    }
}
