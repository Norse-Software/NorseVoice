//! The desktop message when a microphone is plugged in or out (D17.62), and when a transmitter
//! connects or disconnects (D17, point 2).
//!
//! The tray shows it, because it runs from login and already gets `DeviceAdded` and
//! `DeviceRemoved` from the service, and `ParamChanged` and `ParamAbsent` for the transmitter
//! parameters once a second (D16). It gets them while its icon is hidden too. Three parts:
//!
//! * [`step`]: a pure state machine. It takes what the tray saw, and the time, and says which
//!   messages to show. No D-Bus, no clock of its own, so the rules are tested one by one.
//! * [`Notifier`]: shows a message through `org.freedesktop.Notifications` (transient, low
//!   urgency, short timeout) and replaces its own previous message about the same transmitter.
//! * [`Prefs`]: the on/off switch, a small file the tray and the window both read.
//!
//! The rules in [`step`]:
//!
//! * No message for the first state the tray learns (at start, after the service came back, or
//!   after a device was added), and none in the [`GRACE`] after a receiver is plugged in, because
//!   the transmitters connect right after it.
//! * A transmitter must be gone for [`DEBOUNCE`] before "disconnected" shows. Back before that:
//!   nothing at all.
//! * At most one new message per transmitter per [`MIN_GAP`]. A change inside that time is held
//!   back, and shown only if the transmitter is still in a different state than the one the last
//!   message told.
//! * Only a transmitter that says it is not connected counts as gone. Any other read failure
//!   changes nothing.
//! * A microphone (or a receiver) follows the same rules: nothing for those that are there when
//!   the tray learns the list, "connected" at once for one that comes later, "disconnected" after
//!   [`DEBOUNCE`], nothing for a quick replug (also into another port), one message per
//!   [`MIN_GAP`]. The grace period keeps a receiver's transmitters quiet when it is plugged in,
//!   and they go without a word when it is unplugged, so there is one message for the set.

use norse_rustguard::{Fact, Feature, Guard, Require, Source};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// After a receiver is plugged in, nothing is shown for this long.
pub const GRACE: Duration = Duration::from_secs(5);
/// A transmitter must be gone this long before "disconnected" is shown.
pub const DEBOUNCE: Duration = Duration::from_secs(2);
/// Shortest time between two new messages about the same transmitter.
pub const MIN_GAP: Duration = Duration::from_secs(10);

/// How long the desktop should show a message, in milliseconds.
const EXPIRE_MS: i32 = 4000;
/// The notification service's well-known name.
const SERVICE: &str = "org.freedesktop.Notifications";

/// What the tray saw about one parameter of a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    /// The device gave a value: the transmitter is connected.
    Present,
    /// The device could not give a value, with the reason it gave.
    Absent(String),
    /// Nothing known (the state has no value and no reason).
    Unknown,
}

/// Only an answer that says the transmitter is not connected counts as gone (research 04, 4.6).
pub fn is_not_connected(reason: &str) -> bool {
    reason.to_ascii_lowercase().contains("not connected")
}

/// One thing the tray tells the state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// The state as loaded from the service. Never gives a message.
    Baseline {
        /// Device id.
        device: String,
        /// Link key (`tx1`).
        link: String,
        /// Parameter id.
        param: String,
        /// What it showed.
        seen: Seen,
    },
    /// A change from the event stream.
    Seen {
        /// Device id.
        device: String,
        /// Link key (`tx1`).
        link: String,
        /// Parameter id.
        param: String,
        /// What it showed.
        seen: Seen,
    },
    /// The supported microphones there are as the tray connects to the service. Never gives a
    /// message.
    Microphones(Vec<Microphone>),
    /// A supported microphone was plugged in. One with transmitters starts the grace period.
    DeviceAdded(Microphone),
    /// A device (by id) was unplugged.
    DeviceRemoved(String),
    /// The tray lost the service: forget everything, the next state is a new baseline.
    Reset,
    /// A deadline from [`Osd::next_deadline`] passed.
    Tick,
}

/// A supported microphone, or a receiver, as the tray lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Microphone {
    /// Device id.
    pub device: String,
    /// Model key (`podmic-usb`).
    pub model: String,
    /// Its name in messages.
    pub name: String,
}

/// A message to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Show {
    /// About a transmitter.
    Link {
        /// Device id.
        device: String,
        /// Link key (`tx1`).
        link: String,
        /// True for "connected", false for "disconnected".
        connected: bool,
    },
    /// About a microphone. It carries its own name: an unplugged one is in no list any more.
    Microphone {
        /// Which of the microphones this tray has seen: the same number when it is plugged in
        /// again, so its message replaces its previous one.
        slot: usize,
        /// The microphone.
        mic: Microphone,
        /// True for "connected", false for "disconnected".
        connected: bool,
    },
}

#[derive(Clone, Debug, Default)]
struct LinkState {
    /// Each parameter of the link: true when it gave a value, false when the transmitter said it
    /// is not connected. A parameter that failed for another reason is not here.
    params: HashMap<String, bool>,
    /// What counts as the state after the debounce. `None` until first seen.
    established: Option<bool>,
    /// Since when the link has looked gone while `established` is still connected.
    gone_since: Option<Duration>,
    /// The state the last message (or the baseline) told.
    told: Option<bool>,
    /// When the last message was shown.
    last_shown: Option<Duration>,
}

