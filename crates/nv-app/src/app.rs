//! The window: header, device list, the device view (screen A), profiles (B), the waiting screens
//! (C), settings and the Recording studio (`crate::studio`).
//!
//! Drawing takes `&self` and collects [`Action`]s; they are carried out after the frame is drawn.
//! Nothing here asks for a repaint in a loop: the window wakes for input, for events from the
//! service (the event thread calls `request_repaint`), for one short wait while a dragged
//! slider has a value held back by the throttle, on the studio tab every [`LIVE_INTERVAL`] while
//! a take is open (D17.13), and for each meter reading while the microphone test is open.

use crate::access::{self, SetupError};
use crate::autostart;
use crate::backend::{Backend, BackendError, Incoming, Mode};
use crate::cards::{self, Badge, Card, RowKind, Section, ToneMode, grid};
use crate::illustration;
use crate::look::{self, Palette, RADIUS_CARD, RADIUS_SM};
use crate::model::{first_device, format_number, shown_profile};
use crate::polkit;
use crate::studio::{self, LIVE_INTERVAL, StudioAction, StudioView};
use crate::throttle::Throttle;
use crate::watch::ServiceWait;
use crate::widgets::{self, Problem, Range, Tone};
use eframe::egui::{
    self, Align, CornerRadius, Frame, Key, Layout, Margin, Modifiers, Panel, Rect, RichText, Role,
    ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use nv_core::{Capability, ParamKind, Value};
use nv_drivers::models;
use nv_ipc::{Blocker, DeviceSummary, Event, ParamState, ProfileSummary, Request, Response};
use nv_look::{Look, Pack};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

/// The pages of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// The device view.
    Device,
    /// The Recording studio (D17).
    Studio,
    // --- soundboard ---
    /// The Soundboard (D17.33).
    Soundboard,
    // --- live ---
    /// Live (D17.57): Norse Voice Mix, voice effects and the custom effect.
    Live,
    /// Profiles.
    Profiles,
    /// Look and about.
    Settings,
}

/// Something the user did, carried out after drawing.
#[derive(Clone, Debug, PartialEq)]
enum Action {
    SelectDevice(String),
    /// The switch for the message when a microphone or transmitter connects or disconnects.
    SetTransmitterMessages(bool),
    Tab(Tab),
    /// A value from a key press, click, switch or choice: sent at once.
    Set(String, Value),
    /// A slider moved during a drag: throttled.
    Drag(String, f32),
    /// A drag ended: the final value is always sent.
    Release(String, f32),
    ApplyProfile(String),
    SaveProfile(String),
    PickProfile(String),
    /// Make this profile the default for its model (`Some`), or clear the model's default.
    SetDefault(String, Option<String>),
    /// First step of deleting a profile: ask to confirm.
    AskDelete(String),
    /// The person confirmed: delete it.
    Delete(String),
    CancelDelete,
    SaveAsText(String),
    Reconnect,
    Dismiss,
    SetPack(Pack),
    SetOpacity(f32, bool),
    /// Open or close the rows behind a card's "More" line (key from [`more_key`]).
    More(String),
    /// Install the udev rule with the system's password dialog (D14).
    SetupAccess,
    /// Start an installed password helper (polkit agent), then install the rule.
    StartAgentAndSetup,
    /// Ask the service to look at the devices again.
    Rescan,
    /// The person's choice when a microphone that forgets its settings was changed elsewhere
    /// (D17.50): only ever from a button they pressed.
    ResolveSettings(String, nv_ipc::KeptChoice),
    /// Start the background service without a terminal.
    StartService,
    /// Turn the tray at login on or off.
    SetTrayAtLogin(bool),
    /// Something in the Recording studio.
    Studio(StudioAction),
    // --- models / processing ---
    Processing(crate::settings_processing::ProcessingAction),
    Models(crate::models_ui::ModelsAction),
    // --- live ---
    /// Something on the Live tab.
    Live(crate::live::LiveAction),
    // --- updates ---
    Updates(crate::updates::UpdatesAction),
}

/// Setting up access: running in a thread, or what the last try gave.
#[derive(Default)]
enum AccessSetup {
    #[default]
    Idle,
    Running(mpsc::Receiver<Result<(), SetupError>>),
    Failed(SetupError),
}

/// The Live tab's key (D17.57). Ctrl+1 to Ctrl+5 keep their tabs (D17.36), so Live, fourth in the
/// row, takes the next free number until `nv-keys` has an action for it.
pub(crate) const LIVE_KEY: &str = "Ctrl+6";

/// Room the header's profile picker, its label and Save need beside the tabs.
const HEADER_PICKER_WIDTH: f32 = 320.0;
/// Content width of the list of saved profiles.
const PROFILE_LIST_WIDTH: f32 = 248.0;
/// Content width of a profile's details, at most.
const PROFILE_DETAIL_WIDTH: f32 = 440.0;

/// Height of the top panel of the device view.
const HERO_HEIGHT: f32 = 152.0;
/// Below this width the top panel leaves out the drawing.
const HERO_ART_MIN_WIDTH: f32 = 620.0;

/// One line on a device card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    /// A parameter row (index into the parameters).
    Param(usize),
    /// The input level caption.
    Level,
    /// A short description, for a card that has nothing but its switch.
    Blurb,
}

/// The application.
pub struct NorseVoiceApp {
    backend: Box<dyn Backend>,
    ctx: egui::Context,
    /// Wakes the window when the service's socket appears (service mode, while it is down).
    service_wait: ServiceWait,
    look: Look,
    look_path: Option<PathBuf>,
    studio_config_path: Option<PathBuf>,
    pal: Palette,
    tab: Tab,
    /// Why the service cannot be reached (service mode only).
    service_down: Option<String>,
    devices: Vec<DeviceSummary>,
    selected: Option<String>,
    params: Vec<ParamState>,
    profiles: Vec<ProfileSummary>,
    /// The profile this window last applied or saved, per device id. Only a fallback: the
    /// service's [`DeviceSummary::profile`] wins (see [`shown_profile`]).
    current_profile: HashMap<String, String>,
    /// Devices this window changed since that profile was applied or saved (fallback, as above).
    edited: HashSet<String>,
    problem: Option<Problem>,
    status: Option<String>,
    throttles: HashMap<String, Throttle>,
    dragging: Option<String>,
    /// Writes sent and not yet answered (see `set_async`).
    sets: set_async::PendingSets,
    save_as: String,
    profile_pick: Option<String>,
    /// The profile waiting for "Delete" to be confirmed.
    confirm_delete: Option<String>,
    /// Cards opened with "More", by [`more_key`].
    expanded: HashSet<String>,
    access: AccessSetup,
    /// The session's password helper, as probed at start and after each setup (D14).
    password: polkit::Status,
    /// The tray at login, as probed at start (D15).
    tray: autostart::Status,
    /// The message when a microphone or transmitter connects or disconnects: the switch and whether a
    /// notification service is there (D17).
    messages: crate::osd::Prefs,
    // --- updates ---
    updates: crate::updates::Updates,
    /// The Recording studio: what the service said and what this window chose.
    studio: StudioView,
    // --- soundboard ---
    /// The Soundboard tab and its own window.
    soundboard: crate::soundboard::SoundboardView,
    /// Numbers the soundboard's requests the window does not wait for (a sound being made).
    soundboard_later_seq: u64,
    // --- models / processing ---
    models: crate::models_ui::ModelsUiState,
    processing: crate::settings_processing::ProcessingUiState,
    // --- live ---
    /// The Live tab: Norse Voice Mix (read from `studio.voice_mix`) and the voice effects.
    live: crate::live::LiveView,
}

impl NorseVoiceApp {
    /// A window on `backend`, with the look from `look_path`.
    pub fn new(
        ctx: &egui::Context,
        mut backend: Box<dyn Backend>,
        look_path: Option<PathBuf>,
    ) -> Self {
        // Waveform bins that come later wake the window (ytelse.md F2).
        backend.set_waker(ctx.clone());
        // The image loaders for the SVG icons and device illustrations.
        crate::icons::install(ctx);
        let look = look_path.as_deref().map(look::load).unwrap_or_default();
        look::apply(ctx, look.pack);
        let studio_config_path = look_path.as_ref().map(|p| p.with_file_name("config.toml"));
        // --- live --- `Ready` once the service answers for voice effects.
        let live = crate::live::LiveView::new(match backend.mode() {
            Mode::Demo => crate::live::fx::Availability::Demo,
            Mode::Service => crate::live::fx::Availability::NotConnected,
        });
        let mut studio = StudioView::default();
        if let Some(path) = studio_config_path.as_deref() {
            studio.apply_prefs(studio::state::load_studio_prefs(path));
        }
        let mut app = NorseVoiceApp {
            backend,
            ctx: ctx.clone(),
            service_wait: ServiceWait::default(),
            look,
            look_path,
            studio_config_path,
            pal: Palette::of(&look.pack.tokens()),
            tab: Tab::Device,
            service_down: None,
            devices: Vec::new(),
            selected: None,
            params: Vec::new(),
            profiles: Vec::new(),
            current_profile: HashMap::new(),
            edited: HashSet::new(),
            problem: None,
            status: None,
            throttles: HashMap::new(),
            dragging: None,
            sets: Default::default(),
            save_as: String::new(),
            profile_pick: None,
            confirm_delete: None,
            expanded: HashSet::new(),
            access: AccessSetup::Idle,
            password: polkit::Status::default(),
            tray: autostart::Status::default(),
            messages: crate::osd::Prefs::default(),
            updates: crate::updates::Updates::default(),
            studio,
            // --- soundboard ---
            soundboard: crate::soundboard::SoundboardView::default(),
            soundboard_later_seq: 0,
            // --- models / processing ---
            models: crate::models_ui::ModelsUiState::default(),
            processing: crate::settings_processing::ProcessingUiState::default(),
            // --- live ---
            live,
        };
        app.reconnect();
        app
    }

    /// What RustGuard found about the password helper at start.
    pub fn with_password_helper(mut self, status: polkit::Status) -> Self {
        self.password = status;
        self
    }

    /// What RustGuard found about the tray at start.
    pub fn with_tray(mut self, status: autostart::Status) -> Self {
        self.tray = status;
        self
    }

    /// The switch for the transmitter message, as read at start.
    pub fn with_messages(mut self, prefs: crate::osd::Prefs) -> Self {
        self.messages = prefs;
        self
    }

    /// The Updates card, the question about daily checks and the mark on the Settings tab.
    pub fn with_updates(mut self, updates: crate::updates::Updates) -> Self {
        self.updates = updates;
        self
    }

    /// The person's keys from `keys.toml`, read once at start (S4; the key editor saves changes).
    pub fn with_keys(mut self, store: Option<nv_keys::KeyStore>) -> Self {
        self.studio.keys = studio::keymap::Keys::load(store);
        self
    }

