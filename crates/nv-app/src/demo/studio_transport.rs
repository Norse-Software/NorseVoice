//! Demo transport: status, start, pause, resume, stop, "Continue this take", markers while a
//! take is open, automatic pause rules, and confirmations the assistant asks for (D17.10,
//! D17.29). The position runs on the wall clock while "recording".

use super::studio::{Handled, RATE, StudioDemo, frames};
use super::studio_takes::TakesDemo;
use nv_ipc::{
    AutoPauseConfig, Event, PauseOrigin, PendingAction, PendingConfirmation, PendingState, Request,
    Response, ResumeMode, StudioCaller, StudioMarkerKind, StudioStatus, StudioTransportState,
    TransmitterState,
};
use std::time::Instant;

/// How long a confirmation waits for the person.
const PENDING_SECS: u64 = 60;
/// Free space the demo pretends to have: about 80 hours of a take.
const DISK_FREE: u64 = 212_000_000_000;
/// Bytes a second of a demo take: two 24-bit mono sources and a 32-bit float stereo mix.
const BYTES_PER_SEC: u64 = RATE as u64 * (3 + 3 + 8);

/// The demo's transport.
pub(super) struct TransportDemo {
    status: StudioStatus,
    /// When recording last started or resumed; the position grows from `base` from here.
    since: Option<Instant>,
    base: f64,
    /// When the pause began.
    paused_at: Option<Instant>,
    next_pending: u32,
    /// When each waiting request was made, so it can expire like in the service.
    pending_born: Vec<(String, Instant)>,
}

impl TransportDemo {
    /// Stopped, with the newest take as the last one.
    pub(super) fn new(takes: &TakesDemo) -> Self {
        let last = takes.takes.first().map(|t| &t.detail.summary);
        let base = last.map_or(0.0, |t| t.duration_secs);
        let status = StudioStatus {
            state: if last.is_some() {
                StudioTransportState::Stopped
            } else {
                StudioTransportState::Idle
            },
            take_id: last.map(|t| t.id.clone()),
            take_name: last.map(|t| t.name.clone()),
            take_dir: last.map(|t| t.path.clone()),
            rate: RATE,
            sources: vec!["sim-podmic-usb".into(), "sim-wireless-micro".into()],
            transmitters: vec![
                TransmitterState {
                    id: "tx1".into(),
                    connected: true,
                    battery_pct: Some(82),
                    muted: None,
                },
                TransmitterState {
                    id: "tx2".into(),
                    connected: false,
                    battery_pct: None,
                    muted: None,
                },
            ],
            lufs_i: Some(-17.6),
            auto_pause_config: AutoPauseConfig {
                tx_dropout: true,
                silence_secs: None,
                script_end: true,
            },
            ..StudioStatus::default()
        };
        TransportDemo {
            status,
            since: None,
            base,
            paused_at: None,
            next_pending: 1,
            pending_born: Vec::new(),
        }
    }

    /// The open or last take.
    pub(super) fn take_id(&self) -> Option<&str> {
        self.status.take_id.as_deref()
    }

    /// A take is open: recording, paused or counting in.
    pub(super) fn is_open(&self) -> bool {
        matches!(
            self.status.state,
            StudioTransportState::Recording
                | StudioTransportState::Paused
                | StudioTransportState::CountIn
        )
    }

    /// Whether the assistant may change the mixer while recording (mirrored in the status).
    pub(super) fn set_agent_mixer(&mut self, allow: bool) {
        self.status.allow_agent_mixer_during_recording = allow;
    }

    /// Recording right now (not paused).
    pub(super) fn is_recording(&self) -> bool {
        self.status.state == StudioTransportState::Recording
    }

    fn position(&self) -> f64 {
        self.base + self.since.map_or(0.0, |t| t.elapsed().as_secs_f64())
    }

