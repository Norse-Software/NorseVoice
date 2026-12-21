//! The Live tab (D17.57): everything that changes what OBS, Discord and Audacity hear, in one
//! place, after the Soundboard.
//!
//! ```text
//! +- NORSE VOICE MIX ------------------------------------------------------- [On] -+
//! | (o) Make the mix available to other programs                                   |
//! | Norse Voice Mix is on: choose it as the microphone in OBS, Discord or Audacity. |
//! | In it: PodMic USB, Wireless Micro.                                              |
//! | While this is on, your microphone stays in use ... default ... is not changed.  |
//! +--------------------------------------------------------------------------------+
//! +- VOICE EFFECTS ------------------------------------------- [All effects off] --+
//! | PodMic USB  Robot, adds 25 ms                                                  |
//! | [Off][Deeper][Higher][Giant][Tiny][Robot][Walkie-talkie] ...  (pads, 2 rows)  |
//! | Tone [=======o====] 60%                                                         |
//! | Wireless Micro TX1 ...                                                         |
//! | (()) To hear an effect yourself ...                 [Open the microphone test] |
//! +--------------------------------------------------------------------------------+
//! +- CUSTOM EFFECT ------------------------------------------------------ [Edit] --+
//! ```
//!
//! * The tiles and the slider are [`tiles`], shared with "Apply voice effect…". Each channel's
//!   tiles are a radio group and one stop for Tab.
//! * Norse Voice Mix goes through `StudioAction::SetVoiceMix`; the voice effects through [`fx`].
//! * A dragged slider or number goes out at most every [`DRAG_INTERVAL`] (the service writes
//!   `config.toml` on every change) and always once more with its last value.
//! * Nothing here sends a request: everything goes out as [`LiveAction`]s. Nothing is drawn while
//!   nothing changes (CONTRIBUTING.md); one repaint is asked for only while a dragged value waits.

pub mod fx;
pub mod tiles;

use crate::icons::Icon;
use crate::look::{self, Palette, RADIUS_CARD};
use crate::look_pro::{self, NumSpec, Weight, size, space};
use crate::studio::kit;
use crate::studio::voice_mix;
use crate::widgets::{self, Tone};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Id, Key, Layout, Margin, Rect, Response, RichText,
    Role, Sense, Stroke, TextEdit, Ui, UiBuilder, pos2, vec2,
};
use fx::{Availability, CUSTOM, FxAction, LiveFxModel, OFF, is_muted, is_on};
use nv_ipc::{VoiceFxChannel, VoiceFxParamInfo, VoiceMixStatus};
use tiles::{Face, Mark};

/// What the Live tab asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveAction {
    /// "Make the mix available to other programs" on or off (wired: `Request::VoiceMixSet`).
    SetVoiceMix(bool),
    /// A voice effect change (see [`fx::requests_for`]).
    Fx(FxAction),
    /// Open the microphone test in the Recording studio, where "Processed, low delay" is chosen.
    OpenMonitoring,
    /// Open Settings, where "If a voice effect fails" is chosen.
    OpenSettings,
    /// Settings has scrolled to that card.
    SettingsShown,
}

/// The shortest time between two values of one drag, in seconds.
pub const DRAG_INTERVAL: f64 = 0.1;

/// What a drag changes.
#[derive(Clone, Debug, PartialEq)]
enum Knob {
    /// The effect's slider.
    Amount,
    /// A value of the custom editor, by its id.
    Param(String),
}

/// A value being changed with the pointer or a held key: shown here until it is let go.
#[derive(Clone, Debug, PartialEq)]
struct Drag {
    channel: String,
    knob: Knob,
    value: f32,
    sent: Option<f32>,
    sent_at: f64,
}

impl Drag {
    fn action(&self) -> FxAction {
        let channel = self.channel.clone();
        match &self.knob {
            Knob::Amount => FxAction::Amount {
                channel,
                amount: self.value,
            },
            Knob::Param(param) => FxAction::Param {
                channel,
                param: param.clone(),
                value: self.value,
            },
        }
    }
}

/// A question the saved effects' row asks before it does something that cannot be undone.
#[derive(Clone, Debug, PartialEq)]
enum Ask {
    /// An effect with the typed name is saved already.
    Replace,
    /// Delete the saved effect with this id.
    Delete(String),
}

/// The tab's own state: the voice effects and what this window chose.
#[derive(Clone, Debug, Default)]
pub struct LiveView {
    /// The voice effects.
    pub fx: LiveFxModel,
    /// The tab was read since it opened (or the service came back).
    pub loaded: bool,
    /// The mixer's channels the effects were last read for, when they were not the ones shown.
    pub read_for: Vec<String>,
    /// The custom editor is open.
    pub custom_open: bool,
    /// The channel the custom editor edits (`None`: the first).
    pub custom_channel: Option<String>,
    /// The name typed for "Save".
    pub save_name: String,
    /// Why the typed name cannot be used.
    save_problem: Option<String>,
    /// The saved effect picked in the list, by id (`None`: the channel's own, or the first).
    picked: Option<String>,
    ask: Option<Ask>,
    /// Settings was opened to choose what a failed effect does: scroll to that card once.
    pub reveal_settings: bool,
    /// The custom editor was just opened: scroll to it once.
    reveal_custom: bool,
    drag: Option<Drag>,
}

impl LiveView {
    /// The tab for a window on the service (`Availability::NotConnected` until it answers) or on
    /// the demo.
    pub fn new(availability: Availability) -> Self {
        LiveView {
            fx: LiveFxModel::new(availability),
            ..LiveView::default()
        }
    }