    /// Overrides the `config.toml` path used to load and save remembered studio heights.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_studio_config(mut self, path: Option<PathBuf>) -> Self {
        self.studio_config_path = path;
        if let Some(p) = self.studio_config_path.as_deref() {
            self.studio.apply_prefs(studio::state::load_studio_prefs(p));
        }
        self
    }

    // ---- talking to the backend -------------------------------------------------------------

    fn reconnect(&mut self) {
        match self.backend.connect() {
            Ok(()) => {
                self.service_down = None;
                self.switched_on(self.backend.experimental());
                self.refresh_all();
            }
            Err(e) => self.lost(&e),
        }
    }

    /// What the service has switched on (D17.58). Without voice effects there is no Live tab, and
    /// nothing about them is shown or read.
    fn switched_on(&mut self, experimental: nv_ipc::Experimental) {
        let on = experimental.voice_fx;
        self.studio.voice_fx_on = on;
        self.soundboard.fx.enabled = on;
        if !on && self.tab == Tab::Live {
            // The service was started again without them.
            self.tab = Tab::Studio;
        }
    }

    fn lost(&mut self, e: &BackendError) {
        self.service_down = Some(e.to_string());
        if self.backend.mode() == Mode::Service {
            let ctx = self.ctx.clone();
            self.service_wait.start(move || ctx.request_repaint());
        }
        self.devices.clear();
        self.params.clear();
        self.profiles.clear();
        self.dragging = None;
        self.throttles.clear();
        self.backend.meters(None);
        self.studio.forget();
        // --- soundboard ---
        self.soundboard.forget();
        // --- live ---
        self.live.forget();
        // --- models / processing ---
        self.models.clear();
        self.processing.status = None;
        self.processing.note = None;
    }

    /// A request; connection failures switch to the "service not running" screen, refusals become
    /// a notice.
    fn call(&mut self, req: Request, doing: &str) -> Option<Response> {
        match self.backend.call(req) {
            Ok(r) => Some(r),
            Err(
                e @ (BackendError::NotRunning(_) | BackendError::Lost(_) | BackendError::Timeout),
            ) => {
                self.lost(&e);
                None
            }
            Err(e) => {
                self.problem = Some(problem_for(doing, &e));
                None
            }
        }
    }

    /// The studio's requests: the first with a notice when it is refused (unless `quiet`), and
    /// the follow-ups the answers ask for, quietly. Stops when the service goes away.
    fn studio_send(&mut self, reqs: Vec<Request>, doing: &str, quiet: bool) {
        /// Far more than any answer chain needs; guards against a loop.
        const MAX: usize = 32;
        let mut queue: std::collections::VecDeque<Request> = reqs.into();
        let mut first = true;
        let mut sent = 0;
        while let Some(req) = queue.pop_front() {
            if sent == MAX || self.service_down.is_some() {
                return;
            }
            sent += 1;
            let answer = if first && !quiet {
                self.call(req, doing)
            } else {
                match self.backend.call(req) {
                    Ok(r) => Some(r),
                    Err(
                        e @ (BackendError::NotRunning(_)
                        | BackendError::Lost(_)
                        | BackendError::Timeout),
                    ) => {
                        self.lost(&e);
                        None
                    }
                    Err(_) => None,
                }
            };
            first = false;
            if let Some(r) = answer {
                let now = self.ctx.input(|i| i.time);
                queue.extend(self.studio.apply(r, now));
            }
        }
    }

    /// Reads everything the studio shows (the tab opened, or the service came back).
    fn studio_refresh(&mut self) {
        self.studio.loaded = true;
        self.studio_send(StudioView::refresh_requests(), "read the studio", true);
    }

    /// Carries out a studio action: its local part, then its requests.
    fn studio_act(&mut self, a: StudioAction) {
        // Waveform bins never hold up the window: they go on their own connection and come back
        // as `Incoming::Waveform` (ytelse.md F2).
        if let StudioAction::Waveform(ask) = a {
            if self.service_down.is_none()
                && let Some(Incoming::Waveform { ask, answer }) = self.backend.waveform(ask)
            {
                // Answered at once (a backend without a waveform thread): one more frame shows it.
                let wake = ask.wake;
                self.studio.on_waveform(ask, *answer);
                if wake {
                    self.ctx.request_repaint();
                }
            }
            return;
        }
        let (doing, quiet) = (a.doing(), a.quiet());
        let hits_edit = matches!(a, StudioAction::SoundboardHitsEdit { .. });
        let apply_fx = matches!(a, StudioAction::ApplyFx(_));
        let before = if apply_fx { self.problem.take() } else { None };
        let reqs = self.studio.requests_for(a);
        self.studio_send(reqs, doing, quiet);
        // --- apply voice effect --- its dialog says itself why it was refused.
        if apply_fx {
            let why = self
                .problem
                .as_ref()
                .map(|p| format!("{} {}", p.what, p.why));
            if self.studio.apply_fx.refused_unless_started(why) || self.problem.is_none() {
                self.problem = before;
            }
        }
        // --- soundboard --- a refused change of the mix leaves no job running.
        if hits_edit {
            self.studio.soundboard_hits.refused_unless_started();
        }
    }

    /// While a take is open on the studio tab: the meters every [`LIVE_INTERVAL`] and a wake-up
    /// for the next. Nothing at all otherwise (D17.13).
    fn studio_live(&mut self, ctx: &egui::Context) {
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if self.tab != Tab::Studio
            || self.service_down.is_some()
            || !self.studio.is_live()
            || minimized
        {
            return;
        }
        let now = ctx.input(|i| i.time);
        if now - self.studio.live_at >= LIVE_INTERVAL {
            self.studio.live_at = now;
            let reqs = self.studio.live_requests();
            self.studio_send(reqs, "read the meters", true);
        }
        ctx.request_repaint_after_secs(LIVE_INTERVAL as f32);
    }

    /// The microphone test's meter stream: open while the test shows on the studio tab and the
    /// window is not minimised, closed otherwise (CONTRIBUTING.md). The service's stream wakes the
    /// window for each reading; a backend that cannot (the demo) gets a draw at its meter rate,
    /// only while its stream is open.
    fn studio_meters(&mut self, ctx: &egui::Context) {
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        let may_run = self.tab == Tab::Studio && self.service_down.is_none() && !minimized;
        if let Some(change) = self.studio.sync_meters(may_run) {
            self.backend.meters(change);
        }
        if self.studio.tester.stream.is_some()
            && let Some(tick) = self.backend.meter_tick()
        {
            ctx.request_repaint_after(tick);
        }
    }

    /// Starts installing the udev rule in a thread (the password dialog blocks until answered).
    /// With `agent`, that password helper is started first.
    fn setup_access(&mut self, ctx: &egui::Context, agent: Option<PathBuf>) {
        if matches!(self.access, AccessSetup::Running(_)) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match agent {
                Some(a) => access::start_agent_and_install(&a),
                None => access::install(),
            };
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.access = AccessSetup::Running(rx);
        self.status = Some("Waiting for the password dialog…".into());
    }

    /// Picks up the result of [`setup_access`](Self::setup_access) once the thread is done.
    fn access_done(&mut self) {
        let AccessSetup::Running(rx) = &self.access else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(())) => {
                self.access = AccessSetup::Idle;
                self.password = polkit::probe();
                self.status = Some("Access is set up.".into());
                self.rescan();
            }
            Ok(Err(e)) => {
                self.status = None;
                self.password = polkit::probe();
                self.access = AccessSetup::Failed(e);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.access = AccessSetup::Failed(SetupError::Failed("the helper stopped".into()));
            }
        }
    }

    /// The service reads the devices again and binds those it now may.
    /// Sends the person's choice in a settings conflict and shows what the service did.
    fn resolve_settings(&mut self, device: &str, choice: nv_ipc::KeptChoice) {
        let req = Request::ResolveSettings {
            device: device.into(),
            choice,
        };
        if let Some(Response::SettingsResolved { device }) =
            self.call(req, "settle the microphone's settings")
        {
            self.status = device.kept.as_ref().map(|k| k.message.clone());
            let reload = self.selected.as_deref() == Some(device.id.as_str());
            self.upsert(device);
            if reload {
                self.load_state();
            }
        }
    }

    fn rescan(&mut self) {
        if let Some(Response::Devices { devices }) = self.call(Request::Rescan, "look for devices")
        {
            self.devices = devices;
            self.refresh_all();
        }
    }

    /// Starts `norse-voiced`: as the user's systemd service when it is installed as one, else the
    /// program next to this one (or on the `PATH`). The window connects by itself once the
    /// service's socket appears.
    fn start_service(&mut self) {
        let by_systemd = std::process::Command::new("systemctl")
            .args(["--user", "start", "norse-voiced"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if by_systemd {
            self.status = Some("Starting the service…".into());
            return;
        }
        let beside = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("norse-voiced")))
            .filter(|p| p.is_file());
        let program = beside.unwrap_or_else(|| PathBuf::from("norse-voiced"));
        match std::process::Command::new(&program)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => self.status = Some("Starting the service…".into()),
            Err(e) => {
                self.problem = Some(Problem {
                    what: "Couldn't start the service.".into(),
                    why: format!("{}: {e}.", program.display()),
                    next: "Reinstall Norse Voice from its package; it sets the service up.".into(),
                });
            }
        }
    }

    fn refresh_all(&mut self) {
        if let Some(Response::Devices { devices }) = self.call(Request::Devices, "list devices") {
            self.devices = devices;
        }
        let keep = self
            .selected
            .as_ref()
            .is_some_and(|id| self.devices.iter().any(|d| &d.id == id));
        if !keep {
            self.selected = first_device(&self.devices);
        }
        self.load_state();
        self.load_profiles();
        // Read again when the studio is next drawn.
        self.studio.loaded = false;
        // --- models / processing ---
        self.models.loaded = false;
        // --- Norse Voice Mix --- (Settings shows it without the studio being read).
        self.studio_send(vec![Request::VoiceMixStatus], "read Norse Voice Mix", true);
        // --- live --- the studio's strips and Settings show the voice effects too; read again
        // when the tab is next drawn.
        self.live_read();
        self.live.loaded = false;
    }

    fn load_state(&mut self) {
        self.params.clear();
        let Some(id) = self.selected.clone() else {
            return;
        };
        if !self.device(&id).is_some_and(|d| d.controllable) {
            return;
        }
        if let Some(Response::State { device, params }) =
            self.call(Request::State { device: id }, "read the device's settings")
        {
            self.studio.sync_device_params(&device.id, &params);
            self.upsert(device);
            self.params = params;
        }
    }

    fn load_profiles(&mut self) {
        if let Some(Response::Profiles { profiles }) = self.call(Request::Profiles, "list profiles")
        {
            self.profiles = profiles;
        }
    }

    /// The profile shown for a device, and whether it was edited since.
    fn shown(&self, id: &str) -> (Option<String>, bool) {
        let Some(dev) = self.device(id) else {
            return (None, false);
        };
        let local = self
            .current_profile
            .get(id)
            .map(|n| (n.as_str(), self.edited.contains(id)));
        shown_profile(dev, local)
    }

    fn device(&self, id: &str) -> Option<&DeviceSummary> {
        self.devices.iter().find(|d| d.id == id)
    }

    fn selected_device(&self) -> Option<&DeviceSummary> {
        self.selected.as_deref().and_then(|id| self.device(id))
    }

    fn upsert(&mut self, d: DeviceSummary) {
        match self.devices.iter_mut().find(|x| x.id == d.id) {
            Some(x) => *x = d,
            None => self.devices.push(d),
        }
    }

    fn set_param(&mut self, id: &str, value: Value) {
        self.set_param_async(id, value);
    }

    fn set_local(&mut self, id: &str, value: Value) {
        if let Some(p) = self.params.iter_mut().find(|p| p.id == id) {
            p.value = Some(value);
            p.absent = None;
        }
    }

    fn handle_incoming(&mut self) {
        for inc in self.backend.take_incoming() {
            match inc {
                Incoming::Lost => {
                    self.lost(&BackendError::Lost("the service stopped".into()));
                }
                Incoming::Event(Event::DeviceAdded { device }) => {
                    self.upsert(device);
                    if self.selected.is_none() {
                        self.selected = first_device(&self.devices);
                        self.load_state();
                    }
                    self.live_read();
                }
                Incoming::Event(Event::DeviceRemoved { id }) => {
                    self.studio.on_device_removed(&id);
                    self.devices.retain(|d| d.id != id);
                    if self.selected.as_deref() == Some(id.as_str()) {
                        self.selected = first_device(&self.devices);
                        self.dragging = None;
                        self.throttles.clear();
                        self.load_state();
                    }
                    self.live_read();
                }
                Incoming::Event(Event::ParamChanged {
                    device,
                    param,
                    value,
                }) => {
                    self.studio.on_device_param_changed(&device, &param, value);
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
                Incoming::Event(Event::ProfilesChanged) => self.load_profiles(),
                // The device's summary that follows carries the conflict; the view shows it.
                Incoming::Event(Event::SettingsConflict { .. }) => {}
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
                Incoming::MetersEnded { device, why } => self.studio.meters_ended(&device, why),
                // --- soundboard ---
                Incoming::Event(
                    ev @ (Event::SoundboardChanged { .. }
                    | Event::SoundboardState { .. }
                    | Event::SoundboardPadFinished { .. }),
                ) => {
                    let now = self.ctx.input(|i| i.time);
                    self.soundboard.on_event(&ev, now);
                }
                // --- models / processing ---
                Incoming::Event(Event::ModelProgress(ev)) => {
                    let dl = *ev.download;
                    let finished = dl.state != nv_ipc::ModelDownloadState::Running;
                    if dl.state == nv_ipc::ModelDownloadState::Failed
                        && let Some(err) = &dl.error
                    {
                        self.models.note = Some(crate::models_ui::ModelNote {
                            text: format!("Download of {} failed: {err}", dl.title),
                            warn: true,
                        });
                    }
                    self.models.apply_download(dl);
                    if finished && self.models.loaded {
                        self.models_refresh();
                    }
                }
                Incoming::Event(ev @ (Event::ProcessingDone(_) | Event::ProcessingFailed(_))) => {
                    if self.models.loaded {
                        self.refresh_processing_status();
                    }
                    let now = self.ctx.input(|i| i.time);
                    let more = self.studio.on_event(ev, now);
                    self.studio_send(more, "read the studio", true);
                }
                Incoming::Waveform { ask, answer } => self.studio.on_waveform(ask, *answer),
                Incoming::SetDone { ask, answer } => self.on_set_done(ask, *answer),
                Incoming::Later { ask, answer } => self.soundboard_later_done(ask, *answer),
                // --- live ---
                Incoming::Event(ev) if self.live_event(&ev) => {}
                // The studio's events (the view leaves the rest alone).
                Incoming::Event(ev) => {
                    let now = self.ctx.input(|i| i.time);
                    let more = self.studio.on_event(ev, now);
                    self.studio_send(more, "read the studio", true);
                }
            }
        }
        // --- live ---
        self.live_follow_mixer();
    }

    fn act(&mut self, ctx: &egui::Context, mut actions: Vec<Action>) {
        // --- prompter --- The teleprompter's own window (S15), on every tab while it is open.
        // Drawn here, after the main window, so its text is laid out last in the frame.
        if self.service_down.is_none() {
            let mut asked = Vec::new();
            crate::prompter_window::show(ctx, &mut self.studio, &self.pal, &mut asked);
            actions.extend(asked.into_iter().map(Action::Studio));
        }
        // --- end prompter ---
        let now = Instant::now();
        for a in actions {
            match a {
                Action::SelectDevice(id) => {
                    if self.selected.as_deref() != Some(id.as_str()) {
                        self.selected = Some(id);
                        self.dragging = None;
                        self.throttles.clear();
                        self.load_state();
                    }
                }
                Action::Tab(t) => {
                    if t == Tab::Settings && self.tab != Tab::Settings {
                        // The tray may have changed the switch, and a service may have started.
                        self.messages.refresh();
                        self.updates.refresh();
                        // --- models / processing ---
                        self.models.loaded = false;
                        // --- Norse Voice Mix --- the switch may have changed elsewhere.
                        if self.service_down.is_none() {
                            self.studio_send(
                                vec![Request::VoiceMixStatus],
                                "read Norse Voice Mix",
                                true,
                            );
                        }
                    }
                    if t == Tab::Studio && self.tab != Tab::Studio {
                        // Read the studio as the tab opens (D17.13: no polling while it is idle).
                        self.studio.loaded = false;
                    }
                    // --- soundboard --- read the banks as the tab opens.
                    if t == Tab::Soundboard && self.tab != Tab::Soundboard {
                        self.soundboard.loaded = false;
                    }
                    // --- live --- read the mixer's channels and the switch as the tab opens.
                    if t == Tab::Live && self.tab != Tab::Live {
                        self.live.loaded = false;
                    }
                    if t != Tab::Live && self.tab == Tab::Live {
                        self.live_let_go();
                    }
                    self.tab = t;
                }
                // --- live --- the studio's badge opens the Live tab.
                Action::Studio(StudioAction::OpenLive) => {
                    if self.tab != Tab::Live {
                        self.live.loaded = false;
                    }
                    self.tab = Tab::Live;
                }
                Action::Live(a) => self.live_act(a),
                Action::Studio(a) => self.studio_act(a),
                Action::SetTransmitterMessages(on) => {
                    if let Err(e) = self.messages.set(on) {
                        self.status = Some(format!("Couldn't save the setting: {e}."));
                    }
                }
                Action::Set(id, v) => {
                    self.set_local(&id, v);
                    self.set_param(&id, v);
                }
                Action::Drag(id, v) => {
                    self.set_local(&id, Value::Number(v));
                    self.dragging = Some(id.clone());
                    let t = self.throttles.entry(id.clone()).or_default();
                    if let Some(send) = t.change(now, v) {
                        self.set_param(&id, Value::Number(send));
                    }
                }
                Action::Release(id, v) => {
                    self.set_local(&id, Value::Number(v));
                    self.dragging = None;
                    let send = self.throttles.remove(&id).unwrap_or_default().release(v);
                    self.set_param(&id, Value::Number(send));
                }
                Action::ApplyProfile(name) => self.apply_profile(&name),
                Action::SaveProfile(name) => self.save_profile(&name),
                Action::PickProfile(name) => {
                    self.confirm_delete = None;
                    self.profile_pick = Some(name);
                }
                Action::SetDefault(model, name) => self.set_default(&model, name),
                Action::AskDelete(name) => self.confirm_delete = Some(name),
                Action::CancelDelete => self.confirm_delete = None,
                Action::Delete(name) => self.delete_profile(&name),
                Action::SaveAsText(text) => self.save_as = text,
                Action::Reconnect => self.reconnect(),
                Action::SetupAccess => {
                    // No helper runs: start the one picked at start first, without failing first.
                    let agent = match (&self.password.running, &self.password.to_start) {
                        (None, Some((_, path))) => Some(path.clone()),
                        _ => None,
                    };
                    self.setup_access(ctx, agent);
                }
                Action::StartAgentAndSetup => {
                    self.password = polkit::probe();
                    let agent = self.password.to_start.as_ref().map(|(_, p)| p.clone());
                    self.setup_access(ctx, agent);
                }
                Action::Rescan => self.rescan(),
                // --- updates ---
                Action::Updates(a) => self.updates.act(ctx, a),
                Action::ResolveSettings(device, choice) => self.resolve_settings(&device, choice),
                Action::StartService => self.start_service(),
                Action::SetTrayAtLogin(on) => match autostart::set_at_login(on, &self.tray) {
                    // Ok means it is so: with no way to start at login, turning it on is an Err.
                    Ok(()) => {
                        self.tray.opted_out = !on;
                        self.tray.at_login = on;
                        self.status = Some(
                            if on {
                                "The tray starts at login."
                            } else {
                                "The tray no longer starts at login."
                            }
                            .into(),
                        );
                    }
                    // The session starts nothing by itself: the choice is kept (the tray runs
                    // now), and the message says what to do, not that something broke.
                    Err(e) if on && self.tray.route == autostart::Route::None => {
                        self.tray.opted_out = false;
                        self.tray.at_login = false;
                        self.status = Some(format!("{e}."));
                    }
                    Err(e) => {
                        self.status = Some(format!("Couldn't change the tray at login: {e}."))
                    }
                },
                Action::Dismiss => self.problem = None,
                Action::SetPack(pack) => {
                    if pack != self.look.pack {
                        self.look.pack = pack;
                        look::apply(ctx, pack);
                        self.pal = Palette::of(&pack.tokens());
                        self.save_look();
                    }
                }
                Action::More(key) => {
                    if !self.expanded.remove(&key) {
                        self.expanded.insert(key);
                    }
                }
                Action::SetOpacity(a, done) => {
                    self.look = Look::new(self.look.pack, a);
                    if done {
                        self.save_look();
                    }
                }
                // --- models / processing ---
                Action::Processing(pa) => self.processing_act(pa),
                Action::Models(ma) => self.models_act(ma),
            }
        }
        // A value held back by a throttle goes out when its time comes; one wake-up, only while
        // something is held back.
        let mut due = Vec::new();
        for (id, t) in &mut self.throttles {
            if let Some(v) = t.due(now) {
                due.push((id.clone(), v));
            }
            if let Some(wait) = t.wait(now) {
                ctx.request_repaint_after(wait);
            }
        }
        for (id, v) in due {
            self.set_param(&id, Value::Number(v));
        }
        self.studio_meters(ctx);
    }

    fn apply_profile(&mut self, name: &str) {
        let Some(dev) = self.selected_device().cloned() else {
            return;
        };
        let req = Request::ApplyProfile {
            device: dev.id.clone(),
            name: name.to_owned(),
        };
        if let Some(Response::Applied { applied, skipped }) = self.call(req, "apply the profile") {
            self.current_profile.insert(dev.id.clone(), name.to_owned());
            let settings = |n: usize| if n == 1 { "setting" } else { "settings" };
            if skipped.is_empty() {
                self.edited.remove(&dev.id);
                self.status = Some(format!(
                    "Applied \"{name}\" on {}: {applied} {} set.",
                    dev.name,
                    settings(applied)
                ));
            } else {
                // Partly applied: the device is not as the profile says, so it shows as edited,
                // as the service tells the assistant too.
                self.edited.insert(dev.id.clone());
                self.status = Some(format!(
                    "Applied part of \"{name}\" on {}: {applied} {} set, {} skipped.",
                    dev.name,
                    settings(applied),
                    skipped.len()
                ));
            }
            if !skipped.is_empty() {
                let list: Vec<String> = skipped
                    .iter()
                    .map(|(id, why)| {
                        let label = self
                            .params
                            .iter()
                            .find(|p| &p.id == id)
                            .map_or(id.as_str(), |p| p.label.as_str());
                        format!("{label}: {why}")
                    })
                    .collect();
                self.problem = Some(Problem {
                    what: format!("{} settings in \"{name}\" were skipped.", skipped.len()),
                    why: list.join("\n"),
                    next: "The rest of the profile was applied. You can change the skipped settings by hand."
                        .into(),
                });
            }
            self.load_state();
        }
    }

    fn save_profile(&mut self, name: &str) {
        let name = name.trim().to_owned();
        if name.is_empty() {
            self.problem = Some(Problem {
                what: "The profile has no name.".into(),
                why: "A profile is saved under its name.".into(),
                next: "Type a name, then save again.".into(),
            });
            return;
        }
        let Some(dev) = self.selected_device().cloned() else {
            return;
        };
        // The person sees "Saving replaces it" for a name that exists, so this may overwrite.
        let req = Request::SaveProfile {
            device: dev.id.clone(),
            name: name.clone(),
            create_only: false,
        };
        if let Some(Response::Saved { name }) = self.call(req, "save the profile") {
            self.current_profile.insert(dev.id.clone(), name.clone());
            self.edited.remove(&dev.id);
            self.status = Some(format!(
                "Saved \"{name}\". Profiles are kept on this computer, not on the device."
            ));
            self.save_as.clear();
            self.profile_pick = Some(name);
            self.load_profiles();
        }
    }

    fn set_default(&mut self, model: &str, name: Option<String>) {
        let req = Request::SetDefaultProfile {
            model: model.to_owned(),
            name,
        };
        if let Some(Response::DefaultSet { model, name }) =
            self.call(req, "change the default profile")
        {
            self.status = Some(match name {
                Some(n) => format!("\"{n}\" is now the default for {}.", model_name(&model)),
                None => format!("No default profile for {}.", model_name(&model)),
            });
            self.load_profiles();
        }
    }

    fn delete_profile(&mut self, name: &str) {
        self.confirm_delete = None;
        let req = Request::DeleteProfile {
            name: name.to_owned(),
        };
        if let Some(Response::Deleted { name }) = self.call(req, "delete the profile") {
            self.status = Some(format!("Deleted \"{name}\" from this computer."));
            if self.profile_pick.as_deref() == Some(name.as_str()) {
                self.profile_pick = None;
            }
            // The service clears the marker on devices that had it; the local fallback too.
            self.current_profile.retain(|_, p| *p != name);
            self.load_profiles();
            if let Some(Response::Devices { devices }) = self.call(Request::Devices, "list devices")
            {
                self.devices = devices;
            }
        }
    }

    fn save_look(&mut self) {
        let Some(path) = &self.look_path else { return };
        if let Err(e) = look::save(path, &self.look) {
            self.problem = Some(Problem {
                what: "Can't save the look.".into(),
                why: format!("Writing {} failed: {e}.", path.display()),
                next: "The look applies until you close the app. Check that the folder can be written.".into(),
            });
        }
    }

    // ---- models / processing ----------------------------------------------------------------

    fn models_refresh(&mut self) {
        self.models.loaded = true;
        if let Some(Response::Models(res)) = self.call(Request::ModelsList, "list models") {
            self.models.catalog = Some(res);
        }
        self.refresh_processing_status();
    }

    fn refresh_processing_status(&mut self) {
        if let Some(Response::Processing(res)) = self.call(
            Request::ProcessingStatus(nv_ipc::ProcessingStatusRequest::default()),
            "read processing status",
        ) {
            self.processing.status = Some(res.status);
        }
    }

    fn call_models(&mut self, req: Request) -> Option<Response> {
        match self.backend.call(req) {
            Ok(r) => Some(r),
            Err(
                e @ (BackendError::NotRunning(_) | BackendError::Lost(_) | BackendError::Timeout),
            ) => {
                self.lost(&e);
                None
            }
            Err(BackendError::Refused(msg)) => {
                self.models.note = Some(crate::models_ui::ModelNote {
                    text: msg,
                    warn: true,
                });
                None
            }
        }
    }

    fn processing_act(&mut self, a: crate::settings_processing::ProcessingAction) {
        use crate::settings_processing::ProcessingAction;
        let req = match a {
            ProcessingAction::SetUseGpu(use_gpu) => nv_ipc::ProcessingGpuRequest {
                use_gpu: Some(use_gpu),
                retry: false,
                by: nv_ipc::StudioCaller::User,
            },
            ProcessingAction::RetryGpu => nv_ipc::ProcessingGpuRequest {
                use_gpu: None,
                retry: true,
                by: nv_ipc::StudioCaller::User,
            },
        };
        let doing = match a {
            ProcessingAction::SetUseGpu(_) => "change GPU setting",
            ProcessingAction::RetryGpu => "retry GPU",
        };
        if let Some(Response::Processing(res)) = self.call(Request::ProcessingSetGpu(req), doing) {
            self.processing.status = Some(res.status);
            self.processing.note = Some(match a {
                ProcessingAction::SetUseGpu(nv_ipc::UseGpu::Auto) => "Use GPU set to Auto.".into(),
                ProcessingAction::SetUseGpu(nv_ipc::UseGpu::Off) => {
                    "Use GPU set to Off. All processing runs on the CPU.".into()
                }
                ProcessingAction::RetryGpu => {
                    "GPU safety breaker reset. The next job will try the GPU again.".into()
                }
            });
        }
    }

    fn models_act(&mut self, a: crate::models_ui::ModelsAction) {
        use crate::models_ui::{ModelNote, ModelsAction};
        match a {
            ModelsAction::AskDownload(id) => {
                self.models.confirm_download = Some(id);
            }
            ModelsAction::CancelConsent => {
                self.models.confirm_download = None;
            }
            ModelsAction::ConfirmDownload(id) => {
                self.models.confirm_download = None;
                let req = Request::ModelDownloadStart(nv_ipc::ModelIdRequest {
                    id,
                    by: nv_ipc::StudioCaller::User,
                });
                if let Some(Response::ModelDownload(res)) = self.call_models(req) {
                    let completed = res.download.state == nv_ipc::ModelDownloadState::Completed;
                    self.models.apply_download(res.download);
                    self.models.note = None;
                    if completed {
                        self.models_refresh();
                    } else {
                        self.refresh_processing_status();
                    }
                }
            }
            ModelsAction::CancelDownload(id) => {
                let title = self.model_title(&id);
                let req = Request::ModelDownloadCancel(nv_ipc::ModelIdRequest {
                    id,
                    by: nv_ipc::StudioCaller::User,
                });
                if let Some(Response::ModelDownload(res)) = self.call_models(req) {
                    self.models.apply_download(res.download);
                    self.models.note = Some(ModelNote {
                        text: format!("Cancelled download of {title}."),
                        warn: false,
                    });
                    self.refresh_processing_status();
                }
            }
            ModelsAction::OpenImportBrowser => {
                self.models.open_browser(self.pal);
            }
            ModelsAction::ImportFile(path) => {
                let req = Request::ModelImport(nv_ipc::ModelImportRequest {
                    id: None,
                    path,
                    by: nv_ipc::StudioCaller::User,
                });
                if let Some(Response::ModelImported(res)) = self.call_models(req) {
                    let title = res.model.title.clone();
                    self.models.upsert_model(res.model);
                    self.models.note = Some(ModelNote {
                        text: format!("Imported {title} (SHA-256 verified)."),
                        warn: false,
                    });
                }
            }
            ModelsAction::Delete(id) => {
                let title = self.model_title(&id);
                let req = Request::ModelDelete(nv_ipc::ModelIdRequest {
                    id,
                    by: nv_ipc::StudioCaller::User,
                });
                if let Some(Response::ModelDeleted(res)) = self.call_models(req) {
                    self.models.mark_deleted(&res.id, res.freed_bytes);
                    self.models.note = Some(ModelNote {
                        text: format!(
                            "Deleted {title} (freed {}).",
                            crate::models_ui::format_bytes(res.freed_bytes)
                        ),
                        warn: false,
                    });
                }
            }
            ModelsAction::Verify(id) => {
                let req = Request::ModelVerify(nv_ipc::ModelIdRequest {
                    id,
                    by: nv_ipc::StudioCaller::User,
                });
                if let Some(Response::ModelVerified(res)) = self.call_models(req) {
                    let title = res.model.title.clone();
                    let text = if res.verified {
                        format!("Verified {title}: SHA-256 matches.")
                    } else {
                        match &res.model.state {
                            nv_ipc::ModelInstallState::Corrupt { reason } => {
                                format!("Verification failed for {title}: {reason}.")
                            }
                            _ => format!(
                                "Verification failed for {title}: model file is missing or incomplete."
                            ),
                        }
                    };
                    self.models.upsert_model(res.model);
                    self.models.note = Some(ModelNote {
                        text,
                        warn: !res.verified,
                    });
                }
            }
            ModelsAction::DismissNote => {
                self.models.note = None;
            }
        }
    }

    fn model_title(&self, id: &str) -> String {
        self.models
            .catalog
            .as_ref()
            .and_then(|c| c.models.iter().find(|m| m.id == id))
            .map_or_else(|| id.to_owned(), |m| m.title.clone())
    }

    // ---- keyboard ---------------------------------------------------------------------------

    fn shortcuts(&self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let live = self.studio.voice_fx_on;
        let (one, two, three, four, five, six, save) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::Num1),
                i.consume_key(Modifiers::COMMAND, Key::Num2),
                i.consume_key(Modifiers::COMMAND, Key::Num3),
                i.consume_key(Modifiers::COMMAND, Key::Num4),
                i.consume_key(Modifiers::COMMAND, Key::Num5),
                live && i.consume_key(Modifiers::COMMAND, Key::Num6),
                i.consume_key(Modifiers::COMMAND, Key::S),
            )
        });
        // --- live --- Ctrl+6: Profiles and Settings keep Ctrl+4 and Ctrl+5 (`LIVE_KEY`).
        for (hit, tab) in [
            (one, Tab::Device),
            (two, Tab::Studio),
            (three, Tab::Soundboard),
            (four, Tab::Profiles),
            (five, Tab::Settings),
            (six, Tab::Live),
        ] {
            if hit {
                actions.push(Action::Tab(tab));
            }
        }
        if save && let Some(name) = self.save_target() {
            actions.push(Action::SaveProfile(name));
        }
        // M mutes, unless a text field has the keyboard. Not in the studio: there M marks a
        // mistake (research 05, 6), and the transport owns its keys.
        if self.tab != Tab::Studio
            && !ctx.egui_wants_keyboard_input()
            && ctx.input_mut(|i| {
                let mute = |a, _| a == nv_keys::Action::MixerMuteApp;
                !self
                    .studio
                    .keys
                    .take(i, nv_keys::StudioState::OtherTab, mute)
                    .is_empty()
            })
            && let Some(p) = self.params.iter().find(|p| {
                p.capability == Capability::Mute && p.kind == ParamKind::Toggle && p.writable
            })
            && self
                .selected_device()
                .is_some_and(|d| d.allowed.contains(&Capability::Mute))
        {
            let on = matches!(p.value, Some(Value::Bool(true)));
            actions.push(Action::Set(p.id.clone(), Value::Bool(!on)));
        }
    }

    /// The profile "Save" writes to: the current one, when there are unsaved changes.
    fn save_target(&self) -> Option<String> {
        let id = self.selected.as_ref()?;
        match self.shown(id) {
            (Some(name), true) => Some(name),
            _ => None,
        }
    }

    // ---- drawing ----------------------------------------------------------------------------

    fn header(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        ui.horizontal(|ui| {
            // --- soundboard --- (and live) six tabs: closer together, and a smaller logo, in a
            // narrow window so all fit.
            let narrow = ui.available_width() < 760.0;
            if narrow {
                ui.spacing_mut().item_spacing.x = 4.0;
            }
            crate::brand::logo(ui, if narrow { 18.0 } else { 22.0 });
            ui.add_space(if narrow { 8.0 } else { 16.0 });
            use nv_keys::Action as K;
            for (tab, name, key) in [
                (Tab::Device, "Device", Some(K::WindowTabDevice)),
                (Tab::Studio, "Recording studio", Some(K::WindowTabStudio)),
                // --- soundboard ---
                (Tab::Soundboard, "Soundboard", Some(K::WindowTabSoundboard)),
                // --- live --- (no action in nv-keys yet: the app's own Ctrl+6)
                (Tab::Live, "Live", None),
                (Tab::Profiles, "Profiles", Some(K::WindowTabProfiles)),
                (Tab::Settings, "Settings", Some(K::WindowTabSettings)),
            ] {
                if tab == Tab::Live && !self.studio.voice_fx_on {
                    continue;
                }
                let keys = match key {
                    Some(key) => crate::studio::keymap::hint(&self.studio, key),
                    None => LIVE_KEY.to_owned(),
                };
                let mut button = tab_button(ui, pal, name, self.tab == tab, narrow);
                // --- updates --- A quiet mark: there is a newer version.
                if tab == Tab::Settings
                    && let Some(v) = self.updates.found()
                {
                    let news = format!("Version {v} is available");
                    let at = button.rect.right_top() + vec2(-3.0, 6.0);
                    ui.painter().circle_filled(at, 3.0, pal.accent);
                    ui.ctx()
                        .accesskit_node_builder(button.id, |b| b.set_description(news.as_str()));
                    button = button.on_hover_text(news);
                }
                if button.on_hover_text(keys).clicked() {
                    actions.push(Action::Tab(tab));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // A take is open and the studio is out of sight: say so, on every other tab (F4).
                if self.tab != Tab::Studio
                    && let Some(take) = OpenTake::of(&self.studio, ui.input(|i| i.time))
                    && take_pill(ui, pal, &take).clicked()
                {
                    actions.push(Action::Tab(Tab::Studio));
                }
                // The device's profile picker and Save belong to the Device page, where the
                // device is (F18): Profiles has its own list with Apply, Settings is about the
                // whole app, and the studio has its own controls. Too narrow for the picker
                // beside the tabs: leave it out rather than draw it over them.
                if self.tab != Tab::Device || ui.available_width() < HEADER_PICKER_WIDTH {
                    return;
                }
                let Some(dev) = self.selected_device() else {
                    return;
                };
                if !dev.controllable || self.service_down.is_some() {
                    widgets::badge(
                        ui,
                        pal,
                        cards::badge(dev, &self.params).text(),
                        Tone::Warning,
                    );
                    ui.label(RichText::new(&dev.name).size(15.0).strong());
                    return;
                }
                let target = self.save_target();
                let save = look::tool_button_named(ui, pal, "Save", "Save", target.is_some())
                    .on_hover_text(format!(
                        "Save changes to the current profile{}",
                        crate::studio::keymap::hint_paren(
                            &self.studio,
                            nv_keys::Action::WindowSaveProfile
                        )
                    ))
                    .on_disabled_hover_text(if self.shown(&dev.id).0.is_some() {
                        "No changes to save"
                    } else {
                        "Pick a profile first, or use Save profile on the Profiles page"
                    });
                if save.clicked()
                    && let Some(name) = target
                {
                    actions.push(Action::SaveProfile(name));
                }
                let current = self.shown(&dev.id).0;
                let shown_name = current.clone().unwrap_or_else(|| "No profile".into());
                let picker = egui::ComboBox::from_id_salt("profile-picker")
                    .selected_text(shown_name.clone())
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        let mine: Vec<&ProfileSummary> = self
                            .profiles
                            .iter()
                            .filter(|p| p.device == dev.model)
                            .collect();
                        if mine.is_empty() {
                            ui.label(RichText::new("No profiles for this device yet").weak());
                        }
                        for p in mine {
                            let on = current.as_deref() == Some(p.name.as_str());
                            if ui.selectable_label(on, &p.name).clicked() {
                                actions.push(Action::ApplyProfile(p.name.clone()));
                            }
                        }
                    });
                // The visible "Profile" label sits next to the picker, so a screen reader needs
                // the name on the picker itself.
                picker.response.widget_info(|| {
                    let mut info = WidgetInfo::labeled(Role::ComboBox, true, "Profile");
                    info.current_text_value = Some(shown_name.clone());
                    info
                });
                // The device view's own summary shows the name and status.
                ui.label(RichText::new("Profile").color(pal.text_dim));
            });
        });
    }

    fn device_list(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        widgets::caption(ui, pal, "Devices");
        for d in &self.devices {
            let on = self.selected.as_deref() == Some(d.id.as_str());
            let sub = if d.simulated {
                "Simulated"
            } else if d.controllable {
                "Connected"
            } else {
                "Detected, not controllable"
            };
            if device_row(ui, pal, &d.name, sub, on).clicked() {
                actions.push(Action::SelectDevice(d.id.clone()));
            }
        }
    }

    fn status_line(&self, ui: &mut Ui) {
        let pal = &self.pal;
        ui.horizontal(|ui| {
            let base = match (self.backend.mode(), &self.service_down) {
                (Mode::Demo, _) => {
                    "Demo mode: simulated devices only. Nothing is sent to hardware."
                }
                (Mode::Service, Some(_)) => "Not connected to the service.",
                (Mode::Service, None) => "Connected to norse-voiced.",
            };
            ui.label(RichText::new(base).size(11.5).color(pal.text_dim));
            if self.backend.mode() == Mode::Service
                && let Some(note) = self.selected_device().and_then(memory_note)
            {
                ui.label(RichText::new(note).size(11.5).color(pal.text_dim));
            }
            if let Some(s) = &self.status {
                ui.label(RichText::new(s).size(11.5).color(pal.text));
            }
            if self.selected.as_ref().is_some_and(|id| self.shown(id).1) {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    widgets::badge(ui, pal, "Edited", Tone::Neutral);
                });
            }
        });
    }

    fn device_view(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        if self.service_down.is_some() {
            return self.service_down_screen(ui, actions);
        }
        if self.devices.is_empty() {
            return self.no_device_screen(ui, actions);
        }
        let Some(dev) = self.selected_device() else {
            return self.no_device_screen(ui, actions);
        };
        if !dev.controllable {
            return self.detected_screen(ui, dev, actions);
        }
        let layout = cards::layout(&dev.allowed, &self.params);
        // A wide window: the summary and the cards share one block, centred, as wide as the grid
        // of cards at their widest (cards::grid::MAX_CARD_WIDTH).
        let width = ui.available_width();
        let (cols, card_w) = grid::columns(width, layout.cards.len());
        let block = if layout.cards.is_empty() {
            width
        } else {
            grid::block_width(cols, card_w).min(width)
        };
        let left = ui.cursor().left() + ((width - block) / 2.0).max(0.0).floor();
        let rect = Rect::from_min_size(
            pos2(left, ui.cursor().top()),
            vec2(block, ui.available_height()),
        );
        ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
            self.device_block(ui, dev, &layout, actions);
        });
    }

    /// The summary, the read-only note and the cards, in the width they get.
    fn device_block(
        &self,
        ui: &mut Ui,
        dev: &DeviceSummary,
        layout: &cards::Layout,
        actions: &mut Vec<Action>,
    ) {
        let pal = &self.pal;
        self.hero(ui, dev, layout, actions);
        ui.add_space(grid::GAP);
        if let Some(kept) = &dev.kept {
            self.kept_notice(ui, dev, kept, actions);
        }
        if layout.cards.iter().any(|c| {
            c.rows
                .iter()
                .chain(c.switch.iter())
                .any(|&i| !self.params[i].writable)
        }) {
            widgets::notice(
                ui,
                pal,
                &Problem {
                    what: "Some settings are read only.".into(),
                    why: "Changing them has not been tested on this microphone yet, so Voice \
                          only shows them."
                        .into(),
                    next: String::new(),
                },
                false,
            );
            ui.add_space(grid::GAP);
        }
        if layout.cards.is_empty() {
            ui.label(
                RichText::new("Nothing on this device can be changed right now.")
                    .color(pal.text_dim),
            );
            return;
        }
        self.card_grid(ui, dev, &layout.cards, actions);
    }

    /// The top of the device view: a drawing of the device, its name, a plain description, and
    /// pills for its status, its profile and (PodMic USB) basic or advanced processing.
    fn hero(
        &self,
        ui: &mut Ui,
        dev: &DeviceSummary,
        layout: &cards::Layout,
        actions: &mut Vec<Action>,
    ) {
        let pal = &self.pal;
        let width = ui.available_width();
        let (_, rect) = ui.allocate_space(vec2(width, HERO_HEIGHT));
        widgets::card_face(ui, pal, rect);
        let mut ui = ui.new_child(
            UiBuilder::new()
                .id_salt("hero")
                .max_rect(rect.shrink(grid::PAD))
                .layout(Layout::left_to_right(Align::Center))
                .accessibility_role(Role::Group)
                .accessibility_label("Device summary"),
        );
        widgets::group_bounds(&ui, rect);
        // A narrow window keeps the words and controls and drops the drawing.
        if rect.width() >= HERO_ART_MIN_WIDTH {
            let side = HERO_HEIGHT - 2.0 * grid::PAD;
            let size = vec2(side * illustration::ASPECT, side);
            let (art, resp) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter()
                .rect_filled(art, CornerRadius::same(RADIUS_CARD), pal.well);
            illustration::show(&ui, art.shrink(4.0), &dev.model, pal);
            resp.widget_info(|| {
                WidgetInfo::labeled(Role::Image, true, illustration::alt_text(&dev.model))
            });
            ui.add_space(20.0);
        }
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            // Name, description and pills are about 90 high: centre them beside the drawing.
            ui.add_space(((ui.available_height() - 90.0) / 2.0).max(0.0));
            ui.label(RichText::new(&dev.name).size(22.0).color(pal.text));
            ui.label(
                RichText::new(illustration::description(&dev.model))
                    .size(13.5)
                    .color(pal.text_dim),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let b = cards::badge(dev, &self.params);
                widgets::badge(ui, pal, b.text(), badge_tone(b));
                let profile = self.shown(&dev.id).0;
                let text = format!("Profile: {}", profile.as_deref().unwrap_or("none"));
                widgets::badge(ui, pal, &text, Tone::Neutral);
                if let Some((i, mode)) = layout.mode {
                    let p = &self.params[i];
                    let names: Vec<&str> = p.choices.iter().map(String::as_str).collect();
                    // Off, Basic and Advanced do not fit beside the pills in a narrow window: then
                    // they go on a line of their own rather than past the edge.
                    let text_w = |t: &str, size: f32| {
                        ui.painter()
                            .layout_no_wrap(
                                t.to_owned(),
                                egui::FontId::proportional(size),
                                pal.text,
                            )
                            .size()
                            .x
                    };
                    let needed = 8.0
                        + text_w("Processing", 12.0)
                        + 8.0
                        + names.iter().map(|n| text_w(n, 13.0) + 24.0).sum::<f32>()
                        + 4.0;
                    // What is visible, not what the layout would allow (it may run past the
                    // window's edge).
                    let room = ui
                        .available_width()
                        .min(ui.clip_rect().right() - ui.cursor().left());
                    if room < needed {
                        ui.end_row();
                    } else {
                        ui.add_space(8.0);
                    }
                    ui.label(RichText::new("Processing").size(12.0).color(pal.text_dim));
                    let wanted = match mode {
                        ToneMode::Off => "Off",
                        ToneMode::Basic => "Basic",
                        ToneMode::Advanced => "Advanced",
                    };
                    let mut sel = names.iter().position(|n| *n == wanted).unwrap_or(0);
                    let r = ui
                        .scope_builder(
                            UiBuilder::new()
                                .accessibility_role(Role::RadioGroup)
                                .accessibility_label("Processing"),
                            |ui| widgets::segmented(ui, pal, &mut sel, &names, p.writable),
                        )
                        .inner
                        .on_hover_text(
                            "Off: no processing. Basic: depth, sparkle and punch. \
                             Advanced: every stage.",
                        );
                    if r.changed() {
                        actions.push(Action::Set(p.id.clone(), Value::Choice(sel as u8)));
                    }
                }
            });
        });
    }

    /// What goes on a card, and how tall each line is at content width `w`.
    fn card_items(&self, ui: &Ui, c: &Card, w: f32) -> Vec<(Item, f32)> {
        let mut items = Vec::new();
        for &i in &c.rows {
            let p = &self.params[i];
            let labelled =
                cards::row_label(c.title, &p.label).is_some() || !p.writable || p.absent.is_some();
            let kind = match p.kind {
                ParamKind::Range { .. } => RowKind::Slider,
                ParamKind::Toggle => RowKind::Toggle,
                ParamKind::Choice => RowKind::Choice { labelled },
            };
            items.push((Item::Param(i), grid::row_height(kind)));
        }
        if c.section == Section::Input {
            // The level caption goes under the gain (or first, when there is no gain).
            let at = c
                .rows
                .iter()
                .position(|&i| matches!(self.params[i].kind, ParamKind::Range { .. }))
                .map_or(0, |k| k + 1);
            items.insert(at, (Item::Level, grid::row_height(RowKind::Caption)));
        }
        if items.is_empty() {
            let h = blurb_galley(ui, &self.pal, c.capability, w).size().y;
            items.push((Item::Blurb, grid::row_height(RowKind::Text(h))));
        }
        items
    }

    /// The cards in a grid: equal widths filling the row (up to a maximum), and one height for
    /// each grid row (see [`cards::grid`] for the rule and the "More" line).
    fn card_grid(
        &self,
        ui: &mut Ui,
        dev: &DeviceSummary,
        cards: &[Card],
        actions: &mut Vec<Action>,
    ) {
        let width = ui.available_width();
        let (cols, card_w) = grid::columns(width, cards.len());
        let inner_w = card_w - 2.0 * grid::PAD;
        let items: Vec<Vec<(Item, f32)>> = cards
            .iter()
            .map(|c| self.card_items(ui, c, inner_w))
            .collect();
        let heights: Vec<Vec<f32>> = items
            .iter()
            .map(|v| v.iter().map(|(_, h)| *h).collect())
            .collect();
        let slices: Vec<&[f32]> = heights.iter().map(Vec::as_slice).collect();
        let row_common = grid::row_heights(&slices, cols, ui.available_height());
        let fits: Vec<grid::Fit> = heights
            .iter()
            .enumerate()
            .map(|(k, h)| grid::fit(h, row_common[k / cols]))
            .collect();
        let keys: Vec<String> = cards.iter().map(|c| more_key(&dev.id, c)).collect();
        let open: Vec<bool> = keys.iter().map(|k| self.expanded.contains(k)).collect();
        // A grid row grows with an open card in it, so the row stays aligned.
        let row_heights: Vec<f32> = row_common
            .iter()
            .enumerate()
            .map(|(r, &common)| {
                let start = r * cols;
                (start..(start + cols).min(cards.len()))
                    .filter(|&k| open[k] && fits[k].overflow)
                    .map(|k| fits[k].open)
                    .fold(common, f32::max)
                    + 2.0 * grid::PAD
            })
            .collect();
        let dupes = cards::CardDupes::collect(cards, &self.params);
        let total = row_heights.iter().sum::<f32>()
            + grid::GAP * row_heights.len().saturating_sub(1) as f32;
        let (_, area) = ui.allocate_space(vec2(width, total));
        let mut y = area.top();
        for (r, h) in row_heights.iter().enumerate() {
            for col in 0..cols {
                let k = r * cols + col;
                if k >= cards.len() {
                    break;
                }
                let x = area.left() + col as f32 * (card_w + grid::GAP);
                let rect = Rect::from_min_size(pos2(x, y), vec2(card_w, *h));
                let shown = if open[k] || !fits[k].overflow {
                    items[k].len()
                } else {
                    fits[k].visible
                };
                let more = fits[k].overflow.then_some((open[k], keys[k].as_str()));
                self.card(
                    ui,
                    rect,
                    &cards[k],
                    &items[k][..shown],
                    more,
                    &dupes,
                    actions,
                );
            }
            y += h + grid::GAP;
        }
    }

    /// One card in `rect`: header (title, and the stage's switch), its rows, and the "More" line
    /// when `more` is set (whether it is open, and its key).
    #[allow(clippy::too_many_arguments)]
    fn card(
        &self,
        ui: &mut Ui,
        rect: Rect,
        c: &Card,
        items: &[(Item, f32)],
        more: Option<(bool, &str)>,
        dupes: &cards::CardDupes,
        actions: &mut Vec<Action>,
    ) {
        let pal = &self.pal;
        widgets::card_face(ui, pal, rect);
        let mut ui = ui.new_child(
            UiBuilder::new()
                .id_salt(("card", c.title))
                .max_rect(rect.shrink(grid::PAD))
                .layout(Layout::top_down(Align::Min))
                .accessibility_role(Role::Group)
                .accessibility_label(c.title),
        );
        widgets::group_bounds(&ui, rect);
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let ui = &mut ui;
        let w = ui.available_width();
        let lit = c
            .switch
            .is_none_or(|i| matches!(self.params[i].value, Some(Value::Bool(true))));

        // Header: title left, switch right.
        let (id, head) = ui.allocate_space(vec2(w, grid::HEADER));
        let mut title_rect = head;
        let mut state = None;
        if let Some(i) = c.switch {
            let p = &self.params[i];
            let at = Rect::from_min_size(
                pos2(
                    head.right() - widgets::SWITCH.x,
                    head.center().y - widgets::SWITCH.y / 2.0,
                ),
                widgets::SWITCH,
            );
            let mut on = matches!(p.value, Some(Value::Bool(true)));
            let r = widgets::switch_at(
                ui,
                pal,
                at,
                id.with("switch"),
                c.title,
                &mut on,
                p.writable && p.value.is_some(),
            )
            .on_hover_text(c.capability.explain());
            if r.changed() {
                actions.push(Action::Set(p.id.clone(), Value::Bool(on)));
            }
            title_rect.max.x = at.left() - 8.0;
            state = Some(match p.value {
                Some(Value::Bool(true)) => "On",
                Some(Value::Bool(false)) => "Off",
                _ => "Unknown",
            });
        }
        let title = widgets::Text {
            text: c.title,
            size: 14.5,
            colour: if lit { pal.text } else { pal.text_dim },
        };
        let state = state.map(|s| widgets::Text {
            text: s,
            size: 12.0,
            colour: pal.text_dim,
        });
        widgets::text_line(ui, pal, title_rect, id, Some(title), state, false);

        for (item, h) in items {
            ui.add_space(grid::ROW_GAP);
            match *item {
                Item::Param(i) => self.row(ui, c, &self.params[i], lit, w, dupes, actions),
                Item::Level => {
                    let (id, r) = ui.allocate_space(vec2(w, *h));
                    widgets::level_caption(ui, pal, r, id);
                }
                Item::Blurb => {
                    let (_, r) = ui.allocate_space(vec2(w, *h));
                    let g = blurb_galley(ui, pal, c.capability, w);
                    ui.painter().galley(r.left_top(), g, pal.text_dim);
                }
            }
        }
        if let Some((open, key)) = more {
            ui.add_space(grid::ROW_GAP);
            let (id, r) = ui.allocate_space(vec2(w, grid::MORE));
            let name = format!(
                "{} {} settings",
                if open { "Fewer" } else { "More" },
                c.title.to_lowercase()
            );
            if widgets::more_line(ui, pal, r, id, open, &name).clicked() {
                actions.push(Action::More(key.to_owned()));
            }
        }
    }

    /// One parameter row, `w` wide: label and value on one line with the slider under it, label and
    /// switch on one line, or a label line over a segmented control.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &self,
        ui: &mut Ui,
        c: &Card,
        p: &ParamState,
        lit: bool,
        w: f32,
        dupes: &cards::CardDupes,
        actions: &mut Vec<Action>,
    ) {
        let pal = &self.pal;
        let enabled = p.writable && p.value.is_some();
        let label = cards::row_label(c.title, &p.label);
        let raw_name = label.clone().unwrap_or_else(|| c.title.to_owned());
        let name = if dupes.rows.contains(&raw_name) && !raw_name.eq_ignore_ascii_case(c.title) {
            format!("{} {}", c.title, raw_name.to_lowercase())
        } else {
            raw_name
        };
        let left = label
            .as_deref()
            .map(|l| widgets::Text::body(l, if lit { pal.text } else { pal.text_dim }));
        match p.kind {
            ParamKind::Range {
                min,
                max,
                step,
                unit,
            } => {
                let mut v = match p.value {
                    Some(Value::Number(n)) => n,
                    _ => min,
                };
                let shown = match p.value {
                    Some(Value::Number(n)) => format_number(n, step, unit.suffix()),
                    _ if p.absent.is_some() => "Not available".into(),
                    _ => "Unknown".into(),
                };
                let (id, line) = ui.allocate_space(vec2(w, grid::LINE));
                let value = widgets::Text::body(&shown, pal.text_dim);
                widgets::text_line(ui, pal, line, id, left, Some(value), !p.writable);
                ui.add_space(grid::LINE_GAP);
                let r = widgets::well_slider(
                    ui,
                    pal,
                    &name,
                    &mut v,
                    Range { min, max, step },
                    lit,
                    enabled,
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
            }
            ParamKind::Toggle => {
                let (id, line) = ui.allocate_space(vec2(w, grid::TOGGLE));
                let at = Rect::from_min_size(
                    pos2(
                        line.right() - widgets::SWITCH.x,
                        line.center().y - widgets::SWITCH.y / 2.0,
                    ),
                    widgets::SWITCH,
                );
                let mut on = matches!(p.value, Some(Value::Bool(true)));
                // The main window has no key for it (the mini window's M is its own).
                let hint = if p.capability == Capability::Mute && !p.writable {
                    "Shown from the microphone. Mute or unmute it with its own control (the \
                     wheel on a PodMic USB)."
                } else if p.capability == Capability::Mute {
                    "Mute or unmute the microphone"
                } else {
                    name.as_str()
                };
                if widgets::switch_at(ui, pal, at, id.with("switch"), &name, &mut on, enabled)
                    .on_hover_text(hint)
                    .changed()
                {
                    actions.push(Action::Set(p.id.clone(), Value::Bool(on)));
                }
                let mut text = line;
                text.max.x = at.left() - 8.0;
                widgets::text_line(ui, pal, text, id, left, None, !p.writable);
            }
            ParamKind::Choice => {
                if label.is_some() || !p.writable || p.absent.is_some() {
                    let (id, line) = ui.allocate_space(vec2(w, grid::LINE));
                    // A transmitter in its case: say so instead of showing no choice (D16).
                    let right = p
                        .absent
                        .as_ref()
                        .map(|_| widgets::Text::body("Not available", pal.text_dim));
                    let r = widgets::text_line(ui, pal, line, id, left, right, !p.writable);
                    if let (Some(r), Some(why)) = (r, &p.absent) {
                        r.on_hover_text(capitalise(why));
                    }
                    ui.add_space(grid::LINE_GAP);
                }
                let names: Vec<&str> = p.choices.iter().map(String::as_str).collect();
                let a11y_owned: Vec<String> = p
                    .choices
                    .iter()
                    .map(|opt| {
                        if dupes.choices.contains(opt.as_str()) {
                            format!("{name}: {opt}")
                        } else {
                            opt.clone()
                        }
                    })
                    .collect();
                let a11y_refs: Vec<&str> = a11y_owned.iter().map(String::as_str).collect();
                let mut sel = match p.value {
                    Some(Value::Choice(c)) => usize::from(c),
                    _ => usize::MAX,
                };
                let hint = p
                    .absent
                    .as_deref()
                    .map_or_else(|| c.capability.explain().to_owned(), capitalise);
                if ui
                    .scope_builder(
                        UiBuilder::new()
                            .accessibility_role(Role::RadioGroup)
                            .accessibility_label(&name),
                        |ui| {
                            widgets::segmented_wide_named(
                                ui, pal, &mut sel, &names, &a11y_refs, enabled, w,
                            )
                        },
                    )
                    .inner
                    .on_hover_text(hint)
                    .changed()
                {
                    actions.push(Action::Set(p.id.clone(), Value::Choice(sel as u8)));
                }
            }
        }
    }

    fn service_down_screen(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        centred(ui, |ui| {
            ui.label(
                RichText::new("The Norse Voice service is not running")
                    .size(18.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "The app talks to your microphone through a small background service, norse-voiced. \
                     Your microphone keeps working as a normal USB microphone without it.",
                )
                .color(pal.text_dim),
            );
            ui.add_space(12.0);
            widgets::card(ui, pal, |ui| {
                ui.set_width(ui.available_width());
                ui.label("Start the service. This page connects by itself when it starts.");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.add(look::primary_button(pal, "Start service")).clicked() {
                        actions.push(Action::StartService);
                    }
                    if look::action_button(ui, pal, "Try again").clicked() {
                        actions.push(Action::Reconnect);
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("In a terminal, the same is:")
                        .size(11.5)
                        .color(pal.text_dim),
                );
                code(ui, pal, "systemctl --user start norse-voiced");
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "To look around without a microphone, start the app with norse-voice --demo.",
                )
                .color(pal.text_dim),
            );
            if let Some(why) = &self.service_down {
                ui.label(
                    RichText::new(format!("Details: {why}"))
                        .size(11.0)
                        .color(pal.text_faint),
                );
            }
        });
    }

    /// No supported microphone: on a card (readable on any desktop behind the canvas), with the
    /// way to the studio, which records with any microphone (D17.30, F17).
    fn no_device_screen(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        centred(ui, |ui| {
            widgets::card(ui, pal, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No supported microphone found")
                        .size(18.0)
                        .strong(),
                );
                ui.label(
                    RichText::new(
                        "Plug in your mic with a USB cable. This page updates by itself.",
                    )
                    .color(pal.text_dim),
                );
                ui.add_space(12.0);
                ui.label(
                    RichText::new(
                        "The Recording studio works with any microphone, also one Voice \
                         has no controls for.",
                    )
                    .color(pal.text_dim),
                );
                ui.add_space(4.0);
                if look::action_icon_button(
                    ui,
                    pal,
                    Some(crate::icons::Icon::Record),
                    Some("Record with any microphone \u{2192} Recording studio"),
                    "Record with any microphone",
                    true,
                )
                .on_hover_text(format!(
                    "Open the Recording studio{}",
                    crate::studio::keymap::hint_paren(
                        &self.studio,
                        nv_keys::Action::WindowTabStudio
                    )
                ))
                .clicked()
                {
                    actions.push(Action::Tab(Tab::Studio));
                }
            });
            ui.add_space(16.0);
            widgets::caption(ui, pal, "Devices Voice knows");
            widgets::card(ui, pal, |ui| {
                ui.set_width(ui.available_width());
                for m in models::ALL {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(m.name).strong());
                        // Only where it is true: a model with verified settings says which
                        // firmware they were verified on.
                        if m.verified_firmware.is_empty() {
                            widgets::badge(ui, pal, "Not verified yet", Tone::Neutral);
                        } else {
                            widgets::badge(
                                ui,
                                pal,
                                &format!("Verified on firmware {}", m.verified_firmware.join(", ")),
                                Tone::Neutral,
                            );
                        }
                    });
                }
                ui.label(
                    RichText::new("Settings are only changed on hardware after we have tested them ourselves.")
                        .size(11.5)
                        .color(pal.text_dim),
                );
            });
        });
    }

    /// What Norse Voice did with the settings it keeps for a microphone that forgets them
    /// (D17.50). In a conflict the person chooses; nothing is written until they do.
    fn kept_notice(
        &self,
        ui: &mut Ui,
        dev: &DeviceSummary,
        kept: &nv_ipc::KeptStatus,
        actions: &mut Vec<Action>,
    ) {
        let pal = &self.pal;
        match kept.state {
            nv_ipc::KeptState::Adopted | nv_ipc::KeptState::Applied => return,
            nv_ipc::KeptState::Failed => {
                widgets::notice(
                    ui,
                    pal,
                    &Problem {
                        what: "Your settings could not all be put back.".into(),
                        why: kept.message.clone(),
                        next: String::new(),
                    },
                    false,
                );
            }
            nv_ipc::KeptState::Conflict => {
                widgets::card(ui, pal, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(format!("The {} was changed elsewhere", dev.name))
                            .size(15.0)
                            .strong(),
                    );
                    ui.label(
                        "Since Voice last saw it, these settings were changed on the \
                         microphone, for example in RØDE Central or on another computer. \
                         Voice has not changed anything.",
                    );
                    ui.add_space(4.0);
                    for d in &kept.differences {
                        ui.label(
                            RichText::new(kept_difference_line(d))
                                .size(11.5)
                                .color(pal.text_dim),
                        );
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(look::primary_button(pal, "Use my Norse Voice settings"))
                            .clicked()
                        {
                            actions.push(Action::ResolveSettings(
                                dev.id.clone(),
                                nv_ipc::KeptChoice::UseMine,
                            ));
                        }
                        if ui.button("Keep what's on the microphone").clicked() {
                            actions.push(Action::ResolveSettings(
                                dev.id.clone(),
                                nv_ipc::KeptChoice::KeepDevice,
                            ));
                        }
                    });
                });
            }
        }
        ui.add_space(grid::GAP);
    }

    fn detected_screen(&self, ui: &mut Ui, dev: &DeviceSummary, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        widgets::notice(ui, pal, &detected_problem(dev), false);
        if let Some(fw) = &dev.firmware {
            ui.label(
                RichText::new(format!("Firmware {fw}"))
                    .size(11.5)
                    .color(pal.text_dim),
            );
        }
        if dev.blocker == Some(Blocker::NeedsAccess) {
            ui.add_space(8.0);
            self.access_card(ui, dev, actions);
        }
    }

    /// The one-button way to give this user access (D14).
    fn access_card(&self, ui: &mut Ui, dev: &DeviceSummary, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        widgets::card(ui, pal, |ui| {
            ui.set_width(ui.available_width().min(620.0));
            ui.label(RichText::new("Give Voice access").size(15.0).strong());
            if access::rule_installed() {
                ui.label(format!(
                    "Access is set up on this computer. Unplug the {} and plug it in again, \
                     then check again.",
                    dev.name
                ));
                ui.add_space(4.0);
                if ui.add(look::primary_button(pal, "Check again")).clicked() {
                    actions.push(Action::Rescan);
                }
                return;
            }
            ui.label(
                "Linux lets a program talk to a USB device's controls only when a small system \
                 rule allows it. Voice can add that rule for you. Your computer asks for \
                 your password once.",
            );
            ui.label(
                RichText::new(
                    "The rule covers only the logged-in user and only these RØDE microphones' \
                     control channel. It never touches firmware.",
                )
                .size(11.5)
                .color(pal.text_dim),
            );
            ui.add_space(6.0);
            let helper = match (&self.password.running, &self.password.to_start) {
                (Some(_), _) => None,
                (None, Some((a, _))) => Some(format!(
                    "Voice first starts {}, the password helper for this desktop.",
                    a.name
                )),
                (None, None) if self.password.desktop.is_some() => Some(format!(
                    "This computer has no password helper yet. Install {} from your software \
                     centre (search for \"polkit agent\"), then press Set up access.",
                    self.password.suggested().name
                )),
                (None, None) => None,
            };
            if let Some(h) = helper {
                ui.label(RichText::new(h).size(11.5).color(pal.text_dim));
                ui.add_space(4.0);
            }
            let running = matches!(self.access, AccessSetup::Running(_));
            let label = if running {
                "Waiting for the password dialog…"
            } else {
                "Set up access"
            };
            if ui
                .add_enabled(!running, look::primary_button(pal, label))
                .clicked()
            {
                actions.push(Action::SetupAccess);
            }
            if let AccessSetup::Failed(e) = &self.access {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("{}.", capitalise(&e.to_string()))).color(pal.text_dim),
                );
                if *e == SetupError::NoAgent {
                    match &self.password.to_start {
                        Some((a, _)) => {
                            ui.label(format!(
                                "Voice can start {}, which is installed on this computer.",
                                a.name
                            ));
                            ui.add_space(4.0);
                            if ui
                                .add_enabled(
                                    !running,
                                    look::primary_button(
                                        pal,
                                        "Start password helper and try again",
                                    ),
                                )
                                .clicked()
                            {
                                actions.push(Action::StartAgentAndSetup);
                            }
                        }
                        None => {
                            ui.label(format!(
                                "Install {} from your software centre (search for \"polkit \
                                 agent\"), then press Set up access again.",
                                self.password.suggested().name
                            ));
                        }
                    }
                }
                if !matches!(e, SetupError::Cancelled) {
                    ui.add_space(4.0);
                    ui.collapsing("For terminal users", |ui| {
                        ui.label(
                            RichText::new("The same, by hand:")
                                .size(11.5)
                                .color(pal.text_dim),
                        );
                        code(ui, pal, access::BY_HAND);
                    });
                }
            }
        });
    }

    fn profiles_view(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        if self.service_down.is_some() {
            return self.service_down_screen(ui, actions);
        }
        let pal = &self.pal;
        let dev = self.selected_device().filter(|d| d.controllable);
        let side_by_side = ui.available_width() >= 700.0;
        let list_card = |ui: &mut Ui, w: f32, actions: &mut Vec<Action>| {
            widgets::card(ui, pal, |ui| {
                ui.set_width(w);
                widgets::caption(ui, pal, "Saved profiles");
                if self.profiles.is_empty() {
                    ui.label(RichText::new("No profiles yet").color(pal.text_dim));
                }
                let mut models_seen: Vec<&str> = Vec::new();
                for p in &self.profiles {
                    if !models_seen.contains(&p.device.as_str()) {
                        models_seen.push(&p.device);
                    }
                }
                for model in models_seen {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(model_name(model))
                            .size(11.0)
                            .color(pal.text_dim),
                    );
                    for p in self.profiles.iter().filter(|p| p.device == model) {
                        let on = self.profile_pick.as_deref() == Some(p.name.as_str());
                        let sub = if p.default { "Default" } else { "" };
                        if device_row(ui, pal, &p.name, sub, on).clicked() {
                            actions.push(Action::PickProfile(p.name.clone()));
                        }
                    }
                }
            });
        };
        let detail_cards = |ui: &mut Ui, w: f32, actions: &mut Vec<Action>| {
            if let Some(name) = &self.profile_pick
                && let Some(p) = self.profiles.iter().find(|p| &p.name == name)
            {
                widgets::card(ui, pal, |ui| {
                    ui.set_width(w);
                    ui.label(RichText::new(&p.name).size(16.0).strong());
                    ui.label(
                        RichText::new(format!("For {}", model_name(&p.device))).color(pal.text_dim),
                    );
                    ui.add_space(8.0);
                    let fits = dev.is_some_and(|d| d.model == p.device);
                    let label = match dev {
                        Some(d) if fits => format!("Apply to {}", d.name),
                        _ => "Apply".into(),
                    };
                    let r = ui
                        .add_enabled(fits, look::primary_button(pal, &label))
                        .on_disabled_hover_text(
                            "Select a connected device of the kind this profile is for",
                        );
                    if r.clicked() {
                        actions.push(Action::ApplyProfile(p.name.clone()));
                    }
                    if !fits {
                        // Say why Apply is off, not only on hover.
                        let model = model_name(&p.device);
                        let why = match dev {
                            Some(d) => format!(
                                "{} is selected. To apply this profile, pick a {model} on the \
                                 Device page.",
                                d.name
                            ),
                            None => format!("Connect a {model} to apply this profile."),
                        };
                        ui.add_space(4.0);
                        ui.label(RichText::new(why).size(11.5).color(pal.text_dim));
                    }
                    ui.add_space(12.0);
                    self.profile_file_actions(ui, p, actions);
                });
                ui.add_space(8.0);
            } else if !self.profiles.is_empty() {
                // Nothing picked yet: say what the list is for, so the column is not a gap.
                widgets::card(ui, pal, |ui| {
                    ui.set_width(w);
                    widgets::card_title(ui, pal, "No profile picked", false);
                    ui.label(
                        RichText::new(
                            "Pick a profile in the list to apply it, make it the default, or \
                             delete it. Profiles are files on this computer; nothing is stored \
                             on the microphone.",
                        )
                        .size(11.5)
                        .color(pal.text_dim),
                    );
                });
                ui.add_space(8.0);
            }
            widgets::card(ui, pal, |ui| {
                ui.set_width(w);
                widgets::card_title(ui, pal, "Save current settings", true);
                let Some(d) = dev else {
                    ui.label(
                        RichText::new("Connect a device to save its settings.").color(pal.text_dim),
                    );
                    return;
                };
                ui.label(
                    RichText::new(format!("Saves what {} has now, on this computer.", d.name))
                        .color(pal.text_dim),
                );
                let mut name = self.save_as.clone();
                let r = ui.add(
                    egui::TextEdit::singleline(&mut name)
                        .hint_text("Profile name")
                        .desired_width(260.0_f32.min(w)),
                );
                ui.ctx()
                    .accesskit_node_builder(r.id, |b| b.set_label("Profile name"));
                if r.changed() {
                    actions.push(Action::SaveAsText(name.clone()));
                }
                // The service treats names that differ only in case as the same profile.
                let wanted = name.trim().to_lowercase();
                let exists = self
                    .profiles
                    .iter()
                    .any(|p| p.name.trim().to_lowercase() == wanted);
                if exists {
                    ui.label(
                        RichText::new("A profile with this name exists. Saving replaces it.")
                            .size(11.5)
                            .color(pal.warning),
                    );
                }
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let save = ui.add_enabled(
                    !name.trim().is_empty(),
                    look::primary_button(pal, "Save profile"),
                );
                if save.clicked() || (enter && !name.trim().is_empty()) {
                    actions.push(Action::SaveProfile(name.clone()));
                }
            });
        };
        // A list with its details, centred as one block like the Settings column (F18).
        // `list_card` and `detail_cards` take the content width; a card adds 2 × 16 of margin.
        const MARGIN: f32 = 32.0;
        const GAP: f32 = 12.0;
        if side_by_side {
            let list_w = PROFILE_LIST_WIDTH;
            let detail_w = (ui.available_width() - list_w - GAP - 2.0 * MARGIN)
                .clamp(280.0, PROFILE_DETAIL_WIDTH);
            let block = list_w + detail_w + 2.0 * MARGIN + GAP;
            let pad = ((ui.available_width() - block) / 2.0).max(0.0).floor();
            ui.horizontal_top(|ui| {
                // No spacing between the columns but the gap; the cards keep their own.
                let spacing = ui.spacing().item_spacing.x;
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(pad);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    list_card(ui, list_w, actions);
                });
                ui.add_space(GAP);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    detail_cards(ui, detail_w, actions);
                });
            });
        } else {
            let col = ui.available_width().min(look::SETTINGS_CARD_MAX_WIDTH);
            let w = (col - MARGIN).max(200.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(col);
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    list_card(ui, w, actions);
                    ui.add_space(8.0);
                    detail_cards(ui, w, actions);
                });
            });
        }
    }

    /// "Set as default" and "Delete" (with a confirm step) for the picked profile. Both change
    /// files on this computer only; nothing is sent to a device.
    fn profile_file_actions(&self, ui: &mut Ui, p: &ProfileSummary, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        let model = model_name(&p.device);
        if self.confirm_delete.as_deref() == Some(p.name.as_str()) {
            ui.label(
                RichText::new(format!(
                    "Delete \"{}\"? The file is removed from this computer. This can't be undone.",
                    p.name
                ))
                .color(pal.warning),
            );
            ui.horizontal(|ui| {
                if look::action_button(ui, pal, "Delete profile").clicked() {
                    actions.push(Action::Delete(p.name.clone()));
                }
                if look::action_button(ui, pal, "Keep it").clicked() {
                    actions.push(Action::CancelDelete);
                }
            });
            return;
        }
        ui.horizontal(|ui| {
            if p.default {
                if look::action_button(ui, pal, "Remove as default")
                    .on_hover_text(format!(
                        "Stop applying this profile by itself when a simulated {model} appears"
                    ))
                    .clicked()
                {
                    actions.push(Action::SetDefault(p.device.clone(), None));
                }
            } else if look::action_button(ui, pal, "Set as default")
                .on_hover_text(format!(
                    "Apply this profile by itself when a simulated {model} appears. Nothing is \
                     written to a real microphone when it connects; apply the profile yourself."
                ))
                .clicked()
            {
                actions.push(Action::SetDefault(p.device.clone(), Some(p.name.clone())));
            }
            if look::action_button(ui, pal, "Delete\u{2026}").clicked() {
                actions.push(Action::AskDelete(p.name.clone()));
            }
        });
        if p.default {
            ui.label(
                RichText::new(format!("Default for {model}"))
                    .size(11.5)
                    .color(pal.text_dim),
            );
        }
    }

    /// Settings: the tray at login, and what RustGuard found that stands in its way.
    fn tray_card(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        let t = &self.tray;
        widgets::card(ui, pal, |ui| {
            ui.set_width(look::settings_card_inner_width(ui));
            widgets::card_title(ui, pal, "Tray", true);
            let mut on = !t.opted_out;
            if ui
                .checkbox(&mut on, "Start the tray at login")
                .on_hover_text("Hidden until a microphone is connected")
                .changed()
            {
                actions.push(Action::SetTrayAtLogin(on));
            }
            let dim = |ui: &mut Ui, text: String| {
                ui.label(RichText::new(text).size(11.5).color(pal.text_dim));
            };
            dim(
                ui,
                "The icon stays hidden until a microphone Voice knows is connected, and its \
                 menu holds only what that microphone has."
                    .into(),
            );
            if !t.opted_out && t.route == autostart::Route::None {
                let desktop = t.desktop.as_deref().unwrap_or("this desktop");
                dim(
                    ui,
                    format!(
                        "Your desktop ({desktop}) does not start programs at login by itself. \
                         Voice starts the tray whenever you open the app. To have it from \
                         login, add \"norse-voice --tray\" to your desktop's startup programs."
                    ),
                );
            }
            if t.tray_host == Some(false) {
                dim(
                    ui,
                    "Your panel has no tray area right now, so the icon cannot be shown. The \
                     Waybar tray module, KDE Plasma, or the AppIndicator extension on GNOME \
                     provide one."
                        .into(),
                );
            }
            ui.add_space(8.0);
            let mut msg = self.messages.on;
            if ui
                .checkbox(
                    &mut msg,
                    "Show a message when a microphone or transmitter connects or disconnects",
                )
                .on_hover_text(
                    "For every supported microphone and the transmitters of the Wireless Micro. \
                     Shown by the tray, not at start-up",
                )
                .changed()
            {
                actions.push(Action::SetTransmitterMessages(msg));
            }
            if self.messages.server == Some(false) {
                dim(
                    ui,
                    "No notification service is running, so these messages cannot be shown. \
                     Install mako or swaync and start it with your session."
                        .into(),
                );
            }
        });
    }

    /// Norse Voice Mix in Settings (D17.54, D17.57): a short pointer. The switch and its status
    /// live on the Live tab (and in the tray), so there is one place that explains it. Without
    /// voice effects (D17.58) that place is the studio's mixer.
    fn voice_mix_card(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        let v = &self.studio.voice_mix;
        widgets::card(ui, pal, |ui| {
            ui.set_width(look::settings_card_inner_width(ui));
            widgets::card_title(ui, pal, "Norse Voice Mix", true);
            let state = if v.on { "on" } else { "off" };
            let (text, button, tab) = if self.studio.voice_fx_on {
                (
                    format!(
                        "Norse Voice Mix is {state}. It and the voice effects are on the Live tab \
                         ({LIVE_KEY})."
                    ),
                    "Open the Live tab",
                    Tab::Live,
                )
            } else {
                (
                    format!(
                        "Norse Voice Mix is {state}. Its switch is in the Recording studio, at the \
                         top of the mixer."
                    ),
                    "Open the Recording studio",
                    Tab::Studio,
                )
            };
            ui.label(RichText::new(text).size(11.5).color(pal.text_dim));
            ui.add_space(4.0);
            if look::action_button_named(ui, pal, button, button).clicked() {
                actions.push(Action::Tab(tab));
            }
        });
    }

    fn settings_view(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let pal = &self.pal;
        let col_w = ui.available_width().min(look::SETTINGS_CARD_MAX_WIDTH);
        ui.vertical_centered(|ui| {
            ui.set_max_width(col_w);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                widgets::card(ui, pal, |ui| {
                    ui.set_width(look::settings_card_inner_width(ui));
                    widgets::card_title(ui, pal, "Colour pack", true);
                    let names: Vec<&str> = Pack::ALL.iter().map(|p| p.name()).collect();
                    let mut sel = Pack::ALL
                        .iter()
                        .position(|p| *p == self.look.pack)
                        .unwrap_or(0);
                    if widgets::segmented(ui, pal, &mut sel, &names, true).changed() {
                        actions.push(Action::SetPack(Pack::ALL[sel]));
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.label("Canvas opacity");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:.0} %", self.look.canvas_alpha * 100.0))
                                    .color(pal.text_dim),
                            );
                        });
                    });
                    let mut a = self.look.canvas_alpha * 100.0;
                    let range = Range {
                        min: Look::MIN_ALPHA * 100.0,
                        max: 100.0,
                        step: 1.0,
                    };
                    let r =
                        widgets::well_slider(ui, pal, "Canvas opacity", &mut a, range, true, true);
                    if r.drag_stopped() {
                        actions.push(Action::SetOpacity(a / 100.0, true));
                    } else if r.changed() {
                        actions.push(Action::SetOpacity(a / 100.0, !r.dragged()));
                    }
                    ui.label(
                        RichText::new(
                            "Lower opacity lets the desktop show through the background. Your compositor may blur \
                             it. Cards always stay solid.",
                        )
                        .size(11.5)
                        .color(pal.text_dim),
                    );
                    if let Some(p) = &self.look_path {
                        ui.label(
                            RichText::new(format!("Saved in {}", p.display()))
                                .size(11.0)
                                .color(pal.text_faint),
                        );
                    }
                });
                ui.add_space(8.0);
                // --- updates ---
                let mut update_actions = Vec::new();
                self.updates.card(ui, pal, &mut update_actions);
                actions.extend(update_actions.into_iter().map(Action::Updates));
                self.tray_card(ui, actions);
                ui.add_space(8.0);
                if crate::keys_ui::settings_card(ui, &self.studio.keys, pal) {
                    actions.push(Action::Studio(StudioAction::OpenKeys));
                }
                ui.add_space(8.0);
                self.voice_mix_card(ui, actions);
                // --- live ---
                if self.studio.voice_fx_on {
                    ui.add_space(8.0);
                    let mut live_actions = Vec::new();
                    let card = ui.scope(|ui| {
                        crate::live::settings_card(ui, pal, &self.live.fx, &mut live_actions);
                    });
                    if self.live.reveal_settings {
                        card.response.scroll_to_me(Some(Align::Center));
                        actions.push(Action::Live(crate::live::LiveAction::SettingsShown));
                    }
                    actions.extend(live_actions.into_iter().map(Action::Live));
                }
                // --- models / processing ---
                ui.add_space(8.0);
                let mut proc_actions = Vec::new();
                crate::settings_processing::card(
                    ui,
                    pal,
                    self.service_down.is_none(),
                    &self.processing,
                    &mut proc_actions,
                );
                actions.extend(proc_actions.into_iter().map(Action::Processing));
                ui.add_space(8.0);
                let mut model_actions = Vec::new();
                crate::models_ui::card(
                    ui,
                    pal,
                    self.service_down.is_none(),
                    &self.models,
                    self.processing.status.as_ref(),
                    &mut model_actions,
                );
                actions.extend(model_actions.into_iter().map(Action::Models));
                ui.add_space(8.0);
                widgets::card(ui, pal, |ui| {
                    ui.set_width(look::settings_card_inner_width(ui));
                    widgets::card_title(ui, pal, "About", true);
                    crate::brand::logo(ui, 34.0);
                    ui.add_space(6.0);
                    ui.label(format!(
                        "Voice {}. Free software under GPL-3.0-or-later.",
                        env!("CARGO_PKG_VERSION")
                    ));
                    ui.label(
                        RichText::new(
                            "RØDE and PodMic are trademarks of their owners. This project is not affiliated with or \
                             endorsed by RØDE.",
                        )
                        .size(11.5)
                        .color(pal.text_dim),
                    );
                });
            });
        });
    }
}

