//! `norse-voice --tray`: the tray icon in service mode (D3, D8, D15).
//!
//! A StatusNotifierItem (via `ksni`) that talks only to the service over `nv_ipc`. It is started at
//! login (see [`autostart`](crate::autostart)) and runs hidden: no icon is registered with the
//! panel until a microphone Norse Voice knows is connected, and the icon is taken away again when
//! the last one goes. So it is hidden on every panel, also on those that show "passive" items.
//! The menu holds only what fits the connected product: mute and gain on a PodMic USB, output
//! level, noise reduction and channels on a Wireless Micro, one submenu per device when there are
//! several.
//!
//! Threads, all asleep while nothing happens (zero idle cost):
//!
//! * the `ksni` D-Bus thread while the icon is shown, which turns clicks into [`Command`]s;
//! * the controller (the main thread), which owns the connection, the [`TrayState`], shows or
//!   hides the icon and pushes a new state to it after every change;
//! * the event thread, asleep in a read on the service's event stream;
//! * the socket watch, asleep in an inotify read until the service's socket appears.
//!
//! The menu is built by [`menu_model`] from the state alone, so it can be tested without D-Bus.
//!
//! While a take of the Recording studio is open, a group at the top of the menu says so and offers
//! Pause or Resume, Add marker and Stop (research 05, 4.3; D17.20). Recording is never started
//! from the tray (D17.29): a request from the assistant only gets "Open Norse Voice". The icon
//! shows the recording and paused variants from `assets/icons/tray/` meanwhile, and the menu text
//! changes only when the state does (it is not a ticking clock).

use crate::instance::{self, Window};
use crate::live::fx;
use crate::model::{self, can_change, gain_param, gain_step, is_muted, mute_param};
use crate::osd::{self, Input, Notifier, Osd, Seen};
use crate::watch::{SocketWatch, connect_soon};
use ksni::blocking::TrayMethods;
use nv_core::{Capability, ParamKind, Value};
use nv_drivers::models;
use nv_ipc::{
    Blocker, Client, DeviceSummary, Event, EventsStop, KeptState, ParamState, PauseOrigin,
    PendingAction, PendingState, ProfileSummary, Request, Response, ResumeMode, StudioCaller,
    StudioMarkerKind, StudioStatus, StudioTransportState, VoiceFxChannel, VoiceFxEffectInfo,
    VoiceFxStatus, VoiceMixStatus,
};
use std::collections::{HashMap, HashSet};
use std::io;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Gain change of the "+3 dB" / "−3 dB" items.
pub const MENU_STEP_DB: f32 = 3.0;
/// Gain change per scroll notch on the icon.
pub const SCROLL_STEP_DB: f32 = 1.0;

const ICON: &str = "norse-voice-symbolic";
const ICON_MUTED: &str = "norse-voice-muted-symbolic";
const START_HINT: &str = "The Norse Voice service is not running. Open Voice to start it.";

/// Settings that belong in the tray menu as choices, when a product has them: the ones people
/// change during a recording. Everything else stays in the window.
const MENU_CHOICES: &[Capability] = &[
    Capability::OutputGain,
    Capability::NoiseReduction,
    Capability::ChannelRouting,
];

/// The menu's switch for the messages of [`crate::osd`].
const MESSAGE_ITEM: &str = "Message when a microphone or transmitter connects";

/// Something the user asked for in the tray.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Apply a saved profile to a device.
    ApplyProfile {
        /// Device id.
        device: String,
        /// Profile name.
        name: String,
    },
    /// Mute or unmute a device.
    SetMute {
        /// Device id.
        device: String,
        /// Muted.
        on: bool,
    },
    /// Change a device's gain by this many dB.
    Gain {
        /// Device id.
        device: String,
        /// dB.
        delta: f32,
    },
    /// Pick one of a choice parameter's options.
    Choose {
        /// Device id.
        device: String,
        /// Parameter id.
        param: String,
        /// The option's index.
        choice: u8,
    },
    /// Scrolling on the icon: the gain of the device the icon follows.
    ScrollGain(f32),
    /// Turn the message about microphones and transmitters connecting and disconnecting on or off.
    SetTransmitterMessages(bool),
    /// "Make the mix available to other programs" on or off (D17.54).
    SetVoiceMix(bool),
    /// Choose a voice effect and switch it on, or switch off (D17.56).
    SetVoiceFx {
        /// Mixer channel id; `None` for every channel.
        channel: Option<String>,
        /// The effect's id, or [`fx::OFF`].
        effect: String,
    },
    /// Open the main window.
    OpenApp,
    /// Open the mini window.
    OpenMini,
    /// Quit the tray until the next login.
    Quit,
    // ---- the Recording studio (research 05, 4.3). Never a start (D17.29). ----
    /// Pause the take.
    PauseRecording,
    /// Resume the paused take where it paused: the person at the machine, so no confirmation.
    ResumeRecording,
    /// Stop the take.
    StopRecording,
    /// A marker at the recording position.
    AddMarker,
}

/// What the tray knows. Built by the controller, read by the menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    /// Connected to the service.
    pub connected: bool,
    /// Connected devices.
    pub devices: Vec<DeviceSummary>,
    /// The device the icon follows (mute state, scrolling): the first controllable one.
    pub selected: Option<String>,
    /// Parameters of each controllable device, by device id.
    pub params: HashMap<String, Vec<ParamState>>,
    /// Saved profiles (all models).
    pub profiles: Vec<ProfileSummary>,
    /// Profiles applied from this tray in this session, per device, and whether a setting was
    /// changed since. Only used when the service does not say (see [`model::shown_profile`]).
    pub local_profile: HashMap<String, (String, bool)>,
    /// The last thing that went wrong, in plain English, until the next change works.
    pub note: Option<String>,
    /// The message when a microphone or transmitter connects or disconnects is on (the switch in
    /// the menu).
    pub transmitter_messages: bool,
    /// The Recording studio's transport, as the service last said.
    pub studio: StudioStatus,
    /// The Norse Voice Mix source (D17.54), as the service last said.
    pub voice_mix: VoiceMixStatus,
    /// Every microphone channel's voice effect (D17.56), as the service last said.
    pub voice_fx: VoiceFxStatus,
    /// The voice effects there are: ready-made and saved.
    pub voice_fx_effects: Vec<VoiceFxEffectInfo>,
    /// A newer version the last update check found (D17.59).
    pub update: Option<String>,
}

impl TrayState {
    /// The device the icon follows.
    pub fn device(&self) -> Option<&DeviceSummary> {
        let id = self.selected.as_deref()?;
        self.devices.iter().find(|d| d.id == id)
    }

    /// Devices of a model Norse Voice knows (an unknown RØDE device is not the tray's business).
    pub fn supported(&self) -> impl Iterator<Item = &DeviceSummary> {
        self.devices
            .iter()
            .filter(|d| models::by_key(&d.model).is_some())
    }

    /// True when the icon should be in the panel: the service runs and a known product is
    /// connected (controllable or not: a device that needs access gets the way to it).
    pub fn visible(&self) -> bool {
        self.connected && (self.supported().next().is_some() || self.take_open())
    }

    /// A take is open in the Recording studio (counting in, recording or paused). The icon shows
    /// then even without a known product: the studio records any microphone (D17.30), and Pause
    /// must be at hand (D17.20).
    pub fn take_open(&self) -> bool {
        matches!(
            self.studio.state,
            StudioTransportState::CountIn
                | StudioTransportState::Recording
                | StudioTransportState::Paused
        )
    }

    /// The parameters of device `id` (empty when it is not controllable or not loaded).
    pub fn params_of(&self, id: &str) -> &[ParamState] {
        self.params.get(id).map_or(&[], Vec::as_slice)
    }

    /// The name of a mixer channel, with its device's name for a transmitter.
    fn fx_channel_name(&self, c: &VoiceFxChannel) -> String {
        fx::channel_label(&c.channel, &c.label, |id| {
            self.devices
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.name.clone())
        })
    }

    /// The profile shown for `dev`, and whether it was edited.
    pub fn profile(&self, dev: &DeviceSummary) -> (Option<String>, bool) {
        let local = self
            .local_profile
            .get(&dev.id)
            .map(|(n, e)| (n.as_str(), *e));
        model::shown_profile(dev, local)
    }

    /// True when the device the icon follows is muted.
    pub fn muted(&self) -> bool {
        self.connected
            && self
                .device()
                .is_some_and(|d| is_muted(mute_param(d, self.params_of(&d.id))))
    }
}

/// One line of the menu, independent of D-Bus.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// Text that cannot be clicked.
    Label(String),
    /// A line between groups.
    Separator,
    /// A menu item.
    Item {
        /// Text.
        label: String,
        /// Clickable.
        enabled: bool,
        /// What a click does.
        command: Command,
    },
    /// An item with a check mark.
    Check {
        /// Text.
        label: String,
        /// Checked now.
        checked: bool,
        /// Clickable.
        enabled: bool,
        /// What a click does.
        command: Command,
    },
    /// A radio list.
    Radio {
        /// Text and command of each option.
        options: Vec<(String, Command)>,
        /// The chosen one, if any.
        selected: Option<usize>,
    },
    /// A submenu.
    Sub {
        /// Text.
        label: String,
        /// Its lines.
        entries: Vec<Entry>,
    },
}

/// The choice parameters of `dev` that belong in the menu.
fn menu_choices<'a>(dev: &DeviceSummary, params: &'a [ParamState]) -> Vec<&'a ParamState> {
    params
        .iter()
        .filter(|p| {
            p.kind == ParamKind::Choice
                && MENU_CHOICES.contains(&p.capability)
                && dev.allowed.contains(&p.capability)
        })
        .collect()
}

/// The status line under a device's name: profile, gain or output level, mute; or why it cannot
/// be controlled.
pub fn status_line(s: &TrayState, dev: &DeviceSummary) -> String {
    if !dev.controllable {
        return match dev.blocker {
            Some(Blocker::NeedsAccess) => "Needs access: open Voice to set it up".into(),
            Some(Blocker::FirmwareNotVerified) => format!(
                "Firmware {} is not tested yet; left alone",
                dev.firmware.as_deref().unwrap_or("?")
            ),
            None => "Detected, not controllable yet".into(),
        };
    }
    let params = s.params_of(&dev.id);
    let mut parts = Vec::new();
    parts.push(match s.profile(dev) {
        (Some(p), true) => format!("{p} (edited)"),
        (Some(p), false) => p,
        (None, _) => "No profile".into(),
    });
    if let Some(g) = gain_param(dev, params) {
        parts.push(format!("Gain {}", model::value_text(g)));
    }
    if let Some(o) = menu_choices(dev, params)
        .into_iter()
        .find(|p| p.capability == Capability::OutputGain)
    {
        parts.push(format!("{} {}", o.label, model::value_text(o)));
    }
    if is_muted(mute_param(dev, params)) {
        parts.push("Muted".into());
    }
    parts.join(", ")
}