impl LinkState {
    /// Connected when any parameter gave a value; gone when all that answered said not connected.
    fn raw(&self) -> Option<bool> {
        if self.params.values().any(|&p| p) {
            Some(true)
        } else if self.params.is_empty() {
            None
        } else {
            Some(false)
        }
    }

    /// When this next has something to do, if anything waits.
    fn deadline(&self, enabled: bool) -> Option<Duration> {
        let debounce = self.gone_since.map(|s| s + DEBOUNCE);
        let held = match (enabled, self.established, self.told, self.last_shown) {
            (true, Some(e), Some(t), Some(last)) if e != t => Some(last + MIN_GAP),
            _ => None,
        };
        debounce.into_iter().chain(held).min()
    }

    /// Moves on to what `now` allows, and gives the state to tell when a message is due.
    fn advance(&mut self, in_grace: bool, enabled: bool, now: Duration) -> Option<bool> {
        let raw = self.raw()?;
        if self.established.is_none() || in_grace {
            // The first state, and everything right after a plug-in: learned, not announced.
            self.established = Some(raw);
            self.gone_since = None;
            self.told = Some(raw);
        } else if raw {
            self.gone_since = None;
            self.established = Some(true);
        } else if self.established == Some(true) {
            let since = *self.gone_since.get_or_insert(now);
            if now >= since + DEBOUNCE {
                self.established = Some(false);
                self.gone_since = None;
            }
        }
        let state = self.established?;
        if !enabled {
            self.told = Some(state);
            return None;
        }
        if self.told == Some(state) || self.last_shown.is_some_and(|last| now < last + MIN_GAP) {
            return None;
        }
        self.told = Some(state);
        self.last_shown = Some(now);
        Some(state)
    }
}

/// A microphone the tray has seen, there or not. Its state has one "parameter": it is plugged in.
#[derive(Clone, Debug)]
struct MicState {
    mic: Microphone,
    state: LinkState,
}

impl MicState {
    /// One that is there, or was there `before` it was plugged in now.
    fn new(mic: Microphone, before: bool) -> Self {
        MicState {
            mic,
            state: LinkState {
                params: HashMap::from([(String::new(), true)]),
                established: Some(before),
                told: Some(before),
                ..LinkState::default()
            },
        }
    }

    fn there(&self) -> bool {
        self.state.raw() == Some(true)
    }

    fn set_there(&mut self, there: bool) {
        self.state.params.insert(String::new(), there);
    }
}

/// The state machine's memory.
#[derive(Clone, Debug)]
pub struct Osd {
    links: HashMap<(String, String), LinkState>,
    /// The microphones seen since the tray connected, each in its slot. One that was unplugged
    /// stays, so its next plug-in is known as the same one: no more than were ever there at once.
    mics: Vec<MicState>,
    grace_until: Option<Duration>,
    enabled: bool,
}

impl Default for Osd {
    fn default() -> Self {
        Osd {
            links: HashMap::new(),
            mics: Vec::new(),
            grace_until: None,
            enabled: true,
        }
    }
}

impl Osd {
    /// Turns the messages on or off. While off, the state is still followed (silently), so turning
    /// them on does not show a message about something that happened earlier.
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
    }

    /// When [`Input::Tick`] next has something to do, as a time on the caller's clock. `None`
    /// while nothing waits (the usual case: the tray then sleeps without a timer).
    pub fn next_deadline(&self) -> Option<Duration> {
        self.links
            .values()
            .chain(self.mics.iter().map(|m| &m.state))
            .filter_map(|l| l.deadline(self.enabled))
            .min()
    }
}

/// Feeds one input in at time `now` (any fixed start, as long as it only grows) and returns the
/// messages to show now.
pub fn step(osd: &mut Osd, input: Input, now: Duration) -> Vec<Show> {
    match input {
        Input::Baseline {
            device,
            link,
            param,
            seen,
        } => observe(osd, device, link, param, seen, true),
        Input::Seen {
            device,
            link,
            param,
            seen,
        } => observe(osd, device, link, param, seen, false),
        Input::Microphones(mics) => {
            osd.mics = mics.into_iter().map(|m| MicState::new(m, true)).collect();
        }
        Input::DeviceAdded(mic) => {
            osd.links.retain(|(d, _), _| *d != mic.device);
            if !nv_drivers::models::links(&mic.model).is_empty() {
                osd.grace_until = Some(now + GRACE);
            }
            plugged_in(osd, mic);
        }
        Input::DeviceRemoved(device) => {
            osd.links.retain(|(d, _), _| *d != device);
            for m in osd.mics.iter_mut().filter(|m| m.mic.device == device) {
                m.set_there(false);
            }
        }
        Input::Reset => {
            osd.links.clear();
            osd.mics.clear();
            osd.grace_until = None;
        }
        Input::Tick => {}
    }
    settle(osd, now)
}

/// Puts a microphone that was plugged in into its slot: the one it had (the id comes from the USB
/// port, so another port gives another id), else that of an unplugged one of the same model, else
/// a new one.
fn plugged_in(osd: &mut Osd, mic: Microphone) {
    let same = osd.mics.iter().position(|m| m.mic.device == mic.device);
    let slot = same.or_else(|| {
        // The one that left last: a move to another port within the debounce is no news.
        let gone = |m: &MicState| !m.there() && m.mic.model == mic.model;
        let waits = |m: &MicState| m.state.gone_since.is_some();
        osd.mics
            .iter()
            .position(|m| gone(m) && waits(m))
            .or_else(|| osd.mics.iter().position(gone))
    });
    match slot.map(|i| &mut osd.mics[i]) {
        Some(m) if m.mic.model == mic.model => {
            m.mic = mic;
            m.set_there(true);
        }
        // Another model in the same port is another microphone.
        Some(m) => *m = MicState::new(mic, false),
        None => osd.mics.push(MicState::new(mic, false)),
    }
}

