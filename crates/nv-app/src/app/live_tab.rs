//! The Live tab's part of the window (D17.57, `crate::live`): reading Norse Voice Mix and the
//! voice effects, following the service's events, drawing the tab, and carrying out what it asks
//! for.
//!
//! Norse Voice Mix goes through the studio's requests (`StudioAction::SetVoiceMix`). The voice
//! effects go through [`fx::requests_for`]; their answers and events go to
//! [`fx::LiveFxModel`], which also gives the studio's strips their "FX" badge. They are read as
//! the window connects, as the tab opens and when a microphone comes or goes. Nothing here runs
//! on a timer.

use super::{Action, NorseVoiceApp, Tab};
use crate::backend::BackendError;
use crate::live::fx::{self, FxAction};
use crate::live::{self, Env, LiveAction};
use crate::studio::{Sheet, StripFx, StudioAction};
use eframe::egui::Ui;
use nv_ipc::{Event, Request};

impl NorseVoiceApp {
    /// Reads what the tab shows: the voice effects and the Norse Voice Mix switch.
    pub(super) fn live_refresh(&mut self) {
        self.live.loaded = true;
        self.studio_send(vec![Request::VoiceMixStatus], "read the Live tab", true);
        self.live_read();
    }

    /// Reads every channel's voice effect and the list of effects. Quiet: an older service
    /// without them is said on the tab, not as a problem.
    pub(super) fn live_read(&mut self) {
        if !self.studio.voice_fx_on {
            // Switched off in the service (D17.58): nothing to read, and no badges.
            self.studio.voice_fx.clear();
            return;
        }
        for req in [
            Request::VoiceFxStatus { channel: None },
            Request::VoiceFxList,
        ] {
            if self.service_down.is_some() {
                return;
            }
            match self.backend.call(req) {
                Ok(r) => self.live.fx.on_answer(r, None),
                Err(BackendError::Refused(_)) => {}
                Err(e) => self.lost(&e),
            }
        }
        self.live_shown();
    }

    /// After the voice effects changed: the channels' names, and the studio strips' badges.
    fn live_shown(&mut self) {
        let devices = &self.devices;
        self.live
            .fx
            .name_channels(|id| devices.iter().find(|d| d.id == id).map(|d| d.name.clone()));
        let model = &self.live.fx;
        self.studio.voice_fx = model
            .channels()
            .iter()
            .filter(|c| fx::is_on(c) || fx::is_muted(c))
            .map(|c| StripFx {
                channel: c.channel.clone(),
                effect: model.name_of(c).unwrap_or_default(),
                muted: fx::is_muted(c),
            })
            .collect();
    }

    /// A voice effect event of the service. False when it was about something else.
    pub(super) fn live_event(&mut self, ev: &Event) -> bool {
        if !self.studio.voice_fx_on {
            return false;
        }
        let mine = self.live.fx.on_event(ev);
        if mine {
            self.live_shown();
        }
        mine
    }

    /// The mixer got other channels (a source was picked, a receiver went to Split): reads their
    /// effects, once for each set of channels.
    pub(super) fn live_follow_mixer(&mut self) {
        let mixer = &self.studio.mixer.channels;
        if !self.live.fx.enabled() || !self.live.fx.misses(mixer) {
            return;
        }
        let ids: Vec<String> = mixer.iter().map(|c| c.channel.clone()).collect();
        if self.live.read_for != ids {
            self.live.read_for = ids;
            self.live_read();
        }
    }

    /// Carries out what the tab asks for.
    pub(super) fn live_act(&mut self, a: LiveAction) {
        match a {
            LiveAction::SetVoiceMix(on) => self.studio_act(StudioAction::SetVoiceMix(on)),
            LiveAction::OpenMonitoring => {
                // The studio's microphone test, where "Processed, low delay" is chosen.
                self.studio.sheet = Some(Sheet::Tester);
                if self.tab != Tab::Studio {
                    self.studio.loaded = false;
                }
                self.tab = Tab::Studio;
            }
            LiveAction::OpenSettings => {
                self.models.loaded = false;
                self.live.reveal_settings = true;
                self.tab = Tab::Settings;
            }
            LiveAction::SettingsShown => self.live.reveal_settings = false,
            LiveAction::Fx(a) => self.live_fx(&a),
        }
    }

    /// Sends a voice effect change. The first refusal is shown with the service's words, and
    /// what the service has is read again, so the tab never shows a change that was not made.
    fn live_fx(&mut self, a: &FxAction) {
        for req in fx::requests_for(&self.live.fx, a) {
            let only = fx::asked_channel(&req).map(str::to_owned);
            let Some(answer) = self.call(req, a.doing()) else {
                if self.service_down.is_none() {
                    self.live_read();
                }
                return;
            };
            self.live.fx.on_answer(answer, only.as_deref());
        }
        if matches!(a, FxAction::Save { .. }) {
            self.live.save_name.clear();
        }
        self.live_shown();
    }

    /// The tab is left while a value is dragged: its last value still goes out.
    pub(super) fn live_let_go(&mut self) {
        if let Some(a) = self.live.release() {
            self.live_fx(&a);
        }
    }

    /// Draws the tab (inside the window's scrolling page).
    pub(super) fn live_view(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let devices = &self.devices;
        let name = |id: &str| devices.iter().find(|d| d.id == id).map(|d| d.name.clone());
        let env = Env {
            mix: &self.studio.voice_mix,
            service_up: self.service_down.is_none(),
            device_name: &name,
        };
        let mut out = Vec::new();
        live::show(ui, &mut self.live, &self.pal, env, &mut out);
        actions.extend(out.into_iter().map(Action::Live));
    }
}
