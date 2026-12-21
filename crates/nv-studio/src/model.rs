//! The studio model: channels, buses and the sends between them.
//!
//! Ids are short lower-case words (`mic`, `chat_mix`) shared by channels and buses, so a send can
//! name its source with one string. Names are what people see ("Norse Voice Stream").

use serde::{Deserialize, Serialize};

/// The schema version of [`StudioConfig`]. Written into the generated file as well.
pub const SCHEMA: u32 = 1;

/// The whole studio: what exists and how it is wired. Levels (gain, mute, solo) live here too, but
/// they are applied at runtime by the service, never written into the PipeWire file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct StudioConfig {
    /// Schema version ([`SCHEMA`]).
    pub schema: u32,
    /// Sample rate the studio asks for (Hz).
    pub rate: u32,
    /// Buffer size the studio asks for (frames per cycle). 256 at 48 kHz is 5.3 ms.
    pub quantum: u32,
    /// Input channels, in strip order.
    pub channels: Vec<Channel>,
    /// Mixes, in order.
    pub buses: Vec<Bus>,
}

/// What a channel carries. Decides which rules apply (effects only on [`ChannelKind::Mic`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChannelKind {
    /// A microphone.
    Mic,
    /// Desktop sound (notifications, browser, games).
    System,
    /// A music player.
    Music,
    /// A call (Discord, Mumble, a browser call). Callers must never hear themselves.
    Chat,
    /// Anything else.
    Other,
}

/// Mono or stereo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    /// One channel (`MONO`).
    Mono,
    /// Two channels (`FL FR`).
    Stereo,
}

impl Layout {
    /// The SPA channel positions.
    pub fn positions(self) -> &'static str {
        match self {
            Layout::Mono => "[ MONO ]",
            Layout::Stereo => "[ FL FR ]",
        }
    }
}

/// Where a channel's sound comes from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum ChannelSource {
    /// A capture device (a microphone).
    Device {
        /// The PipeWire `node.name` of the device, or `None` for the default input.
        #[serde(default)]
        target: Option<String>,
        /// Mono or stereo.
        layout: Layout,
        /// True when the device processes the sound itself (the PodMic USB's DSP). Then the
        /// studio adds no software effects.
        has_dsp: bool,
    },
    /// A virtual output that applications play into ("Norse Voice Music").
    AppSink,
    /// Another bus (for example a submix). Must not form a loop.
    Bus {
        /// The bus id.
        bus: String,
    },
}

/// One input strip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Channel {
    /// Id, `[a-z][a-z0-9_]*`, at most [`MAX_ID`] bytes.
    pub id: String,
    /// Shown name ("Mic", "Music").
    pub name: String,
    /// What it carries.
    pub kind: ChannelKind,
    /// Where the sound comes from.
    pub source: ChannelSource,
    /// Channel gain in dB.
    #[serde(default)]
    pub gain_db: f32,
    /// Muted everywhere.
    #[serde(default)]
    pub mute: bool,
    /// Soloed: only soloed channels are heard on listen buses while any channel is soloed.
    #[serde(default)]
    pub solo: bool,
    /// Software effects, in order. Only on a mic without DSP of its own.
    #[serde(default)]
    pub effects: Vec<Effect>,
}

/// A software effect (a PipeWire filter-chain builtin biquad).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum Effect {
    /// Removes rumble below the frequency.
    HighPass {
        /// Corner frequency (Hz).
        freq: f32,
    },
    /// Lifts or cuts everything below the frequency.
    LowShelf {
        /// Frequency (Hz).
        freq: f32,
        /// Gain (dB).
        gain_db: f32,
    },
    /// Lifts or cuts a band.
    Peaking {
        /// Centre frequency (Hz).
        freq: f32,
        /// Width (Q).
        q: f32,
        /// Gain (dB).
        gain_db: f32,
    },
    /// Lifts or cuts everything above the frequency.
    HighShelf {
        /// Frequency (Hz).
        freq: f32,
        /// Gain (dB).
        gain_db: f32,
    },
}

/// What a bus is for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum BusRole {
    /// A plain mix of its sends.
    Mix,
    /// The mix of `follows` without `excludes`: what a caller hears (all but themselves).
    MixMinus {
        /// The channel left out (the caller).
        excludes: String,
        /// The bus this one mirrors (usually the stream mix).
        follows: String,
    },
}

/// Where a bus goes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case"
)]
pub enum BusOutput {
    /// A virtual microphone other programs can pick (OBS, Discord).
    VirtualSource,
    /// An output device (headphones). A listen bus: solo applies here.
    Device {
        /// The PipeWire `node.name`, or `None` for the default output.
        #[serde(default)]
        target: Option<String>,
    },
    /// Nowhere on its own; only used as a source by other buses or channels.
    Internal,
}