    /// The connection was lost: forget what the service said, keep what the person has open.
    pub fn forget(&mut self) {
        let availability = match self.fx.availability {
            Availability::Demo => Availability::Demo,
            _ => Availability::NotConnected,
        };
        *self = LiveView {
            custom_open: self.custom_open,
            custom_channel: self.custom_channel.take(),
            save_name: std::mem::take(&mut self.save_name),
            ..LiveView::new(availability)
        };
    }

    /// Opens the custom editor (for `channel`, when given) and brings it into view.
    fn open_custom(&mut self, channel: Option<&str>) {
        self.custom_open = true;
        self.reveal_custom = true;
        if let Some(c) = channel {
            self.custom_channel = Some(c.to_owned());
        }
    }

    /// The channel the custom editor edits.
    pub fn custom_target(&self) -> Option<&VoiceFxChannel> {
        self.custom_channel
            .as_deref()
            .and_then(|id| self.fx.channel(id))
            .or_else(|| self.fx.channels().first())
    }

    /// The value to show: the one being dragged, else the service's.
    fn shown(&self, channel: &str, knob: &Knob, service: f32) -> f32 {
        self.drag
            .as_ref()
            .filter(|d| d.channel == channel && d.knob == *knob)
            .map_or(service, |d| d.value)
    }

    /// A new value from the pointer or the keyboard: at once, then at most every
    /// [`DRAG_INTERVAL`]; [`release`](Self::release) sends what was held back.
    fn turn(&mut self, channel: &str, knob: Knob, value: f32, now: f64, out: &mut Vec<LiveAction>) {
        match &mut self.drag {
            Some(d) if d.channel == channel && d.knob == knob => d.value = value,
            _ => {
                out.extend(self.release().map(LiveAction::Fx));
                self.drag = Some(Drag {
                    channel: channel.to_owned(),
                    knob,
                    value,
                    sent: None,
                    sent_at: f64::NEG_INFINITY,
                });
            }
        }
        out.extend(self.due(now).map(LiveAction::Fx));
    }

    /// The held-back value, when its time has come.
    fn due(&mut self, now: f64) -> Option<FxAction> {
        let d = self.drag.as_mut()?;
        if d.sent == Some(d.value) || now - d.sent_at < DRAG_INTERVAL {
            return None;
        }
        d.sent = Some(d.value);
        d.sent_at = now;
        Some(d.action())
    }

    /// How long until a held-back value is due, in seconds.
    fn wait(&self, now: f64) -> Option<f64> {
        let d = self.drag.as_ref()?;
        (d.sent != Some(d.value)).then(|| (d.sent_at + DRAG_INTERVAL - now).max(0.0))
    }

    /// The control was let go (or the tab left): the last value, unless it was sent already.
    pub fn release(&mut self) -> Option<FxAction> {
        let d = self.drag.take()?;
        (d.sent != Some(d.value)).then(|| d.action())
    }
}

/// What the tab needs from the rest of the window.
pub struct Env<'a> {
    /// Norse Voice Mix, as the service last said.
    pub mix: &'a VoiceMixStatus,
    /// The service answers (the switch is enabled).
    pub service_up: bool,
    /// A device's name from its id (for "In it: …").
    pub device_name: &'a dyn Fn(&str) -> Option<String>,
}

/// Where to pick the source, while it is on and the status line does not say it.
pub const PICK: &str = "Choose it as the microphone in OBS, Discord or Audacity.";

/// What the switch leaves alone (D17.9).
pub const DEFAULT_KEPT: &str = "Your system's default microphone is not changed.";

/// What the source is and where to pick it, before it is switched on.
pub const HOLDS: &str = "Adds a microphone called Norse Voice Mix, with your processed voice, its \
     voice effect and the soundboard. Choose it in OBS, Discord or Audacity.";

/// The listening hint under the effects.
pub const LISTEN: &str = "To hear an effect yourself, choose Processed, low delay in the \
     microphone test. Direct listening plays your normal voice.";

/// Narrower than this, the saved effects go under the name and Save.
const SAVE_ROW_W: f32 = 800.0;
/// Narrower than this, the listening hint gets its button under it.
const LISTEN_ROW_W: f32 = 900.0;
/// The number field in the custom editor.
const FIELD_W: f32 = 104.0;
/// A cell of the custom editor (label and field).
const CELL_MIN_W: f32 = 240.0;
/// The widest a cell of the custom editor gets.
const CELL_MAX_W: f32 = 320.0;

/// Draws the whole tab into `ui` (a scrolling page) and collects what it asks for.
pub fn show(
    ui: &mut Ui,
    view: &mut LiveView,
    pal: &Palette,
    env: Env<'_>,
    out: &mut Vec<LiveAction>,
) {
    ui.spacing_mut().item_spacing.y = space::SM;
    // Every card is as wide as the page, measured once (a card's edge would widen the next).
    ui.set_max_width(ui.available_width());
    mix_section(ui, pal, &env, out);
    ui.add_space(space::XS);
    effects_section(ui, view, pal, out);
    ui.add_space(space::XS);
    custom_section(ui, view, pal, out);
    // Let go (pointer up, no key held): the last value goes out. Still held: one frame when the
    // held-back value is due, and none otherwise.
    let (now, held) = ui.input(|i| (i.time, i.pointer.any_down() || !i.keys_down.is_empty()));
    if !held {
        out.extend(view.release().map(LiveAction::Fx));
    } else {
        out.extend(view.due(now).map(LiveAction::Fx));
        if let Some(secs) = view.wait(now) {
            ui.ctx().request_repaint_after_secs(secs as f32);
        }
    }
    // AI voices (download), D17.56 point 13: a section "AI voices" goes here, after the licence
    // review (AI0) and the offline "Convert voice…" (AI1). The models come from Settings → Models
    // with consent, a pinned SHA-256 and the licence shown; the assistant can never switch one on.
}

