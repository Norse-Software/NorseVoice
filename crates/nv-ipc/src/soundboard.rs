//! Soundboard protocol types (IPC v4, D17.33, SB4).
//!
//! Wire representations for soundboard banks, pads, clip references, LUFS normalization
//! metadata, playback state, mixer bus settings, playback-only surface lease, and
//! assistant playback permission (`allow_agent_soundboard = false` by default).

use crate::studio::{StudioCaller, default_true};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Semantic color token from the Norse palette (`nv-look`), matching `nv_soundboard::PadTint`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardPadTint {
    /// Default raised card surface.
    #[default]
    Neutral,
    /// Primary theme accent.
    Accent,
    /// Positive / confirmation semantic tint.
    Success,
    /// Caution semantic tint.
    Warning,
    /// Urgent / censor / stop semantic tint.
    Danger,
    /// Subdued secondary tint.
    Muted,
}

/// How triggering a soundboard pad behaves, matching `nv_soundboard::PlayMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardPlayMode {
    /// Starts from the trimmed beginning on every trigger (retrigger seeks to start).
    #[default]
    OneShot,
    /// First trigger starts playback; second trigger fades out and stops.
    Toggle,
    /// Plays while held; fades out on release.
    Hold,
    /// Loops continuously until toggled off or stopped.
    Loop,
}

/// Whether a pad's audio file is copied into XDG data storage or linked externally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardClipStorage {
    /// Copied into `$XDG_DATA_HOME/norse-voice/soundboard/clips/`.
    #[default]
    Copied,
    /// Linked to an external audio file without copying.
    Linked,
}

/// Which measurement metric drove the automatic normalization gain calculation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardLoudnessBasis {
    /// Gated EBU R128 integrated loudness (`duration >= 1000 ms`).
    Integrated,
    /// Max 400 ms momentary loudness (short stingers `< 1000 ms`).
    Momentary,
    /// RMS fallback for ultra-short impulses.
    RmsFallback,
    /// Pure digital silence.
    Silence,
}

/// Wire representation of `nv_soundboard::ClipRef`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardClipRef {
    /// Relative path inside clips storage (when `Copied`) or external file path (when `Linked`).
    pub path: String,
    /// Whether the file was copied or linked.
    #[serde(default)]
    pub storage: SoundboardClipStorage,
    /// Original filename captured at import time, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    /// Lowercase SHA-256 hex digest of the source audio file, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Un-trimmed source clip duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Wire representation of `nv_soundboard::LoudnessMetadata`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardLoudness {
    /// Analyzed (trimmed) clip duration in milliseconds.
    pub duration_ms: u64,
    /// Gated EBU R128 integrated loudness in LUFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f64>,
    /// Maximum 400 ms momentary loudness in LUFS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_momentary_lufs: Option<f64>,
    /// 4x-oversampled true peak in dBTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f64>,
    /// Metric selected for normalization.
    pub basis: SoundboardLoudnessBasis,
    /// Target loudness in LUFS (default `-18.0`).
    pub target_lufs: f64,
    /// Hard true-peak ceiling in dBTP (default `-1.0`).
    pub ceiling_dbtp: f64,
    /// Computed auto-normalization gain in dB.
    pub computed_gain_db: f64,
    /// Whether the `+12.0 dB` positive gain cap limited `computed_gain_db`.
    #[serde(default)]
    pub gain_capped: bool,
    /// Whether the true-peak ceiling limited `computed_gain_db`.
    #[serde(default)]
    pub ceiling_limited: bool,
}

/// What a "Voice effect" pad does (D17.56, VX8), matching `nv_soundboard::VoiceFxPad`. The pad's
/// `mode` is `toggle` (press to switch the effect on, press again to switch it off) or `hold`
/// (on while pressed; on release what was there before is put back).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardVoiceFx {
    /// A ready-made effect id (`"robot"`) or a saved effect's id (see `voice-fx-list`).
    pub effect: String,
    /// The effect's slider, 0 to 100 (50 is the effect's own setting).
    #[serde(default = "default_voice_fx_amount")]
    pub amount: f32,
    /// One mixer channel id, or `None` for every channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

fn default_voice_fx_amount() -> f32 {
    50.0
}