    /// The status as it is now.
    pub(super) fn status(&self) -> StudioStatus {
        let mut s = self.status.clone();
        let pos = self.position();
        // Like the service: after Stop the position is the last take's length.
        if self.is_open() || self.status.state == StudioTransportState::Stopped {
            s.position_secs = pos;
            s.position_frames = frames(pos);
        } else {
            s.position_secs = 0.0;
            s.position_frames = 0;
        }
        s.paused_secs = self.paused_at.map(|t| t.elapsed().as_secs());
        let used = if self.is_open() {
            (pos as u64) * BYTES_PER_SEC
        } else {
            0
        };
        let free = DISK_FREE.saturating_sub(used);
        s.disk_free_bytes = Some(free);
        s.disk_left_secs = Some(free / BYTES_PER_SEC);
        if self.is_recording() {
            s.lufs_m = Some(-18.4);
            s.lufs_s = Some(-17.9);
        }
        s
    }

    /// Updates transport status when a take is trashed or permanently deleted.
    pub(super) fn on_take_trashed(
        &mut self,
        take_id: &str,
        summary: Option<nv_ipc::TrashedTakeSummary>,
    ) {
        if self.status.take_id.as_deref() == Some(take_id) {
            self.status.take_id = None;
            self.status.take_name = None;
            self.status.take_dir = None;
            self.status.state = StudioTransportState::Idle;
            self.base = 0.0;
        }
        if let Some(s) = summary {
            self.status.last_trashed_take = Some(s);
        } else if self
            .status
            .last_trashed_take
            .as_ref()
            .is_some_and(|t| t.id == take_id)
        {
            self.status.last_trashed_take = None;
        }
    }

    /// Clears `last_trashed_take` when the matching entry is restored from Trash.
    pub(super) fn on_take_restored(&mut self, trash_entry: &str) {
        if self
            .status
            .last_trashed_take
            .as_ref()
            .is_some_and(|t| t.trash_entry == trash_entry)
        {
            self.status.last_trashed_take = None;
        }
    }
}

fn origin(by: StudioCaller) -> PauseOrigin {
    match by {
        StudioCaller::User => PauseOrigin::You,
        StudioCaller::Agent => PauseOrigin::Assistant,
    }
}

/// Announces the transport and gives the answer.
fn changed(s: &mut StudioDemo) -> Response {
    let status = s.transport.status();
    let rec = matches!(
        status.state,
        StudioTransportState::Recording
            | StudioTransportState::Paused
            | StudioTransportState::CountIn
    );
    s.soundboard.set_recording(rec);
    let sb = s.soundboard.status();
    s.emit(Event::StudioTransportChanged {
        status: Box::new(status.clone()),
    });
    s.emit(Event::SoundboardState {
        status: Box::new(sb),
    });
    Response::StudioTransport { status }
}

fn start(s: &mut StudioDemo, name: Option<String>) -> Result<Response, String> {
    if s.transport.is_open() {
        return Err("A take is being recorded already. Stop it before you start a new one.".into());
    }
    let take = s.takes.start(name);
    let t = &mut s.transport;
    t.status.state = StudioTransportState::Recording;
    t.status.take_id = Some(take.id.clone());
    t.status.take_name = Some(take.name.clone());
    t.status.take_dir = Some(take.path.clone());
    t.status.pause_count = 0;
    t.status.paused_by = None;
    t.status.auto_pause = None;
    t.status.lufs_i = None;
    t.base = 0.0;
    t.since = Some(Instant::now());
    t.paused_at = None;
    s.emit(Event::StudioTakeAdded {
        take: Box::new(take),
    });
    Ok(changed(s))
}

fn pause(s: &mut StudioDemo, by: StudioCaller) -> Result<Response, String> {
    if !s.transport.is_recording() {
        return Err("Nothing is being recorded, so there is nothing to pause.".into());
    }
    let t = &mut s.transport;
    t.base = t.position();
    t.since = None;
    t.paused_at = Some(Instant::now());
    t.status.state = StudioTransportState::Paused;
    t.status.paused_by = Some(origin(by));
    t.status.pause_count += 1;
    Ok(changed(s))
}