/// A region card as wide as `ui`, sized by its content: the name in small capitals, controls on
/// the right of the heading line, and a group named `name` for a screen reader and the tests.
fn section<H, R>(
    ui: &mut Ui,
    pal: &Palette,
    name: &str,
    head: impl FnOnce(&mut Ui) -> H,
    body: impl FnOnce(&mut Ui) -> R,
) -> (H, R) {
    // The edge is drawn outside the margin: take it off, so the card is exactly as wide as `ui`.
    const EDGE: f32 = 1.0;
    let width = ui.max_rect().width();
    Frame::NONE
        .fill(pal.card)
        .stroke(Stroke::new(EDGE, pal.hairline))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(kit::PAD as i8))
        .show(ui, |ui| {
            ui.set_width(width - 2.0 * (kit::PAD + EDGE));
            ui.scope_builder(
                UiBuilder::new()
                    .id_salt(("nv-live-section", name))
                    .accessibility_role(Role::Group)
                    .accessibility_label(name),
                |ui| {
                    let (line, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), kit::HEADER),
                        Sense::hover(),
                    );
                    let mut title = ui.new_child(
                        UiBuilder::new()
                            .id_salt("title")
                            .max_rect(line)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    look_pro::region_heading(&mut title, pal, name);
                    let mut controls = ui.new_child(
                        UiBuilder::new()
                            .id_salt("head")
                            .max_rect(line)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    controls.spacing_mut().item_spacing.x = space::XS;
                    let h = head(&mut controls);
                    let r = body(ui);
                    widgets::group_bounds(ui, ui.min_rect().expand(kit::PAD));
                    (h, r)
                },
            )
            .inner
        })
        .inner
}

/// A line of secondary text that wraps.
fn note(ui: &mut Ui, text: &str, colour: Color32) -> Response {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(colour),
        )
        .wrap(),
    )
}

// ---- Norse Voice Mix -------------------------------------------------------------------------

/// The switch's badge: what the source does now.
pub fn mix_badge(v: &VoiceMixStatus) -> (&'static str, Tone) {
    if voice_mix::is_problem(v) {
        ("Problem", Tone::Warning)
    } else if v.on && v.active {
        ("On", Tone::Success)
    } else if v.on {
        ("Starting", Tone::Neutral)
    } else {
        ("Off", Tone::Neutral)
    }
}

/// "In it: PodMic USB, Wireless Micro.", while it is on and has microphones.
pub fn mix_members(
    v: &VoiceMixStatus,
    device_name: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if !v.on || v.devices.is_empty() {
        return None;
    }
    let names: Vec<String> = v
        .devices
        .iter()
        .map(|d| device_name(d).unwrap_or_else(|| d.clone()))
        .collect();
    Some(format!("In it: {}.", names.join(", ")))
}

/// The counters, only when one is not zero.
pub fn mix_counters(v: &VoiceMixStatus) -> Option<String> {
    let mut parts = Vec::new();
    if v.underruns > 0 {
        let times = if v.underruns == 1 { "time" } else { "times" };
        parts.push(format!(
            "A microphone ran dry {} {times} (a moment of silence each)",
            v.underruns
        ));
    }
    if v.dropped > 0 {
        parts.push(format!(
            "{} audio frames were dropped to keep the delay short",
            v.dropped
        ));
    }
    (!parts.is_empty()).then(|| format!("{}.", parts.join("; ")))
}

fn mix_section(ui: &mut Ui, pal: &Palette, env: &Env<'_>, out: &mut Vec<LiveAction>) {
    let v = env.mix;
    section(
        ui,
        pal,
        "Norse Voice Mix",
        |h| {
            let (text, tone) = mix_badge(v);
            widgets::badge(h, pal, text, tone);
        },
        |ui| {
            if let Some(on) = mix_body(ui, pal, v, env.service_up, env.device_name, HOLDS) {
                out.push(LiveAction::SetVoiceMix(on));
            }
        },
    );
}

/// The switch and what it says, for the Live tab and the mixer's heading. `holds` is what the
/// source has in it, shown while it is off. `Some` when the person asks for a change.
pub fn mix_body(
    ui: &mut Ui,
    pal: &Palette,
    v: &VoiceMixStatus,
    enabled: bool,
    device_name: &dyn Fn(&str) -> Option<String>,
    holds: &str,
) -> Option<bool> {
    let mut asked = None;
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        let mut on = v.on;
        let (r, _) = ui.allocate_exact_size(widgets::SWITCH, Sense::hover());
        let id = ui.make_persistent_id("nv-live-voice-mix");
        if widgets::switch_at(ui, pal, r, id, voice_mix::SWITCH, &mut on, enabled).changed() {
            asked = Some(on);
        }
        ui.label(
            RichText::new(voice_mix::SWITCH)
                .font(look_pro::font(ui.ctx(), Weight::Medium, size::LABEL))
                .color(pal.text),
        );
    });
    if v.on {
        let colour = if voice_mix::is_problem(v) {
            pal.warning
        } else {
            pal.text
        };
        note(ui, &voice_mix::status_line(v), colour);
    } else {
        note(ui, holds, pal.text_dim);
    }
    if let Some(m) = mix_members(v, device_name) {
        let r = note(ui, &m, pal.text_dim);
        if let Some(node) = &v.node {
            r.on_hover_text(format!("Its name in PipeWire is {node}"));
        }
    }
    if v.on && !voice_mix::says_where(v) {
        note(ui, PICK, pal.text_dim);
    }
    note(
        ui,
        &format!("{} {DEFAULT_KEPT}", voice_mix::IN_USE),
        pal.text_dim,
    );
    if let Some(c) = mix_counters(v) {
        note(ui, &c, pal.warning);
    }
    asked
}