impl eframe::App for NorseVoiceApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The icons pick their master by physical pixels (a window may move to another screen).
        crate::icons::set_pixels_per_point(ctx.pixels_per_point());
        if self.service_wait.appeared() && self.service_down.is_some() {
            self.reconnect();
        }
        self.handle_incoming();
        self.access_done();
        self.updates.tick(&ctx);
        if self.tab == Tab::Studio && self.service_down.is_none() && !self.studio.loaded {
            self.studio_refresh();
        }
        // --- soundboard ---
        if self.tab == Tab::Soundboard && self.service_down.is_none() && !self.soundboard.loaded {
            self.soundboard_refresh();
        }
        // --- models / processing ---
        if self.tab == Tab::Settings && self.service_down.is_none() && !self.models.loaded {
            self.models_refresh();
        }
        // --- live ---
        if self.tab == Tab::Live && self.service_down.is_none() && !self.live.loaded {
            self.live_refresh();
        }
        // The key editor takes "Press a key" before the shortcuts below see it.
        crate::keys_ui::show(&ctx, &mut self.studio.keys, &self.pal);
        let mut actions = Vec::new();
        // --- models / processing ---
        let mut browser_actions = Vec::new();
        crate::models_ui::show_browser(&ctx, &mut self.models, &self.pal, &mut browser_actions);
        actions.extend(browser_actions.into_iter().map(Action::Models));
        self.shortcuts(&ctx, &mut actions);

        Panel::top("header")
            .frame(Frame::NONE.inner_margin(Margin {
                left: 16,
                right: 16,
                top: 12,
                bottom: 8,
            }))
            .show_separator_line(false)
            .show(ui, |ui| self.header(ui, &mut actions));
        // --- updates --- Asked once, until it is answered; Settings has the same switch.
        if self.updates.asks() && self.tab != Tab::Settings {
            let mut asked = Vec::new();
            Panel::top("updates-question")
                .frame(Frame::NONE.inner_margin(Margin::symmetric(16, 4)))
                .show_separator_line(false)
                .show(ui, |ui| self.updates.question(ui, &self.pal, &mut asked));
            actions.extend(asked.into_iter().map(Action::Updates));
        }
        Panel::bottom("status")
            .frame(Frame::NONE.inner_margin(Margin {
                left: 16,
                right: 16,
                top: 6,
                bottom: 8,
            }))
            .show_separator_line(false)
            .show(ui, |ui| self.status_line(ui));
        let show_list =
            self.tab == Tab::Device && self.service_down.is_none() && !self.devices.is_empty();
        if show_list {
            Panel::left("devices")
                .frame(Frame::NONE.inner_margin(Margin {
                    left: 16,
                    right: 8,
                    top: 8,
                    bottom: 8,
                }))
                .resizable(false)
                .exact_size(200.0)
                .show_separator_line(false)
                .show(ui, |ui| self.device_list(ui, &mut actions));
        }
        if self.tab == Tab::Studio && self.service_down.is_none() {
            // What the studio's pad row and soundboard strip ask of the soundboard.
            let mut sb_asked = Vec::new();
            // The studio fills the window and lays itself out (no scrolling page).
            egui::CentralPanel::no_frame().show(ui, |ui| {
                Frame::NONE
                    .inner_margin(Margin {
                        left: 16,
                        right: 16,
                        top: 4,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        if let Some(p) = &self.problem
                            && widgets::notice(ui, &self.pal, p, true)
                        {
                            actions.push(Action::Dismiss);
                        }
                        if self.problem.is_some() {
                            ui.add_space(8.0);
                        }
                        let mut asked = Vec::new();
                        // --- soundboard --- (lent to the studio for its pad row and mixer strip)
                        let mut host =
                            studio::padrow::Host::new(&mut self.soundboard, &mut sb_asked);
                        studio::show_with(
                            ui,
                            &mut self.studio,
                            Some(&mut host),
                            &self.pal,
                            &mut asked,
                        );
                        if host.open_tab {
                            actions.push(Action::Tab(Tab::Soundboard));
                        }
                        if self.studio.prefs_dirty {
                            self.studio.prefs_dirty = false;
                            if let Some(path) = &self.studio_config_path {
                                let _ =
                                    studio::state::save_studio_prefs(path, &self.studio.prefs());
                            }
                        }
                        actions.extend(asked.into_iter().map(Action::Studio));
                    });
            });
            self.act(&ctx, actions);
            // --- soundboard ---
            self.soundboard_frame(&ctx, sb_asked);
            self.studio_live(&ctx);
            return;
        }
        // --- soundboard --- the tab fills the window and lays itself out, like the studio.
        if self.tab == Tab::Soundboard && self.service_down.is_none() {
            let mut asked = Vec::new();
            egui::CentralPanel::no_frame().show(ui, |ui| {
                Frame::NONE
                    .inner_margin(Margin {
                        left: 16,
                        right: 16,
                        top: 4,
                        bottom: 8,
                    })
                    .show(ui, |ui| asked = self.soundboard_draw(ui));
            });
            self.act(&ctx, actions);
            self.soundboard_frame(&ctx, asked);
            return;
        }
        egui::CentralPanel::no_frame().show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                Frame::NONE.inner_margin(Margin::same(16)).show(ui, |ui| {
                    if let Some(p) = &self.problem
                        && widgets::notice(ui, &self.pal, p, true)
                    {
                        actions.push(Action::Dismiss);
                    }
                    if self.problem.is_some() {
                        ui.add_space(8.0);
                    }
                    match self.tab {
                        Tab::Device => self.device_view(ui, &mut actions),
                        // Drawn above while the service runs; this is the waiting screen.
                        Tab::Studio => self.service_down_screen(ui, &mut actions),
                        // --- soundboard ---
                        Tab::Soundboard => self.service_down_screen(ui, &mut actions),
                        // --- live ---
                        Tab::Live if self.service_down.is_none() => {
                            self.live_view(ui, &mut actions)
                        }
                        Tab::Live => self.service_down_screen(ui, &mut actions),
                        Tab::Profiles => self.profiles_view(ui, &mut actions),
                        Tab::Settings => self.settings_view(ui, &mut actions),
                    }
                });
            });
        });

        self.act(&ctx, actions);
        // --- soundboard ---
        self.soundboard_frame(&ctx, Vec::new());
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        look::clear_color(&self.look)
    }
}