/// One input of a bus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Send {
    /// Channel or bus id.
    pub from: String,
    /// Send level in dB.
    #[serde(default)]
    pub gain_db: f32,
}

/// A mix.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Bus {
    /// Id, shares the name space with channel ids.
    pub id: String,
    /// Shown name ("Stream", "Chat Mix").
    pub name: String,
    /// Plain mix or mix-minus.
    pub role: BusRole,
    /// Where it goes.
    pub output: BusOutput,
    /// The sends into it.
    pub inputs: Vec<Send>,
}

/// Longest id.
pub const MAX_ID: usize = 24;
/// Longest shown name.
pub const MAX_NAME: usize = 40;
/// Lowest gain (dB); anything below is muted in practice.
pub const MIN_GAIN_DB: f32 = -60.0;
/// Highest gain (dB).
pub const MAX_GAIN_DB: f32 = 12.0;

impl StudioConfig {
    /// The default studio: Mic, System, Music and Chat; a Stream mix (virtual source "Norse Voice
    /// Stream"), a Monitor mix to the default output, and a Chat Mix (Stream minus Chat) for the
    /// call program's microphone.
    ///
    /// The mic is the default input, assumed to have its own DSP and its own zero-latency
    /// headphone monitoring (the PodMic USB), so it is left out of the Monitor mix: hearing it
    /// twice, once late, sounds like a comb filter.
    pub fn default_studio() -> StudioConfig {
        let ch = |id: &str, name: &str, kind, source| Channel {
            id: id.into(),
            name: name.into(),
            kind,
            source,
            gain_db: 0.0,
            mute: false,
            solo: false,
            effects: Vec::new(),
        };
        let sends = |ids: &[&str]| {
            ids.iter()
                .map(|id| Send {
                    from: (*id).into(),
                    gain_db: 0.0,
                })
                .collect()
        };
        StudioConfig {
            schema: SCHEMA,
            rate: 48_000,
            quantum: 256,
            channels: vec![
                ch(
                    "mic",
                    "Mic",
                    ChannelKind::Mic,
                    ChannelSource::Device {
                        target: None,
                        layout: Layout::Mono,
                        has_dsp: true,
                    },
                ),
                ch(
                    "system",
                    "System",
                    ChannelKind::System,
                    ChannelSource::AppSink,
                ),
                ch("music", "Music", ChannelKind::Music, ChannelSource::AppSink),
                ch("chat", "Chat", ChannelKind::Chat, ChannelSource::AppSink),
            ],
            buses: vec![
                Bus {
                    id: "stream".into(),
                    name: "Stream".into(),
                    role: BusRole::Mix,
                    output: BusOutput::VirtualSource,
                    inputs: sends(&["mic", "system", "music", "chat"]),
                },
                Bus {
                    id: "monitor".into(),
                    name: "Monitor".into(),
                    role: BusRole::Mix,
                    output: BusOutput::Device { target: None },
                    inputs: sends(&["system", "music", "chat"]),
                },
                Bus {
                    id: "chat_mix".into(),
                    name: "Chat Mix".into(),
                    role: BusRole::MixMinus {
                        excludes: "chat".into(),
                        follows: "stream".into(),
                    },
                    output: BusOutput::VirtualSource,
                    inputs: sends(&["mic", "system", "music"]),
                },
            ],
        }
    }

    /// The default studio for a mic without DSP of its own: the same, with a high-pass filter and
    /// a gentle presence lift on the mic, and the mic in the Monitor mix (it has no hardware
    /// monitoring to rely on).
    pub fn default_studio_software_mic() -> StudioConfig {
        let mut s = StudioConfig::default_studio();
        let mic = &mut s.channels[0];
        mic.source = ChannelSource::Device {
            target: None,
            layout: Layout::Mono,
            has_dsp: false,
        };
        mic.effects = vec![
            Effect::HighPass { freq: 80.0 },
            Effect::Peaking {
                freq: 3500.0,
                q: 1.0,
                gain_db: 2.0,
            },
        ];
        s.buses[1].inputs.insert(
            0,
            Send {
                from: "mic".into(),
                gain_db: 0.0,
            },
        );
        s
    }

    /// The channel with this id.
    pub fn channel(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// The bus with this id.
    pub fn bus(&self, id: &str) -> Option<&Bus> {
        self.buses.iter().find(|b| b.id == id)
    }
}

impl Default for StudioConfig {
    fn default() -> Self {
        StudioConfig::default_studio()
    }
}
