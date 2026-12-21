//! The PodMic USB harvest plan as data: the coverage table (our capture plan
//! chapter 8) and the sessions (chapters 5 and 6). `coverage` checks a set of captures against
//! it, and a test keeps the Windows capture script (`tools/windows/podmic-capture.ps1`) in step.
//!
//! The types here ([`Plan`], [`Setting`], [`Session`]) are shared with the other microphones'
//! plans (`ntusbplus`); each device has its own tables.

/// How a setting is changed in Central, and so how many logged points count as covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    /// On and off.
    Toggle,
    /// A few named choices (Off, Basic, Advanced).
    Choice,
    /// A slider: five fixed points and a slow drag (chapter 6.2).
    Slider,
    /// Something the person does on the microphone (the wheel).
    Event,
    /// Set through the sound card on Linux, not through Central.
    Audio,
}

impl SettingKind {
    /// Distinct logged values with host writes needed before the row counts as set.
    pub fn points_needed(self) -> usize {
        match self {
            SettingKind::Toggle => 2,
            SettingKind::Choice => 3,
            SettingKind::Slider => 5,
            SettingKind::Event | SettingKind::Audio => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            SettingKind::Toggle => "toggle",
            SettingKind::Choice => "choice",
            SettingKind::Slider => "slider",
            SettingKind::Event => "event",
            SettingKind::Audio => "audio",
        }
    }
}

/// One row of the coverage table.
#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub name: &'static str,
    /// The `what` used in sidecars.
    pub key: &'static str,
    pub kind: SettingKind,
    /// Sessions where the plan sets it.
    pub sessions: &'static [&'static str],
}

pub(crate) const fn s(
    name: &'static str,
    key: &'static str,
    kind: SettingKind,
    sessions: &'static [&'static str],
) -> Setting {
    Setting {
        name,
        key,
        kind,
        sessions,
    }
}

use SettingKind::{Audio, Choice, Event, Slider, Toggle};

/// Chapter 8 of the plan, in its order.
pub const SETTINGS: &[Setting] = &[
    s("Gain", "input.gain", Slider, &["W5"]),
    s("Mute", "input.mute", Toggle, &["W6"]),
    s("High-pass", "hpf.enabled", Toggle, &["W4", "W16"]),
    s("Direct monitor", "monitor.direct", Toggle, &["W6"]),
    s("Monitor mix", "monitor.mix", Slider, &["W6"]),
    s(
        "Processing Off/Basic/Advanced",
        "processing.mode",
        Choice,
        &["W7"],
    ),
    s("Depth", "tone.depth", Slider, &["W8", "W9"]),
    s("Sparkle", "tone.sparkle", Slider, &["W8", "W9"]),
    s("Punch", "tone.punch", Slider, &["W8", "W9"]),
    s("Compressor on/off", "comp.enabled", Toggle, &["W10", "W16"]),
    s(
        "Compressor threshold",
        "comp.threshold",
        Slider,
        &["W10", "W16"],
    ),
    s("Compressor ratio", "comp.ratio", Slider, &["W10", "W16"]),
    s("Compressor attack", "comp.attack", Slider, &["W11"]),
    s("Compressor release", "comp.release", Slider, &["W11"]),
    s("Compressor make-up", "comp.makeup", Slider, &["W11"]),
    s("Noise gate on/off", "gate.enabled", Toggle, &["W12"]),
    s("Noise gate threshold", "gate.threshold", Slider, &["W12"]),
    s("Noise gate range", "gate.range", Slider, &["W12"]),
    s("Noise gate attack", "gate.attack", Slider, &["W13"]),
    s("Noise gate hold", "gate.hold", Slider, &["W13"]),
    s("Noise gate release", "gate.release", Slider, &["W13"]),
    s("Noise gate hysteresis", "gate.hysteresis", Slider, &["W13"]),
    s("Exciter on/off", "exciter.enabled", Toggle, &["W14", "W16"]),
    s("Exciter amount", "exciter.amount", Slider, &["W14", "W16"]),
    s("Exciter tune", "exciter.tune", Slider, &["W14", "W16"]),
    s("Bass on/off", "bass.enabled", Toggle, &["W15"]),
    s("Bass amount", "bass.amount", Slider, &["W15"]),
    s("Bass tune", "bass.tune", Slider, &["W15"]),
    s("Wheel press", "wheel.press", Event, &["L4", "W19"]),
    s("Wheel turn", "wheel.turn", Event, &["L4", "W19"]),
    s("Headphone volume", "headphone.volume", Audio, &["L2"]),
];

/// Sidecar keys that mark what happened rather than a setting.
pub const EVENT_KEYS: &[&str] = &[
    "plug",
    "unplug",
    "central.open",
    "central.shown",
    "central.close",
    "idle",
    "screenshots",
    "connect.open",
    "connect.close",
    "preset.load",
    "system.volume",
];

/// Value that marks a setting as not present in Central (`na` in the Windows script).
pub const NOT_IN_CENTRAL: &str = "n/a";

/// True for drag start/end markers (`drag up start` ...). They are not fixed points.
pub fn is_drag_marker(value: &str) -> bool {
    value.starts_with("drag")
}

/// What a session's capture must show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Expect {
    /// Device and configuration descriptors of the microphone.
    pub descriptors: bool,
    /// HID writes (questions) from the host.
    pub hid_writes: bool,
    /// Any host write to the microphone (HID or USB audio class).
    pub writes: bool,
    /// Interrupt IN with data from the microphone.
    pub answers: bool,
    /// No HID writes at all (L5: our own service must stay silent).
    pub no_hid_writes: bool,
}