// ---- small helpers -------------------------------------------------------------------------

/// What the detected-but-not-controllable screen says: the service's reason (which says why and
/// what to do), or the general explanation when the service gives none.
fn detected_problem(dev: &DeviceSummary) -> Problem {
    let what = format!("{} is detected, not controllable.", dev.name);
    let next = match dev.blocker {
        Some(Blocker::NeedsAccess) => "Set up access below; it takes one password.",
        Some(Blocker::FirmwareNotVerified) => {
            "Voice never updates firmware. Until this version is tested, the device works \
             as a normal USB device and Voice leaves it alone."
        }
        None => {
            "Voice leaves the device alone until then; it still works as a normal USB \
             microphone."
        }
    };
    match dev
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(reason) => Problem {
            what,
            why: reason.to_owned(),
            next: next.into(),
        },
        None => Problem {
            what,
            why: "Its settings have not been verified on Linux with our own tests, so the app \
                  leaves the device alone. The microphone still works as a normal USB microphone."
                .into(),
            next: "Nothing to do now. Control arrives in a later version.".into(),
        },
    }
}

/// The key that remembers whether a card is open, per device.
fn more_key(device: &str, c: &Card) -> String {
    format!("{device}/{}", c.title)
}

/// A short plain description for a card that has only its switch.
fn blurb(cap: Capability) -> &'static str {
    match cap {
        Capability::HighPass => "Removes low rumble, such as desk bumps and traffic.",
        other => other.explain(),
    }
}