// ---- voice effects ---------------------------------------------------------------------------

/// The state beside a channel's name: "Robot, adds 25 ms", "Off, Robot is remembered", "Off", or
/// "Muted" and "Stopped" after a fault (the notice under it says the rest).
pub fn state_line(c: &VoiceFxChannel, name: Option<&str>) -> String {
    match (&c.fault, name) {
        (Some(f), _) if f.muted => "Muted".into(),
        (Some(_), _) => "Stopped".into(),
        (None, Some(name)) if is_on(c) => {
            let ms = c.latency_ms.round();
            let ears = c.monitor_latency_ms.round();
            let mut line = if ms < 1.0 {
                name.to_owned()
            } else {
                format!("{name}, adds {ms:.0} ms")
            };
            if ears >= 1.0 && ears != ms {
                line.push_str(&format!(" ({ears:.0} ms when you listen to yourself)"));
            }
            line
        }
        (None, Some(name)) => format!("Off, {name} is remembered"),
        (None, None) => "Off".into(),
    }
}

/// What the numbers in [`state_line`] mean, for its tooltip.
fn delay_tip(c: &VoiceFxChannel) -> Option<String> {
    is_on(c).then(|| {
        format!(
            "The processed track, the mix and Norse Voice Mix come {:.0} ms later while the effect \
             is on, whichever effect it is. Processed, low delay listening comes {:.0} ms later. \
             The raw track is not changed. In OBS, Sync Offset can make up for it.",
            c.latency_ms, c.monitor_latency_ms
        )
    })
}

/// What the effects can do here, when it is not the plain case.
fn availability_line(a: Availability) -> Option<(&'static str, bool)> {
    match a {
        Availability::Ready => None,
        Availability::Demo => Some((
            "Demo: voice effects can be chosen, but nothing is heard.",
            false,
        )),
        Availability::NotConnected => Some((
            "The Norse Voice service that runs now has no voice effects: it is older than this \
             window. Restart the service to use them.",
            true,
        )),
    }
}

fn effects_section(ui: &mut Ui, view: &mut LiveView, pal: &Palette, out: &mut Vec<LiveAction>) {
    let enabled = view.fx.enabled();
    let muted = view.fx.any_muted();
    let any_on = view.fx.any_on() || muted;
    let (all_off, ()) = section(
        ui,
        pal,
        "Voice effects",
        |h| {
            h.add_enabled_ui(enabled && any_on, |ui| {
                kit::tool_button(ui, pal, Some(Icon::Power), "All effects off", true, None)
            })
            .inner
            .on_hover_text(if muted {
                "Turns the voice effect off on every microphone. A channel that a failed effect \
                 muted plays your normal voice again."
            } else {
                "Turns the voice effect off on every microphone"
            })
            .clicked()
        },
        |ui| {
            if let Some((line, careful)) = availability_line(view.fx.availability) {
                note(ui, line, if careful { pal.warning } else { pal.text_dim });
            }
            if enabled && !view.fx.status.available {
                switched_off(ui, view, pal, out);
            }
            if view.fx.channels().is_empty() {
                kit::placeholder(
                    ui,
                    pal,
                    "No microphone yet. Connect one to give it a voice effect.",
                );
            }
            for i in 0..view.fx.channels().len() {
                if i > 0 {
                    hairline(ui, pal);
                }
                channel_block(ui, view, i, pal, enabled, out);
            }
            hairline(ui, pal);
            listen_row(ui, pal, out);
        },
    );
    if all_off {
        out.push(LiveAction::Fx(FxAction::AllOff));
    }
}

/// How to hear an effect yourself, and the way there: in one row, or the button under the text
/// in a narrow window, so nothing is cut.
fn listen_row(ui: &mut Ui, pal: &Palette, out: &mut Vec<LiveAction>) {
    let button = |ui: &mut Ui, out: &mut Vec<LiveAction>| {
        let label = "Open the microphone test";
        if kit::tool_button(ui, pal, Some(Icon::Mic), label, true, None)
            .on_hover_text(
                "The Recording studio's microphone test, where you choose how you listen",
            )
            .clicked()
        {
            out.push(LiveAction::OpenMonitoring);
        }
    };
    if ui.available_width() < LISTEN_ROW_W {
        note(ui, LISTEN, pal.text_dim);
        button(ui, out);
        return;
    }
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        ui.spacing_mut().item_spacing.x = space::SM;
        let (r, _) = ui.allocate_exact_size(vec2(kit::ICON, kit::ICON), Sense::hover());
        Icon::Headphones
            .image_as(kit::ICON, pal.text_dim, false)
            .paint_at(ui, r);
        note(ui, LISTEN, pal.text_dim);
        button(ui, out);
    });
}

/// A framed warning: what went wrong, and the ways out under it.
fn warning_box(ui: &mut Ui, pal: &Palette, text: &str, buttons: impl FnOnce(&mut Ui)) -> Response {
    Frame::NONE
        .fill(pal.raised)
        .stroke(Stroke::new(1.0, pal.warning))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let said = ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                        .color(pal.text),
                )
                .wrap(),
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = space::SM;
                buttons(ui);
            });
            said
        })
        .inner
}