fn observe(osd: &mut Osd, device: String, link: String, param: String, seen: Seen, base: bool) {
    let state = osd.links.entry((device, link)).or_default();
    match seen {
        Seen::Present => {
            state.params.insert(param, true);
        }
        Seen::Absent(reason) if is_not_connected(&reason) => {
            state.params.insert(param, false);
        }
        // A failed read that does not say "not connected" tells nothing.
        Seen::Absent(_) | Seen::Unknown => {}
    }
    if base {
        // A new baseline forgets what came before it.
        state.established = None;
        state.gone_since = None;
        state.told = None;
    }
}

/// Moves everything on to what the time allows and collects the messages that are due: the
/// microphones first, then the transmitters by device and link.
fn settle(osd: &mut Osd, now: Duration) -> Vec<Show> {
    let in_grace = osd.grace_until.is_some_and(|g| now < g);
    let enabled = osd.enabled;
    let mut shown = Vec::new();
    for (slot, m) in osd.mics.iter_mut().enumerate() {
        if let Some(connected) = m.state.advance(false, enabled, now) {
            shown.push(Show::Microphone {
                slot,
                mic: m.mic.clone(),
                connected,
            });
        }
    }
    let mut links: Vec<_> = osd.links.iter_mut().collect();
    links.sort_by(|a, b| a.0.cmp(b.0));
    for ((device, link), l) in links {
        if let Some(connected) = l.advance(in_grace, enabled, now) {
            shown.push(Show::Link {
                device: device.clone(),
                link: link.clone(),
                connected,
            });
        }
    }
    shown
}

/// The title and the text of a message about a microphone.
pub fn microphone_message(mic: &Microphone, connected: bool) -> (String, String) {
    let what = if nv_drivers::models::links(&mic.model).is_empty() {
        "microphone"
    } else {
        "receiver"
    };
    let (state, how) = if connected {
        ("connected", "plugged in")
    } else {
        ("disconnected", "unplugged")
    };
    (
        format!("{} {state}", mic.name),
        format!("The {what} is {how}."),
    )
}

/// The title and the text of a message about a transmitter.
pub fn message(link_name: &str, device_name: &str, connected: bool) -> (String, String) {
    if connected {
        (format!("{link_name} connected"), device_name.to_owned())
    } else {
        (
            format!("{link_name} disconnected"),
            format!("{device_name}. Out of range, switched off or back in the case."),
        )
    }
}

// ---- showing it --------------------------------------------------------------------------------

/// Shows messages through `org.freedesktop.Notifications`.
#[derive(Default)]
pub struct Notifier {
    conn: Option<zbus::blocking::Connection>,
    /// The id of the message shown last for each link or microphone, to replace it with the next.
    ids: HashMap<(String, String), u32>,
}

impl Notifier {
    /// Shows `title` and `body` for a link or a microphone, replacing its previous message. An error says why
    /// (usually: no notification service is running).
    pub fn show(
        &mut self,
        key: (String, String),
        connected: bool,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        let replaces = self.ids.get(&key).copied().unwrap_or(0);
        match self.notify(replaces, connected, title, body) {
            Ok(id) => {
                self.ids.insert(key, id);
                Ok(())
            }
            Err(e) => {
                // A connection that failed once is made again next time.
                self.conn = None;
                Err(e)
            }
        }
    }

    fn notify(
        &mut self,
        replaces: u32,
        connected: bool,
        title: &str,
        body: &str,
    ) -> Result<u32, String> {
        use zbus::zvariant::Value;
        if self.conn.is_none() {
            self.conn = Some(zbus::blocking::Connection::session().map_err(|e| e.to_string())?);
        }
        let conn = self.conn.as_ref().ok_or("no session bus")?;
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("urgency", Value::U8(0));
        hints.insert("transient", Value::Bool(true));
        hints.insert("desktop-entry", Value::from("norse-voice"));
        hints.insert(
            "category",
            Value::from(if connected {
                "device.added"
            } else {
                "device.removed"
            }),
        );
        let reply = conn
            .call_method(
                Some(SERVICE),
                "/org/freedesktop/Notifications",
                Some(SERVICE),
                "Notify",
                &(
                    "Voice",
                    replaces,
                    "norse-voice",
                    title,
                    body,
                    Vec::<&str>::new(),
                    hints,
                    EXPIRE_MS,
                ),
            )
            .map_err(|e| e.to_string())?;
        reply.body().deserialize::<u32>().map_err(|e| e.to_string())
    }
}

// ---- the kept-settings message (D17.50) -------------------------------------------------------

/// The action a click on the message's body sends (the spec's default action).
const DEFAULT_ACTION: &str = "default";

/// The message when a device's settings were changed elsewhere and Norse Voice wrote nothing: the
/// title and the body. `name` is the device's name.
pub fn conflict_message(name: &str) -> (String, String) {
    (
        format!("{name}: your settings were not applied"),
        "It was changed in RØDE Central or on another computer, so Voice changed nothing. \
         Open Voice to choose which settings to use."
            .to_owned(),
    )
}