/// [`blurb`] laid out at width `w`.
fn blurb_galley(ui: &Ui, pal: &Palette, cap: Capability, w: f32) -> std::sync::Arc<egui::Galley> {
    ui.painter().layout(
        blurb(cap).to_owned(),
        egui::FontId::proportional(12.5),
        pal.text_dim,
        w,
    )
}

fn model_name(key: &str) -> &str {
    models::by_key(key).map_or(key, |m| m.name)
}

fn badge_tone(b: Badge) -> Tone {
    match b {
        Badge::Simulated => Tone::Neutral,
        Badge::Verified => Tone::Success,
        Badge::Detected | Badge::ReadOnly => Tone::Warning,
    }
}

/// What to show when a request was refused or failed.
fn problem_for(doing: &str, e: &BackendError) -> Problem {
    match e {
        BackendError::Refused(msg) => Problem {
            what: format!("Couldn't {doing}."),
            why: msg.clone(),
            next: "The setting shown is what the device has now.".into(),
        },
        other => Problem {
            what: format!("Couldn't {doing}."),
            why: format!("{}.", capitalise(&other.to_string())),
            next: "Check that norse-voiced is running, then try again.".into(),
        },
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn code(ui: &mut Ui, pal: &Palette, text: &str) {
    Frame::NONE
        .fill(pal.well)
        .corner_radius(CornerRadius::same(RADIUS_SM))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().color(pal.text));
        });
}

