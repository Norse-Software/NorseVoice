//! The Soundboard tab's part of the window (D17.33, `crate::soundboard`): reading the banks as
//! the tab opens, sending what the tab, its own window and the soundboard keys ask for, telling
//! the service when the tab or the window shows (the playback-only lease), and drawing on a timer
//! only while a pad plays and the soundboard can be seen.

use super::{NorseVoiceApp, Tab};
use crate::backend::{BackendError, Incoming, LaterAsk};
use crate::soundboard::state::{PROGRESS_INTERVAL, SURFACE_POPOUT, SURFACE_TAB, SbProblem};
use crate::soundboard::{self, Env, SbAction, SoundboardView};
use crate::studio;
use eframe::egui;
use nv_ipc::Request;
use nv_keys::StudioState;
use std::collections::VecDeque;

impl NorseVoiceApp {
    /// Reads the banks and the status (the tab opened, a soundboard key on another tab, or the
    /// service came back), and the studio's transport when the studio has not been read, so the
    /// tab knows whether a take is recorded.
    pub(super) fn soundboard_refresh(&mut self) {
        self.soundboard.loaded = true;
        let mut reqs = SoundboardView::refresh_requests();
        if self.soundboard.library.open {
            reqs.push(self.soundboard.library.list_request());
        }
        self.soundboard_send(reqs, None);
        if !self.studio.loaded {
            self.studio_send(vec![Request::StudioStatus], "read the studio", true);
        }
    }

    /// Carries out what the soundboard asks for: its local part, then its requests. A sound being
    /// made ("Generate a sound…") goes without the window waiting for it.
    pub(super) fn soundboard_act(&mut self, a: SbAction) {
        let voice_fx = self.soundboard.fx.enabled;
        let problem = (!a.quiet()).then(|| (a.doing(), a.next(voice_fx)));
        let later = a.later();
        let reqs = self.soundboard.requests_for(a);
        if later {
            for req in reqs {
                self.soundboard_later_seq += 1;
                let ask = LaterAsk {
                    seq: self.soundboard_later_seq,
                    req,
                };
                if let Some(Incoming::Later { ask, answer }) = self.backend.call_later(ask) {
                    self.soundboard_later_done(ask, *answer);
                }
            }
            return;
        }
        self.soundboard_send(reqs, problem);
    }

    /// The answer to a request the window did not wait for: taken like any other, or the
    /// refusal shown in plain English.
    pub(super) fn soundboard_later_done(
        &mut self,
        ask: LaterAsk,
        answer: Result<nv_ipc::Response, BackendError>,
    ) {
        let (doing, next) = match &ask.req {
            Request::SoundboardPreviewSound { .. } => (
                "preview the sound",
                "Check that the soundboard can play; press Try again if it was switched off.",
            ),
            _ => (
                "make the sound",
                "Choose an empty pad, or use Add to library and put the sound on a pad later.",
            ),
        };
        match answer {
            Ok(r) => {
                let now = self.ctx.input(|i| i.time);
                self.soundboard.problem = None;
                if let Some(more) = self.soundboard.apply(r, now) {
                    self.soundboard_send(more, None);
                }
            }
            Err(
                e @ (BackendError::NotRunning(_) | BackendError::Lost(_) | BackendError::Timeout),
            ) => {
                self.soundboard.generate.busy = false;
                self.soundboard.generate.status = None;
                self.lost(&e);
            }
            Err(BackendError::Refused(why)) => {
                self.soundboard.generate.busy = false;
                self.soundboard.generate.status = None;
                self.soundboard.problem = Some(SbProblem {
                    what: format!("Couldn't {doing}."),
                    why,
                    next: next.to_owned(),
                });
            }
        }
    }

