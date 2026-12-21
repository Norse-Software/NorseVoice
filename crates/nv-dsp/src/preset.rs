//! The voice presets of research 05, section 5.3, with their loudness targets, and user presets
//! as TOML.
//!
//! * Eight built-in presets ([`Preset::VOICES`]) plus `Off` ([`Preset::Off`]). Our own,
//!   descriptive names; none is copied from a hardware or software product.
//! * Every number is a starting point (H). They are tuned after a test recording with the
//!   owner's voice and room (research 05, section 10; D17.29).
//! * A preset sets the whole strip and the loudness target. The target does not change the
//!   level by itself: it is the mark on the LUFS meter, the goal of "Set levels for me", the
//!   default of the export's Check, and the ceiling of the mix limiter.
//! * A user preset is a [`VoicePreset`] in `voice-presets/<id>.toml` (`schema = 1`, values in
//!   physical units, D9). [`VoicePreset::from_toml`] refuses unknown keys and a newer schema, and
//!   clamps every out-of-range number to its parameter's range.

use crate::{
    ChainSettings, CompressorParams, DeEsserParams, GateParams, HighPassParams, HighPassSlope,
    LimiterParams, NoiseReductionParams, StageSetting, VoiceEqParams,
};
use serde::{Deserialize, Serialize};

/// The schema of a preset file. Bumped only when an old file would be read wrongly.
pub const PRESET_SCHEMA: u32 = 1;

/// The loudness goal of a preset (research 05, 5.3 and 5.6).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum LoudnessTarget {
    /// No goal of its own: the export preset decides. The mix limiter stays at −1 dBFS.
    FollowExport,
    /// Integrated loudness (EBU R128 / ITU-R BS.1770) and a true-peak ceiling.
    Lufs {
        integrated_lufs: f32,
        /// The goal for a mono file, when it differs (podcasts: −19 LUFS).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mono_lufs: Option<f32>,
        tolerance_lu: f32,
        true_peak_max_db: f32,
    },
    /// An RMS window, a peak ceiling and a noise-floor ceiling (audiobooks).
    Rms {
        rms_db: f32,
        rms_min_db: f32,
        rms_max_db: f32,
        peak_max_db: f32,
        noise_floor_max_db: f32,
    },
}

impl LoudnessTarget {
    /// The ceiling of the mix limiter: the peak limit of the target, −1 dBFS when it has none.
    /// The limiter works on sample peaks; the export checks true peak.
    pub fn peak_ceiling_db(&self) -> f32 {
        match *self {
            LoudnessTarget::FollowExport => -1.0,
            LoudnessTarget::Lufs {
                true_peak_max_db, ..
            } => true_peak_max_db,
            LoudnessTarget::Rms { peak_max_db, .. } => peak_max_db,
        }
    }

    /// Mix limiter settings for this target.
    pub fn mix_limiter(&self) -> LimiterParams {
        LimiterParams {
            ceiling_db: self.peak_ceiling_db(),
            ..LimiterParams::default()
        }
    }

    /// Where the mark on the LUFS meter goes, if the target is in LUFS.
    pub fn meter_mark_lufs(&self) -> Option<f32> {
        match *self {
            LoudnessTarget::Lufs {
                integrated_lufs, ..
            } => Some(integrated_lufs),
            _ => None,
        }
    }

    /// A short line for the UI, for example "−16 LUFS (−19 mono), ≤ −1 dBTP".
    pub fn summary(&self) -> String {
        fn n(v: f32) -> String {
            let s = format!("{v}");
            s.replace('-', "\u{2212}")
        }
        match *self {
            LoudnessTarget::FollowExport => "Follows the export preset".to_string(),
            LoudnessTarget::Lufs {
                integrated_lufs,
                mono_lufs,
                true_peak_max_db,
                ..
            } => match mono_lufs {
                Some(m) => format!(
                    "{} LUFS ({} mono), \u{2264} {} dBTP",
                    n(integrated_lufs),
                    n(m),
                    n(true_peak_max_db)
                ),
                None => format!(
                    "{} LUFS, \u{2264} {} dBTP",
                    n(integrated_lufs),
                    n(true_peak_max_db)
                ),
            },
            LoudnessTarget::Rms {
                rms_db,
                rms_min_db,
                rms_max_db,
                peak_max_db,
                noise_floor_max_db,
            } => format!(
                "RMS {} dB ({} to {}), peak \u{2264} {} dB, noise floor \u{2264} {} dB",
                n(rms_db),
                n(rms_min_db),
                n(rms_max_db),
                n(peak_max_db),
                n(noise_floor_max_db)
            ),
        }
    }