fn centred(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let width = ui.available_width().min(560.0);
    ui.add_space(32.0);
    ui.vertical_centered(|ui| {
        ui.set_max_width(width);
        ui.with_layout(Layout::top_down(Align::Min), add);
    });
}

/// What the header pill says about the open take (F4).
#[derive(Clone, Debug, PartialEq)]
struct OpenTake {
    state: nv_ipc::StudioTransportState,
    /// The recorded time, whole seconds (none during the count-in).
    secs: Option<u64>,
    /// Seconds until the shown time changes; `None` while it stands still (paused, count-in).
    next_tick: Option<f64>,
}

impl OpenTake {
    /// The open take, from what the studio already knows (D17.13: its timer runs only while
    /// recording). `None` when no take is open.
    fn of(view: &StudioView, now: f64) -> Option<OpenTake> {
        use nv_ipc::StudioTransportState as T;
        let state = view.status.state;
        match state {
            T::Recording | T::Paused => {
                let at = view.recording_secs(now).max(0.0);
                Some(OpenTake {
                    state,
                    secs: Some(at.floor() as u64),
                    next_tick: (state == T::Recording).then(|| (1.0 - at.fract()).max(0.05)),
                })
            }
            T::CountIn => Some(OpenTake {
                state,
                secs: None,
                next_tick: None,
            }),
            T::Idle | T::Stopped => None,
        }
    }