fn resume(
    s: &mut StudioDemo,
    mode: ResumeMode,
    pick_up_from: Option<u64>,
) -> Result<Response, String> {
    if s.transport.status.state != StudioTransportState::Paused {
        return Err("The recording is not paused, so there is nothing to resume.".into());
    }
    let t = &mut s.transport;
    if mode == ResumeMode::PickUp
        && let Some(f) = pick_up_from
    {
        t.base = t.base.min(f as f64 / f64::from(RATE));
    }
    t.since = Some(Instant::now());
    t.paused_at = None;
    t.status.state = StudioTransportState::Recording;
    t.status.paused_by = None;
    Ok(changed(s))
}

fn stop(s: &mut StudioDemo) -> Result<Response, String> {
    if !s.transport.is_open() {
        return Err("Nothing is being recorded, so there is nothing to stop.".into());
    }
    let t = &mut s.transport;
    t.base = t.position();
    t.since = None;
    t.paused_at = None;
    t.status.state = StudioTransportState::Stopped;
    t.status.paused_by = None;
    t.status.lufs_i = Some(-17.8);
    let secs = t.base;
    if let Some(id) = t.status.take_id.clone()
        && let Some(take) = s.takes.grow(&id, secs, true)
    {
        s.emit(Event::StudioTakeChanged {
            take: Box::new(take),
        });
    }
    Ok(changed(s))
}

fn continue_take(s: &mut StudioDemo, take: &str, allow_edited: bool) -> Result<Response, String> {
    if s.transport.is_open() {
        return Err("A take is being recorded. Stop it before you continue another.".into());
    }
    let t = s.takes.get_mut(take)?;
    let summary = t.detail.summary.clone();
    if summary.has_edits && !allow_edited {
        return Err(format!(
            "\"{}\" has edits. Continuing adds audio after the end; confirm that you want this.",
            summary.name
        ));
    }
    let tr = &mut s.transport;
    tr.status.state = StudioTransportState::Recording;
    tr.status.take_id = Some(summary.id.clone());
    tr.status.take_name = Some(summary.name.clone());
    tr.status.take_dir = Some(summary.path.clone());
    tr.base = summary.duration_secs;
    tr.since = Some(Instant::now());
    if let Some(sum) = s.takes.grow(&summary.id, summary.duration_secs, false) {
        s.emit(Event::StudioTakeChanged {
            take: Box::new(sum),
        });
    }
    Ok(changed(s))
}

/// Queues a confirmation for the person and announces it.
fn ask(s: &mut StudioDemo, action: PendingAction, summary: String) -> Result<Response, String> {
    let id = format!("p{}", s.transport.next_pending);
    s.transport.next_pending += 1;
    let pending = PendingConfirmation {
        id,
        action,
        requested_by: StudioCaller::Agent,
        client: "mcp".into(),
        summary,
        created_at: "2026-12-13T11:10:00".into(),
        expires_in_secs: Some(PENDING_SECS),
        state: PendingState::Pending,
    };
    s.transport.status.pending.push(pending.clone());
    s.transport
        .pending_born
        .push((pending.id.clone(), Instant::now()));
    let list = s.transport.status.pending.clone();
    s.emit(Event::StudioPendingChanged { pending: list });
    Ok(Response::StudioPending { pending })
}

/// Requests whose time ran out are expired and announced, as the service does when it next
/// handles a request.
fn expire(s: &mut StudioDemo) {
    let t = &mut s.transport;
    let old: Vec<String> = t
        .pending_born
        .iter()
        .filter(|(id, born)| {
            let secs = t
                .status
                .pending
                .iter()
                .find(|p| p.id == *id)
                .and_then(|p| p.expires_in_secs)
                .unwrap_or(PENDING_SECS);
            born.elapsed().as_secs() >= secs
        })
        .map(|(id, _)| id.clone())
        .collect();
    if old.is_empty() {
        return;
    }
    t.pending_born.retain(|(id, _)| !old.contains(id));
    let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut t.status.pending)
        .into_iter()
        .partition(|p| old.contains(&p.id));
    t.status.pending = kept;
    for mut p in gone {
        p.state = PendingState::Expired;
        s.emit(Event::StudioPendingResolved {
            pending: Box::new(p),
        });
    }
    let list = s.transport.status.pending.clone();
    s.emit(Event::StudioPendingChanged { pending: list });
}