/// A 1 px line across the section, with room around it.
fn hairline(ui: &mut Ui, pal: &Palette) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), space::SM), Sense::hover());
    ui.painter().hline(
        r.x_range(),
        r.center().y.round() + 0.5,
        Stroke::new(1.0, pal.hairline),
    );
}

/// Effects are switched off after repeated failures: why, and "Try again".
fn switched_off(ui: &mut Ui, view: &LiveView, pal: &Palette, out: &mut Vec<LiveAction>) {
    let mut line = "Voice effects are switched off after repeated failures.".to_owned();
    // The breaker's own reason, unless it only says the same.
    if let Some(why) = &view.fx.status.reason
        && !why.contains("switched off")
    {
        line.push_str(&format!(" The last one: {why}"));
    }
    warning_box(ui, pal, &line, |ui| {
        if look::action_button(ui, pal, "Allow voice effects again")
            .on_hover_text(
                "Lets you switch voice effects on again. It switches nothing on by itself.",
            )
            .clicked()
        {
            out.push(LiveAction::Fx(FxAction::Retry));
        }
    });
}

/// One channel: its name and state, what a fault did, the tiles, the effect's slider and its
/// notes.
fn channel_block(
    ui: &mut Ui,
    view: &mut LiveView,
    i: usize,
    pal: &Palette,
    enabled: bool,
    out: &mut Vec<LiveAction>,
) {
    let c = view.fx.channels()[i].clone();
    let name = view.fx.name_of(&c);
    ui.horizontal(|ui| {
        ui.set_height(space::CONTROL);
        ui.spacing_mut().item_spacing.x = space::MD;
        ui.label(
            RichText::new(&c.label)
                .font(look_pro::font(ui.ctx(), Weight::SemiBold, size::TITLE))
                .color(pal.text),
        );
        let colour = if c.fault.is_some() {
            pal.warning
        } else if is_on(&c) {
            pal.text
        } else {
            pal.text_dim
        };
        let r = ui.add(
            egui::Label::new(
                RichText::new(state_line(&c, name.as_deref()))
                    .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                    .color(colour),
            )
            .truncate(),
        );
        if let Some(tip) = delay_tip(&c) {
            r.on_hover_text(tip);
        }
    });
    fault_block(ui, &c, name.as_deref(), pal, out);
    let group = format!("Voice effect for {}", c.label);
    ui.scope_builder(
        UiBuilder::new()
            .id_salt(("nv-live-tiles", &c.channel))
            .accessibility_role(Role::RadioGroup)
            .accessibility_label(group),
        |ui| effect_grid(ui, view, &c, pal, enabled, out),
    );
    amount_row(ui, view, &c, pal, enabled, out);
    if c.effect.as_deref() == Some("disguise") {
        note(ui, fx::DISGUISE_NOTE, pal.text_dim);
    }
    if c.podmic {
        let mut line = fx::IN_THE_MIC_NOTE.to_owned();
        if is_on(&c) {
            line.push(' ');
            line.push_str(fx::OWN_MONITOR_NOTE);
        }
        note(ui, &line, pal.text_dim);
    }
}

/// After a fault: the service's message, the effect again or the normal voice, and where to
/// choose what a fault does.
fn fault_block(
    ui: &mut Ui,
    c: &VoiceFxChannel,
    name: Option<&str>,
    pal: &Palette,
    out: &mut Vec<LiveAction>,
) {
    let Some(f) = &c.fault else {
        return;
    };
    warning_box(ui, pal, &f.message, |ui| {
        if let Some(name) = name
            && look::action_button(ui, pal, "Try again")
                .on_hover_text(format!("Turns {name} on again on {}", c.label))
                .clicked()
        {
            out.push(LiveAction::Fx(FxAction::TryAgain {
                channel: c.channel.clone(),
            }));
        }
        let (text, tip) = if f.muted {
            (
                "Use my normal voice",
                "Leaves the effect off and lets the channel be heard again",
            )
        } else {
            ("Dismiss", "Leaves the effect off")
        };
        if look::action_button(ui, pal, text)
            .on_hover_text(tip)
            .clicked()
        {
            out.push(LiveAction::Fx(FxAction::Select {
                channel: c.channel.clone(),
                effect: OFF.into(),
            }));
        }
        if kit::tool_button(ui, pal, None, "If an effect fails…", true, None)
            .on_hover_text("Settings: mute the channel, or play your normal voice")
            .clicked()
        {
            out.push(LiveAction::OpenSettings);
        }
    })
    .on_hover_text(format!("What went wrong: {}", f.reason));
}

/// The accessible name of a tile: "PodMic USB: Robot".
pub fn tile_name(channel_label: &str, tile: &str) -> String {
    format!("{channel_label}: {tile}")
}

fn effect_grid(
    ui: &mut Ui,
    view: &mut LiveView,
    c: &VoiceFxChannel,
    pal: &Palette,
    enabled: bool,
    out: &mut Vec<LiveAction>,
) {
    let may_switch_on = view.fx.may_switch_on();
    let id = fx::tile_id(c, &view.fx.effects);
    let faces: Vec<Face> = view
        .fx
        .tiles()
        .iter()
        .map(|t| Face {
            name: tile_name(&c.label, &t.name),
            mark: mark_of(c, id, &t.id),
            // Off always works, also while effects may not be switched on.
            enabled: enabled && (may_switch_on || t.id == OFF),
            tile: t.clone(),
        })
        .collect();
    let Some(k) = tiles::grid(ui, pal, ("nv-live-tiles", &c.channel), &faces) else {
        return;
    };
    let f = &faces[k];
    if f.tile.id == CUSTOM && c.effect.as_deref() == Some(CUSTOM) && f.mark == Mark::Plain {
        // A saved effect is a set of custom values already: change them in the editor.
        view.open_custom(Some(&c.channel));
    } else if f.mark != Mark::Chosen {
        out.push(LiveAction::Fx(FxAction::Select {
            channel: c.channel.clone(),
            effect: f.tile.id.clone(),
        }));
    }
}

