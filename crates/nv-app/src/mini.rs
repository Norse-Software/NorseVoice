//! `norse-voice --mini`: the mini window (research 03, section 3.D). Window title
//! "Voice mini" (Hyprland rules match it, see `docs/hyprland.md`), about 360 × 148, one
//! opaque card: device and status dot, profile, gain, Mute and "Open app".
//!
//! Same backend, widgets and look as the main window, and the same rules: nothing repaints unless
//! input or an event from the service arrives.

use crate::backend::{Backend, BackendError, Incoming, Mode};
use crate::instance::{self, Window};
use crate::look::{self, Palette, RADIUS_SM};
use crate::model::{self, can_change, first_device, gain_param, is_muted, mute_param};
use crate::throttle::Throttle;
use crate::watch::ServiceWait;
use crate::widgets::{self, Range, Tone};
use eframe::egui::{
    self, Align, Button, CornerRadius, Frame, Key, Layout, Margin, Modifiers, RichText, Sense,
    Stroke, Ui, vec2,
};
use nv_core::{ParamKind, Value};
use nv_ipc::{DeviceSummary, Event, ParamState, Request, Response};
use nv_look::Look;
use std::time::Instant;

/// Window title; window rules match it.
pub const TITLE: &str = "Voice mini";
/// Window size.
pub const SIZE: [f32; 2] = [360.0, 148.0];

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Set(String, Value),
    Drag(String, f32),
    Release(String, f32),
    OpenApp,
    Reconnect,
}

/// The mini window.
pub struct MiniApp {
    backend: Box<dyn Backend>,
    ctx: egui::Context,
    service_wait: ServiceWait,
    pal: Palette,
    service_down: Option<String>,
    devices: Vec<DeviceSummary>,
    selected: Option<String>,
    params: Vec<ParamState>,
    throttle: Throttle,
    dragging: Option<String>,
    note: Option<String>,
}

impl MiniApp {
    /// A mini window on `backend`, in the pack the main window uses.
    pub fn new(ctx: &egui::Context, backend: Box<dyn Backend>, look: Look) -> Self {
        look::apply(ctx, look.pack);
        let mut app = MiniApp {
            backend,
            ctx: ctx.clone(),
            service_wait: ServiceWait::default(),
            pal: Palette::of(&look.pack.tokens()),
            service_down: None,
            devices: Vec::new(),
            selected: None,
            params: Vec::new(),
            throttle: Throttle::default(),
            dragging: None,
            note: None,
        };
        app.reconnect();
        app
    }

    fn reconnect(&mut self) {
        match self.backend.connect() {
            Ok(()) => {
                self.service_down = None;
                self.refresh();
            }
            Err(e) => self.lost(&e),
        }
    }

    fn lost(&mut self, e: &BackendError) {
        self.service_down = Some(e.to_string());
        self.devices.clear();
        self.params.clear();
        self.dragging = None;
        self.throttle = Throttle::default();
        if self.backend.mode() == Mode::Service {
            let ctx = self.ctx.clone();
            self.service_wait.start(move || ctx.request_repaint());
        }
    }

    fn call(&mut self, req: Request) -> Option<Response> {
        match self.backend.call(req) {
            Ok(r) => Some(r),
            Err(BackendError::Refused(msg)) => {
                self.note = Some(msg);
                None
            }
            Err(e) => {
                self.lost(&e);
                None
            }
        }
    }

    fn refresh(&mut self) {
        if let Some(Response::Devices { devices }) = self.call(Request::Devices) {
            self.devices = devices;
        }
        if !self
            .selected
            .as_ref()
            .is_some_and(|id| self.devices.iter().any(|d| &d.id == id))
        {
            self.selected = first_device(&self.devices);
        }
        self.load_state();
    }