    /// The word, and its colour role.
    fn word(&self, pal: &Palette) -> (&'static str, egui::Color32) {
        use nv_ipc::StudioTransportState as T;
        match self.state {
            T::Paused => ("PAUSED", pal.warning),
            T::CountIn => ("COUNT-IN", pal.recording),
            _ => ("REC", pal.recording),
        }
    }

    /// The name a screen reader says.
    fn name(&self) -> String {
        use nv_ipc::StudioTransportState as T;
        let what = match self.state {
            T::Paused => "Recording paused",
            T::CountIn => "Recording starts",
            _ => "Recording",
        };
        format!("{what}. Go to Recording studio")
    }
}

/// The REC / PAUSED pill at the right of the header: a dot (or pause bars), the word and the time.
/// A click goes to the studio. While recording it asks for one frame per second, so the time
/// moves; paused or idle it asks for nothing (CONTRIBUTING.md).
fn take_pill(ui: &mut Ui, pal: &Palette, take: &OpenTake) -> egui::Response {
    let (word, tone) = take.word(pal);
    let word_font = crate::look_pro::font(
        ui.ctx(),
        crate::look_pro::Weight::SemiBold,
        crate::look_pro::size::SMALL,
    );
    let time_font = crate::look_pro::font(
        ui.ctx(),
        crate::look_pro::Weight::Medium,
        crate::look_pro::size::SMALL,
    );
    let word_g =
        ui.painter()
            .layout_no_wrap(word.to_owned(), word_font, egui::Color32::PLACEHOLDER);
    let time = take.secs.map(|s| look_pro_time(s as f64));
    let time_w = time.as_ref().map_or(0.0, |_| {
        crate::look_pro::tabular_width(ui.ctx(), &time_font, "00:00:00")
    });
    let mark = 10.0;
    let gap = 6.0;
    let pad = 10.0;
    let w =
        pad + mark + gap + word_g.size().x + if time.is_some() { gap + time_w } else { 0.0 } + pad;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let fill = if resp.hovered() {
            tone.gamma_multiply(0.27)
        } else {
            pal.soft(tone)
        };
        p.rect(
            rect,
            CornerRadius::same(12),
            fill,
            egui::Stroke::new(1.0, tone),
            egui::StrokeKind::Inside,
        );
        let cy = rect.center().y;
        let mx = rect.left() + pad + mark / 2.0;
        if take.state == nv_ipc::StudioTransportState::Paused {
            for dx in [-2.5, 2.5] {
                p.rect_filled(
                    Rect::from_center_size(pos2(mx + dx, cy), vec2(3.0, 9.0)),
                    CornerRadius::same(1),
                    tone,
                );
            }
        } else {
            p.circle_filled(pos2(mx, cy), 4.5, tone);
        }
        let mut x = rect.left() + pad + mark + gap;
        let wh = word_g.size();
        p.galley(pos2(x, cy - wh.y / 2.0), word_g, tone);
        x += wh.x + gap;
        if let Some(t) = &time {
            crate::look_pro::paint_tabular(p, pos2(x, cy), Align::Min, t, &time_font, pal.text);
        }
    }
    widgets::focus_ring(ui, pal, rect, 12, &resp);
    let name = take.name();
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
    if let Some(after) = take.next_tick {
        ui.ctx().request_repaint_after_secs(after as f32);
    }
    resp.on_hover_text("A take is open. Click to go to the Recording studio.")
}