/// How the tile `id` stands on a channel whose effect has the tile `current`. After a fault
/// nothing is chosen, so both Off and the effect take a click: each is a way out.
fn mark_of(c: &VoiceFxChannel, current: Option<&str>, id: &str) -> Mark {
    let this = current == Some(id);
    match (is_on(c), id == OFF) {
        (true, _) if this => Mark::Chosen,
        (true, _) => Mark::Plain,
        (false, true) if c.fault.is_none() => Mark::Chosen,
        (false, false) if this => Mark::Remembered,
        _ => Mark::Plain,
    }
}

/// The effect's one slider ("Amount", "Size", "Tone" …) with its value; for Custom, the way to
/// its editor; nothing before an effect was chosen. It works while the effect is off too, and
/// never turns it on. While a fault mutes the channel it waits: any change would let the normal
/// voice through.
fn amount_row(
    ui: &mut Ui,
    view: &mut LiveView,
    c: &VoiceFxChannel,
    pal: &Palette,
    enabled: bool,
    out: &mut Vec<LiveAction>,
) {
    if c.effect.as_deref() == Some(CUSTOM) {
        if kit::tool_button(ui, pal, None, "Edit custom effect", true, None)
            .on_hover_text("Opens the custom editor below for this microphone")
            .clicked()
        {
            view.open_custom(Some(&c.channel));
        }
        return;
    }
    let Some(name) = c.amount_label.as_deref() else {
        return;
    };
    let mut v = view.shown(&c.channel, &Knob::Amount, c.amount);
    let label = format!("{name} for {}", c.label);
    let active = enabled && !is_muted(c);
    if tiles::amount(ui, pal, (name, &label), &mut v, is_on(c), active).changed() {
        let now = ui.input(|i| i.time);
        view.turn(&c.channel, Knob::Amount, v, now, out);
    }
}

// ---- the custom editor -----------------------------------------------------------------------

fn custom_section(ui: &mut Ui, view: &mut LiveView, pal: &Palette, out: &mut Vec<LiveAction>) {
    let open = view.custom_open;
    let mut toggle = false;
    let top = ui.cursor().top();
    section(
        ui,
        pal,
        "Custom effect",
        |h| {
            let label = if open { "Close editor" } else { "Edit" };
            if kit::tool_button(h, pal, None, label, true, Some(open))
                .on_hover_text("Every value of the Custom effect, by hand")
                .clicked()
            {
                toggle = true;
            }
        },
        |ui| {
            if !open {
                note(
                    ui,
                    "Pitch, character, tone, space and output by hand. Save it under a name to \
                     use it again.",
                    pal.text_dim,
                );
                return;
            }
            custom_editor(ui, view, pal, out);
        },
    );
    if std::mem::take(&mut view.reveal_custom) {
        let r = ui.min_rect();
        ui.scroll_to_rect(
            Rect::from_min_max(pos2(r.left(), top), r.max),
            Some(Align::Min),
        );
    }
    match (toggle, open) {
        (true, true) => view.custom_open = false,
        (true, false) => view.open_custom(None),
        _ => {}
    }
}

fn custom_editor(ui: &mut Ui, view: &mut LiveView, pal: &Palette, out: &mut Vec<LiveAction>) {
    let enabled = view.fx.enabled();
    let Some(target) = view.custom_target().cloned() else {
        kit::placeholder(
            ui,
            pal,
            "No microphone yet. Connect one to make a custom effect.",
        );
        return;
    };
    // Which channel, when there is more than one.
    if view.fx.channels().len() > 1 {
        let labels: Vec<String> = view.fx.channels().iter().map(|c| c.label.clone()).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut sel = view
            .fx
            .channels()
            .iter()
            .position(|c| c.channel == target.channel)
            .unwrap_or(0);
        let resp = ui
            .scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::RadioGroup)
                    .accessibility_label("Custom effect for"),
                |ui| widgets::segmented(ui, pal, &mut sel, &refs, true),
            )
            .inner;
        if resp.changed() {
            view.custom_channel = Some(view.fx.channels()[sel].channel.clone());
        }
    }
    let muted = is_muted(&target);
    if muted {
        note(
            ui,
            &format!(
                "{} is muted because its voice effect stopped. Choose Try again or Use my normal \
                 voice above first.",
                target.label
            ),
            pal.warning,
        );
    } else if target.effect.as_deref() != Some(CUSTOM) {
        let from = view.fx.name_of(&target).map_or_else(String::new, |name| {
            format!(", starting from {name}'s values")
        });
        let off = if is_on(&target) {
            ""
        } else {
            " It stays off until you turn it on."
        };
        note(
            ui,
            &format!(
                "Changing a value here gives {} a Custom effect{from}.{off}",
                target.label
            ),
            pal.text_dim,
        );
    }
    let w = ui.available_width();
    // Four columns at most, and a cell no wider than it needs, so a name stays near its number.
    let cols = ((w + space::LG) / (CELL_MIN_W + space::LG))
        .floor()
        .clamp(1.0, 4.0) as usize;
    let cell_w = ((w - space::LG * (cols as f32 - 1.0)) / cols as f32).min(CELL_MAX_W);
    // The service's values, in its order, under its group names.
    let params = view.fx.params.clone();
    for group in params.chunk_by(|a, b| a.group == b.group) {
        ui.add_space(space::XS);
        look_pro::region_heading(ui, pal, &group[0].group);
        for row in group.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = space::LG;
                for p in row {
                    ui.allocate_ui_with_layout(
                        vec2(cell_w, space::CONTROL),
                        Layout::left_to_right(Align::Center),
                        |ui| custom_cell(ui, view, pal, &target, p, cell_w, enabled && !muted, out),
                    );
                }
            });
        }
    }
    hairline(ui, pal);
    save_load(ui, view, pal, &target, enabled, out);
}