/// One soundboard pad in a bank, with runtime playback and availability state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardPad {
    /// Safe lowercase identifier (`[a-z0-9][a-z0-9_-]*`, 1..=64 bytes).
    pub id: String,
    /// Human-readable label shown on the pad tile.
    pub label: String,
    /// Optional 0-based grid slot (`0..16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u8>,
    /// Optional semantic color token from `nv-look`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<SoundboardPadTint>,
    /// Trigger / playback mode.
    #[serde(default)]
    pub mode: SoundboardPlayMode,
    /// Trim start offset in milliseconds.
    #[serde(default)]
    pub trim_start_ms: u64,
    /// Optional trim end offset in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_end_ms: Option<u64>,
    /// Fade-in duration in milliseconds.
    #[serde(default)]
    pub fade_in_ms: u64,
    /// Stop fade-out duration in milliseconds.
    #[serde(default)]
    pub fade_out_ms: u64,
    /// Whether automatic LUFS normalization is applied.
    #[serde(default = "default_true")]
    pub normalize: bool,
    /// Manual per-pad gain offset in dB (`-24.0..=+12.0`).
    #[serde(default)]
    pub gain_db: f32,
    /// Whether this pad routes into `Norse Voice Mix` when the virtual source is active.
    #[serde(default = "default_true")]
    pub send_to_virtual_source: bool,
    /// If true, plays only to local headphones (`Monitor`), never to recording or virtual source.
    #[serde(default)]
    pub cue_only: bool,
    /// Source clip reference. A voice effect pad has none (an empty path).
    pub clip: SoundboardClipRef,
    /// Persisted loudness analysis and normalization plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<SoundboardLoudness>,
    /// Set for a "Voice effect" pad: it makes no sound and switches a voice effect on and off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_fx: Option<SoundboardVoiceFx>,
    /// True while this pad is actively playing. For a voice effect pad: its effect is on now
    /// (whoever switched it on).
    #[serde(default)]
    pub playing: bool,
    /// Plain-English reason this pad is currently unavailable (for example corrupt or missing clip).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Compact 128-point `(min, max)` waveform thumbnail across the un-trimmed clip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waveform: Vec<(f32, f32)>,
}

/// One soundboard bank (`bank.toml`, up to 8 banks).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardBank {
    /// Safe lowercase identifier.
    pub id: String,
    /// Display name shown in bank tabs.
    pub name: String,
    /// 0-based bank index (`0..8`).
    pub index: u8,
    /// Pads belonging to this bank.
    #[serde(default)]
    pub pads: Vec<SoundboardPad>,
}

/// One currently active soundboard pad voice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardActivePad {
    /// Bank id owning this pad.
    pub bank_id: String,
    /// Pad id.
    pub pad_id: String,
    /// Display label.
    pub label: String,
    /// True when playing in private `Cue only` monitor mode.
    #[serde(default)]
    pub cue_only: bool,
    /// Current playback position in milliseconds.
    #[serde(default)]
    pub position_ms: u64,
    /// Total trimmed clip duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Remaining playback duration in milliseconds, if finite and known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_ms: Option<u64>,
    /// Who triggered this voice (`you` or `assistant`).
    #[serde(default)]
    pub by: StudioCaller,
}

/// Live snapshot of the soundboard mixer bus, lease, and RustGuard availability.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundboardStatus {
    /// Master soundboard bus fader in dB.
    pub gain_db: f32,
    /// Master soundboard bus mute flag.
    pub mute: bool,
    /// Background ducking flag on the soundboard bus.
    pub duck: bool,
    /// Global `Cue only` mode (routes soundboard only to local headphones).
    pub cue_only: bool,
    /// Whether soundboard output is enabled for the `Norse Voice Mix` virtual source.
    pub send_to_virtual_source: bool,
    /// True while the `Norse Voice Mix` virtual source is active (D17.7, false by default).
    pub virtual_source_active: bool,
    /// D17.33 toggle: `"Allow the assistant to trigger soundboard clips"` (**false by default**).
    pub allow_agent_soundboard: bool,
    /// True while the Soundboard tab or popped-out `Voice Soundboard` window is open.
    pub surface_open: bool,
    /// True while the playback-only audio engine lease is held by the soundboard.
    pub lease_active: bool,
    /// True when RustGuard `audio.soundboard` allows playback.
    pub available: bool,
    /// Plain-English reason `audio.soundboard` is disabled, when `available` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Currently selected bank id, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_bank_id: Option<String>,
    /// Currently playing pad voices.
    pub active_pads: Vec<SoundboardActivePad>,
    /// True while an open recording take has `Soundboard.wav` active (D17.33).
    pub recording_soundboard: bool,
}

// ----- Library, folder import and bank folders (W2-C) -----

/// Info about a clip that the person (or the assistant) can fill in: where it came from and on
/// what terms. Empty fields are unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardClipInfo {
    /// License, for example `CC0` or `CC BY 4.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Link to where the sound came from (`http` or `https`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Lowercase tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// A change to [`SoundboardClipInfo`]. A field that is `None` is left alone; empty text (or an
/// empty tag list) clears the field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardClipInfoPatch {
    /// New license.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// New author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// New source link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// New tag list (replaces the old one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// A pad that uses a library clip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardLibraryUse {
    /// Bank id.
    pub bank_id: String,
    /// Pad id.
    pub pad_id: String,
    /// Pad label.
    pub label: String,
}

/// One clip in the library index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardLibraryClip {
    /// Lowercase SHA-256 of the file. This is the key for `SoundboardSetClipInfo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Clip file name in the clips folder (copied) or the linked file path.
    pub file: String,
    /// Copied or linked.
    #[serde(default)]
    pub storage: SoundboardClipStorage,
    /// A name to show.
    pub title: String,
    /// Clip duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// License, author, source and tags.
    #[serde(default)]
    pub info: SoundboardClipInfo,
    /// Pads that use the clip. Empty for a file no pad uses.
    #[serde(default)]
    pub used_by: Vec<SoundboardLibraryUse>,
    /// False when the clip file is missing.
    #[serde(default)]
    pub present: bool,
}