/// Confirms (runs the action) or turns a request down.
fn resolve(s: &mut StudioDemo, id: &str, confirm: bool) -> Result<Response, String> {
    let at = s
        .transport
        .status
        .pending
        .iter()
        .position(|p| p.id == id)
        .ok_or_else(|| {
            format!("There is no request {id} waiting. It may have expired or been answered.")
        })?;
    let mut pending = s.transport.status.pending.remove(at);
    let mut status = None;
    if confirm {
        let done = match pending.action.clone() {
            PendingAction::StartRecording { name, .. } => start(s, name).map(Some),
            PendingAction::ResumeRecording {
                mode, pick_up_from, ..
            } => resume(s, mode, pick_up_from).map(Some),
            PendingAction::ContinueTake { take, allow_edited } => {
                continue_take(s, &take, allow_edited).map(Some)
            }
            PendingAction::RetakeChapter { take, .. } => continue_take(s, &take, true).map(Some),
            PendingAction::OverwriteVoicePreset { .. } | PendingAction::TrashTake { .. } => {
                Ok(None)
            }
        };
        if let Err(e) = done {
            s.transport.status.pending.insert(at, pending);
            return Err(e);
        }
        status = Some(s.transport.status());
        pending.state = PendingState::Confirmed;
    } else {
        pending.state = PendingState::Rejected;
    }
    s.transport.pending_born.retain(|(p, _)| *p != id);
    s.emit(Event::StudioPendingResolved {
        pending: Box::new(pending.clone()),
    });
    let list = s.transport.status.pending.clone();
    s.emit(Event::StudioPendingChanged { pending: list });
    Ok(Response::StudioPendingResolved { pending, status })
}

/// Answers the transport's requests.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    let agent_refused = |what: &str| {
        Err(format!(
            "The assistant cannot {what} on its own. It asks, and you confirm in the app."
        ))
    };
    expire(s);
    Handled::Done(match req {
        Request::StudioStatus => Ok(Response::StudioStatus {
            status: s.transport.status(),
        }),
        Request::StudioStart {
            name,
            by,
            confirm_token,
            ..
        } => {
            if by == StudioCaller::Agent && confirm_token.is_none() {
                agent_refused("start a recording")
            } else {
                start(s, name)
            }
        }
        Request::StudioRequestStart {
            name,
            sources,
            count_in_secs,
        } => {
            let what = name.as_deref().map_or_else(
                || "a new take".to_owned(),
                |n| format!("\u{201c}{n}\u{201d}"),
            );
            ask(
                s,
                PendingAction::StartRecording {
                    name,
                    sources,
                    count_in_secs,
                },
                format!("The assistant asks to start recording {what}."),
            )
        }
        Request::StudioPause { by, .. } => pause(s, by),
        Request::StudioResume {
            mode,
            pick_up_from,
            by,
            confirm_token,
            ..
        } => {
            if by == StudioCaller::Agent && confirm_token.is_none() {
                agent_refused("resume the recording")
            } else {
                resume(s, mode, pick_up_from)
            }
        }
        Request::StudioRequestResume {
            mode,
            pick_up_from,
            preroll_secs,
        } => {
            if s.transport.status.state == StudioTransportState::Paused {
                ask(
                    s,
                    PendingAction::ResumeRecording {
                        mode,
                        pick_up_from,
                        preroll_secs,
                    },
                    "The assistant asks to resume the recording.".into(),
                )
            } else {
                Err("The recording is not paused, so there is nothing to resume.".into())
            }
        }
        Request::StudioStop { .. } => stop(s),
        Request::StudioContinueTake {
            take,
            allow_edited,
            by,
            confirm_token,
        } => {
            if by == StudioCaller::Agent && confirm_token.is_none() {
                agent_refused("continue a take")
            } else {
                continue_take(s, &take, allow_edited)
            }
        }
        Request::StudioRequestContinueTake { take, allow_edited } => {
            match s.takes.get(&take).map(|t| t.detail.summary.name.clone()) {
                Some(name) => ask(
                    s,
                    PendingAction::ContinueTake { take, allow_edited },
                    format!("The assistant asks to continue \u{201c}{name}\u{201d}."),
                ),
                None => Err(format!("There is no take called {take}.")),
            }
        }
        Request::StudioRecordMarker { label, kind, by } => record_marker(s, label, kind, by),
        Request::StudioSetAutoPause { config } => match config.silence_secs {
            Some(n) if !(10..=300).contains(&n) => Err(format!(
                "Pause after silence takes 10 to 300 seconds, not {n}."
            )),
            _ => {
                s.transport.status.auto_pause_config = config;
                Ok(Response::StudioStatus {
                    status: s.transport.status(),
                })
            }
        },
        Request::StudioPendingList => Ok(Response::StudioPendingList {
            pending: s.transport.status.pending.clone(),
        }),
        Request::StudioConfirmPending { id, .. } => resolve(s, &id, true),
        Request::StudioRejectPending { id, .. } => resolve(s, &id, false),
        other => return Handled::Pass(other),
    })
}