pub(crate) const NONE: Expect = Expect {
    descriptors: false,
    hid_writes: false,
    writes: false,
    answers: false,
    no_hid_writes: false,
};
pub(crate) const DESC: Expect = Expect {
    descriptors: true,
    ..NONE
};
pub(crate) const READS: Expect = Expect {
    hid_writes: true,
    answers: true,
    ..NONE
};
pub(crate) const WRITES: Expect = Expect {
    writes: true,
    ..NONE
};

#[derive(Clone, Copy, Debug)]
pub struct Session {
    pub code: &'static str,
    /// 0 for Linux (chapter 5), 1-6 for the parts of chapter 6.3.
    pub part: u8,
    pub required: bool,
    pub title: &'static str,
    pub expect: Expect,
}

pub(crate) const fn w(
    code: &'static str,
    part: u8,
    title: &'static str,
    expect: Expect,
) -> Session {
    Session {
        code,
        part,
        required: part <= 5,
        title,
        expect,
    }
}

/// All sessions in plan order.
pub const SESSIONS: &[Session] = &[
    w("L1", 0, "plug in on Linux, descriptors", DESC),
    w("L2", 0, "sound card controls, system volume", WRITES),
    w("L3", 0, "formats, silence and voice sample", NONE),
    w(
        "L4",
        0,
        "listen on the HID node, wheel",
        Expect {
            no_hid_writes: true,
            ..NONE
        },
    ),
    w(
        "L5",
        0,
        "norse-voiced starts: zero HID writes",
        Expect {
            no_hid_writes: true,
            ..NONE
        },
    ),
    w("L6", 0, "30 min of sound in and out", NONE),
    w("W1", 1, "plug in, Central closed", DESC),
    w(
        "W2",
        1,
        "open Central",
        Expect {
            descriptors: true,
            ..READS
        },
    ),
    w("W3", 1, "idle 60 s, close Central", READS),
    w("W4", 1, "high-pass on/off", WRITES),
    w("W5", 1, "gain sweep", WRITES),
    w("W6", 2, "mute, direct monitor, monitor mix", WRITES),
    w("W7", 2, "processing Off/Basic/Advanced", WRITES),
    w("W8", 2, "Depth, Sparkle, Punch", WRITES),
    w("W9", 2, "tone interplay", WRITES),
    w("W10", 3, "compressor on/off, threshold, ratio", WRITES),
    w("W11", 3, "compressor attack, release, make-up", WRITES),
    w("W12", 3, "noise gate on/off, threshold, range", WRITES),
    w(
        "W13",
        3,
        "noise gate attack, hold, release, hysteresis",
        WRITES,
    ),
    w("W14", 3, "exciter on/off, amount, tune", WRITES),
    w("W15", 3, "bass on/off, amount, tune", WRITES),
    w("W16", 3, "control: W4, W10, W14 again", WRITES),
    w("W17", 4, "read back state A", READS),
    w("W18", 4, "read back state B", READS),
    w("W19", 4, "wheel with Central open and closed", NONE),
    w("W20", 5, "unplug and plug in from state B", READS),
    w("W21", 5, "as W20 with mute on and monitor changed", READS),
    w("W22", 5, "change a value, unplug after 3 s", WRITES),
    w("W23", 6, "RODE Connect or UNIFY, wheel", NONE),
    w("W24", 6, "Central presets", WRITES),
];

pub fn session(code: &str) -> Option<&'static Session> {
    PLAN.session(code)
}

pub fn setting(key: &str) -> Option<&'static Setting> {
    PLAN.setting(key)
}

/// One microphone's harvest plan: its coverage table and its sessions.
#[derive(Debug)]
pub struct Plan {
    /// The device as file names and sidecars spell it (`podmicusb`).
    pub device: &'static str,
    /// Name for people.
    pub name: &'static str,
    /// Where the plan is written down, for the report.
    pub doc: &'static str,
    pub settings: &'static [Setting],
    pub sessions: &'static [Session],
    /// Sessions where the app reads back two known states (`Lest`).
    pub read_back: &'static [&'static str],
    /// Sessions that show what survives an unplug (`Husket`).
    pub memory: &'static [&'static str],
}

impl Plan {
    pub fn session(&self, code: &str) -> Option<&'static Session> {
        self.sessions.iter().find(|s| s.code == code)
    }

    pub fn setting(&self, key: &str) -> Option<&'static Setting> {
        self.settings.iter().find(|s| s.key == key)
    }
}

/// The PodMic USB's plan.
pub static PLAN: Plan = Plan {
    device: "podmicusb",
    name: "PodMic USB",
    doc: "our capture plan, chapter 8",
    settings: SETTINGS,
    sessions: SESSIONS,
    read_back: &["W17", "W18"],
    memory: &["W20", "W21", "W22"],
};

/// Every plan, by the device name in file names. The first is the default.
pub static PLANS: [&Plan; 2] = [&PLAN, &crate::ntusbplus::PLAN];

/// The plan for a device as file names spell it (`podmicusb`, `ntusbplus`).
pub fn plan(device: &str) -> Option<&'static Plan> {
    PLANS.iter().copied().find(|p| p.device == device)
}

/// `bcdDevice` as a firmware string: 0x0119 -> "1.1.9", 0x0231 -> "2.3.1". This is how both
/// RØDE devices we have seen number their firmware; it is a reading aid, not a fact.
pub fn fw_from_bcd(bcd: u16) -> String {
    let hi = bcd >> 8;
    let lo = bcd & 0xff;
    format!("{hi:x}.{:x}.{:x}", lo >> 4, lo & 0xf)
}

/// The RØDE USB vendor id.
pub const VID: u16 = 0x19f7;