/// Why a file was not added by an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoundboardSkipReason {
    /// The same sound (same SHA-256) was already earlier in this import.
    Duplicate,
    /// The same sound is already on a pad.
    AlreadyOnBoard,
    /// No free pad: the bank is full and no new bank was allowed or possible.
    NoRoom,
    /// The file is too large (or the import's total size limit was reached).
    TooLarge,
    /// The file could not be read or decoded as audio.
    Unreadable,
    /// A checksum in the bank folder did not match the file.
    ChecksumMismatch,
}

/// One file or pad that an import left out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardImportSkip {
    /// The file path inside the imported folder (never an absolute path), or a pad label.
    pub name: String,
    /// Why it was left out.
    pub reason: SoundboardSkipReason,
    /// More detail in plain English (decoder message, limit), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A pad an import added.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardImportedPad {
    /// Bank id.
    pub bank_id: String,
    /// Pad id.
    pub pad_id: String,
    /// Pad label.
    pub label: String,
    /// Grid slot.
    pub slot: u8,
}

/// The result of importing a folder or a bank folder: "x of y added" and why the rest were not.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardImportReport {
    /// Audio files found (up to the file limit) or pads in the bank folder.
    pub found: u32,
    /// Pads added.
    pub added: u32,
    /// Audio files found beyond the file limit (not looked at).
    #[serde(default)]
    pub over_limit: u32,
    /// Files in the folder that were not audio.
    #[serde(default)]
    pub ignored_non_audio: u32,
    /// Files and pads left out, with the reason.
    #[serde(default)]
    pub skipped: Vec<SoundboardImportSkip>,
    /// The pads that were added.
    #[serde(default)]
    pub added_pads: Vec<SoundboardImportedPad>,
    /// Ids of banks that got new pads.
    #[serde(default)]
    pub banks_touched: Vec<String>,
    /// Ids of banks the import created.
    #[serde(default)]
    pub banks_created: Vec<String>,
    /// Labels of the pads that send to the Norse Voice Mix source after a bank import the person
    /// made themselves (the bank's own choice, kept as it was). Empty for other imports and for
    /// banks the assistant imported (those never send to the source).
    #[serde(default)]
    pub routed_to_virtual_source: Vec<String>,
}

/// What an export of a bank folder wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardBankExport {
    /// The exported bank id.
    pub bank_id: String,
    /// Folder written (`bank.toml` and `clips/`).
    pub folder: PathBuf,
    /// Pads written.
    pub pads: u32,
    /// Sound files written.
    pub clips: u32,
    /// Pads left out, with the reason.
    #[serde(default)]
    pub skipped: Vec<String>,
}

/// The credit text for the sounds on a board.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardCreditsInfo {
    /// Text for a video description. Empty when no sound needs credit.
    pub text: String,
    /// Sounds that need credit (CC BY and similar) and are in the text.
    pub credited: u32,
    /// Sounds whose license needs no credit (for example CC0).
    pub no_credit_needed: u32,
    /// Sounds with no license info.
    pub unknown_license: u32,
}

// ----- Generate a sound (D17.44) -----

/// The controls of a sound recipe. A field left out takes the recipe's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SoundboardSynthParams {
    /// Length in milliseconds (each recipe has its own limits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_ms: Option<u32>,
    /// Pitch in semitones, -12 to 12 (0 is the recipe's own pitch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pitch: Option<f32>,
    /// Brightness in percent, 0 to 100 (50 is the recipe's own colour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<f32>,
}

/// A recipe of "Generate a sound…" and the limits of its controls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardRecipe {
    /// Stable id (`censor-beep`).
    pub id: String,
    /// Name to show; also the sound's title and the pad's label.
    pub name: String,
    /// One line about the sound.
    pub description: String,
    /// Default length in milliseconds.
    pub default_length_ms: u32,
    /// Shortest length in milliseconds.
    pub min_length_ms: u32,
    /// Longest length in milliseconds.
    pub max_length_ms: u32,
    /// Lowest pitch in semitones.
    pub min_pitch: f32,
    /// Highest pitch in semitones.
    pub max_pitch: f32,
    /// What the brightness control does for this recipe.
    pub brightness_does: String,
}

/// A generated sound that was stored in the clip library.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SoundboardGeneratedSound {
    /// Lowercase SHA-256 of the file (the key of the library).
    pub sha256: String,
    /// Name to show.
    pub title: String,
    /// Recipe id.
    pub recipe: String,
    /// The file name in the clips folder.
    pub file: String,
    /// Length in milliseconds.
    pub duration_ms: u64,
    /// The controls used (defaults filled in).
    pub params: SoundboardSynthParams,
    /// License, author and tags it got.
    #[serde(default)]
    pub info: SoundboardClipInfo,
}
