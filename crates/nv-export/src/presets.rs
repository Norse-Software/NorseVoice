//! Export formats, settings and the preset list.

use crate::ffmpeg::Ffmpeg;
use crate::lossless::PcmDepth;
use crate::loudness::LoudnessTarget;

/// An output format with its codec settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// Plain WAV.
    Wav(PcmDepth),
    /// Broadcast WAV: WAV plus a `bext` chunk.
    Bwf(PcmDepth),
    /// AIFF (16 or 24-bit).
    Aiff(PcmDepth),
    /// CAF with linear PCM.
    Caf(PcmDepth),
    /// FLAC, 16 or 24-bit.
    Flac {
        /// Bits per sample.
        bits: u8,
    },
    /// ALAC (Apple Lossless, 16-bit) in a CAF file.
    Alac,
    /// MP3, constant bitrate, from LAME.
    Mp3 {
        /// Bitrate in kbps.
        kbps: u16,
    },
    /// Opus in Ogg.
    Opus {
        /// Bitrate in kbps.
        kbps: u16,
    },
    /// Vorbis in Ogg.
    Vorbis {
        /// Average bitrate in kbps.
        kbps: u16,
    },
    /// AAC-LC in M4A. Only through the user's own `ffmpeg`.
    Aac {
        /// Bitrate in kbps.
        kbps: u16,
    },
}

impl Format {
    /// File name extension, without the dot.
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Wav(_) | Self::Bwf(_) => "wav",
            Self::Aiff(_) => "aiff",
            Self::Caf(_) | Self::Alac => "caf",
            Self::Flac { .. } => "flac",
            Self::Mp3 { .. } => "mp3",
            Self::Opus { .. } => "opus",
            Self::Vorbis { .. } => "ogg",
            Self::Aac { .. } => "m4a",
        }
    }

    /// Short format name for the UI.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Wav(_) => "WAV",
            Self::Bwf(_) => "BWF (WAV with bext)",
            Self::Aiff(_) => "AIFF",
            Self::Caf(_) => "CAF",
            Self::Flac { .. } => "FLAC",
            Self::Alac => "ALAC in CAF",
            Self::Mp3 { .. } => "MP3 (CBR)",
            Self::Opus { .. } => "Opus in Ogg",
            Self::Vorbis { .. } => "Vorbis in Ogg",
            Self::Aac { .. } => "AAC in M4A",
        }
    }

    /// True for codecs that throw information away.
    pub fn is_lossy(&self) -> bool {
        matches!(
            self,
            Self::Mp3 { .. } | Self::Opus { .. } | Self::Vorbis { .. } | Self::Aac { .. }
        )
    }

    /// True if this format needs the user's `ffmpeg`.
    pub fn needs_ffmpeg(&self) -> bool {
        matches!(self, Self::Aac { .. })
    }

    /// Bitrate in kbps for lossy formats.
    pub fn kbps(&self) -> Option<u16> {
        match self {
            Self::Mp3 { kbps }
            | Self::Opus { kbps }
            | Self::Vorbis { kbps }
            | Self::Aac { kbps } => Some(*kbps),
            _ => None,
        }
    }

    /// Sample depth in bits for lossless formats.
    pub fn bits(&self) -> Option<u32> {
        match self {
            Self::Wav(d) | Self::Bwf(d) | Self::Aiff(d) | Self::Caf(d) => Some(d.bits()),
            Self::Flac { bits } => Some(*bits as u32),
            Self::Alac => Some(16),
            _ => None,
        }
    }
}

/// Channel layout of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelMode {
    /// Keep what the recording has.
    AsSource,
    /// Mix down to one channel.
    Mono,
    /// Two channels.
    Stereo,
}

/// Everything the exporter needs to know besides the audio and the file name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportSettings {
    /// Format and codec settings.
    pub format: Format,
    /// Output sample rate; `None` keeps the source rate (Opus and MP3 still switch
    /// to the nearest rate the codec supports).
    pub sample_rate: Option<u32>,
    /// Output channels.
    pub channels: ChannelMode,
    /// Loudness target, or `None` for no change.
    pub loudness: Option<LoudnessTarget>,
}