    /// Clamps every number to a sane range (NaN becomes the middle of it). Returns how many
    /// values changed.
    pub fn clamp(&mut self) -> usize {
        fn c(v: &mut f32, lo: f32, hi: f32, changed: &mut usize) {
            let new = if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                (lo + hi) / 2.0
            };
            if new.to_bits() != v.to_bits() {
                *v = new;
                *changed += 1;
            }
        }
        let mut n = 0;
        match self {
            LoudnessTarget::FollowExport => {}
            LoudnessTarget::Lufs {
                integrated_lufs,
                mono_lufs,
                tolerance_lu,
                true_peak_max_db,
            } => {
                c(integrated_lufs, -36.0, -6.0, &mut n);
                if let Some(m) = mono_lufs {
                    c(m, -36.0, -6.0, &mut n);
                }
                c(tolerance_lu, 0.1, 3.0, &mut n);
                c(true_peak_max_db, -6.0, -0.5, &mut n);
            }
            LoudnessTarget::Rms {
                rms_db,
                rms_min_db,
                rms_max_db,
                peak_max_db,
                noise_floor_max_db,
            } => {
                c(rms_db, -36.0, -6.0, &mut n);
                c(rms_min_db, -36.0, -6.0, &mut n);
                c(rms_max_db, -36.0, -6.0, &mut n);
                c(peak_max_db, -6.0, -0.5, &mut n);
                c(noise_floor_max_db, -90.0, -30.0, &mut n);
            }
        }
        n
    }

    fn lufs(integrated: f32, mono: Option<f32>, tolerance: f32) -> Self {
        LoudnessTarget::Lufs {
            integrated_lufs: integrated,
            mono_lufs: mono,
            tolerance_lu: tolerance,
            true_peak_max_db: -1.0,
        }
    }
}

/// The built-in presets: `Off` and the eight voice presets of research 05, section 5.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    /// No processing: every stage off, trim at 0 dB. Bit for bit, no latency.
    Off,
    Natural,
    Radio,
    PodcastHost,
    PodcastGuest,
    Audiobook,
    YoutubeNarration,
    VoiceOver,
    NoisyRoom,
}

impl Preset {
    /// The eight voice presets, in the order of the menu.
    pub const VOICES: [Preset; 8] = [
        Preset::Natural,
        Preset::Radio,
        Preset::PodcastHost,
        Preset::PodcastGuest,
        Preset::Audiobook,
        Preset::YoutubeNarration,
        Preset::VoiceOver,
        Preset::NoisyRoom,
    ];

    /// Every built-in preset: `Off`, then the voices.
    pub const ALL: [Preset; 9] = [
        Preset::Off,
        Preset::Natural,
        Preset::Radio,
        Preset::PodcastHost,
        Preset::PodcastGuest,
        Preset::Audiobook,
        Preset::YoutubeNarration,
        Preset::VoiceOver,
        Preset::NoisyRoom,
    ];