/// `00:12:31`: the recorded time in whole seconds.
fn look_pro_time(secs: f64) -> String {
    crate::look_pro::format_time(secs, 0)
}

/// A line tab: text, and a 3 px accent line under the selected one.
fn tab_button(ui: &mut Ui, pal: &Palette, text: &str, on: bool, narrow: bool) -> egui::Response {
    let font = egui::FontId::proportional(14.0);
    // Laid out uncoloured, so the colour picked after hover is the one painted (F2).
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER);
    // Room on each side of the name: less in a narrow window, so six tabs fit in 640 px.
    let pad = if narrow { 6.0 } else { 10.0 };
    let size = vec2(galley.size().x + 2.0 * pad, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let colour = if on || resp.hovered() {
        pal.text
    } else {
        pal.text_dim
    };
    ui.painter()
        .galley(pos2(rect.left() + pad, rect.top() + 4.0), galley, colour);
    if on {
        let line = Rect::from_min_max(
            pos2(rect.left() + pad, rect.bottom() - 3.0),
            pos2(rect.right() - pad, rect.bottom()),
        );
        ui.painter()
            .rect_filled(line, CornerRadius::same(1), pal.accent);
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, text));
    resp
}

/// A list row, 32 (or 46 with a subtitle) high; selected is raised with an accent mark.
fn device_row(ui: &mut Ui, pal: &Palette, title: &str, sub: &str, on: bool) -> egui::Response {
    let h = if sub.is_empty() { 32.0 } else { 46.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let p = ui.painter();
    if on || resp.hovered() {
        p.rect_filled(
            rect,
            CornerRadius::same(RADIUS_SM),
            if on { pal.raised } else { pal.card },
        );
    }
    if on {
        let mark =
            Rect::from_center_size(pos2(rect.left() + 1.5, rect.center().y), vec2(3.0, 18.0));
        p.rect_filled(mark, CornerRadius::same(1), pal.accent);
    }
    let x = rect.left() + 12.0;
    if sub.is_empty() {
        p.text(
            pos2(x, rect.center().y),
            egui::Align2::LEFT_CENTER,
            title,
            egui::FontId::proportional(13.5),
            pal.text,
        );
    } else {
        p.text(
            pos2(x, rect.top() + 8.0),
            egui::Align2::LEFT_TOP,
            title,
            egui::FontId::proportional(13.5),
            pal.text,
        );
        p.text(
            pos2(x, rect.bottom() - 8.0),
            egui::Align2::LEFT_BOTTOM,
            sub,
            egui::FontId::proportional(11.5),
            pal.text_dim,
        );
    }
    widgets::focus_ring(ui, pal, rect, RADIUS_SM, &resp);
    resp.widget_info(|| WidgetInfo::selected(Role::ListItem, true, on, title));
    resp
}

/// What the status line says about whether `dev` keeps its settings itself (D13): only what our
/// own captures show.
fn memory_note(dev: &DeviceSummary) -> Option<String> {
    let model = nv_drivers::models::by_key(&dev.model)?;
    Some(match model.memory {
        nv_core::Memory::Keeps
            if model
                .params
                .iter()
                .any(|p| p.capability == nv_core::Capability::InputGain) =>
        {
            format!(
                "The {} keeps its settings itself, also when it is unplugged, except gain: \
                 Voice puts the gain you set back when it connects.",
                model.name
            )
        }
        nv_core::Memory::Keeps => format!(
            "The {} keeps its settings itself, also when it is unplugged.",
            model.name
        ),
        nv_core::Memory::UntilUnplugged => format!(
            "The {} forgets changes when it is unplugged; Voice keeps your settings and \
             puts them back when it connects.",
            model.name
        ),
        nv_core::Memory::Unknown => format!(
            "Not known yet whether the {} keeps its settings when unplugged; save a profile to \
             be sure.",
            model.name
        ),
    })
}

/// One setting of a conflict: what Norse Voice has and what the microphone has.
fn kept_difference_line(d: &nv_ipc::KeptDifference) -> String {
    let show = |v: &Value| match v {
        Value::Choice(i) => d
            .choices
            .get(usize::from(*i))
            .cloned()
            .unwrap_or_else(|| v.to_string()),
        Value::Bool(true) => "On".into(),
        Value::Bool(false) => "Off".into(),
        other => other.to_string(),
    };
    format!(
        "{}: Norse Voice {}, the microphone {}",
        d.label,
        show(&d.mine),
        show(&d.on_device)
    )
}

mod set_async;

#[cfg(test)]
mod set_async_tests;

#[cfg(test)]
mod ui_tests;

#[cfg(test)]
mod studio_ui_tests;

#[cfg(test)]
mod studio_keys_tests;

#[cfg(test)]
mod studio_tester_tests;

#[cfg(test)]
mod studio_transport_tests;

#[cfg(test)]
mod studio_export_tests;

#[cfg(test)]
mod studio_timeline_tests;

#[cfg(test)]
mod studio_waveform_tests;

#[cfg(test)]
mod studio_cleanup_tests;

#[cfg(test)]
mod studio_prompter_tests;

#[cfg(test)]
mod studio_mixer_tests;

// --- soundboard ---
mod soundboard_tab;

#[cfg(test)]
mod studio_soundboard_fx_tests;
#[cfg(test)]
mod studio_soundboard_tests;

#[cfg(test)]
mod studio_chapters_tests;

#[cfg(test)]
mod studio_takes_tests;

#[cfg(test)]
mod studio_edit_tests;

#[cfg(test)]
mod studio_apply_fx_tests;

#[cfg(test)]
mod studio_fresh_tests;

#[cfg(test)]
mod studio_lines_tests;

#[cfg(test)]
mod studio_models_tests;

#[cfg(test)]
mod studio_transcript_tests;

#[cfg(test)]
mod studio_a11y_tests;

#[cfg(test)]
mod studio_trial_tests;

#[cfg(test)]
mod design_review_tests;

#[cfg(test)]
mod studio_tracks_tests;

#[cfg(test)]
mod studio_padrow_tests;

// --- live ---
mod live_tab;

#[cfg(test)]
mod live_tab_tests;
// --- updates ---
#[cfg(all(test, debug_assertions))]
mod updates_tests;
#[cfg(test)]
mod voice_fx_off_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_what_why_and_what_next() {
        let p = problem_for(
            "change gain",
            &BackendError::Refused("Gain is not verified.".into()),
        );
        assert_eq!(p.what, "Couldn't change gain.");
        assert!(!p.why.is_empty() && !p.next.is_empty());
        let p = problem_for("list devices", &BackendError::Timeout);
        assert!(p.why.starts_with("The service"));
    }

    #[test]
    fn the_first_controllable_device_is_picked() {
        let d = |id: &str, controllable| DeviceSummary {
            id: id.into(),
            model: "podmic-usb".into(),
            name: "PodMic USB".into(),
            firmware: None,
            simulated: false,
            controllable,
            allowed: vec![],
            profile: None,
            edited: false,
            reason: None,
            blocker: None,
            kept: None,
        };
        assert_eq!(
            first_device(&[d("a", false), d("b", true)]),
            Some("b".into())
        );
        assert_eq!(first_device(&[d("a", false)]), Some("a".into()));
        assert_eq!(first_device(&[]), None);
    }
}