/// The lines for one device: what it is, how it stands, and the controls its product has.
fn device_entries(s: &TrayState, dev: &DeviceSummary) -> Vec<Entry> {
    use Entry::{Item, Label, Separator};
    let mut m = vec![Label(dev.name.clone()), Label(status_line(s, dev))];
    if in_conflict(dev) {
        // Changed elsewhere: the service wrote nothing and waits for the person (D17.50).
        m.push(Item {
            label: "Settings not applied. Choose in Voice…".into(),
            enabled: true,
            command: Command::OpenApp,
        });
    }
    if !dev.controllable {
        if dev.blocker == Some(Blocker::NeedsAccess) {
            m.push(Item {
                label: "Set up access…".into(),
                enabled: true,
                command: Command::OpenApp,
            });
        }
        return m;
    }
    let params = s.params_of(&dev.id);
    let id = &dev.id;
    let mut controls = Vec::new();
    if let Some(p) = mute_param(dev, params) {
        let on = is_muted(Some(p));
        controls.push(Entry::Check {
            // A mute only the microphone's own control changes (the PodMic USB's wheel) is shown,
            // greyed out, and says where it is changed.
            label: if p.writable {
                "Mute"
            } else {
                "Mute (on the microphone)"
            }
            .into(),
            checked: on,
            enabled: can_change(p),
            command: Command::SetMute {
                device: id.clone(),
                on: !on,
            },
        });
    }
    if let Some(g) = gain_param(dev, params) {
        for (label, delta) in [("Gain +3 dB", MENU_STEP_DB), ("Gain -3 dB", -MENU_STEP_DB)] {
            controls.push(Item {
                label: label.into(),
                enabled: can_change(g) && gain_step(g, delta).is_some(),
                command: Command::Gain {
                    device: id.clone(),
                    delta,
                },
            });
        }
    }
    for p in menu_choices(dev, params) {
        let selected = match p.value {
            Some(Value::Choice(c)) => Some(usize::from(c)),
            _ => None,
        };
        let options = if can_change(p) {
            p.choices
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    (
                        name.clone(),
                        Command::Choose {
                            device: id.clone(),
                            param: p.id.clone(),
                            choice: i as u8,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        controls.push(Entry::Sub {
            label: format!("{}: {}", p.label, model::value_text(p)),
            entries: if options.is_empty() {
                // Why there is nothing to pick: the device's own reason (a transmitter in its
                // case, D16), else it is read-only.
                vec![Label(p.absent.as_deref().map_or_else(
                    || "Read-only".into(),
                    |why| {
                        let mut c = why.chars();
                        c.next()
                            .map(|f| f.to_uppercase().chain(c).collect())
                            .unwrap_or_default()
                    },
                ))]
            } else {
                vec![Entry::Radio { options, selected }]
            },
        });
    }
    if !controls.is_empty() {
        m.push(Separator);
        m.extend(controls);
    }
    let mine: Vec<&ProfileSummary> = s
        .profiles
        .iter()
        .filter(|p| p.device == dev.model)
        .collect();
    if !mine.is_empty() {
        let current = s.profile(dev).0;
        m.push(Separator);
        m.push(Label("Profile".into()));
        m.push(Entry::Radio {
            selected: mine
                .iter()
                .position(|p| current.as_deref() == Some(p.name.as_str())),
            options: mine
                .iter()
                .map(|p| {
                    (
                        p.name.clone(),
                        Command::ApplyProfile {
                            device: id.clone(),
                            name: p.name.clone(),
                        },
                    )
                })
                .collect(),
        });
    }
    m
}

/// The studio's status line, while a take is open: `Recording: Episode 13`. Text only, no clock.
pub fn studio_line(st: &StudioStatus) -> Option<String> {
    let name = st.take_name.as_deref().unwrap_or("new take");
    Some(match st.state {
        StudioTransportState::CountIn => format!("Starting: {name}"),
        StudioTransportState::Recording => format!("Recording: {name}"),
        StudioTransportState::Paused => {
            let by = match st.paused_by {
                Some(PauseOrigin::Auto) => " (automatically)",
                Some(PauseOrigin::Assistant) => " (by the assistant)",
                _ => "",
            };
            format!("Paused{by}: {name}")
        }
        StudioTransportState::Idle | StudioTransportState::Stopped => return None,
    })
}

/// The studio's group at the top of the menu: the status line and Pause or Resume, Add marker
/// and Stop while a take is open; a request from the assistant to record only opens the window
/// (research 05, 4.3). Never a way to start recording (D17.29).
pub fn studio_entries(st: &StudioStatus) -> Vec<Entry> {
    use Entry::{Item, Label};
    let mut m = Vec::new();
    let item = |label: &str, command| Item {
        label: label.into(),
        enabled: true,
        command,
    };
    if let Some(line) = studio_line(st) {
        m.push(Label(line));
        match st.state {
            StudioTransportState::Recording => {
                m.push(item("Pause recording", Command::PauseRecording));
                m.push(item("Add marker", Command::AddMarker));
            }
            StudioTransportState::Paused => {
                m.push(item("Resume recording", Command::ResumeRecording));
                m.push(item("Add marker", Command::AddMarker));
            }
            _ => {}
        }
        m.push(item("Stop recording", Command::StopRecording));
    }
    let asks = st.pending.iter().any(|p| {
        p.state == PendingState::Pending
            && p.requested_by == StudioCaller::Agent
            && matches!(
                p.action,
                PendingAction::StartRecording { .. }
                    | PendingAction::ResumeRecording { .. }
                    | PendingAction::ContinueTake { .. }
                    | PendingAction::RetakeChapter { .. }
            )
    });
    if asks {
        m.push(item(
            "The assistant asks to record. Open Voice",
            Command::OpenApp,
        ));
    }
    if !m.is_empty() {
        m.push(Entry::Separator);
    }
    m
}

/// True when the service kept this device's settings back because it was changed elsewhere.
fn in_conflict(dev: &DeviceSummary) -> bool {
    dev.kept
        .as_ref()
        .is_some_and(|k| k.state == KeptState::Conflict)
}

/// The devices that have just come into a settings conflict, so each gets one message. Devices no
/// longer in conflict (chosen, or unplugged) are forgotten, so a new conflict is said again.
pub fn new_conflicts(devices: &[DeviceSummary], noticed: &mut HashSet<String>) -> Vec<String> {
    noticed.retain(|id| devices.iter().any(|d| d.id == *id && in_conflict(d)));
    devices
        .iter()
        .filter(|d| in_conflict(d) && noticed.insert(d.id.clone()))
        .map(|d| d.id.clone())
        .collect()
}

/// The menu for a state.
pub fn menu_model(s: &TrayState) -> Vec<Entry> {
    use Entry::{Item, Label, Separator};
    let quit = Item {
        label: "Quit tray".into(),
        enabled: true,
        command: Command::Quit,
    };
    let open = Item {
        label: "Open Voice".into(),
        enabled: true,
        command: Command::OpenApp,
    };
    if !s.connected {
        return vec![Label(START_HINT.into()), Separator, open, quit];
    }
    let devices: Vec<&DeviceSummary> = s.supported().collect();
    let mut m = studio_entries(&s.studio);
    match devices.as_slice() {
        [] => m.push(Label("No supported microphone connected".into())),
        [one] => m.extend(device_entries(s, one)),
        several => m.extend(several.iter().map(|d| Entry::Sub {
            label: d.name.clone(),
            entries: device_entries(s, d),
        })),
    }
    if let Some(note) = &s.note {
        m.push(Label(note.clone()));
    }
    m.push(Separator);
    // Every supported microphone has the message (D17.62), also one that cannot be controlled.
    if !devices.is_empty() {
        m.push(Entry::Check {
            label: MESSAGE_ITEM.into(),
            checked: s.transmitter_messages,
            enabled: true,
            command: Command::SetTransmitterMessages(!s.transmitter_messages),
        });
        m.push(Separator);
    }
    // The Norse Voice Mix source (D17.54): one switch, there even without a microphone.
    m.push(Entry::Check {
        label: "Make the mix available to other programs".into(),
        checked: s.voice_mix.on,
        enabled: true,
        command: Command::SetVoiceMix(!s.voice_mix.on),
    });
    if s.voice_mix.on {
        m.push(Label(voice_mix_line(&s.voice_mix)));
    }
    m.extend(voice_fx_entry(s));
    m.push(Separator);
    // The mini window has mute and gain: only offered for a product that has one of them.
    let mini = devices.iter().filter(|d| d.controllable).any(|d| {
        mute_param(d, s.params_of(&d.id)).is_some() || gain_param(d, s.params_of(&d.id)).is_some()
    });
    if mini {
        m.push(Item {
            label: "Mini window".into(),
            enabled: true,
            command: Command::OpenMini,
        });
    }
    if let Some(v) = &s.update {
        // Installed from the window (Settings, Updates), never from here.
        m.push(Item {
            label: format!("Version {v} is available. Open Voice…"),
            enabled: true,
            command: Command::OpenApp,
        });
    }
    m.push(open);
    m.push(quit);
    m
}

/// How one channel's voice effect stands, in a few words: "Robot", "Off", "Stopped, muted".
fn voice_fx_state(s: &TrayState, c: &VoiceFxChannel) -> String {
    match &c.fault {
        Some(f) if f.muted => "Stopped, channel muted".into(),
        Some(_) => "Stopped".into(),
        None if fx::is_on(c) => fx::effect_name(c, &s.voice_fx_effects).unwrap_or_default(),
        None => "Off".into(),
    }
}

/// "Voice effect: Robot" with its submenu (D17.57): the effects of the one microphone, or one
/// submenu per microphone and "All effects off". Nothing without a microphone or without voice
/// effects in the service.
fn voice_fx_entry(s: &TrayState) -> Option<Entry> {
    use Entry::{Item, Label, Separator, Sub};
    if s.voice_fx_effects.is_empty() {
        return None;
    }
    let mut entries = Vec::new();
    if !s.voice_fx.available {
        entries.push(Label(
            "Switched off after repeated failures: open Voice".into(),
        ));
    }
    let channels = &s.voice_fx.channels;
    let state = match channels.as_slice() {
        [] => return None,
        [one] => {
            entries.extend(voice_fx_channel(s, one));
            voice_fx_state(s, one)
        }
        several => {
            let busy: Vec<&VoiceFxChannel> = several
                .iter()
                .filter(|c| fx::is_on(c) || c.fault.is_some())
                .collect();
            entries.push(Item {
                label: "All effects off".into(),
                enabled: !busy.is_empty(),
                command: Command::SetVoiceFx {
                    channel: None,
                    effect: fx::OFF.into(),
                },
            });
            entries.push(Separator);
            entries.extend(several.iter().map(|c| Sub {
                label: format!("{}: {}", s.fx_channel_name(c), voice_fx_state(s, c)),
                entries: voice_fx_channel(s, c),
            }));
            match busy.as_slice() {
                [] => "Off".into(),
                [one] => format!("{} ({})", voice_fx_state(s, one), s.fx_channel_name(one)),
                more if more.iter().any(|c| fx::is_muted(c)) => {
                    "Stopped, a channel is muted".into()
                }
                more => format!("On for {} microphones", more.len()),
            }
        }
    };
    Some(Sub {
        label: format!("Voice effect: {state}"),
        entries,
    })
}

/// One channel's lines: what a fault did, the remembered effect again, and Off with every
/// effect. After a fault nothing is ticked, so Off and the effect both take a click.
fn voice_fx_channel(s: &TrayState, c: &VoiceFxChannel) -> Vec<Entry> {
    let mut m = Vec::new();
    if let Some(f) = &c.fault {
        m.push(Entry::Label(
            if f.muted {
                "The effect stopped and the channel is muted"
            } else {
                "The effect stopped: your normal voice plays"
            }
            .into(),
        ));
    }
    let to = |effect: &str| Command::SetVoiceFx {
        channel: Some(c.channel.clone()),
        effect: effect.to_owned(),
    };
    let on = fx::is_on(c);
    let may = s.voice_fx.available;
    if let (Some(id), Some(name), false) = (
        c.effect.as_deref(),
        fx::effect_name(c, &s.voice_fx_effects),
        on,
    ) {
        m.push(Entry::Item {
            label: format!("Turn on {name} again"),
            enabled: may,
            command: to(id),
        });
    }
    let mut options = vec![("Off".to_owned(), to(fx::OFF))];
    // The one that is on: by its saved effect, or by its own id.
    let id = c.effect.as_deref().unwrap_or(fx::OFF);
    let current = c
        .custom
        .as_deref()
        .filter(|custom| id == fx::CUSTOM && s.voice_fx_effects.iter().any(|e| e.id == **custom))
        .unwrap_or(id);
    let mut selected = (!on && c.fault.is_none()).then_some(0);
    if may {
        for e in &s.voice_fx_effects {
            if on && e.id == current {
                selected = Some(options.len());
            }
            options.push((e.name.clone(), to(&e.id)));
        }
        // Values of one's own that were never saved: only there while they are the ones chosen.
        if current == fx::CUSTOM {
            if on {
                selected = Some(options.len());
            }
            options.push(("Custom".into(), to(fx::CUSTOM)));
        }
    }
    m.push(Entry::Radio { options, selected });
    m
}

/// What the tray says about the Norse Voice Mix source while it is switched on.
pub fn voice_mix_line(v: &VoiceMixStatus) -> String {
    if v.error.is_some() {
        "Norse Voice Mix is not working: open Voice".into()
    } else if v.active {
        "Norse Voice Mix is on: the microphone is in use".into()
    } else {
        "Norse Voice Mix is starting".into()
    }
}

/// Tooltip text (plain; escaped for the panel where needed).
pub fn tooltip_text(s: &TrayState) -> String {
    if !s.connected {
        return START_HINT.into();
    }
    let lines: Vec<String> = studio_line(&s.studio)
        .into_iter()
        .chain(
            s.supported()
                .map(|d| format!("{}: {}", d.name, status_line(s, d))),
        )
        .chain(
            s.voice_fx
                .channels
                .iter()
                .filter(|c| fx::is_on(c) || c.fault.is_some())
                .map(|c| {
                    let (name, state) = (s.fx_channel_name(c), voice_fx_state(s, c));
                    format!("Voice effect on {name}: {state}")
                }),
        )
        .collect();
    if lines.is_empty() {
        "No supported microphone connected".into()
    } else {
        lines.join("\n")
    }
}

/// The gain change for one scroll notch. Waybar sends a negative delta for scrolling up; up means
/// louder.
pub fn scroll_delta(delta: i32) -> Option<f32> {
    match delta.signum() {
        -1 => Some(SCROLL_STEP_DB),
        1 => Some(-SCROLL_STEP_DB),
        _ => None,
    }
}

/// Escapes text for the tooltip, which may carry a little HTML.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ---- the icon (ksni) ---------------------------------------------------------------------------

enum Msg {
    Cmd(Command),
    Event(u64, Event),
    Lost(u64),
    SocketAppeared,
    /// The settings file changed (the window turned the message on or off).
    SettingsChanged,
    /// An update check is done, or was already made by another program today.
    UpdateChecked,
}

/// What `ksni` holds: the state to show and a way to hand clicks to the controller.
struct Icon {
    state: TrayState,
    tx: Sender<Msg>,
}

impl Icon {
    fn send(&self, c: Command) {
        let _ = self.tx.send(Msg::Cmd(c));
    }
}

fn to_ksni(entries: Vec<Entry>) -> Vec<ksni::MenuItem<Icon>> {
    use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
    entries
        .into_iter()
        .map(|e| match e {
            Entry::Separator => ksni::MenuItem::Separator,
            Entry::Label(label) => StandardItem {
                label,
                enabled: false,
                ..Default::default()
            }
            .into(),
            Entry::Item {
                label,
                enabled,
                command,
            } => StandardItem {
                label,
                enabled,
                activate: Box::new(move |t: &mut Icon| t.send(command.clone())),
                ..Default::default()
            }
            .into(),
            Entry::Check {
                label,
                checked,
                enabled,
                command,
            } => CheckmarkItem {
                label,
                checked,
                enabled,
                activate: Box::new(move |t: &mut Icon| t.send(command.clone())),
                ..Default::default()
            }
            .into(),
            Entry::Radio { options, selected } => {
                let (labels, commands): (Vec<String>, Vec<Command>) = options.into_iter().unzip();
                RadioGroup {
                    selected: selected.unwrap_or(usize::MAX),
                    select: Box::new(move |t: &mut Icon, i| {
                        if let Some(c) = commands.get(i) {
                            t.send(c.clone());
                        }
                    }),
                    options: labels
                        .into_iter()
                        .map(|label| RadioItem {
                            label,
                            ..Default::default()
                        })
                        .collect(),
                }
                .into()
            }
            Entry::Sub { label, entries } => SubMenu {
                label,
                submenu: to_ksni(entries),
                ..Default::default()
            }
            .into(),
        })
        .collect()
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        "norse-voice".into()
    }

    fn title(&self) -> String {
        "Voice".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn icon_name(&self) -> String {
        // While a take is open the picture says so (research 05, 3.7), from `icon_pixmap`.
        if studio_icon(&self.state.studio).is_some() {
            return String::new();
        }
        if self.state.muted() { ICON_MUTED } else { ICON }.into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        studio_icon(&self.state.studio).map_or_else(Vec::new, <[ksni::Icon]>::to_vec)
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Voice".into(),
            description: escape(&tooltip_text(&self.state)),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        // A left click opens the window that fits the product: the mini window has mute and gain.
        let mini = self.state.device().is_some_and(|d| {
            let p = self.state.params_of(&d.id);
            mute_param(d, p).is_some() || gain_param(d, p).is_some()
        });
        self.send(if mini {
            Command::OpenMini
        } else {
            Command::OpenApp
        });
    }

    fn scroll(&mut self, delta: i32, orientation: ksni::Orientation) {
        if orientation == ksni::Orientation::Vertical
            && let Some(d) = scroll_delta(delta)
        {
            self.send(Command::ScrollGain(d));
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        to_ksni(menu_model(&self.state))
    }
}

/// The tray picture while a take is open: the recording dot or the pause bars from
/// `assets/icons/tray/`, rasterised once at the sizes panels ask for.
fn studio_icon(st: &StudioStatus) -> Option<&'static [ksni::Icon]> {
    use std::sync::OnceLock;
    static RECORDING: OnceLock<Vec<ksni::Icon>> = OnceLock::new();
    static PAUSED: OnceLock<Vec<ksni::Icon>> = OnceLock::new();
    let (cell, svg): (_, &[u8]) = match st.state {
        StudioTransportState::Recording | StudioTransportState::CountIn => (
            &RECORDING,
            include_bytes!("../../../assets/icons/tray/recording.svg"),
        ),
        StudioTransportState::Paused => (
            &PAUSED,
            include_bytes!("../../../assets/icons/tray/paused.svg"),
        ),
        StudioTransportState::Idle | StudioTransportState::Stopped => return None,
    };
    let icons = cell.get_or_init(|| {
        [22, 32, 44, 64]
            .into_iter()
            .filter_map(|px| tray_pixmap(svg, px))
            .collect()
    });
    (!icons.is_empty()).then_some(icons.as_slice())
}

/// An SVG as a StatusNotifierItem pixmap: `px` square, ARGB32 in network byte order.
fn tray_pixmap(svg: &[u8], px: u32) -> Option<ksni::Icon> {
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default()).ok()?;
    let mut map = resvg::tiny_skia::Pixmap::new(px, px)?;
    let s = tree.size();
    let t = resvg::tiny_skia::Transform::from_scale(px as f32 / s.width(), px as f32 / s.height());
    resvg::render(&tree, t, &mut map.as_mut());
    let data = map
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.alpha(), c.red(), c.green(), c.blue()]
        })
        .collect();
    Some(ksni::Icon {
        width: px as i32,
        height: px as i32,
        data,
    })
}

