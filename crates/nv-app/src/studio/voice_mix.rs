//! "Make the mix available to other programs" (D17.54): the words for the Norse Voice Mix
//! source, shared by the Live tab (D17.57), the transport's Live badge and their tests. The switch
//! itself lives in the service; the window only shows it and asks for a change.
//!
//! While voice effects are switched off (D17.58) there is no Live tab: [`menu`] puts the same
//! switch and status in the mixer's heading.

use super::state::{StudioAction, StudioView};
use crate::icons::Icon;
use crate::look::{self, Palette};
use crate::look_pro::{self, space};
use crate::widgets;
use eframe::egui::{self, Popup, PopupCloseBehavior, Ui};
use nv_ipc::VoiceMixStatus;

/// The switch's label, the same in the app, the tray and the docs.
pub const SWITCH: &str = "Make the mix available to other programs";

/// The short line beside the switch: what it costs.
pub const IN_USE: &str = "While this is on, your microphone stays in use, even with Voice closed.";

/// The status line while it is switched on.
pub fn status_line(v: &VoiceMixStatus) -> String {
    if let Some(e) = &v.error {
        return e.clone();
    }
    if !v.active {
        return "Norse Voice Mix is starting.".into();
    }
    if v.devices.is_empty() {
        return "Norse Voice Mix is on, but no microphone is connected: it gives silence until \
                one is plugged in."
            .into();
    }
    "Norse Voice Mix is on: choose it as the microphone in OBS, Discord or Audacity.".into()
}

/// True when [`status_line`] says where to choose the source, so nothing else has to.
pub fn says_where(v: &VoiceMixStatus) -> bool {
    v.error.is_none() && v.active && !v.devices.is_empty()
}

/// True when the status line is a problem (shown in the warning colour).
pub fn is_problem(v: &VoiceMixStatus) -> bool {
    v.on && v.error.is_some()
}

/// What the source has in it, shown in the mixer before it is switched on.
pub const HOLDS: &str = "Adds a microphone called Norse Voice Mix, with your processed voice and \
     the soundboard. Choose it in OBS, Discord or Audacity.";

/// The name of the button in the mixer's heading, for a screen reader: the source and its state.
pub fn menu_name(v: &VoiceMixStatus) -> String {
    let (state, _) = crate::live::mix_badge(v);
    format!("Norse Voice Mix: {}", state.to_lowercase())
}

/// The width of the menu's text.
const MENU_W: f32 = 340.0;

/// "Norse Voice Mix: on" in the mixer's heading, lit while the source is on. It opens the switch
/// with its status. `short` (the folded mixer) says "Mix on"; `icon_only` has no room for words.
pub fn menu(
    ui: &mut Ui,
    view: &StudioView,
    pal: &Palette,
    short: bool,
    icon_only: bool,
    actions: &mut Vec<StudioAction>,
) {
    let v = &view.voice_mix;
    let name = menu_name(v);
    let text = if short {
        let (state, _) = crate::live::mix_badge(v);
        format!("Mix {}", state.to_lowercase())
    } else {
        name.clone()
    };
    let tip = if v.on {
        format!("{} {IN_USE}", status_line(v))
    } else {
        HOLDS.to_owned()
    };
    let resp = look::tool_button_tipped(
        ui,
        pal,
        Some(Icon::Mixer),
        (!icon_only).then_some(&text),
        &name,
        Some(v.on),
        true,
        super::kit::HEADER,
        Some(&tip),
    );
    Popup::menu(&resp)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(MENU_W);
            ui.spacing_mut().item_spacing.y = space::SM;
            ui.horizontal(|ui| {
                look_pro::region_heading(ui, pal, "Norse Voice Mix");
                let (state, tone) = crate::live::mix_badge(v);
                widgets::badge(ui, pal, state, tone);
            });
            let device = |id: &str| device_name(view, id);
            // A menu's own layout would stretch the lines of text to both edges.
            let set = ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                crate::live::mix_body(ui, pal, v, true, &device, HOLDS)
            });
            if let Some(on) = set.inner {
                actions.push(StudioAction::SetVoiceMix(on));
            }
        });
}

/// What the mixer calls a device: its strip's label (a Split receiver has one for each
/// transmitter, so the first one's).
fn device_name(view: &StudioView, id: &str) -> Option<String> {
    let of = |c: &str| c == id || c.strip_prefix(id).is_some_and(|r| r.starts_with('/'));
    view.mixer
        .channels
        .iter()
        .find(|c| of(&c.channel))
        .map(|c| c.label.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_line_says_what_to_do_and_why_not() {
        let mut v = VoiceMixStatus {
            on: true,
            active: true,
            devices: vec!["sim-podmic-usb".into()],
            ..VoiceMixStatus::default()
        };
        assert!(
            status_line(&v).contains("choose it as the microphone in OBS, Discord or Audacity")
        );
        assert!(!is_problem(&v) && says_where(&v));
        v.devices.clear();
        assert!(!says_where(&v));
        assert!(status_line(&v).contains("gives silence"));
        v.active = false;
        assert!(status_line(&v).contains("starting"));
        v.error = Some("Norse Voice Mix is not available: the audio engine is off.".into());
        assert!(status_line(&v).contains("not available"));
        assert!(is_problem(&v));
    }

    #[test]
    fn the_switch_asks_the_service_and_the_view_follows_its_answers() {
        use crate::studio::{StudioAction, StudioView};
        use nv_ipc::{Event, Request, Response};
        let mut view = StudioView::default();
        assert!(StudioView::refresh_requests().contains(&Request::VoiceMixStatus));
        assert_eq!(
            view.requests_for(StudioAction::SetVoiceMix(true)),
            vec![Request::VoiceMixSet { on: true }]
        );
        let on = VoiceMixStatus {
            on: true,
            active: true,
            ..VoiceMixStatus::default()
        };
        view.apply(Response::VoiceMix { status: on.clone() }, 0.0);
        assert_eq!(view.voice_mix, on);
        let before = super::super::transport::banner_rows(&view);
        assert!(
            super::super::transport::live_badge_tip(&view).contains(IN_USE),
            "the Live badge says the microphone is in use while it is on"
        );
        view.on_event(
            Event::VoiceMixChanged {
                status: VoiceMixStatus::default(),
            },
            0.0,
        );
        assert!(!view.voice_mix.on);
        assert_eq!(
            super::super::transport::banner_rows(&view),
            before,
            "no row over the transport: the Live tab has it (D17.57)"
        );
        assert!(!super::super::transport::live_badge_tip(&view).contains(IN_USE));
    }
}