/// One value: its name on the left, its number on the right.
#[allow(clippy::too_many_arguments)]
fn custom_cell(
    ui: &mut Ui,
    view: &mut LiveView,
    pal: &Palette,
    c: &VoiceFxChannel,
    p: &VoiceFxParamInfo,
    cell_w: f32,
    enabled: bool,
    out: &mut Vec<LiveAction>,
) {
    ui.spacing_mut().item_spacing.x = space::SM;
    let label_w = (cell_w - FIELD_W - space::SM).max(40.0);
    let (lr, _) = ui.allocate_exact_size(vec2(label_w, space::CONTROL), Sense::hover());
    let font = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let g = ui
        .painter()
        .layout_no_wrap(p.label.clone(), font, pal.text_dim);
    ui.painter().galley(
        pos2(lr.left(), lr.center().y - g.size().y / 2.0),
        g,
        pal.text_dim,
    );
    let unit = fx::unit_of(p);
    let spec = NumSpec {
        unit,
        min: f64::from(p.min),
        max: f64::from(p.max),
        per_pixel: f64::from(p.max - p.min) / 400.0,
        // Never finer than the number shows.
        step: f64::from(p.step).max(unit.step()),
        default: Some(f64::from(p.default)),
    };
    let knob = Knob::Param(p.id.clone());
    let service = c.params.get(&p.id).copied().unwrap_or(p.default);
    let mut v = f64::from(view.shown(&c.channel, &knob, service));
    let name = format!("{} for {}", p.label, c.label);
    let res = ui
        .add_enabled_ui(enabled, |ui| {
            look_pro::num_field(
                ui,
                pal,
                ("nv-live-custom", &c.channel, &p.id),
                &name,
                &mut v,
                &spec,
                FIELD_W,
            )
        })
        .inner;
    let resp = res.response;
    if let Some(about) = fx::param_about(&p.key) {
        resp.on_hover_text(about);
    }
    if enabled && res.changed {
        let now = ui.input(|i| i.time);
        view.turn(&c.channel, knob, v as f32, now, out);
    }
}

/// "Name [      ] Save", "Saved [effect ▾] Load Delete", and the question before replacing or
/// deleting one.
fn save_load(
    ui: &mut Ui,
    view: &mut LiveView,
    pal: &Palette,
    c: &VoiceFxChannel,
    enabled: bool,
    out: &mut Vec<LiveAction>,
) {
    let small = look_pro::font(ui.ctx(), Weight::Regular, size::SMALL);
    let caption = |ui: &mut Ui, text: &str| {
        // As high as the controls, so it is centred on its row in the second row too.
        let g = ui
            .painter()
            .layout_no_wrap(text.to_owned(), small.clone(), pal.text_dim);
        ui.add_sized(
            vec2(g.size().x, space::CONTROL),
            egui::Label::new(RichText::new(text).font(small.clone()).color(pal.text_dim)),
        );
    };
    // The two parts get a row each when they do not fit beside each other.
    let narrow = ui.available_width() < SAVE_ROW_W;
    ui.horizontal_wrapped(|ui| {
        ui.set_height(space::CONTROL);
        ui.spacing_mut().item_spacing.x = space::SM;
        caption(ui, "Name");
        let te = ui.add_enabled(
            enabled,
            TextEdit::singleline(&mut view.save_name)
                .id(Id::unique("nv-live-custom-name"))
                .hint_text("My voice")
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::LABEL))
                .desired_width(180.0),
        );
        ui.ctx()
            .accesskit_node_builder(te.id, |b| b.set_label("Custom effect name"));
        if te.changed() {
            view.save_problem = None;
            view.ask = None;
        }
        let name = view.save_name.trim().to_owned();
        let enter = te.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let save = ui
            .add_enabled_ui(enabled && !name.is_empty(), |ui| {
                kit::tool_button(ui, pal, Some(Icon::Save), "Save", true, None)
            })
            .inner
            .on_hover_text("Saves these values under the name, to load on any microphone");
        if (save.clicked() || enter) && enabled && !name.is_empty() {
            if view.fx.is_ready_made(&name) {
                view.save_problem = Some(format!(
                    "\"{name}\" is a ready-made effect. Pick another name."
                ));
            } else if view.fx.saved_named(&name).is_some() {
                view.ask = Some(Ask::Replace);
            } else {
                out.push(LiveAction::Fx(FxAction::Save {
                    channel: c.channel.clone(),
                    name,
                    replace: false,
                }));
            }
        }
        if narrow {
            ui.end_row();
        } else {
            ui.add_space(space::LG);
        }
        caption(ui, "Saved");
        let saved: Vec<(String, String)> = view
            .fx
            .saved()
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        let has = |id: &str| saved.iter().any(|s| s.0 == id);
        let picked = view
            .picked
            .clone()
            .or_else(|| c.custom.clone())
            .filter(|id| has(id))
            .or_else(|| saved.first().map(|s| s.0.clone()));
        let shown = saved
            .iter()
            .find(|s| Some(&s.0) == picked.as_ref())
            .map_or("Nothing saved yet", |s| s.1.as_str());
        ui.add_enabled_ui(enabled && !saved.is_empty(), |ui| {
            egui::ComboBox::from_id_salt("nv-live-custom-load")
                .selected_text(shown)
                .width(200.0)
                .show_ui(ui, |ui| {
                    for (id, name) in &saved {
                        let on = Some(id) == picked.as_ref();
                        if ui
                            .add(egui::Button::selectable(on, name.as_str()))
                            .clicked()
                        {
                            view.picked = Some(id.clone());
                            view.ask = None;
                        }
                    }
                })
                .response
                .accessible_name("Saved custom effects")
        });
        let load = ui
            .add_enabled_ui(view.fx.may_switch_on() && picked.is_some(), |ui| {
                kit::tool_button(ui, pal, None, "Load", true, None)
            })
            .inner
            .on_hover_text(format!("Puts {shown} on {} and turns it on", c.label));
        if let Some(id) = &picked
            && load.clicked()
        {
            out.push(LiveAction::Fx(FxAction::Select {
                channel: c.channel.clone(),
                effect: id.clone(),
            }));
        }
        let delete = ui
            .add_enabled_ui(enabled && picked.is_some(), |ui| {
                kit::tool_button(ui, pal, Some(Icon::Delete), "Delete", true, None)
            })
            .inner
            .on_hover_text(format!("Deletes the saved effect {shown}"));
        if let Some(id) = picked
            && delete.clicked()
        {
            view.ask = Some(Ask::Delete(id));
        }
    });
    if let Some(why) = &view.save_problem {
        note(ui, why, pal.warning);
    }
    question(ui, view, pal, c, out);
}