/// Ids of the messages a click should open the window for, shared with the listener thread.
pub type Clickable = std::sync::Arc<std::sync::Mutex<std::collections::HashSet<u32>>>;

impl Notifier {
    /// Shows the kept-settings message for a device. Unlike the transmitter message it stays until
    /// it is dismissed (no expiry, normal urgency), and a click on it is reported through
    /// [`listen_for_clicks`] when its id is in `clickable`.
    pub fn show_conflict(
        &mut self,
        device: &str,
        title: &str,
        body: &str,
        clickable: &Clickable,
    ) -> Result<(), String> {
        use zbus::zvariant::Value;
        let key = (device.to_owned(), "kept-settings".to_owned());
        let replaces = self.ids.get(&key).copied().unwrap_or(0);
        if self.conn.is_none() {
            self.conn = Some(zbus::blocking::Connection::session().map_err(|e| e.to_string())?);
        }
        let conn = self.conn.as_ref().ok_or("no session bus")?;
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("urgency", Value::U8(1));
        hints.insert("desktop-entry", Value::from("norse-voice"));
        hints.insert("category", Value::from("device"));
        let reply = conn.call_method(
            Some(SERVICE),
            "/org/freedesktop/Notifications",
            Some(SERVICE),
            "Notify",
            &(
                "Voice",
                replaces,
                "norse-voice",
                title,
                body,
                vec![DEFAULT_ACTION, "Choose…"],
                hints,
                0i32,
            ),
        );
        let id = match reply.and_then(|r| r.body().deserialize::<u32>()) {
            Ok(id) => id,
            Err(e) => {
                self.conn = None;
                return Err(e.to_string());
            }
        };
        self.ids.insert(key, id);
        if let Ok(mut c) = clickable.lock() {
            c.insert(id);
        }
        Ok(())
    }
}

/// Waits on the session bus for clicks on Norse Voice's messages and calls `open` for a click on
/// one whose id is in `clickable`. Blocks in the bus read (no polling); returns when the bus goes
/// away. Run it on its own thread.
pub fn listen_for_clicks(clickable: Clickable, open: impl Fn()) -> Result<(), String> {
    let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
    let proxy =
        zbus::blocking::Proxy::new(&conn, SERVICE, "/org/freedesktop/Notifications", SERVICE)
            .map_err(|e| e.to_string())?;
    let signals = proxy
        .receive_signal("ActionInvoked")
        .map_err(|e| e.to_string())?;
    for msg in signals {
        let Ok((id, action)) = msg.body().deserialize::<(u32, String)>() else {
            continue;
        };
        if action != DEFAULT_ACTION {
            continue;
        }
        let ours = clickable.lock().map(|mut c| c.remove(&id)).unwrap_or(false);
        if ours {
            open();
        }
    }
    Ok(())
}

/// Asks the session bus whether a notification service runs or can be started. `None`: the bus
/// could not be asked. Sends no message.
pub fn server_present() -> Option<bool> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).ok()?;
    let name = zbus::names::BusName::try_from(SERVICE).ok()?;
    if dbus.name_has_owner(name).ok()? {
        return Some(true);
    }
    let activatable = dbus.list_activatable_names().ok()?;
    Some(activatable.iter().any(|n| n.as_str() == SERVICE))
}

/// Tells RustGuard whether a notification service is there, and registers the feature that
/// depends on it.
pub fn report(guard: &Guard, server: Option<bool>) -> Feature {
    let feature = guard
        .feature(
            "notify.osd",
            "Shows a message when a microphone or transmitter connects or disconnects",
        )
        .requires(
            Require::fact("notify.server")
                .because("no notification service is running (try mako or swaync)"),
        )
        .register();
    if let Some(s) = server {
        guard.add_facts([Fact {
            key: "notify.server",
            value: if s { "yes" } else { "no" }.into(),
            source: Source::Probe,
        }]);
    }
    feature
}

// ---- the switch --------------------------------------------------------------------------------

/// The file name inside `$XDG_CONFIG_HOME/norse-voice/`.
pub const SETTINGS_FILE: &str = "app.toml";
/// The key in it: from when there were only messages about transmitters.
const KEY: &str = "transmitter_messages";

/// `$XDG_CONFIG_HOME/norse-voice/app.toml`, else `~/.config/norse-voice/app.toml`.
pub fn settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("norse-voice").join(SETTINGS_FILE))
}

/// Reads the switch. A missing or damaged file means on.
pub fn load_on(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get(KEY).and_then(toml::Value::as_bool))
        .unwrap_or(true)
}

/// Writes the switch, keeping other keys in the file. Written to a temporary file and renamed, so
/// a reader never sees half a file.
pub fn save_on(path: &Path, on: bool) -> Result<(), String> {
    let mut table = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .unwrap_or_default();
    table.insert(KEY.into(), toml::Value::Boolean(on));
    let text = toml::to_string(&table).map_err(|e| e.to_string())?;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".{SETTINGS_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

/// What the window knows about the messages: the switch and whether a service is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prefs {
    path: Option<PathBuf>,
    /// Ask the session bus in [`Prefs::refresh`].
    probe: bool,
    /// The switch.
    pub on: bool,
    /// A notification service runs or can be started. `None`: not asked.
    pub server: Option<bool>,
}