    fn load_state(&mut self) {
        self.params.clear();
        self.dragging = None;
        self.throttle = Throttle::default();
        let Some(id) = self
            .device()
            .filter(|d| d.controllable)
            .map(|d| d.id.clone())
        else {
            return;
        };
        if let Some(Response::State { device, params }) = self.call(Request::State { device: id }) {
            self.upsert(device);
            self.params = params;
        }
    }

    fn device(&self) -> Option<&DeviceSummary> {
        let id = self.selected.as_deref()?;
        self.devices.iter().find(|d| d.id == id)
    }

    fn upsert(&mut self, d: DeviceSummary) {
        match self.devices.iter_mut().find(|x| x.id == d.id) {
            Some(x) => *x = d,
            None => self.devices.push(d),
        }
    }

    fn set_local(&mut self, id: &str, v: Value) {
        if let Some(p) = self.params.iter_mut().find(|p| p.id == id) {
            p.value = Some(v);
            p.absent = None;
        }
    }

    fn set(&mut self, id: &str, value: Value) {
        let Some(dev) = self.selected.clone() else {
            return;
        };
        let req = Request::Set {
            device: dev,
            param: id.to_owned(),
            value,
        };
        match self.call(req) {
            Some(Response::Set { value }) => {
                self.note = None;
                if self.dragging.as_deref() != Some(id) {
                    self.set_local(id, value);
                }
            }
            Some(_) => {}
            None => {
                if self.service_down.is_none() {
                    self.load_state();
                }
            }
        }
    }

    fn handle_incoming(&mut self) {
        for inc in self.backend.take_incoming() {
            match inc {
                Incoming::Lost => self.lost(&BackendError::Lost("the service stopped".into())),
                // The mini window opens no meter stream, asks for no waveform and writes synchronously.
                Incoming::MetersEnded { .. }
                | Incoming::Waveform { .. }
                | Incoming::SetDone { .. }
                | Incoming::Later { .. } => {}
                Incoming::Event(Event::DeviceAdded { device }) => {
                    self.upsert(device);
                    if self.selected.is_none() {
                        self.selected = first_device(&self.devices);
                        self.load_state();
                    }
                }
                Incoming::Event(Event::DeviceRemoved { id }) => {
                    self.devices.retain(|d| d.id != id);
                    if self.selected.as_deref() == Some(id.as_str()) {
                        self.selected = first_device(&self.devices);
                        self.load_state();
                    }
                }
                Incoming::Event(Event::ParamChanged {
                    device,
                    param,
                    value,
                }) => {
                    if self.selected.as_deref() == Some(device.as_str())
                        && self.dragging.as_deref() != Some(param.as_str())
                    {
                        self.set_local(&param, value);
                    }
                }
                Incoming::Event(Event::ParamAbsent {
                    device,
                    param,
                    reason,
                }) => {
                    if self.selected.as_deref() == Some(device.as_str())
                        && let Some(p) = self.params.iter_mut().find(|p| p.id == param)
                    {
                        p.value = None;
                        p.absent = Some(reason);
                    }
                }
                Incoming::Event(Event::AllowedChanged { device }) => {
                    let reload = self.selected.as_deref() == Some(device.id.as_str());
                    self.upsert(device);
                    if reload {
                        self.load_state();
                    }
                }
                Incoming::Event(Event::DeviceChanged { device }) => {
                    // A late bind (the HID interface after the USB device) must not leave the
                    // settings read-only as they were while the device was only seen.
                    let reload = self.selected.as_deref() == Some(device.id.as_str())
                        && crate::model::changed_needs_reload(
                            self.devices.iter().find(|d| d.id == device.id),
                            &device,
                        );
                    self.upsert(device);
                    if reload {
                        self.load_state();
                    }
                }
                Incoming::Event(
                    Event::ProfilesChanged | Event::AudioChanged { .. } | Event::Meter { .. },
                ) => {}
                Incoming::Event(_) => {}
            }
        }
    }