// ---- the controller ----------------------------------------------------------------------------

/// Registers the icon with the panel. Waits for a panel that shows tray icons, so a tray started
/// at login before the panel still shows up.
fn show_icon(state: TrayState, tx: Sender<Msg>) -> Result<ksni::blocking::Handle<Icon>, String> {
    Icon { state, tx }
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| e.to_string())
}

struct Controller {
    tx: Sender<Msg>,
    /// The icon in the panel, while a known product is connected.
    icon: Option<ksni::blocking::Handle<Icon>>,
    client: Option<Client>,
    /// Closes the current event stream (and so ends its thread) when replaced or dropped.
    events_stop: Option<EventsStop>,
    generation: u64,
    state: TrayState,
    /// Said once when the panel cannot show the icon, so the log is not flooded.
    icon_failed: bool,
    /// When the tray started: the clock the messages run on.
    started: Instant,
    osd: Osd,
    notifier: Notifier,
    /// `$XDG_CONFIG_HOME/norse-voice/app.toml`.
    settings: Option<std::path::PathBuf>,
    /// Said once when no message could be shown.
    osd_failed: bool,
    /// Devices whose settings conflict has had its message (D17.50).
    kept_noticed: HashSet<String>,
    /// Ids of conflict messages a click opens the window for.
    clickable: osd::Clickable,
    updates: DailyCheck,
}

/// The daily update check (D17.59): off until the person said yes in the window. At rest it is one
/// deadline in the controller's sleep, at most one wake-up a day.
struct DailyCheck {
    cfg: nv_update::Config,
    prefs: nv_update::prefs::Prefs,
    /// When to look next; `None` while automatic checks are off or a check runs.
    next: Option<Instant>,
}

/// Not in the middle of a login.
const FIRST_CHECK: Duration = Duration::from_secs(120);

impl DailyCheck {
    fn new() -> DailyCheck {
        DailyCheck {
            cfg: nv_update::Config::standard(),
            prefs: nv_update::prefs::Prefs::standard(),
            next: None,
        }
    }

    /// Reads the answer and the last result; gives the newer version to show.
    fn reload(&mut self) -> Option<String> {
        self.next = self
            .prefs
            .due_in(std::time::SystemTime::now())
            .map(|d| Instant::now() + d.max(FIRST_CHECK));
        self.prefs.found(&self.cfg.current).map(|v| v.to_string())
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.next?.saturating_duration_since(Instant::now()))
    }

    /// Makes the check on a thread when it is due.
    fn run_if_due(&mut self, tx: &Sender<Msg>) {
        if self.next.is_none_or(|n| n > Instant::now()) {
            return;
        }
        self.next = None;
        let (cfg, prefs, tx) = (self.cfg.clone(), self.prefs.clone(), tx.clone());
        let _ = std::thread::Builder::new()
            .name("nv-update".into())
            .spawn(move || {
                // A failure is left for tomorrow: nobody waits for this one.
                let _ = prefs.daily_check(&cfg, std::time::SystemTime::now());
                let _ = tx.send(Msg::UpdateChecked);
            });
    }
}