impl Default for Prefs {
    /// Touches nothing outside the app: no file, no bus.
    fn default() -> Self {
        Prefs {
            path: None,
            probe: false,
            on: true,
            server: None,
        }
    }
}

impl Prefs {
    /// The real file and the real bus, read now.
    pub fn standard() -> Prefs {
        let mut p = Prefs {
            path: settings_path(),
            probe: true,
            ..Prefs::default()
        };
        p.refresh();
        p
    }

    /// Reads the file and asks the bus again (the tray may have changed the switch).
    pub fn refresh(&mut self) {
        if let Some(path) = &self.path {
            self.on = load_on(path);
        }
        if self.probe {
            self.server = server_present();
        }
    }

    /// A file of the test's own and a service answer made up by the test; no bus is asked.
    #[cfg(test)]
    pub fn for_test(path: PathBuf, server: Option<bool>) -> Prefs {
        let mut p = Prefs {
            path: Some(path),
            probe: false,
            on: true,
            server,
        };
        p.refresh();
        p
    }

    /// Turns the messages on or off and writes it for the tray.
    pub fn set(&mut self, on: bool) -> Result<(), String> {
        let path = self.path.as_ref().ok_or("no settings folder")?;
        save_on(path, on)?;
        self.on = on;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::testdir::TempDir;

    const DEV: &str = "usb-1";

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn input(link: &str, seen: Seen, base: bool) -> Input {
        let (device, link, param) = (DEV.to_owned(), link.to_owned(), format!("{link}.noise"));
        if base {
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
        }
    }

    fn gone() -> Seen {
        Seen::Absent("transmitter 1 is not connected (in its case or out of range)".into())
    }

    fn base(osd: &mut Osd, link: &str, seen: Seen, now: Duration) -> Vec<Show> {
        step(osd, input(link, seen, true), now)
    }

    fn see(osd: &mut Osd, link: &str, seen: Seen, now: Duration) -> Vec<Show> {
        step(osd, input(link, seen, false), now)
    }

    fn show(link: &str, connected: bool) -> Show {
        Show::Link {
            device: DEV.into(),
            link: link.into(),
            connected,
        }
    }

    /// A tray that loaded `tx1` as connected at 100 s.
    fn started() -> Osd {
        let mut osd = Osd::default();
        assert!(base(&mut osd, "tx1", Seen::Present, s(100)).is_empty());
        osd
    }

    #[test]
    fn the_baseline_and_the_first_rounds_say_nothing() {
        let mut osd = Osd::default();
        assert!(base(&mut osd, "tx1", gone(), s(0)).is_empty());
        assert!(base(&mut osd, "tx2", Seen::Present, s(0)).is_empty());
        // The first watch round repeats the baseline.
        assert!(see(&mut osd, "tx1", gone(), s(1)).is_empty());
        assert!(see(&mut osd, "tx2", Seen::Present, s(1)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(60)).is_empty());
        assert_eq!(osd.next_deadline(), None, "nothing waits: no timer");
    }

    #[test]
    fn an_unknown_baseline_is_filled_in_silently_by_the_first_answer() {
        let mut osd = Osd::default();
        assert!(base(&mut osd, "tx1", Seen::Unknown, s(0)).is_empty());
        assert!(see(&mut osd, "tx1", Seen::Present, s(1)).is_empty());
        assert!(see(&mut osd, "tx1", gone(), s(5)).is_empty());
        assert_eq!(see(&mut osd, "tx1", gone(), s(7)), vec![show("tx1", false)]);
    }

    fn mic(device: &str, model: &str) -> Microphone {
        Microphone {
            device: device.into(),
            model: model.into(),
            name: nv_drivers::models::by_key(model).unwrap().name.into(),
        }
    }

    fn receiver() -> Microphone {
        mic(DEV, "wireless-micro")
    }

    fn pod() -> Microphone {
        mic("usb-2", "podmic-usb")
    }

    fn plug(osd: &mut Osd, m: Microphone, now: Duration) -> Vec<Show> {
        step(osd, Input::DeviceAdded(m), now)
    }

    fn unplug(osd: &mut Osd, device: &str, now: Duration) -> Vec<Show> {
        step(osd, Input::DeviceRemoved(device.into()), now)
    }

    fn tick(osd: &mut Osd, now: Duration) -> Vec<Show> {
        step(osd, Input::Tick, now)
    }

    fn said(slot: usize, mic: Microphone, connected: bool) -> Vec<Show> {
        vec![Show::Microphone {
            slot,
            mic,
            connected,
        }]
    }

    /// A tray that connected to the service with these microphones there.
    fn with(mics: &[Microphone]) -> Osd {
        let mut osd = Osd::default();
        assert!(step(&mut osd, Input::Microphones(mics.to_vec()), s(0)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        osd
    }

    #[test]
    fn every_supported_microphone_is_announced_in_and_out() {
        for m in nv_drivers::models::ALL {
            let mut osd = with(&[]);
            let one = mic("usb-9", m.key);
            assert_eq!(
                plug(&mut osd, one.clone(), s(20)),
                said(0, one.clone(), true)
            );
            assert_eq!(osd.next_deadline(), None, "nothing waits: no timer");
            assert!(unplug(&mut osd, "usb-9", s(60)).is_empty());
            assert_eq!(osd.next_deadline(), Some(s(62)));
            assert!(tick(&mut osd, ms(61_999)).is_empty());
            assert_eq!(tick(&mut osd, s(62)), said(0, one, false));
            assert_eq!(osd.next_deadline(), None);
        }
    }

    #[test]
    fn a_microphone_that_is_already_there_says_nothing() {
        let mut osd = with(&[pod(), receiver()]);
        assert!(tick(&mut osd, s(60)).is_empty());
        // The event about one the list had already (it was plugged in as the tray connected).
        assert!(plug(&mut osd, pod(), s(61)).is_empty());
        // The service stops: it lets its devices go and the connection ends. Then it is back.
        assert!(unplug(&mut osd, "usb-2", s(70)).is_empty());
        assert!(step(&mut osd, Input::Reset, ms(70_100)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        assert!(step(&mut osd, Input::Microphones(vec![pod()]), s(72)).is_empty());
        assert!(tick(&mut osd, s(120)).is_empty());
        // And from there on it is news again.
        unplug(&mut osd, "usb-2", s(130));
        assert_eq!(tick(&mut osd, s(132)), said(0, pod(), false));
    }

    #[test]
    fn a_quick_replug_says_nothing_not_even_into_another_port() {
        let mut osd = with(&[pod()]);
        unplug(&mut osd, "usb-2", s(10));
        assert!(plug(&mut osd, pod(), s(11)).is_empty());
        assert!(tick(&mut osd, s(20)).is_empty());
        unplug(&mut osd, "usb-2", s(30));
        let moved = mic("usb-7", "podmic-usb");
        assert!(plug(&mut osd, moved.clone(), s(31)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        // It is followed by its new id, in the same slot.
        assert!(unplug(&mut osd, "usb-2", s(40)).is_empty());
        unplug(&mut osd, "usb-7", s(40));
        assert_eq!(tick(&mut osd, s(42)), said(0, moved, false));
    }

    #[test]
    fn a_microphone_gets_one_message_per_ten_seconds() {
        let mut osd = with(&[]);
        assert_eq!(plug(&mut osd, pod(), s(10)), said(0, pod(), true));
        unplug(&mut osd, "usb-2", s(12));
        assert!(tick(&mut osd, s(14)).is_empty(), "held back");
        assert_eq!(osd.next_deadline(), Some(s(20)));
        assert_eq!(tick(&mut osd, s(20)), said(0, pod(), false));
        // Out and in again before the held message is due: what was told is true again.
        assert!(plug(&mut osd, pod(), s(23)).is_empty());
        unplug(&mut osd, "usb-2", s(24));
        assert!(tick(&mut osd, s(26)).is_empty());
        assert!(tick(&mut osd, s(40)).is_empty());
        assert_eq!(osd.next_deadline(), None);
    }

    #[test]
    fn two_microphones_have_a_message_each() {
        let mut osd = with(&[pod()]);
        let nt = mic("usb-3", "nt-usb-plus");
        assert_eq!(plug(&mut osd, nt.clone(), s(10)), said(1, nt.clone(), true));
        let second = Microphone {
            name: "PodMic USB (2)".into(),
            ..mic("usb-4", "podmic-usb")
        };
        assert_eq!(
            plug(&mut osd, second.clone(), s(11)),
            said(2, second.clone(), true),
            "the first one is still there: a new one"
        );
        unplug(&mut osd, "usb-3", s(30));
        unplug(&mut osd, "usb-4", s(30));
        assert_eq!(
            tick(&mut osd, s(32)),
            [said(1, nt.clone(), false), said(2, second, false)].concat()
        );
        // Another model in a port that was used before is another microphone.
        let other = mic("usb-3", "podmic-usb");
        assert_eq!(plug(&mut osd, other.clone(), s(33)), said(1, other, true));
    }

    #[test]
    fn a_receiver_and_its_transmitters_are_one_message() {
        let mut osd = with(&[]);
        assert_eq!(plug(&mut osd, receiver(), s(10)), said(0, receiver(), true));
        for tx in ["tx1", "tx2"] {
            assert!(base(&mut osd, tx, gone(), s(10)).is_empty());
            assert!(see(&mut osd, tx, Seen::Present, s(13)).is_empty());
        }
        assert!(tick(&mut osd, s(20)).is_empty());
        // Unplugged: a transmitter may look gone just before. Only the receiver is said.
        see(&mut osd, "tx1", gone(), s(39));
        assert!(unplug(&mut osd, DEV, s(40)).is_empty());
        assert_eq!(tick(&mut osd, s(42)), said(0, receiver(), false));
        assert!(tick(&mut osd, s(80)).is_empty());
    }

    #[test]
    fn a_microphone_with_a_cable_does_not_silence_the_transmitters() {
        let mut osd = started();
        plug(&mut osd, pod(), s(110));
        see(&mut osd, "tx1", gone(), s(111));
        assert_eq!(tick(&mut osd, s(113)), vec![show("tx1", false)]);
    }

    #[test]
    fn while_off_microphones_are_followed_without_a_message() {
        let mut osd = with(&[]);
        osd.set_enabled(false);
        assert!(plug(&mut osd, pod(), s(10)).is_empty());
        osd.set_enabled(true);
        assert!(tick(&mut osd, s(30)).is_empty());
        unplug(&mut osd, "usb-2", s(40));
        assert_eq!(tick(&mut osd, s(42)), said(0, pod(), false));
    }

    #[test]
    fn the_text_about_a_microphone_is_plain() {
        let text = |m: &Microphone, on| {
            let (t, b) = microphone_message(m, on);
            format!("{t}|{b}")
        };
        assert_eq!(
            text(&pod(), true),
            "PodMic USB connected|The microphone is plugged in."
        );
        assert_eq!(
            text(&pod(), false),
            "PodMic USB disconnected|The microphone is unplugged."
        );
        assert_eq!(
            text(&receiver(), true),
            "Wireless Micro connected|The receiver is plugged in."
        );
    }

    #[test]
    fn nothing_is_shown_in_the_grace_period_after_a_plug_in() {
        let mut osd = Osd::default();
        assert_eq!(plug(&mut osd, receiver(), s(10)), said(0, receiver(), true));
        assert!(base(&mut osd, "tx1", gone(), s(10)).is_empty());
        // The transmitter connects 3 s after the receiver, and the other drops a moment later.
        assert!(see(&mut osd, "tx1", Seen::Present, s(13)).is_empty());
        assert!(base(&mut osd, "tx2", Seen::Present, s(10)).is_empty());
        assert!(see(&mut osd, "tx2", gone(), s(14)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(16)).is_empty());
        // After the grace period the usual rules apply: tx1 is connected now.
        assert!(see(&mut osd, "tx1", gone(), s(16)).is_empty());
        assert_eq!(step(&mut osd, Input::Tick, s(18)), vec![show("tx1", false)]);
    }

    #[test]
    fn a_connection_after_the_grace_period_is_announced() {
        let mut osd = Osd::default();
        plug(&mut osd, receiver(), s(10));
        base(&mut osd, "tx1", gone(), s(10));
        assert!(step(&mut osd, Input::Tick, s(16)).is_empty());
        assert_eq!(
            see(&mut osd, "tx1", Seen::Present, s(20)),
            vec![show("tx1", true)]
        );
    }

    #[test]
    fn disconnected_waits_two_seconds() {
        let mut osd = started();
        assert!(see(&mut osd, "tx1", gone(), s(110)).is_empty());
        assert_eq!(osd.next_deadline(), Some(s(112)));
        assert!(see(&mut osd, "tx1", gone(), s(111)).is_empty());
        assert!(step(&mut osd, Input::Tick, ms(111_999)).is_empty());
        assert_eq!(
            see(&mut osd, "tx1", gone(), s(112)),
            vec![show("tx1", false)]
        );
        assert_eq!(osd.next_deadline(), None);
    }

    #[test]
    fn a_dropout_shorter_than_two_seconds_says_nothing() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        assert!(see(&mut osd, "tx1", Seen::Present, ms(111_500)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(120)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        // The clock starts again with the next dropout.
        see(&mut osd, "tx1", gone(), s(130));
        assert!(step(&mut osd, Input::Tick, ms(131_900)).is_empty());
    }

    #[test]
    fn connected_shows_at_once_after_a_disconnect_that_was_shown() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        assert_eq!(
            step(&mut osd, Input::Tick, s(112)),
            vec![show("tx1", false)]
        );
        // More than 10 s later: at once.
        assert_eq!(
            see(&mut osd, "tx1", Seen::Present, s(123)),
            vec![show("tx1", true)]
        );
    }

    #[test]
    fn at_most_one_new_message_per_transmitter_per_ten_seconds() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        assert_eq!(
            step(&mut osd, Input::Tick, s(112)),
            vec![show("tx1", false)]
        );
        // Back after 3 s: held until 10 s after the last message, then shown once.
        assert!(see(&mut osd, "tx1", Seen::Present, s(115)).is_empty());
        assert_eq!(osd.next_deadline(), Some(s(122)));
        assert!(step(&mut osd, Input::Tick, ms(121_999)).is_empty());
        assert_eq!(step(&mut osd, Input::Tick, s(122)), vec![show("tx1", true)]);
        assert_eq!(osd.next_deadline(), None);
    }

    #[test]
    fn a_change_that_undoes_itself_inside_the_gap_shows_nothing() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        step(&mut osd, Input::Tick, s(112));
        // Connects at 114 s, gone again at 116 s (and for good by 118 s): the message at 112 s
        // already said "disconnected", so nothing more is due.
        see(&mut osd, "tx1", Seen::Present, s(114));
        see(&mut osd, "tx1", gone(), s(116));
        assert!(step(&mut osd, Input::Tick, s(118)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(130)).is_empty());
        assert_eq!(osd.next_deadline(), None);
    }

    #[test]
    fn each_transmitter_has_its_own_gap() {
        let mut osd = started();
        base(&mut osd, "tx2", Seen::Present, s(100));
        see(&mut osd, "tx1", gone(), s(110));
        see(&mut osd, "tx2", gone(), s(110));
        assert_eq!(
            step(&mut osd, Input::Tick, s(112)),
            vec![show("tx1", false), show("tx2", false)]
        );
    }

    #[test]
    fn only_not_connected_counts_as_disconnected() {
        let mut osd = started();
        for reason in [
            "the receiver refused the status query for transmitter 1",
            "the device did not answer",
            "",
        ] {
            assert!(see(&mut osd, "tx1", Seen::Absent(reason.into()), s(110)).is_empty());
            assert!(step(&mut osd, Input::Tick, s(200)).is_empty());
        }
        assert!(see(&mut osd, "tx1", Seen::Unknown, s(210)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        assert!(is_not_connected("Transmitter 2 is NOT CONNECTED"));
        assert!(!is_not_connected("is the transmitter connected?"));
        // A baseline with another reason is no baseline: the first real answer is.
        let mut osd = Osd::default();
        base(&mut osd, "tx1", Seen::Absent("timed out".into()), s(0));
        assert!(see(&mut osd, "tx1", gone(), s(1)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(60)).is_empty());
    }

    #[test]
    fn a_link_with_several_parameters_is_connected_while_one_answers() {
        let mut osd = Osd::default();
        for p in ["tx1.noise", "tx1.gain"] {
            step(
                &mut osd,
                Input::Baseline {
                    device: DEV.into(),
                    link: "tx1".into(),
                    param: p.into(),
                    seen: Seen::Present,
                },
                s(0),
            );
        }
        let seen = |p: &str, seen| Input::Seen {
            device: DEV.into(),
            link: "tx1".into(),
            param: p.into(),
            seen,
        };
        step(&mut osd, seen("tx1.noise", gone()), s(10));
        assert!(step(&mut osd, Input::Tick, s(30)).is_empty());
        step(&mut osd, seen("tx1.gain", gone()), s(30));
        assert_eq!(step(&mut osd, Input::Tick, s(32)), vec![show("tx1", false)]);
    }

    #[test]
    fn a_new_baseline_forgets_the_old_state_without_a_message() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        step(&mut osd, Input::Tick, s(112));
        // The service came back and the tray loaded the state again.
        step(&mut osd, Input::Reset, s(150));
        assert!(base(&mut osd, "tx1", Seen::Present, s(150)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(200)).is_empty());
        // And a baseline without a reset (the state was loaded again) is silent too.
        assert!(base(&mut osd, "tx1", gone(), s(210)).is_empty());
        assert!(step(&mut osd, Input::Tick, s(300)).is_empty());
    }

    #[test]
    fn removing_the_device_clears_its_links() {
        let mut osd = started();
        see(&mut osd, "tx1", gone(), s(110));
        assert!(osd.next_deadline().is_some());
        assert!(step(&mut osd, Input::DeviceRemoved(DEV.into()), s(111)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        assert!(step(&mut osd, Input::Tick, s(200)).is_empty());
    }

    #[test]
    fn while_off_nothing_is_shown_and_turning_on_shows_nothing_old() {
        let mut osd = started();
        osd.set_enabled(false);
        see(&mut osd, "tx1", gone(), s(110));
        assert!(step(&mut osd, Input::Tick, s(112)).is_empty());
        assert_eq!(osd.next_deadline(), None);
        osd.set_enabled(true);
        assert!(step(&mut osd, Input::Tick, s(120)).is_empty());
        // From now on it works as usual.
        assert_eq!(
            see(&mut osd, "tx1", Seen::Present, s(130)),
            vec![show("tx1", true)]
        );
    }

    #[test]
    fn the_text_is_plain_and_names_the_device() {
        let (t, b) = message("TX1", "Wireless Micro", true);
        assert_eq!(
            (t.as_str(), b.as_str()),
            ("TX1 connected", "Wireless Micro")
        );
        let (t, b) = message("TX2", "Wireless Micro (2)", false);
        assert_eq!(t, "TX2 disconnected");
        assert!(b.starts_with("Wireless Micro (2)"), "{b}");
    }

    #[test]
    fn the_switch_is_on_unless_the_file_says_off() {
        let dir = TempDir::new("osd-switch");
        let path = dir.path().join("norse-voice").join(SETTINGS_FILE);
        assert!(load_on(&path), "no file: on");
        save_on(&path, false).unwrap();
        assert!(!load_on(&path));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "transmitter_messages = false\n"
        );
        save_on(&path, true).unwrap();
        assert!(load_on(&path));
        std::fs::write(&path, "this is [not toml").unwrap();
        assert!(load_on(&path), "damaged file: on");
        std::fs::write(&path, "transmitter_messages = \"no\"\n").unwrap();
        assert!(load_on(&path), "wrong type: on");
    }

    #[test]
    fn saving_the_switch_keeps_other_keys_and_leaves_no_temporary_file() {
        let dir = TempDir::new("osd-keep");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "other = 3\n").unwrap();
        save_on(&path, false).unwrap();
        let t: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(t["other"].as_integer(), Some(3));
        assert_eq!(t[KEY].as_bool(), Some(false));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }

    #[test]
    fn default_prefs_touch_nothing() {
        let mut p = Prefs::default();
        assert!(p.on);
        p.refresh();
        assert_eq!(p.server, None);
        assert!(p.set(false).is_err());
        assert!(p.on);
    }

    #[test]
    fn rustguard_turns_the_feature_off_without_a_service() {
        use norse_rustguard::GuardBuilder;
        let fake = norse_rustguard::testkit::FakeSystem::new();
        let guard = GuardBuilder::new("nv-osd-test")
            .testkit(&fake)
            .start_detached();
        assert!(report(&guard, Some(true)).is_enabled());
        let fake = norse_rustguard::testkit::FakeSystem::new();
        let guard = GuardBuilder::new("nv-osd-test-2")
            .testkit(&fake)
            .start_detached();
        let f = report(&guard, Some(false));
        assert!(!f.is_enabled());
        assert!(f.reason().unwrap().contains("mako"), "{:?}", f.reason());
        assert_eq!(&*guard.get_fact("notify.server").unwrap().value, "no");
    }
}