/// "Night caller is saved already. [Replace it] [Cancel]", or the same for Delete.
fn question(
    ui: &mut Ui,
    view: &mut LiveView,
    pal: &Palette,
    c: &VoiceFxChannel,
    out: &mut Vec<LiveAction>,
) {
    let Some(ask) = view.ask.clone() else {
        return;
    };
    let (text, yes, action) = match ask {
        Ask::Replace => {
            let name = view.save_name.trim().to_owned();
            (
                format!("\"{name}\" is saved already."),
                "Replace it",
                FxAction::Save {
                    channel: c.channel.clone(),
                    name,
                    replace: true,
                },
            )
        }
        Ask::Delete(id) => {
            let Some(name) = view.fx.saved().find(|e| e.id == id).map(|e| e.name.clone()) else {
                view.ask = None;
                return;
            };
            (
                format!(
                    "Delete \"{name}\"? A microphone that uses it keeps its values, but the \
                     saved effect cannot be brought back."
                ),
                "Delete it",
                FxAction::Delete { id },
            )
        }
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = space::SM;
        ui.label(
            RichText::new(text)
                .font(look_pro::font(ui.ctx(), Weight::Regular, size::SMALL))
                .color(pal.warning),
        );
        if kit::tool_button(ui, pal, None, yes, true, None).clicked() {
            out.push(LiveAction::Fx(action));
            view.ask = None;
        }
        if kit::tool_button(ui, pal, None, "Cancel", true, None).clicked() {
            view.ask = None;
        }
    });
}

// ---- the settings ----------------------------------------------------------------------------

/// "Allow the assistant to change voice effects live" (D17.56, off by default).
pub const ASSISTANT_LIVE: &str = "Allow the assistant to change voice effects live";

/// The voice effects' card in Settings: what a failed effect does, and what the assistant may do.
pub fn settings_card(ui: &mut Ui, pal: &Palette, fx: &LiveFxModel, out: &mut Vec<LiveAction>) {
    use nv_ipc::VoiceFxOnFault as F;
    widgets::card(ui, pal, |ui| {
        ui.set_width(crate::look::settings_card_inner_width(ui));
        widgets::card_title(ui, pal, "Voice effects", true);
        let dim = |ui: &mut Ui, text: &str| {
            ui.label(RichText::new(text).size(11.5).color(pal.text_dim));
        };
        let enabled = fx.enabled();
        if let Some((line, _)) = availability_line(fx.availability) {
            dim(ui, line);
        }
        ui.label("If a voice effect fails while it is on");
        let mut sel = usize::from(fx.status.on_fault == F::PlainVoice);
        let changed = ui
            .scope_builder(
                UiBuilder::new()
                    .accessibility_role(Role::RadioGroup)
                    .accessibility_label("If a voice effect fails"),
                |ui| {
                    let options = ["Mute the channel", "Play my normal voice"];
                    widgets::segmented(ui, pal, &mut sel, &options, enabled)
                },
            )
            .inner
            .changed();
        if changed {
            let f = if sel == 1 { F::PlainVoice } else { F::Mute };
            out.push(LiveAction::Fx(FxAction::OnFault(f)));
        }
        dim(
            ui,
            "Muted: nobody hears your normal voice by surprise. The Live tab says so, and lets \
             you try again.",
        );
        ui.add_space(8.0);
        let mut allow = fx.status.allow_assistant_live;
        if ui
            .add_enabled(enabled, egui::Checkbox::new(&mut allow, ASSISTANT_LIVE))
            .changed()
        {
            out.push(LiveAction::Fx(FxAction::AssistantLive(allow)));
        }
        dim(
            ui,
            "Off: while Norse Voice Mix is on, the assistant can only turn an effect off. While \
             you record it can never turn one on or change one.",
        );
    });
}

#[cfg(test)]
mod tests;