impl Controller {
    /// Shows, updates or takes away the icon to match the state.
    fn push(&mut self) {
        match (self.state.visible(), &self.icon) {
            (true, Some(icon)) => {
                let s = self.state.clone();
                icon.update(move |t| t.state = s);
            }
            (true, None) => match show_icon(self.state.clone(), self.tx.clone()) {
                Ok(h) => self.icon = Some(h),
                Err(e) if !self.icon_failed => {
                    self.icon_failed = true;
                    eprintln!(
                        "Norse Voice could not show its tray icon: {e}. The tray needs a panel \
                         with StatusNotifierItem support, such as the Waybar tray module, KDE \
                         Plasma, or the AppIndicator extension on GNOME."
                    );
                }
                Err(_) => {}
            },
            (false, Some(_)) => {
                if let Some(icon) = self.icon.take() {
                    icon.shutdown().wait();
                }
            }
            (false, None) => {}
        }
    }

    fn connect(&mut self) -> io::Result<()> {
        self.generation += 1;
        let client = Client::connect("tray")?;
        let mut events = Client::connect("tray-events")?.into_events()?;
        // Replacing the old handle closes the old stream, so its thread ends now.
        self.events_stop = Some(events.stopper()?);
        let tx = self.tx.clone();
        let generation = self.generation;
        std::thread::Builder::new()
            .name("nv-tray-events".into())
            .spawn(move || {
                while let Ok(Some(ev)) = events.next_event() {
                    if tx.send(Msg::Event(generation, ev)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Msg::Lost(generation));
            })?;
        self.client = Some(client);
        self.state.connected = true;
        self.state.note = None;
        self.refresh();
        Ok(())
    }

    fn down(&mut self) {
        self.client = None;
        self.events_stop = None;
        let local = std::mem::take(&mut self.state.local_profile);
        self.state = TrayState {
            local_profile: local,
            transmitter_messages: self.state.transmitter_messages,
            ..TrayState::default()
        };
        // What the service says next is a new baseline, not news.
        self.feed(Input::Reset);
    }

    // ---- the kept-settings message (D17.50) -----------------------------------------------

    /// Says once per conflict that a device's settings were not applied. Always on: unlike the
    /// transmitter message it is not news but something the person has to decide.
    fn check_conflicts(&mut self) {
        for id in new_conflicts(&self.state.devices, &mut self.kept_noticed) {
            let Some(name) = self
                .state
                .devices
                .iter()
                .find(|d| d.id == id)
                .map(|d| d.name.clone())
            else {
                continue;
            };
            let (title, body) = osd::conflict_message(&name);
            if let Err(e) = self
                .notifier
                .show_conflict(&id, &title, &body, &self.clickable)
            {
                eprintln!(
                    "Norse Voice could not say that the settings of the {name} were not applied \
                     ({e}). The tray menu shows it."
                );
            }
        }
    }

    // ---- the message about microphones (D17.62) and transmitters (D17) --------------------

    /// A device as the messages see it; `None` when Norse Voice does not support its model.
    fn microphone(&self, dev: &DeviceSummary) -> Option<osd::Microphone> {
        models::by_key(&dev.model)?;
        Some(osd::Microphone {
            device: dev.id.clone(),
            model: dev.model.clone(),
            name: self.message_name(dev),
        })
    }

    /// A device's name in messages. Two devices of one model: the second is "(2)".
    fn message_name(&self, dev: &DeviceSummary) -> String {
        let same: Vec<&str> = self
            .state
            .supported()
            .filter(|d| d.model == dev.model)
            .map(|d| d.id.as_str())
            .collect();
        match same.iter().position(|id| *id == dev.id) {
            Some(i) if i > 0 => format!("{} ({})", dev.name, i + 1),
            _ => dev.name.clone(),
        }
    }

    /// Reads the switch from the settings file.
    fn reload_settings(&mut self) {
        let on = self.settings.as_deref().is_none_or(osd::load_on);
        self.state.transmitter_messages = on;
        self.osd.set_enabled(on);
        self.state.update = self.updates.reload();
    }

    /// Feeds the state machine and shows what it says is due.
    fn feed(&mut self, input: Input) {
        let due = osd::step(&mut self.osd, input, self.started.elapsed());
        for s in due {
            self.show(&s);
        }
    }

    /// How long the tray may sleep: until the next debounce or held-back message, or for ever.
    fn timeout(&self) -> Option<Duration> {
        let message = self
            .osd
            .next_deadline()
            .map(|d| d.saturating_sub(self.started.elapsed()));
        let next = message.into_iter().chain(self.updates.timeout()).min()?;
        Some(next + Duration::from_millis(1))
    }

    fn show(&mut self, s: &osd::Show) {
        let (key, connected, (title, body)) = match s {
            osd::Show::Microphone {
                slot,
                mic,
                connected,
            } => (
                ("microphone".to_owned(), slot.to_string()),
                *connected,
                osd::microphone_message(mic, *connected),
            ),
            osd::Show::Link {
                device,
                link,
                connected,
            } => {
                let Some(dev) = self.state.devices.iter().find(|d| d.id == *device) else {
                    return;
                };
                let Some(tx) = models::links(&dev.model).iter().find(|l| l.key == link) else {
                    return;
                };
                let name = self.message_name(dev);
                (
                    (device.clone(), link.clone()),
                    *connected,
                    osd::message(tx.name, &name, *connected),
                )
            }
        };
        if let Err(e) = self.notifier.show(key, connected, &title, &body)
            && !self.osd_failed
        {
            self.osd_failed = true;
            // RustGuard learns it, so the log says why there are no messages.
            let guard = norse_rustguard::GuardBuilder::new("norse-voice-tray").start_detached();
            osd::report(&guard, Some(osd::server_present().unwrap_or(false)));
            eprintln!(
                "Norse Voice could not show a message ({e}). A notification service such as mako \
                 or swaync is needed."
            );
        }
    }

    /// Tells the state machine what a parameter shows.
    fn observe(&mut self, device: &str, param: &str, seen: Seen, baseline: bool) {
        let Some(model) = self.state.devices.iter().find(|d| d.id == device) else {
            return;
        };
        let Some(link) = nv_drivers::models::link_of(&model.model, param) else {
            return;
        };
        let (device, link, param) = (device.to_owned(), link.key.to_owned(), param.to_owned());
        self.feed(if baseline {
            Input::Baseline {
                device,
                link,
                param,
                seen,
            }
        } else {
            Input::Seen {
                device,
                link,
                param,
                seen,
            }
        });
    }

    /// A request. A broken connection switches to "not running"; a refusal becomes the note.
    fn call(&mut self, req: Request) -> Option<Response> {
        let client = self.client.as_mut()?;
        match client.call(&req) {
            Ok(Response::Error { message }) => {
                self.state.note = Some(message);
                None
            }
            Ok(r) => Some(r),
            Err(_) => {
                self.down();
                None
            }
        }
    }

    fn refresh(&mut self) {
        if let Some(Response::Devices { devices }) = self.call(Request::Devices) {
            self.state.devices = devices;
            // What is there already is not news.
            let mics = self
                .state
                .devices
                .iter()
                .filter_map(|d| self.microphone(d))
                .collect();
            self.feed(Input::Microphones(mics));
        }
        self.reselect();
        let ids: Vec<String> = self.state.devices.iter().map(|d| d.id.clone()).collect();
        for id in ids {
            self.load_state(&id);
        }
        if let Some(Response::Profiles { profiles }) = self.call(Request::Profiles) {
            self.state.profiles = profiles;
        }
        self.studio_refresh();
        // Quiet, like the studio: an older service without it is not a problem here.
        if let Some(Ok(Response::VoiceMix { status })) = self
            .client
            .as_mut()
            .map(|c| c.call(&Request::VoiceMixStatus))
        {
            self.state.voice_mix = status;
        }
        self.voice_fx_refresh();
        self.check_conflicts();
    }

    /// The service has voice effects switched on (D17.58). Without them the menu and the tooltip
    /// say nothing about them, because nothing is known.
    fn voice_fx(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|c| c.experimental().voice_fx)
    }

    /// Reads the voice effects and the list of them. Quiet, as above.
    fn voice_fx_refresh(&mut self) {
        if !self.voice_fx() {
            return;
        }
        for req in [
            Request::VoiceFxStatus { channel: None },
            Request::VoiceFxList,
        ] {
            let Some(client) = self.client.as_mut() else {
                return;
            };
            match client.call(&req) {
                Ok(Response::VoiceFx { status, .. }) => self.state.voice_fx = status,
                Ok(Response::VoiceFxEffects { effects, .. }) => {
                    self.state.voice_fx_effects = effects;
                }
                Ok(_) => {}
                Err(_) => self.down(),
            }
        }
    }

    /// Reads the studio's transport. Quiet: a service without the studio is not a problem here.
    fn studio_refresh(&mut self) {
        let Some(client) = self.client.as_mut() else {
            return;
        };
        match client.call(&Request::StudioStatus) {
            Ok(Response::StudioStatus { status }) => self.state.studio = status,
            Ok(_) => {}
            Err(_) => self.down(),
        }
    }

    /// A studio request from the menu: the person at the machine (`by: you`).
    fn studio(&mut self, req: Request) {
        match self.call(req) {
            Some(Response::StudioTransport { status } | Response::StudioStatus { status }) => {
                self.state.note = None;
                self.state.studio = status;
            }
            Some(Response::StudioMarkerAdded { .. }) => self.state.note = None,
            _ => {}
        }
    }

    /// Keeps the followed device while it is there, else the first controllable known one.
    fn reselect(&mut self) {
        let keep = self
            .state
            .selected
            .as_ref()
            .is_some_and(|id| self.state.supported().any(|d| &d.id == id));
        if !keep {
            let known: Vec<DeviceSummary> = self.state.supported().cloned().collect();
            self.state.selected = model::first_device(&known);
        }
    }

    fn load_state(&mut self, id: &str) {
        self.state.params.remove(id);
        let controllable = self.state.supported().any(|d| d.id == id && d.controllable);
        if !controllable {
            return;
        }
        let req = Request::State {
            device: id.to_owned(),
        };
        if let Some(Response::State { device, params }) = self.call(req) {
            self.upsert(device);
            for p in &params {
                let seen = match (&p.value, &p.absent) {
                    (Some(_), _) => Seen::Present,
                    (None, Some(reason)) => Seen::Absent(reason.clone()),
                    (None, None) => Seen::Unknown,
                };
                self.observe(id, &p.id, seen, true);
            }
            self.state.params.insert(id.to_owned(), params);
        }
    }

    fn upsert(&mut self, d: DeviceSummary) {
        match self.state.devices.iter_mut().find(|x| x.id == d.id) {
            Some(x) => *x = d,
            None => self.state.devices.push(d),
        }
    }