    /// A stable id (file names, IPC, MCP). User presets may not use these.
    pub fn id(self) -> &'static str {
        match self {
            Preset::Off => "off",
            Preset::Natural => "natural",
            Preset::Radio => "radio",
            Preset::PodcastHost => "podcast-host",
            Preset::PodcastGuest => "podcast-guest",
            Preset::Audiobook => "audiobook",
            Preset::YoutubeNarration => "youtube-narration",
            Preset::VoiceOver => "voice-over",
            Preset::NoisyRoom => "noisy-room",
        }
    }

    /// The name in the menu.
    pub fn name(self) -> &'static str {
        match self {
            Preset::Off => "Off",
            Preset::Natural => "Natural",
            Preset::Radio => "Radio",
            Preset::PodcastHost => "Podcast host",
            Preset::PodcastGuest => "Podcast guest",
            Preset::Audiobook => "Audiobook",
            Preset::YoutubeNarration => "YouTube narration",
            Preset::VoiceOver => "Voice-over",
            Preset::NoisyRoom => "Noisy room",
        }
    }

    /// The line under the name: what kind of sound it is in the style of.
    pub fn style(self) -> &'static str {
        match self {
            Preset::Off => "No processing",
            Preset::Natural => {
                "In the style of a clean studio microphone: only a 70 Hz high-pass and a gentle \
                 1.5:1 compressor"
            }
            Preset::Radio => "In the style of an FM broadcast voice",
            Preset::PodcastHost => "In the style of a podcast host in a treated room",
            Preset::PodcastGuest => "In the style of a podcast guest with a simpler mic or room",
            Preset::Audiobook => "In the style of an audiobook narration",
            Preset::YoutubeNarration => "In the style of the narrator of a video",
            Preset::VoiceOver => "In the style of a commercial voice-over (ads and trailers)",
            Preset::NoisyRoom => "For a recording in an untreated room",
        }
    }

    /// The built-in preset with this id.
    pub fn from_id(id: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|p| p.id() == id)
    }

    /// The loudness target (research 05, 5.3, second table).
    pub fn target(self) -> LoudnessTarget {
        match self {
            Preset::Off | Preset::Natural => LoudnessTarget::FollowExport,
            // EBU R128 for broadcast.
            Preset::Radio | Preset::VoiceOver => LoudnessTarget::lufs(-23.0, None, 0.5),
            // −16 LUFS (−19 mono) and −1 dBTP for podcasts.
            Preset::PodcastHost | Preset::PodcastGuest => {
                LoudnessTarget::lufs(-16.0, Some(-19.0), 1.0)
            }
            // ACX: RMS −23 to −18 dB (aim at −20), peak ≤ −3 dB (−3.5 for margin), noise
            // floor ≤ −60 dB.
            Preset::Audiobook => LoudnessTarget::Rms {
                rms_db: -20.0,
                rms_min_db: -23.0,
                rms_max_db: -18.0,
                peak_max_db: -3.5,
                noise_floor_max_db: -60.0,
            },
            // "YouTube voice": −16 LUFS for the video editor (D17.29).
            Preset::YoutubeNarration => LoudnessTarget::lufs(-16.0, None, 1.0),
            Preset::NoisyRoom => LoudnessTarget::lufs(-16.0, None, 1.0),
        }
    }

    /// The strip settings (research 05, 5.3, both tables).
    pub fn settings(self) -> ChainSettings {
        use HighPassSlope::{Db12, Db24};
        let off = ChainSettings::bypass_all();
        let hp = |freq_hz, slope| StageSetting::with(true, HighPassParams { freq_hz, slope });
        let nr = |pct| StageSetting::with(true, NoiseReductionParams { amount_pct: pct });
        let gate = |threshold_db, range_db| {
            StageSetting::with(
                true,
                GateParams {
                    threshold_db,
                    range_db,
                    ..GateParams::default()
                },
            )
        };
        let comp = |ratio, threshold_db, attack_ms, release_ms| {
            StageSetting::with(
                true,
                CompressorParams {
                    ratio,
                    threshold_db,
                    attack_ms,
                    release_ms,
                    ..CompressorParams::default()
                },
            )
        };
        let de_ess = |freq_hz, max_reduction_db| {
            StageSetting::with(
                true,
                DeEsserParams {
                    freq_hz,
                    max_reduction_db,
                    ..DeEsserParams::default()
                },
            )
        };
        let pop = StageSetting::on();
        let body = |pct| {
            StageSetting::with(
                true,
                crate::BodyParams {
                    amount_pct: pct,
                    ..crate::BodyParams::default()
                },
            )
        };
        let shine = |pct| {
            StageSetting::with(
                true,
                crate::ShineParams {
                    amount_pct: pct,
                    ..crate::ShineParams::default()
                },
            )
        };
        // (warmth dB @ Hz, mud cut dB @ Hz with Q, presence dB @ Hz with Q, air dB @ Hz).
        #[allow(clippy::too_many_arguments)]
        fn eq(
            warmth_db: f32,
            warmth_hz: f32,
            mud_cut_db: f32,
            mud_cut_hz: f32,
            mud_cut_q: f32,
            presence_db: f32,
            presence_hz: f32,
            presence_q: f32,
            air_db: f32,
            air_hz: f32,
        ) -> StageSetting<VoiceEqParams> {
            StageSetting::with(
                true,
                VoiceEqParams {
                    warmth_db,
                    warmth_hz,
                    mud_cut_db,
                    mud_cut_hz,
                    mud_cut_q,
                    presence_db,
                    presence_hz,
                    presence_q,
                    air_db,
                    air_hz,
                },
            )
        }

        match self {
            Preset::Off => off,
            Preset::Natural => ChainSettings {
                high_pass: hp(70.0, Db12),
                compressor: comp(1.5, -24.0, 20.0, 200.0),
                ..off
            },
            Preset::Radio => ChainSettings {
                high_pass: hp(100.0, Db24),
                pop_guard: pop,
                noise_reduction: nr(20.0),
                gate: gate(-50.0, 12.0),
                compressor: comp(4.0, -24.0, 5.0, 80.0),
                de_esser: de_ess(7000.0, 8.0),
                voice_eq: eq(
                    2.0, 150.0, -3.0, 300.0, 1.4, 3.0, 4000.0, 1.0, 2.0, 12_000.0,
                ),
                body: body(25.0),
                shine: shine(20.0),
                ..off
            },
            Preset::PodcastHost => ChainSettings {
                high_pass: hp(80.0, Db12),
                pop_guard: pop,
                noise_reduction: nr(20.0),
                gate: gate(-50.0, 10.0),
                compressor: comp(3.0, -20.0, 10.0, 120.0),
                de_esser: de_ess(6500.0, 5.0),
                voice_eq: eq(
                    1.0, 180.0, -2.0, 350.0, 1.2, 2.0, 3500.0, 1.0, 1.0, 11_000.0,
                ),
                body: body(10.0),
                ..off
            },
            Preset::PodcastGuest => ChainSettings {
                high_pass: hp(100.0, Db12),
                pop_guard: pop,
                noise_reduction: nr(40.0),
                gate: gate(-45.0, 15.0),
                compressor: comp(3.5, -22.0, 8.0, 100.0),
                de_esser: de_ess(6000.0, 6.0),
                voice_eq: eq(
                    1.5, 180.0, -3.0, 400.0, 1.2, 2.5, 3000.0, 1.0, 0.0, 11_000.0,
                ),
                ..off
            },
            Preset::Audiobook => ChainSettings {
                high_pass: hp(80.0, Db12),
                pop_guard: pop,
                noise_reduction: nr(15.0),
                gate: gate(-60.0, 6.0),
                compressor: comp(2.0, -24.0, 15.0, 200.0),
                de_esser: de_ess(6500.0, 4.0),
                voice_eq: eq(
                    0.0, 180.0, -1.5, 350.0, 1.2, 1.0, 3500.0, 1.0, 0.0, 11_000.0,
                ),
                ..off
            },
            Preset::YoutubeNarration => ChainSettings {
                high_pass: hp(90.0, Db12),
                pop_guard: pop,
                noise_reduction: nr(30.0),
                gate: gate(-55.0, 8.0),
                compressor: comp(3.0, -22.0, 10.0, 120.0),
                de_esser: de_ess(6500.0, 6.0),
                voice_eq: eq(
                    1.5, 180.0, -2.0, 350.0, 1.2, 2.0, 3500.0, 1.0, 1.5, 11_000.0,
                ),
                body: body(15.0),
                shine: shine(10.0),
                ..off
            },
            Preset::VoiceOver => ChainSettings {
                high_pass: hp(90.0, Db24),
                pop_guard: pop,
                noise_reduction: nr(20.0),
                gate: gate(-50.0, 12.0),
                compressor: comp(4.0, -22.0, 3.0, 60.0),
                de_esser: de_ess(7000.0, 8.0),
                voice_eq: eq(
                    2.0, 160.0, -3.0, 300.0, 1.4, 3.0, 5000.0, 1.0, 2.5, 12_000.0,
                ),
                body: body(20.0),
                shine: shine(20.0),
                ..off
            },
            Preset::NoisyRoom => ChainSettings {
                high_pass: hp(120.0, Db24),
                pop_guard: pop,
                noise_reduction: nr(60.0),
                gate: StageSetting::with(
                    true,
                    GateParams {
                        threshold_db: -45.0,
                        range_db: 15.0,
                        hold_ms: 150.0,
                        ..GateParams::default()
                    },
                ),
                compressor: comp(3.0, -20.0, 10.0, 120.0),
                de_esser: de_ess(6000.0, 4.0),
                voice_eq: eq(
                    0.0, 180.0, -3.0, 350.0, 1.2, 2.0, 3500.0, 1.0, -1.0, 11_000.0,
                ),
                ..off
            },
        }
    }

    /// The preset as an owned [`VoicePreset`], for example to "Duplicate" it.
    pub fn to_voice_preset(self) -> VoicePreset {
        VoicePreset {
            schema: PRESET_SCHEMA,
            id: self.id().to_string(),
            name: self.name().to_string(),
            style: self.style().to_string(),
            target: self.target(),
            chain: self.settings(),
        }
    }
}