    fn act(&mut self, actions: Vec<Action>) {
        let now = Instant::now();
        for a in actions {
            match a {
                Action::Set(id, v) => {
                    self.set_local(&id, v);
                    self.set(&id, v);
                }
                Action::Drag(id, v) => {
                    self.set_local(&id, Value::Number(v));
                    self.dragging = Some(id.clone());
                    if let Some(send) = self.throttle.change(now, v) {
                        self.set(&id, Value::Number(send));
                    }
                }
                Action::Release(id, v) => {
                    self.set_local(&id, Value::Number(v));
                    self.dragging = None;
                    let send = self.throttle.release(v);
                    self.set(&id, Value::Number(send));
                }
                Action::OpenApp => {
                    if let Err(e) = instance::open(Window::Main) {
                        self.note = Some(format!("Couldn't open Voice: {e}."));
                    }
                }
                Action::Reconnect => self.reconnect(),
            }
        }
        if let Some(id) = self.dragging.clone() {
            if let Some(v) = self.throttle.due(now) {
                self.set(&id, Value::Number(v));
            }
            if let Some(wait) = self.throttle.wait(now) {
                self.ctx.request_repaint_after(wait);
            }
        }
    }

    // ---- drawing ----------------------------------------------------------------------------

    fn draw(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        if self.service_down.is_some() {
            ui.label(RichText::new("The Norse Voice service is not running").strong());
            ui.label(
                RichText::new("Start it with systemctl --user start norse-voiced. This window connects by itself.")
                    .size(11.5)
                    .color(pal.text_dim),
            );
            ui.add_space(4.0);
            if look::action_button(ui, pal, "Try again").clicked() {
                actions.push(Action::Reconnect);
            }
            return;
        }
        let Some(dev) = self.device() else {
            ui.label(RichText::new("No supported microphone connected").strong());
            ui.label(
                RichText::new("Plug in your mic with a USB cable. This window updates by itself.")
                    .size(11.5)
                    .color(pal.text_dim),
            );
            ui.add_space(4.0);
            self.open_button(ui, actions);
            return;
        };

        // Line 1: status dot, name, profile.
        ui.horizontal(|ui| {
            status_dot(ui, pal, dot_tone(dev, &self.params));
            ui.label(RichText::new(&dev.name).size(14.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (profile, edited) = model::shown_profile(dev, None);
                if edited {
                    widgets::badge(ui, pal, "Edited", Tone::Neutral);
                }
                ui.label(
                    RichText::new(profile.unwrap_or_else(|| "No profile".into()))
                        .color(pal.text_dim),
                );
            });
        });

        if !dev.controllable {
            let r = ui.label(
                RichText::new("Detected, not controllable.")
                    .size(11.5)
                    .color(pal.text_dim),
            );
            // The reason (and what to do) is longer than this window; the main window shows it.
            if let Some(reason) = &dev.reason {
                r.on_hover_text(reason);
            }
            self.open_button(ui, actions);
            return;
        }

        // Line 2 and 3: gain.
        let gain = gain_param(dev, &self.params);
        if let Some(p) = gain
            && let ParamKind::Range { min, max, step, .. } = p.kind
        {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&p.label).color(pal.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(model::value_text(p)).color(pal.text_dim));
                    if !p.writable {
                        ui.label(RichText::new("Read only").size(11.0).color(pal.warning))
                            .on_hover_text(
                                "Not tested on this microphone yet, so Voice leaves it alone.",
                            );
                    }
                });
            });
            let mut v = match p.value {
                Some(Value::Number(n)) => n,
                _ => min,
            };
            let r = widgets::well_slider(
                ui,
                pal,
                &p.label,
                &mut v,
                Range { min, max, step },
                true,
                can_change(p),
            );
            if r.drag_stopped() {
                actions.push(Action::Release(p.id.clone(), v));
            } else if r.changed() {
                if r.dragged() {
                    actions.push(Action::Drag(p.id.clone(), v));
                } else {
                    actions.push(Action::Set(p.id.clone(), Value::Number(v)));
                }
            }
        } else {
            ui.label(
                RichText::new("This device has no gain Voice may change.")
                    .size(11.5)
                    .color(pal.text_dim),
            );
        }

        // Line 4: Mute and Open app.
        ui.horizontal(|ui| {
            if let Some(p) = mute_param(dev, &self.params) {
                let on = is_muted(Some(p));
                let (text, fill, stroke, colour) = if on {
                    (
                        "Muted",
                        pal.soft(pal.danger),
                        Stroke::new(1.0, pal.danger),
                        pal.danger,
                    )
                } else {
                    ("Mute", pal.raised, Stroke::new(1.0, pal.hairline), pal.text)
                };
                let b = ui
                    .add_enabled(
                        can_change(p),
                        Button::new(RichText::new(text).color(colour))
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(CornerRadius::same(RADIUS_SM)),
                    )
                    .on_hover_text(format!(
                        "Mute{}",
                        crate::studio::keymap::fixed_paren(nv_keys::KeyCombo::plain(
                            nv_keys::Key::M
                        ))
                    ));
                if b.clicked() {
                    actions.push(Action::Set(p.id.clone(), Value::Bool(!on)));
                }
            }
            if let Some(n) = &self.note {
                ui.label(RichText::new(n).size(11.0).color(pal.warning))
                    .on_hover_text(n);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.open_button(ui, actions);
            });
        });
    }

    fn open_button(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        if look::action_button(ui, &self.pal, "Open app")
            .on_hover_text("Open the full Voice window")
            .clicked()
        {
            actions.push(Action::OpenApp);
        }
    }

    fn shortcuts(&self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::M))
            && let Some(dev) = self.device()
            && let Some(p) = mute_param(dev, &self.params).filter(|p| can_change(p))
        {
            let on = is_muted(Some(p));
            actions.push(Action::Set(p.id.clone(), Value::Bool(!on)));
        }
    }
}