    fn set(&mut self, device: &str, param: String, value: Value) {
        let req = Request::Set {
            device: device.to_owned(),
            param: param.clone(),
            value,
        };
        if let Some(Response::Set { value }) = self.call(req) {
            self.state.note = None;
            if let Some(p) = self
                .state
                .params
                .get_mut(device)
                .and_then(|ps| ps.iter_mut().find(|p| p.id == param))
            {
                p.value = Some(value);
            }
            if let Some((_, edited)) = self.state.local_profile.get_mut(device) {
                *edited = true;
            }
        }
    }

    /// The device `id` when it is connected, known and controllable.
    fn controllable(&self, id: &str) -> Option<&DeviceSummary> {
        self.state
            .supported()
            .find(|d| d.id == id && d.controllable)
    }

    fn gain(&mut self, device: &str, delta: f32) {
        let target = self.controllable(device).and_then(|d| {
            gain_param(d, self.state.params_of(device))
                .filter(|p| can_change(p))
                .and_then(|p| gain_step(p, delta).map(|v| (p.id.clone(), v)))
        });
        if let Some((id, v)) = target {
            self.set(device, id, Value::Number(v));
        }
    }

    fn command(&mut self, c: Command) -> bool {
        match c {
            Command::Quit => return false,
            Command::SetTransmitterMessages(on) => {
                let saved = match &self.settings {
                    Some(path) => osd::save_on(path, on),
                    None => Err("no settings folder".into()),
                };
                match saved {
                    Ok(()) => self.reload_settings(),
                    Err(e) => {
                        self.state.note = Some(format!("Couldn't save the setting: {e}."));
                    }
                }
            }
            Command::SetVoiceMix(on) => {
                if let Some(Response::VoiceMix { status }) = self.call(Request::VoiceMixSet { on })
                {
                    self.state.note = None;
                    self.state.voice_mix = status;
                }
            }
            Command::SetVoiceFx { channel, effect } => {
                let req = fx::select_request(channel.as_deref(), &effect);
                if let Some(Response::VoiceFx { status, .. }) = self.call(req) {
                    self.state.note = None;
                    fx::merge(&mut self.state.voice_fx, status, channel.as_deref());
                }
            }
            Command::OpenApp | Command::OpenMini => {
                let w = if c == Command::OpenApp {
                    Window::Main
                } else {
                    Window::Mini
                };
                if let Err(e) = instance::open(w) {
                    self.state.note = Some(format!("Couldn't open the window: {e}."));
                }
            }
            Command::ApplyProfile { device, name } => {
                if self.controllable(&device).is_none() {
                    return true;
                }
                let req = Request::ApplyProfile {
                    device: device.clone(),
                    name: name.clone(),
                };
                if let Some(Response::Applied { skipped, .. }) = self.call(req) {
                    self.state
                        .local_profile
                        .insert(device.clone(), (name.clone(), !skipped.is_empty()));
                    self.state.note = (!skipped.is_empty()).then(|| {
                        format!(
                            "{} settings in \"{name}\" were skipped; the rest was applied.",
                            skipped.len()
                        )
                    });
                    self.load_state(&device);
                }
            }
            Command::SetMute { device, on } => {
                let id = self.controllable(&device).and_then(|d| {
                    mute_param(d, self.state.params_of(&device))
                        .filter(|p| can_change(p))
                        .map(|p| p.id.clone())
                });
                if let Some(id) = id {
                    self.set(&device, id, Value::Bool(on));
                }
            }
            Command::Gain { device, delta } => self.gain(&device, delta),
            Command::PauseRecording => self.studio(Request::StudioPause {
                by: StudioCaller::User,
                reason: None,
            }),
            Command::ResumeRecording => self.studio(Request::StudioResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 0.0,
                by: StudioCaller::User,
                confirm_token: None,
            }),
            Command::StopRecording => self.studio(Request::StudioStop {
                by: StudioCaller::User,
            }),
            Command::AddMarker => self.studio(Request::StudioRecordMarker {
                label: None,
                kind: StudioMarkerKind::User,
                by: StudioCaller::User,
            }),
            Command::ScrollGain(delta) => {
                if let Some(device) = self.state.selected.clone() {
                    self.gain(&device, delta);
                }
            }
            Command::Choose {
                device,
                param,
                choice,
            } => {
                // Only an option the menu offered: a choice parameter of this product that the
                // sentinel allows, with that many options.
                let ok = self.controllable(&device).is_some_and(|d| {
                    menu_choices(d, self.state.params_of(&device))
                        .iter()
                        .any(|p| {
                            p.id == param && can_change(p) && usize::from(choice) < p.choices.len()
                        })
                });
                if ok {
                    self.set(&device, param, Value::Choice(choice));
                }
            }
        }
        true
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::DeviceAdded { device } => {
                let id = device.id.clone();
                self.upsert(device.clone());
                // Said now, while the icon may still be hidden. The transmitters connect right
                // after their receiver: no message about them for a while.
                if let Some(mic) = self.microphone(&device) {
                    self.feed(Input::DeviceAdded(mic));
                }
                self.reselect();
                self.load_state(&id);
                self.voice_fx_refresh();
            }
            Event::DeviceRemoved { id } => {
                self.feed(Input::DeviceRemoved(id.clone()));
                self.state.devices.retain(|d| d.id != id);
                self.state.params.remove(&id);
                self.reselect();
                self.voice_fx_refresh();
            }
            Event::ParamChanged {
                device,
                param,
                value,
            } => {
                if let Some(p) = self
                    .state
                    .params
                    .get_mut(&device)
                    .and_then(|ps| ps.iter_mut().find(|p| p.id == param))
                {
                    p.value = Some(value);
                    p.absent = None;
                }
                self.observe(&device, &param, Seen::Present, false);
            }
            Event::ParamAbsent {
                device,
                param,
                reason,
            } => {
                if let Some(p) = self
                    .state
                    .params
                    .get_mut(&device)
                    .and_then(|ps| ps.iter_mut().find(|p| p.id == param))
                {
                    p.value = None;
                    p.absent = Some(reason.clone());
                }
                self.observe(&device, &param, Seen::Absent(reason), false);
            }
            Event::AllowedChanged { device } | Event::DeviceChanged { device } => {
                let id = device.id.clone();
                let was = self.controllable(&id).is_some();
                self.upsert(device);
                self.reselect();
                if was != self.controllable(&id).is_some() || !self.state.params.contains_key(&id) {
                    self.load_state(&id);
                }
            }
            Event::ProfilesChanged => {
                if let Some(Response::Profiles { profiles }) = self.call(Request::Profiles) {
                    self.state.profiles = profiles;
                }
            }
            Event::StudioTransportChanged { status } => self.state.studio = *status,
            Event::StudioPendingChanged { pending } => self.state.studio.pending = pending,
            Event::StudioPendingResolved { pending } => {
                self.state.studio.pending.retain(|p| p.id != pending.id);
            }
            Event::VoiceMixChanged { status } => self.state.voice_mix = status,
            // A fault comes as a change too, with the fault in it.
            Event::VoiceFxChanged { status, .. } if self.voice_fx() => {
                self.state.voice_fx = status;
            }
            Event::VoiceFxEffectsChanged { effects } if self.voice_fx() => {
                self.state.voice_fx_effects = effects;
            }
            // The tray shows no audio yet (D17).
            Event::AudioChanged { .. } | Event::Meter { .. } => {}
            _ => {}
        }
    }

    /// Handles one message. False when the tray should quit.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Cmd(c) => {
                if !self.command(c) {
                    return false;
                }
            }
            Msg::Event(g, ev) if g == self.generation && self.client.is_some() => {
                self.event(ev);
                self.check_conflicts();
            }
            Msg::Event(..) => return true,
            Msg::SettingsChanged => self.reload_settings(),
            Msg::UpdateChecked => {
                self.state.update = self.updates.reload();
                // Still due (the time could not be written): not again at once.
                let later = Instant::now() + Duration::from_secs(3600);
                self.updates.next = self.updates.next.map(|n| n.max(later));
            }
            Msg::Lost(g) if g == self.generation && self.client.is_some() => {
                self.down();
                // The service may be back already (a restart); otherwise the socket watch wakes
                // us when it is.
                let _ = connect_soon(|| self.connect());
            }
            Msg::Lost(_) => return true,
            Msg::SocketAppeared => {
                if self.client.is_some() {
                    return true;
                }
                let _ = connect_soon(|| self.connect());
            }
        }
        self.push();
        true
    }
}