/// A preset as data: built-in ([`Preset::to_voice_preset`]) or the user's own, saved as TOML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoicePreset {
    /// [`PRESET_SCHEMA`].
    pub schema: u32,
    /// Lower-case letters, digits and `-`, 1 to 64 characters. The file name without `.toml`.
    pub id: String,
    /// What the menu shows, 1 to 64 characters.
    pub name: String,
    #[serde(default)]
    pub style: String,
    pub target: LoudnessTarget,
    pub chain: ChainSettings,
}

/// Why a preset file could not be read.
#[derive(Debug, Clone, PartialEq)]
pub enum PresetError {
    /// Not valid TOML, or a value of the wrong type.
    Parse(String),
    /// Keys this version does not know, as dotted paths (`chain.gate.colour`).
    UnknownKeys(Vec<String>),
    /// The file has a schema this version cannot read.
    Schema(u32),
    /// The id is empty, too long or has characters outside `a-z`, `0-9` and `-`.
    BadId(String),
    /// The name is empty or longer than 64 characters.
    BadName,
}

impl std::fmt::Display for PresetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresetError::Parse(e) => write!(f, "the preset is not valid: {e}"),
            PresetError::UnknownKeys(k) => {
                write!(f, "the preset has unknown settings: {}", k.join(", "))
            }
            PresetError::Schema(s) => write!(
                f,
                "the preset has schema {s}; this version reads schema {PRESET_SCHEMA}"
            ),
            PresetError::BadId(id) => write!(
                f,
                "the preset id {id:?} must be 1 to 64 lower-case letters, digits or '-'"
            ),
            PresetError::BadName => write!(f, "the preset name must be 1 to 64 characters"),
        }
    }
}