    /// Sends the soundboard's requests and the follow-ups the answers ask for. When the first is
    /// refused and `problem` is set, the tab shows what, why (the service's words) and what next.
    /// Stops when the service goes away.
    fn soundboard_send(&mut self, reqs: Vec<Request>, problem: Option<(String, &'static str)>) {
        /// Far more than any answer chain needs; guards against a loop.
        const MAX: usize = 16;
        let mut queue: VecDeque<Request> = reqs.into();
        let mut first = true;
        let mut sent = 0;
        while let Some(req) = queue.pop_front() {
            if sent == MAX || self.service_down.is_some() {
                return;
            }
            sent += 1;
            let was_play = matches!(req, Request::SoundboardPlay { .. });
            let was_recipes = matches!(req, Request::SoundboardRecipes);
            match self.backend.call(req) {
                Ok(r) => {
                    let now = self.ctx.input(|i| i.time);
                    if first && problem.is_some() {
                        self.soundboard.problem = None;
                    }
                    match self.soundboard.apply(r.clone(), now) {
                        Some(more) => queue.extend(more),
                        None => queue.extend(self.studio.apply(r, now)),
                    }
                    // "Copy credits": the text goes on the clipboard when it comes.
                    if let Some(text) = self.soundboard.library.clipboard.take() {
                        self.ctx.copy_text(text);
                    }
                }
                Err(
                    e @ (BackendError::NotRunning(_)
                    | BackendError::Lost(_)
                    | BackendError::Timeout),
                ) => {
                    self.lost(&e);
                    return;
                }
                Err(BackendError::Refused(why)) => {
                    // A pad that would not play may now be marked (its file is gone): read the
                    // banks again so the mark shows.
                    if was_play {
                        queue.push_back(Request::SoundboardList { bank_id: None });
                    }
                    // The generator sheet says why it has no recipes.
                    if was_recipes {
                        self.soundboard.generate.busy = false;
                        self.soundboard.generate.loaded = true;
                        self.soundboard.generate.unavailable = Some(why.clone());
                    }
                    if first && let Some((doing, next)) = &problem {
                        self.soundboard.problem = Some(SbProblem {
                            what: format!("Couldn't {doing}."),
                            why,
                            next: (*next).to_owned(),
                        });
                    }
                }
            }
            first = false;
        }
    }

    /// Draws the tab into the window's central part and returns what it asks for.
    pub(super) fn soundboard_draw(&mut self, ui: &mut egui::Ui) -> Vec<SbAction> {
        let mut out = Vec::new();
        let now = ui.input(|i| i.time);
        let recording = self.studio.is_live();
        let env = Env {
            keys: &mut self.studio.keys,
            recording,
            now,
        };
        soundboard::show(ui, &mut self.soundboard, &self.pal, env, &mut out);
        out
    }

    /// Tells the service that the tab and the own window are gone, and closes the own window.
    fn soundboard_close_surfaces(&mut self) {
        // A held pad is let go when the window closes: a voice effect must not stay on because
        // nobody can release it (a lost release is never left to chance).
        if let Some(h) = self.soundboard.held.take() {
            self.soundboard_act(SbAction::Stop(h.pad_id));
        }
        for (open, surface) in [
            (self.soundboard.surfaces_sent.0, SURFACE_TAB),
            (self.soundboard.surfaces_sent.1, SURFACE_POPOUT),
        ] {
            if open {
                self.soundboard_act(SbAction::Surface {
                    surface,
                    open: false,
                });
            }
        }
        self.soundboard.popout = false;
    }

    /// Once per frame on every tab, after the tab has drawn: the soundboard keys (in the state of
    /// the tab, which took its own keys first), the own window, what `asked` asks for, the lease
    /// and the timer while a pad plays.
    pub(super) fn soundboard_frame(&mut self, ctx: &egui::Context, asked: Vec<SbAction>) {
        if self.service_down.is_some() {
            return;
        }
        let now = ctx.input(|i| i.time);

        // The window is closing: let the service's lease go and close the own window, so the
        // engine does not stay up for a soundboard nobody can see (CONTRIBUTING.md: zero at rest).
        if ctx.input(|i| i.viewport().close_requested()) {
            self.soundboard_close_surfaces();
            return;
        }
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        let mut out = asked;

        // The library may have changed (an import, another window, the assistant): read it
        // again while the sheet can be seen.
        if self.soundboard.library.open
            && self.soundboard.library.stale
            && self.tab == Tab::Soundboard
        {
            out.push(SbAction::LibraryRefresh);
        }

        // The keys of the main window.
        let state = match self.tab {
            Tab::Soundboard => StudioState::Soundboard,
            Tab::Studio => studio::keymap::state_of(&self.studio),
            _ => StudioState::OtherTab,
        };
        if !self.studio.keys.editor.is_open() && !ctx.text_edit_focused() {
            if !self.soundboard.loaded
                && ctx.input(|i| soundboard::keys::pressed(i, &self.studio.keys, state))
            {
                self.soundboard_refresh();
            }
            let focused = ctx.memory(|m| m.focused().is_some());
            let (view, keys) = (&mut self.soundboard, &self.studio.keys);
            out.extend(
                ctx.input_mut(|i| soundboard::keys::take(i, view, keys, state, focused, now)),
            );
        }

        // The own window, on every tab while it is open.
        if self.soundboard.popout && !self.soundboard.loaded {
            self.soundboard_refresh();
        }
        let recording = self.studio.is_live();
        let env = Env {
            keys: &mut self.studio.keys,
            recording,
            now,
        };
        soundboard::window::show(ctx, &mut self.soundboard, &self.pal, env, &mut out);

        for a in out {
            self.soundboard_act(a);
        }

        // The playback-only lease while the tab or the window shows (research 07, 4.2).
        let tab = self.tab == Tab::Soundboard && !self.soundboard.popout && !minimized;
        let pop = self.soundboard.popout;
        if tab != self.soundboard.surfaces_sent.0 {
            self.soundboard_act(SbAction::Surface {
                surface: SURFACE_TAB,
                open: tab,
            });
        }
        if pop != self.soundboard.surfaces_sent.1 {
            self.soundboard_act(SbAction::Surface {
                surface: SURFACE_POPOUT,
                open: pop,
            });
        }

        // A playing pad's progress, only while it can be seen (D17.13).
        let seen = (self.tab == Tab::Soundboard || self.soundboard.popout) && !minimized;
        let more = self.soundboard.tick(now);
        if !more.is_empty() {
            self.soundboard_send(more, None);
        }
        if seen && self.soundboard.any_playing(now) {
            ctx.request_repaint_after_secs(PROGRESS_INTERVAL as f32);
        }
    }
}