fn record_marker(
    s: &mut StudioDemo,
    label: Option<String>,
    kind: StudioMarkerKind,
    by: StudioCaller,
) -> Result<Response, String> {
    let id = match (s.transport.is_open(), s.transport.take_id()) {
        (true, Some(id)) => id.to_owned(),
        _ => {
            return Err(
                "Markers go into a take while it is recorded or paused. Start \
                        recording first, or add the marker on the take."
                    .into(),
            );
        }
    };
    let at = frames(s.transport.position());
    let marker = s.takes.add_marker(&id, at, kind, label, by)?;
    s.emit(Event::StudioMarkerAdded {
        take: id,
        marker: Box::new(marker.clone()),
    });
    Ok(Response::StudioMarkerAdded { marker })
}

/// A pad heard in the recording was played while a take records: a soundboard marker at the
/// recording position, which the demo answers `StudioListSoundboardHits` from, and a Soundboard
/// track on the take (the service makes Soundboard.wav when the soundboard is in use).
pub(super) fn soundboard_marker(s: &mut StudioDemo, label: String, by: StudioCaller) {
    if !s.transport.is_recording() {
        return;
    }
    let Some(id) = s.transport.take_id().map(str::to_owned) else {
        return;
    };
    let at = frames(s.transport.position());
    s.takes.ensure_soundboard_track(&id);
    if let Ok(marker) = s
        .takes
        .add_marker(&id, at, StudioMarkerKind::Soundboard, Some(label), by)
    {
        s.emit(Event::StudioMarkerAdded {
            take: id,
            marker: Box::new(marker),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(s: &StudioDemo) -> StudioTransportState {
        s.transport.status().state
    }

    #[test]
    fn record_pause_resume_stop_and_the_events() {
        let mut s = StudioDemo::new();
        assert_eq!(status(&s), StudioTransportState::Stopped);
        let before = s.takes.takes.len();
        s.handle(Request::StudioStart {
            name: Some("Episode 14".into()),
            sources: vec![],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
        assert_eq!(status(&s), StudioTransportState::Recording);
        assert_eq!(s.takes.takes.len(), before + 1);
        let ev = s.take_events();
        assert!(matches!(ev[0], Event::StudioTakeAdded { .. }));
        assert!(matches!(ev[1], Event::StudioTransportChanged { .. }));
        // A second start is refused while one runs.
        assert!(
            s.handle(Request::StudioStart {
                name: None,
                sources: vec![],
                count_in_secs: None,
                by: StudioCaller::User,
                confirm_token: None,
            })
            .is_err()
        );
        s.handle(Request::StudioPause {
            by: StudioCaller::Agent,
            reason: None,
        })
        .unwrap();
        assert_eq!(status(&s), StudioTransportState::Paused);
        assert_eq!(s.transport.status().paused_by, Some(PauseOrigin::Assistant));
        // The assistant may pause, but not resume without the person (D17.29).
        assert!(
            s.handle(Request::StudioResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
                by: StudioCaller::Agent,
                confirm_token: None,
            })
            .is_err()
        );
        let Response::StudioPending { pending } = s
            .handle(Request::StudioRequestResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
            })
            .unwrap()
        else {
            panic!("a pending confirmation");
        };
        assert_eq!(s.transport.status().pending.len(), 1);
        s.handle(Request::StudioConfirmPending {
            id: pending.id,
            confirm_token: None,
        })
        .unwrap();
        assert_eq!(status(&s), StudioTransportState::Recording);
        assert!(s.transport.status().pending.is_empty());
        let m = s
            .handle(Request::StudioRecordMarker {
                label: None,
                kind: StudioMarkerKind::Mistake,
                by: StudioCaller::User,
            })
            .unwrap();
        assert!(matches!(m, Response::StudioMarkerAdded { .. }));
        s.handle(Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();
        assert_eq!(status(&s), StudioTransportState::Stopped);
        assert!(
            s.handle(Request::StudioRecordMarker {
                label: None,
                kind: StudioMarkerKind::User,
                by: StudioCaller::User,
            })
            .is_err(),
            "no live marker after stop"
        );
    }

    #[test]
    fn the_assistant_cannot_start_a_recording_on_its_own() {
        let mut s = StudioDemo::new();
        assert!(
            s.handle(Request::StudioStart {
                name: None,
                sources: vec![],
                count_in_secs: None,
                by: StudioCaller::Agent,
                confirm_token: None,
            })
            .is_err()
        );
        let Response::StudioPending { pending } = s
            .handle(Request::StudioRequestStart {
                name: None,
                sources: vec![],
                count_in_secs: None,
            })
            .unwrap()
        else {
            panic!("a pending confirmation");
        };
        assert_eq!(status(&s), StudioTransportState::Stopped, "nothing started");
        s.handle(Request::StudioRejectPending {
            id: pending.id,
            reason: None,
        })
        .unwrap();
        assert_eq!(status(&s), StudioTransportState::Stopped);
        assert!(s.transport.status().pending.is_empty());
    }

    #[test]
    fn after_stop_the_position_is_the_last_takes_length() {
        let s = StudioDemo::new();
        let last = s.takes.takes[0].detail.summary.duration_secs;
        assert!(last > 0.0);
        assert_eq!(s.transport.status().position_secs, last);
    }

    #[test]
    fn a_request_nobody_answers_expires_and_is_announced() {
        let mut s = StudioDemo::new();
        s.handle(Request::StudioRequestStart {
            name: None,
            sources: vec![],
            count_in_secs: None,
        })
        .unwrap();
        s.take_events();
        // A minute and a bit later, the next request finds it gone.
        let long_ago = Instant::now()
            .checked_sub(std::time::Duration::from_secs(PENDING_SECS + 1))
            .expect("the clock goes back a minute");
        s.transport.pending_born[0].1 = long_ago;
        s.handle(Request::StudioStatus).unwrap();
        assert!(s.transport.status().pending.is_empty());
        let ev = s.take_events();
        assert!(
            ev.iter().any(|e| matches!(
                e,
                Event::StudioPendingResolved { pending } if pending.state == PendingState::Expired
            )),
            "{ev:?}"
        );
        assert_eq!(status(&s), StudioTransportState::Stopped, "nothing started");
    }
}