impl std::error::Error for PresetError {}

/// A preset read from TOML, with the parameters that were out of range and clamped.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedPreset {
    pub preset: VoicePreset,
    /// Parameter ids (see [`crate::params`]) that were clamped, and `target` if the loudness
    /// target was.
    pub clamped: Vec<&'static str>,
}

impl VoicePreset {
    /// Whether `id` is a valid preset id.
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }

    /// The preset as TOML. Values are clamped first, so the file is always valid.
    pub fn to_toml(&self) -> String {
        let mut p = self.clone();
        p.schema = PRESET_SCHEMA;
        p.chain.clamp_all();
        p.target.clamp();
        // Plain data with string keys cannot fail to serialise.
        toml::to_string(&p).unwrap_or_default()
    }

    /// Reads a preset. Unknown keys, a newer or missing schema and a bad id or name are refused;
    /// numbers out of range are clamped (NaN becomes the default), and listed in `clamped`.
    pub fn from_toml(text: &str) -> Result<LoadedPreset, PresetError> {
        let value: toml::Table =
            toml::from_str(text).map_err(|e| PresetError::Parse(e.message().to_string()))?;
        match value.get("schema").and_then(toml::Value::as_integer) {
            Some(s) if s == i64::from(PRESET_SCHEMA) => {}
            Some(s) => return Err(PresetError::Schema(u32::try_from(s).unwrap_or(u32::MAX))),
            None => return Err(PresetError::Parse("missing `schema`".to_string())),
        }
        let mut preset: VoicePreset = value
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| PresetError::Parse(e.message().to_string()))?;
        // Unknown keys: anything in the file that does not come back when written again.
        let back = toml::Table::try_from(&preset).map_err(|e| PresetError::Parse(e.to_string()))?;
        let mut unknown = Vec::new();
        unknown_keys(&value, &back, "", &mut unknown);
        if !unknown.is_empty() {
            return Err(PresetError::UnknownKeys(unknown));
        }
        if !Self::valid_id(&preset.id) {
            return Err(PresetError::BadId(preset.id));
        }
        if preset.name.trim().is_empty() || preset.name.chars().count() > 64 {
            return Err(PresetError::BadName);
        }
        let mut clamped = preset.chain.clamp_all_report();
        if preset.target.clamp() > 0 {
            clamped.push("target");
        }
        Ok(LoadedPreset { preset, clamped })
    }
}

pub(crate) fn unknown_keys(
    input: &toml::Table,
    known: &toml::Table,
    prefix: &str,
    out: &mut Vec<String>,
) {
    for (k, v) in input {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match (v, known.get(k)) {
            (_, None) => out.push(path),
            (toml::Value::Table(a), Some(toml::Value::Table(b))) => unknown_keys(a, b, &path, out),
            _ => {}
        }
    }
}