/// One line in a preset's list of settings, for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    /// What the setting is, for example "Bitrate".
    pub label: &'static str,
    /// Its value, for example "128 kbps".
    pub value: String,
}

/// A named, stable export option.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    /// Stable id. Never changes once released; safe to store in profiles.
    pub id: &'static str,
    /// Name shown in the UI.
    pub name: &'static str,
    /// What the preset does.
    pub settings: ExportSettings,
    /// True if the preset is meant to run once per track instead of on the mix.
    pub per_track: bool,
}

impl Preset {
    /// True if the preset needs the user's `ffmpeg`.
    pub fn needs_ffmpeg(&self) -> bool {
        self.settings.format.needs_ffmpeg()
    }

    /// The preset's settings as label/value lines.
    pub fn details(&self) -> Vec<Setting> {
        let s = &self.settings;
        let mut v = vec![Setting {
            label: "Format",
            value: s.format.label().to_string(),
        }];
        if let Some(k) = s.format.kbps() {
            v.push(Setting {
                label: "Bitrate",
                value: format!("{k} kbps"),
            });
        }
        if let Some(b) = s.format.bits() {
            v.push(Setting {
                label: "Bit depth",
                value: if matches!(
                    s.format,
                    Format::Wav(PcmDepth::Float32)
                        | Format::Bwf(PcmDepth::Float32)
                        | Format::Caf(PcmDepth::Float32)
                ) {
                    "32-bit float".to_string()
                } else {
                    format!("{b}-bit")
                },
            });
        }
        v.push(Setting {
            label: "Sample rate",
            value: match s.sample_rate {
                Some(r) => format!("{} kHz", r as f64 / 1000.0),
                None => "As recorded".to_string(),
            },
        });
        v.push(Setting {
            label: "Channels",
            value: match s.channels {
                ChannelMode::AsSource => "As recorded",
                ChannelMode::Mono => "Mono",
                ChannelMode::Stereo => "Stereo",
            }
            .to_string(),
        });
        v.push(Setting {
            label: "Loudness",
            value: match s.loudness {
                None => "No change".to_string(),
                Some(t) => {
                    let lufs = match s.channels {
                        ChannelMode::Mono => t.lufs_mono,
                        _ => t.lufs_stereo,
                    };
                    format!("{lufs} LUFS, at most {} dBTP", t.ceiling_dbtp)
                }
            },
        });
        if self.per_track {
            v.push(Setting {
                label: "Tracks",
                value: "One file per track".to_string(),
            });
        }
        v
    }
}

/// What this machine can do beyond the built-in codecs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// A usable `ffmpeg` with an AAC encoder, if there is one.
    pub ffmpeg: Option<Ffmpeg>,
}

impl Capabilities {
    /// Look for `ffmpeg` on `PATH`. Do this once when the export window opens.
    pub fn detect() -> Self {
        Self {
            ffmpeg: crate::ffmpeg::detect(),
        }
    }

    /// Same, with an explicit `PATH`-style list (for tests and sandboxes).
    pub fn detect_in(path_var: &std::ffi::OsStr) -> Self {
        Self {
            ffmpeg: crate::ffmpeg::detect_in(path_var),
        }
    }

    /// True if AAC export can run.
    pub fn aac(&self) -> bool {
        self.ffmpeg.is_some()
    }
}

const HZ48: Option<u32> = Some(48_000);

/// Stable id of the "Small file" preset.
pub const SMALL_FILE_ID: &str = "small-opus-speech-32";

/// Bitrate of the "Small file" preset: 32 kbps mono Opus is clearly good for a speaking voice
/// (about 240 kB a minute, 14 MB an hour) and leaves music and noise thin.
pub const SMALL_FILE_KBPS: u16 = 32;