fn watch_socket(tx: Sender<Msg>) -> io::Result<()> {
    let mut watch = SocketWatch::standard()?;
    std::thread::Builder::new()
        .name("nv-tray-watch".into())
        .spawn(move || {
            while watch.wait().is_ok() {
                if tx.send(Msg::SocketAppeared).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Wakes the tray when the settings file is written. The thread sleeps in a blocking read; it
/// wakes only when something happens in the settings folder, so it costs nothing at rest.
fn watch_settings(tx: Sender<Msg>, path: &std::path::Path) -> io::Result<()> {
    use inotify::{Inotify, WatchMask};
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no folder"))?;
    // The folder may not exist yet on a first start.
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map(std::ffi::OsStr::to_os_string);
    let mut inotify = Inotify::init()?;
    // The file is written to a temporary one and renamed (MOVED_TO); an editor may write in place.
    inotify.watches().add(
        dir,
        WatchMask::MOVED_TO | WatchMask::CLOSE_WRITE | WatchMask::CREATE | WatchMask::DELETE,
    )?;
    std::thread::Builder::new()
        .name("nv-tray-settings".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(events) = inotify.read_events_blocking(&mut buf) {
                let mine = events
                    .into_iter()
                    .any(|e| e.name.map(std::ffi::OsStr::to_os_string) == name);
                if mine && tx.send(Msg::SettingsChanged).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Runs the tray, hidden until a known product is connected, until "Quit tray".
pub fn run() -> ExitCode {
    let Some(_held) = instance::hold(Window::Tray) else {
        eprintln!("The Norse Voice tray is already running.");
        return ExitCode::SUCCESS;
    };
    let (tx, rx) = mpsc::channel();
    // Watch before the first connect, so a service that starts in between is not missed.
    if let Err(e) = watch_socket(tx.clone()) {
        eprintln!(
            "norse-voice: can't watch for the service ({e}); the tray will not notice when it \
             starts. Check that XDG_RUNTIME_DIR is set."
        );
    }
    let settings = osd::settings_path();
    // Watch before the first read, so a change in between is not missed.
    if let Some(path) = &settings
        && let Err(e) = watch_settings(tx.clone(), path)
    {
        eprintln!("norse-voice: can't watch {}: {e}", path.display());
    }
    let mut c = Controller {
        tx,
        icon: None,
        client: None,
        events_stop: None,
        generation: 0,
        state: TrayState::default(),
        icon_failed: false,
        started: Instant::now(),
        osd: Osd::default(),
        notifier: Notifier::default(),
        settings,
        osd_failed: false,
        kept_noticed: HashSet::new(),
        clickable: osd::Clickable::default(),
        updates: DailyCheck::new(),
    };
    {
        // A click on a conflict message opens the window. The thread sleeps in the bus read.
        let clickable = c.clickable.clone();
        let tx = c.tx.clone();
        let _ = std::thread::Builder::new()
            .name("nv-tray-clicks".into())
            .spawn(move || {
                let open = || {
                    let _ = tx.send(Msg::Cmd(Command::OpenApp));
                };
                if let Err(e) = osd::listen_for_clicks(clickable, open) {
                    eprintln!("norse-voice: clicks on messages will not open the window ({e}).");
                }
            });
    }
    c.reload_settings();
    let _ = c.connect();
    c.push();
    loop {
        // Sleeps until something happens. Only while such a message waits (a dropout being
        // debounced, or one held back by the 10 s limit) it wakes at that one deadline, and once a
        // day for the update check when the person said yes to it.
        let msg = match c.timeout() {
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
            Some(t) => match rx.recv_timeout(t) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        match msg {
            Some(m) => {
                if !c.handle(m) {
                    break;
                }
            }
            None => {
                c.feed(Input::Tick);
                c.updates.run_if_due(&c.tx);
            }
        }
    }
    c.state = TrayState::default();
    c.push();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::fixtures::{device, params};
    use nv_core::DeviceModel;
    use nv_drivers::models::{PODMIC_USB, WIRELESS_MICRO};

    fn profile(name: &str, device: &str) -> ProfileSummary {
        ProfileSummary {
            name: name.into(),
            device: device.into(),
            default: false,
        }
    }

    fn state_with(models: &[&DeviceModel]) -> TrayState {
        let mut s = TrayState {
            connected: true,
            profiles: vec![
                profile("Podcast voice", "podmic-usb"),
                profile("Interview", "wireless-micro"),
                profile("Flat", "podmic-usb"),
            ],
            ..TrayState::default()
        };
        for m in models {
            let d = device(m);
            s.params.insert(d.id.clone(), params(m));
            s.devices.push(d);
        }
        s.selected = model::first_device(&s.devices);
        s
    }

    fn podmic_state() -> TrayState {
        state_with(&[&PODMIC_USB])
    }

    fn labels(m: &[Entry]) -> Vec<String> {
        m.iter()
            .filter_map(|e| match e {
                Entry::Label(l)
                | Entry::Item { label: l, .. }
                | Entry::Check { label: l, .. }
                | Entry::Sub { label: l, .. } => Some(l.clone()),
                _ => None,
            })
            .collect()
    }

    fn set(s: &mut TrayState, id: &str, v: Value) {
        let dev = s.selected.clone().unwrap();
        s.params
            .get_mut(&dev)
            .unwrap()
            .iter_mut()
            .find(|p| p.id == id)
            .unwrap()
            .value = Some(v);
    }

    fn sub<'a>(m: &'a [Entry], starts: &str) -> &'a [Entry] {
        m.iter()
            .find_map(|e| match e {
                Entry::Sub { label, entries } if label.starts_with(starts) => {
                    Some(entries.as_slice())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no submenu {starts}: {:?}", labels(m)))
    }

    fn nt_in_conflict(on: bool) -> TrayState {
        let mut s = state_with(&[&nv_drivers::models::NT_USB_PLUS]);
        s.devices[0].kept = Some(nv_ipc::KeptStatus {
            state: if on {
                KeptState::Conflict
            } else {
                KeptState::Adopted
            },
            differences: Vec::new(),
            message: String::new(),
        });
        s
    }

    #[test]
    fn a_new_version_is_one_line_that_only_opens_the_window() {
        let mut s = TrayState {
            connected: true,
            ..TrayState::default()
        };
        let lines = |s: &TrayState| {
            let new = |e: &Entry| {
                matches!(e, Entry::Item { label, command, .. }
                if label.starts_with("Version 26.12.2-alpha") && *command == Command::OpenApp)
            };
            menu_model(s).iter().filter(|e| new(e)).count()
        };
        assert_eq!(lines(&s), 0);
        s.update = Some("26.12.2-alpha".into());
        assert_eq!(lines(&s), 1);
    }

    #[test]
    fn the_daily_check_wakes_the_tray_only_after_a_yes() {
        let tmp = crate::watch::testdir::TempDir::new("daily");
        let mut d = DailyCheck {
            cfg: nv_update::Config::standard(),
            prefs: nv_update::prefs::Prefs {
                settings: Some(tmp.path().join("app.toml")),
                state: Some(tmp.path().join("updates.toml")),
            },
            next: None,
        };
        assert_eq!((d.reload(), d.timeout()), (None, None), "not answered");
        d.prefs.set_auto(true).unwrap();
        d.reload();
        let t = d.timeout().unwrap();
        assert!(t <= FIRST_CHECK && t > FIRST_CHECK / 2);
        // Checked an hour ago by the window, which found something.
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let at = hour_ago
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            tmp.path().join("updates.toml"),
            format!("last_check = {at}\nlatest = \"99.1.1-alpha\"\n"),
        )
        .unwrap();
        assert_eq!(d.reload().as_deref(), Some("99.1.1-alpha"));
        assert!(d.timeout().unwrap() > Duration::from_secs(22 * 3600));
        d.prefs.set_auto(false).unwrap();
        d.reload();
        assert_eq!(d.timeout(), None);
    }

    #[test]
    fn a_settings_conflict_puts_a_way_to_choose_in_the_menu() {
        let item = "Settings not applied. Choose in Voice…".to_owned();
        let m = menu_model(&nt_in_conflict(true));
        assert!(labels(&m).contains(&item), "{:?}", labels(&m));
        assert!(m.iter().any(|e| matches!(e,
            Entry::Item { label, command: Command::OpenApp, enabled: true } if *label == item)));
        assert!(!labels(&menu_model(&nt_in_conflict(false))).contains(&item));
    }

    #[test]
    fn a_settings_conflict_is_said_once_and_again_after_a_new_one() {
        let mut noticed = HashSet::new();
        let s = nt_in_conflict(true);
        let id = s.devices[0].id.clone();
        assert_eq!(new_conflicts(&s.devices, &mut noticed), vec![id.clone()]);
        assert!(
            new_conflicts(&s.devices, &mut noticed).is_empty(),
            "said once"
        );
        // Chosen: forgotten, so the next conflict is said again.
        assert!(new_conflicts(&nt_in_conflict(false).devices, &mut noticed).is_empty());
        assert_eq!(new_conflicts(&s.devices, &mut noticed), vec![id.clone()]);
        // Unplugged: forgotten too.
        assert!(new_conflicts(&[], &mut noticed).is_empty());
        assert_eq!(new_conflicts(&s.devices, &mut noticed), vec![id]);
    }

    #[test]
    fn the_conflict_message_says_what_happened_and_what_to_do() {
        let (title, body) = osd::conflict_message("NT-USB+");
        assert_eq!(title, "NT-USB+: your settings were not applied");
        assert!(body.contains("RØDE Central") && body.contains("changed nothing"));
        assert!(body.contains("Open Voice"));
    }

    #[test]
    fn hidden_until_a_known_product_is_connected() {
        assert!(!TrayState::default().visible(), "service down: hidden");
        let mut s = podmic_state();
        assert!(s.visible());
        s.devices.clear();
        assert!(!s.visible(), "nothing connected: hidden");
        let mut unknown = device(&PODMIC_USB);
        unknown.model = "some-other-rode".into();
        s.devices.push(unknown);
        assert!(!s.visible(), "a product we do not know: hidden");
        let mut needs = device(&WIRELESS_MICRO);
        needs.controllable = false;
        needs.blocker = Some(Blocker::NeedsAccess);
        s.devices.push(needs);
        assert!(
            s.visible(),
            "a known product that needs access: shown, with the way to it"
        );
        let m = menu_model(&s);
        assert!(labels(&m).contains(&"Needs access: open Voice to set it up".to_owned()));
        assert!(m.contains(&Entry::Item {
            label: "Set up access…".into(),
            enabled: true,
            command: Command::OpenApp,
        }));
    }

    #[test]
    fn not_running_offers_to_open_the_app() {
        let m = menu_model(&TrayState::default());
        assert!(matches!(&m[0], Entry::Label(t) if t.contains("not running")));
        assert!(labels(&m).contains(&"Open Voice".to_owned()));
        assert!(
            !labels(&m).iter().any(|l| l.contains("systemctl")),
            "no terminal"
        );
    }

    #[test]
    fn a_podmic_gets_status_mute_gain_and_its_own_profiles() {
        let mut s = podmic_state();
        set(&mut s, "input.gain", Value::Number(46.0));
        set(&mut s, "input.mute", Value::Bool(true));
        let id = s.selected.clone().unwrap();
        let m = menu_model(&s);
        let l = labels(&m);
        assert_eq!(l[0], "PodMic USB");
        assert_eq!(l[1], "No profile, Gain 46 dB, Muted");
        assert!(m.contains(&Entry::Check {
            label: "Mute".into(),
            checked: true,
            enabled: true,
            command: Command::SetMute {
                device: id.clone(),
                on: false
            },
        }));
        assert!(m.contains(&Entry::Item {
            label: "Gain +3 dB".into(),
            enabled: true,
            command: Command::Gain {
                device: id.clone(),
                delta: 3.0
            },
        }));
        let names: Vec<String> = m
            .iter()
            .find_map(|e| match e {
                Entry::Radio { options, .. } => {
                    Some(options.iter().map(|(n, _)| n.clone()).collect())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            names,
            ["Podcast voice", "Flat"],
            "only this model's profiles"
        );
        assert!(l.contains(&"Mini window".to_owned()));
        assert!(
            !l.iter()
                .any(|l| l.starts_with("Noise") || l.starts_with("Channels"))
        );
        assert_eq!(l.last().unwrap(), "Quit tray");
        assert!(s.muted());
    }

    #[test]
    fn a_wireless_micro_gets_only_what_it_has() {
        let s = state_with(&[&WIRELESS_MICRO]);
        let id = s.selected.clone().unwrap();
        let m = menu_model(&s);
        let l = labels(&m);
        assert_eq!(l[0], "Wireless Micro");
        // No mute, no dB steps, no mini window: the receiver has none of them.
        assert!(!l.contains(&"Mute".to_owned()));
        assert!(
            !l.iter()
                .any(|l| l.starts_with("Gain") || l == "Mini window")
        );
        // The message when a microphone or transmitter connects. On, it is checked, and a click
        // turns it off.
        let on = TrayState {
            transmitter_messages: true,
            ..s.clone()
        };
        let check = menu_model(&on)
            .into_iter()
            .find_map(|e| match e {
                Entry::Check {
                    label,
                    checked,
                    command,
                    ..
                } if label == MESSAGE_ITEM => Some((checked, command)),
                _ => None,
            })
            .expect("a Wireless Micro has the message switch");
        assert_eq!(check, (true, Command::SetTransmitterMessages(false)));
        // The Norse Voice Mix switch is always there; on, it says the microphone is in use.
        let vm = |s: &TrayState| {
            menu_model(s).into_iter().find_map(|e| match e {
                Entry::Check {
                    label,
                    checked,
                    command,
                    ..
                } if label == "Make the mix available to other programs" => {
                    Some((checked, command))
                }
                _ => None,
            })
        };
        assert_eq!(vm(&s), Some((false, Command::SetVoiceMix(true))));
        let mix_on = TrayState {
            voice_mix: VoiceMixStatus {
                on: true,
                active: true,
                ..VoiceMixStatus::default()
            },
            ..s.clone()
        };
        assert_eq!(vm(&mix_on), Some((true, Command::SetVoiceMix(false))));
        assert!(
            labels(&menu_model(&mix_on))
                .iter()
                .any(|l| l.contains("the microphone is in use"))
        );
        // So has a microphone without transmitters (D17.62), also one that cannot be controlled.
        // Without any there is no switch.
        let has_switch = |s: &TrayState| labels(&menu_model(s)).contains(&MESSAGE_ITEM.to_owned());
        let mut pod = podmic_state();
        assert!(has_switch(&pod));
        pod.devices[0].controllable = false;
        assert!(has_switch(&pod));
        pod.devices.clear();
        assert!(!has_switch(&pod));
        // Its own settings, each a choice of the options the product has.
        let choices: Vec<&ParamState> = s
            .params_of(&id)
            .iter()
            .filter(|p| p.kind == ParamKind::Choice)
            .collect();
        assert_eq!(
            choices.len(),
            4,
            "output level, routing, noise TX1, noise TX2"
        );
        for p in choices {
            let entries = sub(&m, &format!("{}:", p.label));
            let Entry::Radio { options, selected } = &entries[0] else {
                panic!("{:?}", entries);
            };
            let names: Vec<&str> = options.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(
                names,
                p.choices.iter().map(String::as_str).collect::<Vec<_>>()
            );
            assert!(selected.is_some());
            assert_eq!(
                options[1].1,
                Command::Choose {
                    device: id.clone(),
                    param: p.id.clone(),
                    choice: 1
                }
            );
        }
        let names: Vec<&str> = m
            .iter()
            .find_map(|e| match e {
                Entry::Radio { options, .. } => {
                    Some(options.iter().map(|(n, _)| n.as_str()).collect())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(names, ["Interview"], "only its own profiles");
        assert!(l[1].starts_with("No profile, "), "{}", l[1]);
    }

    #[test]
    fn a_setting_the_sentinel_holds_back_is_not_in_the_menu() {
        let mut s = state_with(&[&WIRELESS_MICRO]);
        s.devices[0]
            .allowed
            .retain(|c| *c != Capability::NoiseReduction);
        let l = labels(&menu_model(&s));
        assert!(!l.iter().any(|l| l.contains("oise")), "{l:?}");
        // Read-only: shown, but nothing to pick.
        let mut s = state_with(&[&WIRELESS_MICRO]);
        let id = s.selected.clone().unwrap();
        s.params
            .get_mut(&id)
            .unwrap()
            .iter_mut()
            .for_each(|p| p.writable = false);
        let m = menu_model(&s);
        assert!(!m.iter().any(|e| matches!(e, Entry::Sub { entries, .. } if entries.iter().any(|e| matches!(e, Entry::Radio { options, .. } if options.iter().any(|(_, c)| matches!(c, Command::Choose { .. })))))));
    }

    #[test]
    fn a_transmitter_in_its_case_says_so_instead_of_offering_choices() {
        let mut s = state_with(&[&WIRELESS_MICRO]);
        let id = s.selected.clone().unwrap();
        let p = s
            .params
            .get_mut(&id)
            .unwrap()
            .iter_mut()
            .find(|p| p.id == "tx2.noise")
            .unwrap();
        p.value = None;
        p.absent = Some("transmitter 2 is not connected (in its case or out of range)".into());
        let label = p.label.clone();
        let m = menu_model(&s);
        let entries = sub(&m, &format!("{label}: Not available"));
        assert_eq!(
            entries,
            [Entry::Label(
                "Transmitter 2 is not connected (in its case or out of range)".into()
            )]
        );
    }

    #[test]
    fn both_products_get_one_submenu_each() {
        let s = state_with(&[&PODMIC_USB, &WIRELESS_MICRO]);
        let m = menu_model(&s);
        let pod = sub(&m, "PodMic USB");
        let wm = sub(&m, "Wireless Micro");
        assert!(
            pod.iter()
                .any(|e| matches!(e, Entry::Check { label, .. } if label == "Mute"))
        );
        assert!(!wm.iter().any(|e| matches!(e, Entry::Check { .. })));
        assert!(labels(wm).iter().any(|l| l.starts_with("Noise")));
        assert!(
            labels(&m).contains(&"Mini window".to_owned()),
            "the PodMic has one"
        );
        assert_eq!(tooltip_text(&s).lines().count(), 2);
    }

    #[test]
    fn the_service_profile_is_checked_and_edited_shows() {
        let mut s = podmic_state();
        s.devices[0].profile = Some("Flat".into());
        s.devices[0].edited = true;
        let m = menu_model(&s);
        assert!(m.iter().any(|e| matches!(
            e,
            Entry::Radio {
                selected: Some(1),
                ..
            }
        )));
        assert!(labels(&m)[1].starts_with("Flat (edited)"));
        s.local_profile
            .insert(s.devices[0].id.clone(), ("Podcast voice".into(), false));
        let d = s.devices[0].clone();
        assert_eq!(s.profile(&d), (Some("Flat".into()), true));
        s.devices[0].profile = None;
        let d = s.devices[0].clone();
        assert_eq!(s.profile(&d), (Some("Podcast voice".into()), false));
    }

    #[test]
    fn gain_items_respect_the_range_and_writability() {
        let mut s = podmic_state();
        let id = s.selected.clone().unwrap();
        set(&mut s, "input.gain", Value::Number(63.0));
        let m = menu_model(&s);
        assert!(m.contains(&Entry::Item {
            label: "Gain +3 dB".into(),
            enabled: false,
            command: Command::Gain {
                device: id.clone(),
                delta: 3.0
            },
        }));
        s.params
            .get_mut(&id)
            .unwrap()
            .iter_mut()
            .for_each(|p| p.writable = false);
        let m = menu_model(&s);
        assert!(
            m.iter()
                .filter(|e| matches!(
                    e,
                    Entry::Item {
                        command: Command::Gain { .. },
                        ..
                    } | Entry::Check { .. }
                ) && !is_general(e))
                .all(|e| matches!(
                    e,
                    Entry::Item { enabled: false, .. } | Entry::Check { enabled: false, .. }
                ))
        );
    }

    /// The switches that are there whatever the microphone: Norse Voice Mix and the messages.
    fn is_general(e: &Entry) -> bool {
        matches!(e, Entry::Check { label, .. }
            if label == "Make the mix available to other programs" || label == MESSAGE_ITEM)
    }

    #[test]
    fn no_device_and_unknown_firmware() {
        let mut s = podmic_state();
        s.devices.clear();
        s.selected = None;
        assert_eq!(
            labels(&menu_model(&s))[0],
            "No supported microphone connected"
        );
        let mut s = state_with(&[&WIRELESS_MICRO]);
        s.devices[0].controllable = false;
        s.devices[0].blocker = Some(Blocker::FirmwareNotVerified);
        s.devices[0].firmware = Some("2.4.0".into());
        s.params.clear();
        let m = menu_model(&s);
        assert_eq!(
            labels(&m)[1],
            "Firmware 2.4.0 is not tested yet; left alone"
        );
        assert!(!m.iter().any(|e| matches!(
            e,
            Entry::Check { .. } | Entry::Radio { .. } | Entry::Sub { .. }
        ) && !is_general(e)));
    }

    #[test]
    fn scrolling_up_is_louder() {
        assert_eq!(scroll_delta(-1), Some(1.0));
        assert_eq!(scroll_delta(-120), Some(1.0));
        assert_eq!(scroll_delta(1), Some(-1.0));
        assert_eq!(scroll_delta(0), None);
    }

    #[test]
    fn tooltips_are_escaped() {
        assert_eq!(escape("a <b> & c"), "a &lt;b&gt; &amp; c");
    }

    // ---- voice effects (D17.56, D17.57) ----

    fn fx_state(models: &[&DeviceModel], channels: &[(&str, &str)]) -> TrayState {
        let mut s = state_with(models);
        s.voice_fx.available = true;
        s.voice_fx.channels = channels
            .iter()
            .map(|(id, label)| VoiceFxChannel {
                channel: (*id).into(),
                label: (*label).into(),
                ..VoiceFxChannel::default()
            })
            .collect();
        s.voice_fx_effects = [
            ("deeper", "Deeper", true),
            ("robot", "Robot", true),
            ("night-caller", "Night caller", false),
        ]
        .map(|(id, name, builtin)| VoiceFxEffectInfo {
            id: id.into(),
            name: name.into(),
            builtin,
            ..VoiceFxEffectInfo::default()
        })
        .to_vec();
        s
    }

    fn fx_menu(s: &TrayState) -> (String, Vec<Entry>) {
        menu_model(s)
            .into_iter()
            .find_map(|e| match e {
                Entry::Sub { label, entries } if label.starts_with("Voice effect:") => {
                    Some((label, entries))
                }
                _ => None,
            })
            .expect("a Voice effect submenu")
    }

    fn radio(m: &[Entry]) -> (Vec<(String, Command)>, Option<usize>) {
        m.iter()
            .find_map(|e| match e {
                Entry::Radio { options, selected } => Some((options.clone(), *selected)),
                _ => None,
            })
            .expect("a radio list")
    }

    fn to(channel: Option<&str>, effect: &str) -> Command {
        Command::SetVoiceFx {
            channel: channel.map(str::to_owned),
            effect: effect.into(),
        }
    }

    #[test]
    fn one_microphone_gets_its_effects_right_under_voice_effect() {
        let mut s = fx_state(&[&PODMIC_USB], &[("pod", "PodMic USB")]);
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Off");
        let (options, selected) = radio(&m);
        let names: Vec<&str> = options.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Off", "Deeper", "Robot", "Night caller"]);
        assert_eq!(selected, Some(0));
        assert_eq!(options[2].1, to(Some("pod"), "robot"));
        assert_eq!(options[0].1, to(Some("pod"), "off"));
        assert_eq!(m.len(), 1, "nothing is remembered yet");
        // On: ticked, in the label and in the tooltip.
        s.voice_fx.channels[0].on = true;
        s.voice_fx.channels[0].effect = Some("robot".into());
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Robot");
        assert_eq!(radio(&m).1, Some(2));
        assert!(tooltip_text(&s).contains("Voice effect on PodMic USB: Robot"));
        // A saved effect is ticked by its own name, and values of one's own get their own line.
        s.voice_fx.channels[0].effect = Some("custom".into());
        s.voice_fx.channels[0].custom = Some("night-caller".into());
        assert_eq!(fx_menu(&s).0, "Voice effect: Night caller");
        assert_eq!(radio(&fx_menu(&s).1).1, Some(3));
        s.voice_fx.channels[0].custom = None;
        let (options, selected) = radio(&fx_menu(&s).1);
        assert_eq!(selected, Some(4));
        assert_eq!(options[4].0, "Custom");
    }

    #[test]
    fn a_remembered_effect_is_one_click_away_after_a_restart() {
        let mut s = fx_state(&[&PODMIC_USB], &[("pod", "PodMic USB")]);
        s.voice_fx.channels[0].effect = Some("deeper".into());
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Off");
        assert_eq!(
            m[0],
            Entry::Item {
                label: "Turn on Deeper again".into(),
                enabled: true,
                command: to(Some("pod"), "deeper"),
            }
        );
        assert_eq!(radio(&m).1, Some(0), "Off is ticked");
        assert!(!tooltip_text(&s).contains("Voice effect"));
    }

    #[test]
    fn a_failed_effect_is_said_and_nothing_is_ticked() {
        let mut s = fx_state(&[&PODMIC_USB], &[("pod", "PodMic USB")]);
        let c = &mut s.voice_fx.channels[0];
        c.effect = Some("robot".into());
        c.fault = Some(nv_ipc::VoiceFxFault {
            reason: "NaN".into(),
            muted: true,
            message: "Voice effect stopped.".into(),
        });
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Stopped, channel muted");
        assert!(labels(&m)[0].contains("the channel is muted"));
        assert_eq!(radio(&m).1, None, "so Off takes a click");
        assert!(tooltip_text(&s).contains("Stopped, channel muted"));
        // Switched off after repeated failures: only Off is left.
        s.voice_fx.available = false;
        let (_, m) = fx_menu(&s);
        assert!(labels(&m)[0].contains("open Voice"));
        assert_eq!(radio(&m).0.len(), 1);
        assert!(
            m.iter()
                .any(|e| matches!(e, Entry::Item { enabled: false, .. }))
        );
    }

    #[test]
    fn several_microphones_get_a_submenu_each_and_all_off() {
        let mut s = fx_state(
            &[&PODMIC_USB, &WIRELESS_MICRO],
            &[("pod", "PodMic USB"), ("wm/tx1", "TX1"), ("wm/tx2", "TX2")],
        );
        s.devices[1].id = "wm".into();
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Off");
        assert_eq!(
            m[0],
            Entry::Item {
                label: "All effects off".into(),
                enabled: false,
                command: to(None, "off"),
            }
        );
        assert_eq!(
            labels(&m)[1..],
            [
                "PodMic USB: Off",
                "Wireless Micro TX1: Off",
                "Wireless Micro TX2: Off"
            ]
        );
        s.voice_fx.channels[1].on = true;
        s.voice_fx.channels[1].effect = Some("robot".into());
        let (label, m) = fx_menu(&s);
        assert_eq!(label, "Voice effect: Robot (Wireless Micro TX1)");
        assert!(matches!(&m[0], Entry::Item { enabled: true, .. }));
        assert_eq!(radio(sub(&m, "Wireless Micro TX1: Robot")).1, Some(2));
        s.voice_fx.channels[0].on = true;
        s.voice_fx.channels[0].effect = Some("deeper".into());
        assert_eq!(fx_menu(&s).0, "Voice effect: On for 2 microphones");
    }

    #[test]
    fn no_submenu_without_a_microphone_or_with_an_older_service() {
        let has = |s: &TrayState| {
            labels(&menu_model(s))
                .iter()
                .any(|l| l.starts_with("Voice effect"))
        };
        assert!(!has(&fx_state(&[&PODMIC_USB], &[])));
        let mut old = fx_state(&[&PODMIC_USB], &[("pod", "PodMic USB")]);
        assert!(has(&old));
        old.voice_fx_effects.clear();
        assert!(!has(&old));
    }

    // ---- the Recording studio (research 05, 4.3; D17.29) ----

    fn studio_state(state: StudioTransportState) -> TrayState {
        let mut s = podmic_state();
        s.studio.state = state;
        s.studio.take_name = Some("Episode 13".into());
        s
    }

    fn commands(m: &[Entry]) -> Vec<Command> {
        m.iter()
            .filter_map(|e| match e {
                Entry::Item { command, .. } => Some(command.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn resume_is_offered_only_while_paused_and_pause_only_while_recording() {
        for (state, line) in [
            (
                StudioTransportState::Recording,
                Some("Recording: Episode 13"),
            ),
            (StudioTransportState::Paused, Some("Paused: Episode 13")),
            (StudioTransportState::Stopped, None),
            (StudioTransportState::Idle, None),
        ] {
            let m = menu_model(&studio_state(state));
            let l = labels(&m);
            let c = commands(&m);
            let paused = state == StudioTransportState::Paused;
            let recording = state == StudioTransportState::Recording;
            assert_eq!(
                l.contains(&"Resume recording".to_owned()),
                paused,
                "{state:?}: {l:?}"
            );
            assert_eq!(c.contains(&Command::ResumeRecording), paused);
            assert_eq!(l.contains(&"Pause recording".to_owned()), recording);
            assert_eq!(
                l.contains(&"Stop recording".to_owned()),
                paused || recording
            );
            assert_eq!(c.contains(&Command::AddMarker), paused || recording);
            match line {
                Some(line) => assert_eq!(l[0], line, "{state:?}: the status line comes first"),
                None => assert!(!l.iter().any(|x| x.contains("Episode 13")), "{l:?}"),
            }
        }
    }

    #[test]
    fn recording_is_never_started_from_the_tray() {
        let mut s = studio_state(StudioTransportState::Stopped);
        s.studio.pending.push(nv_ipc::PendingConfirmation {
            id: "p1".into(),
            action: PendingAction::StartRecording {
                name: None,
                sources: Vec::new(),
                count_in_secs: None,
            },
            requested_by: StudioCaller::Agent,
            client: "mcp".into(),
            summary: "The assistant asks to start recording a new take.".into(),
            created_at: "2026-12-13T11:10:00".into(),
            expires_in_secs: Some(60),
            state: PendingState::Pending,
        });
        let m = menu_model(&s);
        let l = labels(&m);
        assert!(
            !l.iter()
                .any(|x| x.starts_with("Record") || x.starts_with("Start")),
            "{l:?}"
        );
        // The request only opens the window, where the person answers it.
        assert!(m.contains(&Entry::Item {
            label: "The assistant asks to record. Open Voice".into(),
            enabled: true,
            command: Command::OpenApp,
        }));
    }

    #[test]
    fn who_paused_is_in_the_status_line_and_the_tooltip() {
        let mut s = studio_state(StudioTransportState::Paused);
        s.studio.paused_by = Some(PauseOrigin::Assistant);
        assert_eq!(
            labels(&menu_model(&s))[0],
            "Paused (by the assistant): Episode 13"
        );
        s.studio.paused_by = Some(PauseOrigin::Auto);
        let tip = tooltip_text(&s);
        assert!(
            tip.starts_with("Paused (automatically): Episode 13\n"),
            "{tip}"
        );
    }

    /// A controller on a service made up of `answer`, on a socket of the test's own. Its messages
    /// are switched off, so nothing goes to a desktop.
    fn controller(
        dir: &crate::watch::testdir::TempDir,
        answer: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> Controller {
        use std::io::{BufRead, BufReader, Write};
        let socket = dir.path().join("s");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut out = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let reply = answer(&serde_json::from_str(&line).unwrap());
                writeln!(out, "{reply}").unwrap();
            }
        });
        let (tx, _) = mpsc::channel();
        let mut c = Controller {
            tx,
            icon: None,
            client: Some(Client::connect_to(&socket, "tray").unwrap()),
            events_stop: None,
            generation: 0,
            state: TrayState {
                connected: true,
                ..TrayState::default()
            },
            icon_failed: false,
            started: Instant::now(),
            osd: Osd::default(),
            notifier: Notifier::default(),
            settings: None,
            osd_failed: false,
            kept_noticed: HashSet::new(),
            clickable: osd::Clickable::default(),
            updates: DailyCheck {
                cfg: nv_update::Config::standard(),
                prefs: Default::default(),
                next: None,
            },
        };
        c.osd.set_enabled(false);
        c
    }

    /// D17.58: the tray follows the service's switch. Off (or an older service that says
    /// nothing): it asks nothing, no event changes that, and there is no submenu or tooltip line.
    #[test]
    fn without_the_switch_the_tray_knows_nothing_about_voice_effects() {
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        let s = fx_state(&[&PODMIC_USB], &[("mic", "PodMic USB")]);
        for (hello, on) in [
            (json!({"voice_fx": true}), true),
            (json!({"voice_fx": false}), false),
            (json!(null), false),
        ] {
            let dir = crate::watch::testdir::TempDir::new("tray-fx-switch");
            let asked: Arc<Mutex<Vec<String>>> = Arc::default();
            let (log, status, effects) = (
                asked.clone(),
                s.voice_fx.clone(),
                s.voice_fx_effects.clone(),
            );
            let mut c = controller(&dir, move |req| {
                let op = req["op"].as_str().unwrap().to_owned();
                let reply = match op.as_str() {
                    "hello" => {
                        let mut r = json!({"ok": "hello", "version": nv_ipc::VERSION});
                        if !hello.is_null() {
                            r["experimental"] = hello.clone();
                        }
                        r
                    }
                    "voice-fx-status" => serde_json::to_value(Response::VoiceFx {
                        status: status.clone(),
                        step_id: None,
                    })
                    .unwrap(),
                    "voice-fx-list" => serde_json::to_value(Response::VoiceFxEffects {
                        effects: effects.clone(),
                        params: Vec::new(),
                    })
                    .unwrap(),
                    _ => json!({"ok": "error", "message": "not part of this test"}),
                };
                log.lock().unwrap().push(op);
                reply
            });
            c.refresh();
            let mut running = s.voice_fx.clone();
            running.channels[0].on = true;
            running.channels[0].effect = Some("robot".into());
            c.event(Event::VoiceFxChanged {
                status: running,
                by: None,
                step_id: None,
            });
            c.event(Event::VoiceFxEffectsChanged {
                effects: s.voice_fx_effects.clone(),
            });
            let has = |starts: &str| {
                menu_model(&c.state)
                    .iter()
                    .any(|e| matches!(e, Entry::Sub { label, .. } if label.starts_with(starts)))
            };
            assert_eq!(has("Voice effect"), on);
            assert_eq!(tooltip_text(&c.state).contains("Voice effect"), on);
            let asked = asked.lock().unwrap();
            assert_eq!(asked.iter().any(|op| op.starts_with("voice-fx")), on);
            assert!(asked.iter().any(|op| op == "voice-mix-status"), "{asked:?}");
        }
    }

    #[test]
    fn an_open_take_shows_the_icon_even_without_a_known_product() {
        let mut s = TrayState {
            connected: true,
            ..TrayState::default()
        };
        assert!(!s.visible());
        s.studio.state = StudioTransportState::Recording;
        assert!(s.visible(), "Pause must be at hand (D17.20)");
        s.studio.state = StudioTransportState::Stopped;
        assert!(!s.visible());
    }

    #[test]
    fn the_icon_has_recording_and_paused_pictures_and_the_theme_icon_otherwise() {
        let mut st = StudioStatus::default();
        assert!(studio_icon(&st).is_none());
        for state in [
            StudioTransportState::Recording,
            StudioTransportState::Paused,
        ] {
            st.state = state;
            let icons = studio_icon(&st).expect("a picture");
            assert!(icons.iter().any(|i| i.width == 22 && i.height == 22));
            for i in icons {
                assert_eq!(i.data.len(), (i.width * i.height * 4) as usize);
                // ARGB: some pixels are opaque.
                assert!(i.data.chunks(4).any(|p| p[0] > 200), "{state:?} draws");
            }
        }
        // The recording dot is red, the pause bars amber.
        st.state = StudioTransportState::Recording;
        let red = studio_icon(&st).unwrap()[0]
            .data
            .chunks(4)
            .find(|p| p[0] == 255)
            .map(|p| (p[1], p[2], p[3]));
        assert_eq!(red, Some((0xFF, 0x4D, 0x5E)));
    }
}