/// The colour of the status dot.
fn dot_tone(dev: &DeviceSummary, params: &[ParamState]) -> Tone {
    if !dev.controllable || !params.iter().any(|p| p.writable) {
        Tone::Warning
    } else if dev.simulated {
        Tone::Neutral
    } else {
        Tone::Success
    }
}

fn status_dot(ui: &mut Ui, pal: &Palette, tone: Tone) {
    let colour = match tone {
        Tone::Neutral => pal.text_dim,
        Tone::Success => pal.success,
        Tone::Warning => pal.warning,
    };
    let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, colour);
}

impl eframe::App for MiniApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.service_wait.appeared() && self.service_down.is_some() {
            self.reconnect();
        }
        self.handle_incoming();
        let mut actions = Vec::new();
        self.shortcuts(&ctx, &mut actions);
        egui::CentralPanel::no_frame().show(ui, |ui| {
            // One opaque card that fills the window (D5: cards are never see-through).
            Frame::NONE
                .fill(self.pal.card)
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    self.draw(ui, &mut actions);
                });
        });
        self.act(actions);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.pal.card.to_normalized_gamma_f32()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::fixtures::{device, params};
    use nv_drivers::models::PODMIC_USB;

    #[test]
    fn the_dot_says_simulated_verified_or_careful() {
        let mut d = device(&PODMIC_USB);
        let ps = params(&PODMIC_USB);
        assert_eq!(dot_tone(&d, &ps), Tone::Neutral);
        d.simulated = false;
        assert_eq!(dot_tone(&d, &ps), Tone::Success);
        let ro: Vec<ParamState> = ps
            .into_iter()
            .map(|p| ParamState {
                writable: false,
                absent: None,
                ..p
            })
            .collect();
        assert_eq!(dot_tone(&d, &ro), Tone::Warning);
        d.controllable = false;
        assert_eq!(dot_tone(&d, &[]), Tone::Warning);
    }
}