/// Every preset, including the ones that need `ffmpeg`. Use [`available_presets`] for
/// the UI list.
pub fn all_presets() -> Vec<Preset> {
    vec![
        Preset {
            id: "podcast-mp3-128-mono",
            name: "Podcast: MP3 128 kbps mono",
            settings: ExportSettings {
                format: Format::Mp3 { kbps: 128 },
                sample_rate: HZ48,
                channels: ChannelMode::Mono,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: "podcast-mp3-192-stereo",
            name: "Podcast: MP3 192 kbps stereo",
            settings: ExportSettings {
                format: Format::Mp3 { kbps: 192 },
                sample_rate: HZ48,
                channels: ChannelMode::Stereo,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: "podcast-opus-64",
            name: "Podcast: Opus 64 kbps",
            settings: ExportSettings {
                format: Format::Opus { kbps: 64 },
                sample_rate: HZ48,
                channels: ChannelMode::Mono,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: SMALL_FILE_ID,
            name: "Small file: Opus for speech",
            settings: ExportSettings {
                format: Format::Opus {
                    kbps: SMALL_FILE_KBPS,
                },
                sample_rate: HZ48,
                channels: ChannelMode::Mono,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: "podcast-vorbis-96",
            name: "Podcast: Vorbis 96 kbps",
            settings: ExportSettings {
                format: Format::Vorbis { kbps: 96 },
                sample_rate: None,
                channels: ChannelMode::Mono,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: "archive-flac",
            name: "Archive: FLAC",
            settings: ExportSettings {
                format: Format::Flac { bits: 24 },
                sample_rate: None,
                channels: ChannelMode::AsSource,
                loudness: None,
            },
            per_track: false,
        },
        Preset {
            id: "broadcast-wav-r128",
            name: "Broadcast: WAV EBU R128",
            settings: ExportSettings {
                format: Format::Bwf(PcmDepth::Int24),
                sample_rate: HZ48,
                channels: ChannelMode::AsSource,
                loudness: Some(LoudnessTarget::BROADCAST),
            },
            per_track: false,
        },
        Preset {
            id: "editing-wav-per-track",
            name: "Editing: WAV per track",
            settings: ExportSettings {
                format: Format::Bwf(PcmDepth::Int24),
                sample_rate: HZ48,
                channels: ChannelMode::AsSource,
                loudness: None,
            },
            per_track: true,
        },
        Preset {
            id: "apple-alac",
            name: "Apple: ALAC",
            settings: ExportSettings {
                format: Format::Alac,
                sample_rate: None,
                channels: ChannelMode::AsSource,
                loudness: None,
            },
            per_track: false,
        },
        Preset {
            id: "apple-aac-128",
            name: "Apple: AAC 128 kbps",
            settings: ExportSettings {
                format: Format::Aac { kbps: 128 },
                sample_rate: None,
                channels: ChannelMode::AsSource,
                loudness: Some(LoudnessTarget::PODCAST),
            },
            per_track: false,
        },
        Preset {
            id: "youtube-voice-wav",
            name: "YouTube voice: WAV 24-bit mono (-16 LUFS)",
            settings: ExportSettings {
                format: Format::Wav(PcmDepth::Int24),
                sample_rate: HZ48,
                channels: ChannelMode::Mono,
                loudness: Some(LoudnessTarget::YOUTUBE_VOICE),
            },
            per_track: false,
        },
        Preset {
            id: "youtube-finished-wav",
            name: "YouTube voice: finished audio (-14 LUFS)",
            settings: ExportSettings {
                format: Format::Wav(PcmDepth::Int24),
                sample_rate: HZ48,
                channels: ChannelMode::AsSource,
                loudness: Some(LoudnessTarget::YOUTUBE_FINISHED),
            },
            per_track: false,
        },
    ]
}

/// The presets that can run here: AAC is left out unless `caps` has an AAC-capable
/// `ffmpeg`. When it is missing, show "AAC needs FFmpeg, which is not installed."
pub fn available_presets(caps: &Capabilities) -> Vec<Preset> {
    all_presets()
        .into_iter()
        .filter(|p| !p.needs_ffmpeg() || caps.aac())
        .collect()
}

/// Find a preset by its stable id.
pub fn preset_by_id(id: &str) -> Option<Preset> {
    all_presets().into_iter().find(|p| p.id == id)
}
