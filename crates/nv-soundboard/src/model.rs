//! Pure soundboard data model (`Bank`, `Pad`, `PlayMode`, `PadTint`, `ClipRef`,
//! `LoudnessMetadata`), `bank.toml` (`schema = 1`, `2` or `3`) serialization, and validation.

use crate::error::{Result, SoundboardError};
use crate::loudness::{DEFAULT_CEILING_DBTP, MAX_AUTO_GAIN_DB, MAX_TARGET_LUFS, MIN_TARGET_LUFS};
use nv_look::{Rgb, Tokens};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path};

/// Current `bank.toml` schema version.
///
/// Schema 2 adds the optional clip info (`license`, `author`, `source_url`, `tags`) to a clip.
/// Schema 3 adds the "Voice effect" pad kind (a `[pads.voice-fx]` table and no clip, D17.56).
/// Schema 1 and 2 files are still read unchanged (the missing fields are empty). A bank without
/// clip info or voice effect pads is written as `schema = 1`, so older builds keep reading it; a
/// bank with clip info is written as `schema = 2`, and a bank with a voice effect pad as
/// `schema = 3` (an older build refuses it instead of misreading a pad without a sound).
pub const BANK_SCHEMA: u32 = 3;

/// The second `bank.toml` schema version (clip info).
pub const BANK_SCHEMA_V2: u32 = 2;

/// The first `bank.toml` schema version (no clip info).
pub const BANK_SCHEMA_V1: u32 = 1;

/// Longest clip license text (an SPDX-like id or a short phrase such as `CC BY 4.0`).
pub const MAX_LICENSE_LEN: usize = 64;

/// Longest clip author text.
pub const MAX_AUTHOR_LEN: usize = 128;

/// Longest clip source link.
pub const MAX_SOURCE_URL_LEN: usize = 512;

/// Most tags on one clip.
pub const MAX_CLIP_TAGS: usize = 16;

/// Longest single tag (characters).
pub const MAX_TAG_LEN: usize = 32;

/// Maximum number of soundboard banks (`0..MAX_BANKS`).
pub const MAX_BANKS: usize = 8;

/// Maximum number of pads in a single bank.
pub const MAX_PADS_PER_BANK: usize = 16;

/// Maximum byte length for bank and pad identifiers.
pub const MAX_ID_LEN: usize = 64;

/// Maximum Unicode scalar value count for bank names and pad labels.
pub const MAX_NAME_LEN: usize = 64;

/// Maximum byte length for a clip path reference.
pub const MAX_CLIP_PATH_LEN: usize = 512;

/// Default pad fade-in duration in milliseconds (`07-soundboard.md` §3.3).
pub const DEFAULT_FADE_IN_MS: u64 = 5;

/// Default pad stop fade-out duration in milliseconds (`07-soundboard.md` §3.3).
pub const DEFAULT_FADE_OUT_MS: u64 = 150;

/// Maximum allowed fade-in or fade-out duration in milliseconds.
pub const MAX_FADE_MS: u64 = 10_000;

/// Minimum manual per-pad gain offset in dB (`07-soundboard.md` §7.3).
pub const MIN_MANUAL_GAIN_DB: f32 = -24.0;

/// Maximum manual per-pad gain offset in dB (`07-soundboard.md` §7.3).
pub const MAX_MANUAL_GAIN_DB: f32 = 12.0;

fn default_true() -> bool {
    true
}

fn default_fade_in_ms() -> u64 {
    DEFAULT_FADE_IN_MS
}

fn default_fade_out_ms() -> u64 {
    DEFAULT_FADE_OUT_MS
}

/// Semantic color token from the Norse palette (`nv-look`), avoiding arbitrary off-palette colors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PadTint {
    /// Default raised card surface (`Tokens::raised`).
    #[default]
    Neutral,
    /// Primary theme accent (`Tokens::accent`).
    Accent,
    /// Positive / confirmation semantic tint (`Tokens::success`).
    Success,
    /// Caution semantic tint (`Tokens::warning`).
    Warning,
    /// Urgent / censor / stop semantic tint (`Tokens::danger`).
    Danger,
    /// Subdued secondary tint (`Tokens::text_dim`).
    Muted,
}

impl PadTint {
    /// All semantic tint variants in display order.
    pub const ALL: [Self; 6] = [
        Self::Neutral,
        Self::Accent,
        Self::Success,
        Self::Warning,
        Self::Danger,
        Self::Muted,
    ];

    /// Stable kebab-case identifier.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Accent => "accent",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Danger => "danger",
            Self::Muted => "muted",
        }
    }

    /// Resolves this semantic token against a Norse palette [`Tokens`] pack.
    pub const fn resolve_rgb(self, tokens: &Tokens) -> Rgb {
        match self {
            Self::Neutral => tokens.raised,
            Self::Accent => tokens.accent,
            Self::Success => tokens.success,
            Self::Warning => tokens.warning,
            Self::Danger => tokens.danger,
            Self::Muted => tokens.text_dim,
        }
    }
}

/// How triggering a pad behaves (`07-soundboard.md` §1.1 & §1.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlayMode {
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

impl PlayMode {
    /// All supported play modes.
    pub const ALL: [Self; 4] = [Self::OneShot, Self::Toggle, Self::Hold, Self::Loop];

    /// Stable kebab-case identifier.
    pub const fn id(self) -> &'static str {
        match self {
            Self::OneShot => "one-shot",
            Self::Toggle => "toggle",
            Self::Hold => "hold",
            Self::Loop => "loop",
        }
    }
}

/// Whether the pad's audio file is copied into the soundboard clips folder or linked externally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipStorage {
    /// Copied into `$XDG_DATA_HOME/norse-voice/soundboard/clips/` (default, safe against Moves).
    #[default]
    Copied,
    /// Linked to an external audio file without copying.
    Linked,
}

/// Reference to a soundboard audio clip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ClipRef {
    /// Relative path inside the soundboard clips directory (when [`ClipStorage::Copied`])
    /// or file path (when [`ClipStorage::Linked`]).
    pub path: String,
    /// Whether the file was copied into XDG data storage or linked.
    #[serde(default)]
    pub storage: ClipStorage,
    /// Original filename (basename only) captured at import time, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    /// Lowercase SHA-256 hex digest of the source audio file, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Un-trimmed source clip duration in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// License of the sound (for example `CC0`, `CC BY 4.0`), if known (`schema = 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Author of the sound, if known (`schema = 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Link to where the sound came from (`http` or `https`), if known (`schema = 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Lowercase tags for searching the library (`schema = 2`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Trims `raw`; empty text becomes `None`. Rejects control characters and text over `max` chars.
pub fn clean_info_text(what: &'static str, raw: &str, max: usize) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(info_error(what, "control characters are not allowed"));
    }
    if trimmed.chars().count() > max {
        return Err(info_error(what, "is too long"));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Cleans a source link: empty becomes `None`; otherwise it must be an `http://` or `https://`
/// link without spaces.
pub fn clean_source_url(raw: &str) -> Result<Option<String>> {
    let Some(url) = clean_info_text("source_url", raw, MAX_SOURCE_URL_LEN)? else {
        return Ok(None);
    };
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(info_error(
            "source_url",
            "must start with http:// or https://",
        ));
    }
    if url.chars().any(char::is_whitespace) {
        return Err(info_error("source_url", "must not contain spaces"));
    }
    Ok(Some(url))
}

/// Cleans a tag list: trims, lowercases, drops empty and repeated tags, and keeps the order.
pub fn clean_tags<S: AsRef<str>>(raw: &[S]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for tag in raw {
        let tag = tag.as_ref().trim().to_lowercase();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().any(char::is_control) {
            return Err(info_error("tags", "control characters are not allowed"));
        }
        if tag.chars().count() > MAX_TAG_LEN {
            return Err(info_error("tags", "a tag is too long"));
        }
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    if out.len() > MAX_CLIP_TAGS {
        return Err(info_error("tags", "has too many tags"));
    }
    Ok(out)
}

fn info_error(what: &'static str, reason: &'static str) -> SoundboardError {
    SoundboardError::InvalidClipInfo { what, reason }
}

impl ClipRef {
    /// The empty reference of a pad that has no sound (a "Voice effect" pad).
    pub fn none() -> Self {
        Self::copied("")
    }

    /// True for [`ClipRef::none`].
    pub fn is_none(&self) -> bool {
        *self == Self::none()
    }

    /// True when the clip has a license, author, source link, or tags (needs `schema = 2`).
    pub fn has_info(&self) -> bool {
        self.license.is_some()
            || self.author.is_some()
            || self.source_url.is_some()
            || !self.tags.is_empty()
    }

    /// Creates a copied relative clip reference (for example `"clips/intro.wav"`).
    pub fn copied(relative_path: impl Into<String>) -> Self {
        Self {
            path: relative_path.into(),
            storage: ClipStorage::Copied,
            original_name: None,
            sha256: None,
            duration_ms: None,
            license: None,
            author: None,
            source_url: None,
            tags: Vec::new(),
        }
    }

    /// Creates a linked clip reference.
    pub fn linked(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            storage: ClipStorage::Linked,
            original_name: None,
            sha256: None,
            duration_ms: None,
            license: None,
            author: None,
            source_url: None,
            tags: Vec::new(),
        }
    }

    /// Validates that the clip path and metadata cannot traverse directories or contain unsafe chars.
    pub fn validate(&self, pad_id: &str) -> Result<()> {
        validate_clip_path(pad_id, &self.path, self.storage)?;
        if let Some(name) = &self.original_name {
            validate_safe_filename(pad_id, name)?;
        }
        if let Some(hex) = &self.sha256
            && (hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        {
            return Err(SoundboardError::InvalidClipRef {
                pad_id: pad_id.to_owned(),
                path: self.path.clone(),
                reason: "sha256 must be 64 lowercase hexadecimal characters",
            });
        }
        if self.duration_ms == Some(0) {
            return Err(SoundboardError::InvalidClipRef {
                pad_id: pad_id.to_owned(),
                path: self.path.clone(),
                reason: "clip duration_ms must be > 0 when specified",
            });
        }
        if let Some(v) = &self.license {
            clean_info_text("license", v, MAX_LICENSE_LEN)?;
        }
        if let Some(v) = &self.author {
            clean_info_text("author", v, MAX_AUTHOR_LEN)?;
        }
        if let Some(v) = &self.source_url {
            clean_source_url(v)?;
        }
        clean_tags(&self.tags)?;
        Ok(())
    }
}

/// Which measurement metric drove the automatic normalization gain calculation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoudnessBasis {
    /// Gated EBU R128 integrated loudness (`duration >= 1000 ms` and finite).
    Integrated,
    /// Max 400 ms momentary loudness (short stingers `< 1000 ms` or non-finite integrated).
    Momentary,
    /// RMS fallback for ultra-short impulses where momentary energy was non-finite.
    RmsFallback,
    /// Pure digital silence (no gain change applied).
    Silence,
}

/// Measured loudness and planned normalization gain persisted in `bank.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct LoudnessMetadata {
    /// Analyzed (trimmed) clip duration in milliseconds.
    pub duration_ms: u64,
    /// Gated EBU R128 integrated loudness in LUFS, or `None` if unavailable/silence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_lufs: Option<f64>,
    /// Maximum 400 ms momentary loudness in LUFS, or `None` if silence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_momentary_lufs: Option<f64>,
    /// 4x-oversampled true peak in dBTP, or `None` if silence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_dbtp: Option<f64>,
    /// Metric selected for normalization (`Integrated`, `Momentary`, `RmsFallback`, or `Silence`).
    pub basis: LoudnessBasis,
    /// Target loudness in LUFS (default `-18.0`).
    pub target_lufs: f64,
    /// Hard true-peak ceiling in dBTP (default `-1.0`).
    pub ceiling_dbtp: f64,
    /// Computed auto-normalization gain in dB (capped by `+12.0` dB and `ceiling_dbtp`).
    pub computed_gain_db: f64,
    /// Whether the `+12.0 dB` positive gain cap limited `computed_gain_db`.
    #[serde(default)]
    pub gain_capped: bool,
    /// Whether the true-peak ceiling limited `computed_gain_db`.
    #[serde(default)]
    pub ceiling_limited: bool,
}

impl LoudnessMetadata {
    /// Validates that persisted loudness fields are finite and respect safety ceilings.
    pub fn validate(&self, pad_id: &str) -> Result<()> {
        if let Some(v) = self.integrated_lufs
            && !v.is_finite()
        {
            return Err(SoundboardError::InvalidGain {
                pad_id: pad_id.to_owned(),
                field: "loudness.integrated_lufs",
                value_db: v,
                reason: "must be finite",
            });
        }
        if let Some(v) = self.max_momentary_lufs
            && !v.is_finite()
        {
            return Err(SoundboardError::InvalidGain {
                pad_id: pad_id.to_owned(),
                field: "loudness.max_momentary_lufs",
                value_db: v,
                reason: "must be finite",
            });
        }
        if !self.target_lufs.is_finite()
            || !(MIN_TARGET_LUFS..=MAX_TARGET_LUFS).contains(&self.target_lufs)
        {
            return Err(SoundboardError::InvalidGain {
                pad_id: pad_id.to_owned(),
                field: "loudness.target_lufs",
                value_db: self.target_lufs,
                reason: "must be finite and within -30.0..=-12.0 LUFS",
            });
        }
        if !self.ceiling_dbtp.is_finite() || !(-12.0..=0.0).contains(&self.ceiling_dbtp) {
            return Err(SoundboardError::InvalidGain {
                pad_id: pad_id.to_owned(),
                field: "loudness.ceiling_dbtp",
                value_db: self.ceiling_dbtp,
                reason: "must be finite and within -12.0..=0.0 dBTP",
            });
        }
        if !self.computed_gain_db.is_finite() || self.computed_gain_db > MAX_AUTO_GAIN_DB + 1e-6 {
            return Err(SoundboardError::InvalidGain {
                pad_id: pad_id.to_owned(),
                field: "loudness.computed_gain_db",
                value_db: self.computed_gain_db,
                reason: "must be finite and <= +12.0 dB",
            });
        }
        if let Some(tp) = self.true_peak_dbtp {
            if !tp.is_finite() {
                return Err(SoundboardError::InvalidGain {
                    pad_id: pad_id.to_owned(),
                    field: "loudness.true_peak_dbtp",
                    value_db: tp,
                    reason: "must be finite",
                });
            }
            if tp + self.computed_gain_db > self.ceiling_dbtp.max(DEFAULT_CEILING_DBTP) + 1e-4 {
                return Err(SoundboardError::InvalidGain {
                    pad_id: pad_id.to_owned(),
                    field: "loudness.computed_gain_db",
                    value_db: self.computed_gain_db,
                    reason: "projected true peak exceeds ceiling_dbtp",
                });
            }
        }
        Ok(())
    }
}

/// Longest voice effect id on a pad (a ready-made id or a saved effect's id).
pub const MAX_VOICE_FX_ID_LEN: usize = 64;

/// Longest mixer channel id on a voice effect pad.
pub const MAX_VOICE_FX_CHANNEL_LEN: usize = 128;

fn default_voice_fx_amount() -> f32 {
    50.0
}

/// What a "Voice effect" pad does (D17.56, VX8): it switches a voice effect on and off and makes
/// no sound. The mode is the pad's [`Pad::mode`], which must be [`PlayMode::Toggle`] (press to
/// switch on, press again to switch off) or [`PlayMode::Hold`] (on while pressed, then what was
/// there before is put back).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct VoiceFxPad {
    /// A ready-made effect id (`"robot"`) or a saved effect's id. Never `"custom"` or `"off"`.
    pub effect: String,
    /// The effect's one slider, 0 to 100 (50 is the effect's own setting).
    #[serde(default = "default_voice_fx_amount")]
    pub amount: f32,
    /// One mixer channel id, or `None` for every channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

impl VoiceFxPad {
    /// A pad for `effect` at the effect's own setting on every channel.
    pub fn new(effect: impl Into<String>) -> Self {
        Self {
            effect: effect.into(),
            amount: default_voice_fx_amount(),
            channel: None,
        }
    }

    /// Validates the effect id, the amount and the channel id.
    pub fn validate(&self, pad_id: &str) -> Result<()> {
        let bad = |reason: &'static str| SoundboardError::InvalidVoiceFx {
            pad_id: pad_id.to_owned(),
            reason,
        };
        let id = self.effect.as_bytes();
        if id.is_empty() || id.len() > MAX_VOICE_FX_ID_LEN {
            return Err(bad("the effect id must be 1 to 64 characters"));
        }
        if !id
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
        {
            return Err(bad(
                "the effect id may only have lowercase letters, digits, - and _",
            ));
        }
        if self.effect == "custom" || self.effect == "off" {
            return Err(bad(
                "choose a ready-made or a saved effect, not custom or off",
            ));
        }
        if !self.amount.is_finite() || !(0.0..=100.0).contains(&self.amount) {
            return Err(bad("the amount must be 0 to 100"));
        }
        if let Some(c) = &self.channel
            && (c.is_empty()
                || c.len() > MAX_VOICE_FX_CHANNEL_LEN
                || c.chars().any(char::is_control))
        {
            return Err(bad("the channel id must be 1 to 128 characters"));
        }
        Ok(())
    }
}

/// One soundboard pad in a bank.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Pad {
    /// Safe lowercase identifier (`[a-z0-9][a-z0-9_-]*`, 1..=64 bytes).
    pub id: String,
    /// Human-readable label shown on the pad tile.
    pub label: String,
    /// Optional 0-based grid slot (`0..MAX_PADS_PER_BANK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<u8>,
    /// Optional semantic color token from the Norse palette (`nv-look`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<PadTint>,
    /// Trigger / playback mode.
    #[serde(default)]
    pub mode: PlayMode,
    /// Trim start offset in milliseconds.
    #[serde(default)]
    pub trim_start_ms: u64,
    /// Optional trim end offset in milliseconds (must be `> trim_start_ms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_end_ms: Option<u64>,
    /// Fade-in duration in milliseconds (`0..=MAX_FADE_MS`).
    #[serde(default = "default_fade_in_ms")]
    pub fade_in_ms: u64,
    /// Stop fade-out duration in milliseconds (`0..=MAX_FADE_MS`).
    #[serde(default = "default_fade_out_ms")]
    pub fade_out_ms: u64,
    /// Whether automatic LUFS normalization is applied.
    #[serde(default = "default_true")]
    pub normalize: bool,
    /// Manual per-pad gain offset in dB (`-24.0..=+12.0`).
    #[serde(default)]
    pub gain_db: f32,
    /// Whether this pad routes into the optional `Norse Voice Mix` virtual source (D17.33).
    #[serde(default = "default_true")]
    pub send_to_virtual_source: bool,
    /// If true, plays only to local headphones (`Monitor`), never to recording or virtual source.
    #[serde(default)]
    pub cue_only: bool,
    /// Source clip reference. A voice effect pad (`voice_fx` is set) has none: the path is empty
    /// and nothing is written to the file.
    #[serde(default = "ClipRef::none", skip_serializing_if = "ClipRef::is_none")]
    pub clip: ClipRef,
    /// Persisted loudness analysis and normalization plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness: Option<LoudnessMetadata>,
    /// Set for a "Voice effect" pad (`schema = 3`): it makes no sound and has no clip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_fx: Option<VoiceFxPad>,
}

impl Pad {
    /// A "Voice effect" pad (D17.56, VX8) in [`PlayMode::Toggle`] or [`PlayMode::Hold`].
    pub fn new_voice_fx(
        id: impl Into<String>,
        label: impl Into<String>,
        voice_fx: VoiceFxPad,
        mode: PlayMode,
    ) -> Self {
        let mut pad = Self::new(id, label, ClipRef::none());
        pad.mode = mode;
        pad.voice_fx = Some(voice_fx);
        pad
    }

    /// True for a "Voice effect" pad: it has no sound.
    pub fn is_voice_fx(&self) -> bool {
        self.voice_fx.is_some()
    }

    /// Creates a pad with sensible defaults (`OneShot`, 5 ms fade-in, 150 ms fade-out,
    /// normalization enabled, virtual source routing enabled, cue-only disabled).
    pub fn new(id: impl Into<String>, label: impl Into<String>, clip: ClipRef) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            slot: None,
            tint: None,
            mode: PlayMode::OneShot,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: DEFAULT_FADE_IN_MS,
            fade_out_ms: DEFAULT_FADE_OUT_MS,
            normalize: true,
            gain_db: 0.0,
            send_to_virtual_source: true,
            cue_only: false,
            clip,
            loudness: None,
            voice_fx: None,
        }
    }

    /// Returns the semantic tint for UI rendering (defaulting to [`PadTint::Neutral`]).
    pub fn effective_tint(&self) -> PadTint {
        self.tint.unwrap_or(PadTint::Neutral)
    }

    /// Effective gain in dB combining automatic normalization (if enabled and analyzed) and manual `gain_db`.
    pub fn effective_gain_db(&self) -> f32 {
        let auto_db = if self.normalize {
            self.loudness
                .as_ref()
                .map_or(0.0, |l| l.computed_gain_db as f32)
        } else {
            0.0
        };
        auto_db + self.gain_db
    }

    /// Effective linear gain multiplier (`10^(effective_gain_db / 20)`).
    pub fn effective_linear_gain(&self) -> f32 {
        10f32.powf(self.effective_gain_db() / 20.0)
    }

    /// Validates all pad invariants (ID, label, slot, clip, trim, fades, gain, loudness).
    pub fn validate(&self) -> Result<()> {
        validate_id("pad", &self.id)?;
        validate_name("pad", &self.label)?;
        if let Some(slot) = self.slot
            && usize::from(slot) >= MAX_PADS_PER_BANK
        {
            return Err(SoundboardError::InvalidIndex {
                kind: "pad slot",
                index: usize::from(slot),
                max: MAX_PADS_PER_BANK,
            });
        }
        if let Some(fx) = &self.voice_fx {
            fx.validate(&self.id)?;
            if !self.clip.is_none() || self.loudness.is_some() {
                return Err(SoundboardError::InvalidVoiceFx {
                    pad_id: self.id.clone(),
                    reason: "a voice effect pad has no sound",
                });
            }
            if !matches!(self.mode, PlayMode::Toggle | PlayMode::Hold) {
                return Err(SoundboardError::InvalidVoiceFx {
                    pad_id: self.id.clone(),
                    reason: "the mode must be toggle or hold",
                });
            }
            if self.trim_start_ms != 0 || self.trim_end_ms.is_some() {
                return Err(SoundboardError::InvalidVoiceFx {
                    pad_id: self.id.clone(),
                    reason: "a voice effect pad has no trim",
                });
            }
            return Ok(());
        }
        self.clip.validate(&self.id)?;

        if let Some(end_ms) = self.trim_end_ms
            && self.trim_start_ms >= end_ms
        {
            return Err(SoundboardError::InvalidTrim {
                pad_id: self.id.clone(),
                start_ms: self.trim_start_ms,
                end_ms: Some(end_ms),
                duration_ms: self.clip.duration_ms,
                reason: "trim_start_ms must be strictly less than trim_end_ms",
            });
        }
        if let Some(duration_ms) = self.clip.duration_ms {
            if self.trim_start_ms >= duration_ms {
                return Err(SoundboardError::InvalidTrim {
                    pad_id: self.id.clone(),
                    start_ms: self.trim_start_ms,
                    end_ms: self.trim_end_ms,
                    duration_ms: Some(duration_ms),
                    reason: "trim_start_ms must be less than clip duration_ms",
                });
            }
            if let Some(end_ms) = self.trim_end_ms
                && end_ms > duration_ms
            {
                return Err(SoundboardError::InvalidTrim {
                    pad_id: self.id.clone(),
                    start_ms: self.trim_start_ms,
                    end_ms: Some(end_ms),
                    duration_ms: Some(duration_ms),
                    reason: "trim_end_ms exceeds clip duration_ms",
                });
            }
        }
        if self.fade_in_ms > MAX_FADE_MS {
            return Err(SoundboardError::InvalidFade {
                pad_id: self.id.clone(),
                field: "fade_in_ms",
                value_ms: self.fade_in_ms,
                max_ms: MAX_FADE_MS,
            });
        }
        if self.fade_out_ms > MAX_FADE_MS {
            return Err(SoundboardError::InvalidFade {
                pad_id: self.id.clone(),
                field: "fade_out_ms",
                value_ms: self.fade_out_ms,
                max_ms: MAX_FADE_MS,
            });
        }
        if !self.gain_db.is_finite()
            || !(MIN_MANUAL_GAIN_DB..=MAX_MANUAL_GAIN_DB).contains(&self.gain_db)
        {
            return Err(SoundboardError::InvalidGain {
                pad_id: self.id.clone(),
                field: "gain_db",
                value_db: f64::from(self.gain_db),
                reason: "must be finite and within -24.0..=+12.0 dB",
            });
        }
        if let Some(loudness) = &self.loudness {
            loudness.validate(&self.id)?;
        }
        Ok(())
    }
}

/// A soundboard bank persisted as `bank.toml` (`schema = 1`, `2` or `3`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Bank {
    /// File schema version (`1`, `2` or `3`; a loaded older one is migrated to [`BANK_SCHEMA`] in memory).
    pub schema: u32,
    /// Safe lowercase identifier (`[a-z0-9][a-z0-9_-]*`, 1..=64 bytes).
    pub id: String,
    /// Display name shown in bank tabs.
    pub name: String,
    /// 0-based bank index (`0..MAX_BANKS`).
    pub index: u8,
    /// Pads belonging to this bank (up to [`MAX_PADS_PER_BANK`]).
    #[serde(default)]
    pub pads: Vec<Pad>,
}

impl Bank {
    /// Creates an empty validated bank shell (`schema = BANK_SCHEMA`).
    pub fn new(id: impl Into<String>, name: impl Into<String>, index: u8) -> Result<Self> {
        let bank = Self {
            schema: BANK_SCHEMA,
            id: id.into(),
            name: name.into(),
            index,
            pads: Vec::new(),
        };
        bank.validate()?;
        Ok(bank)
    }

    /// Creates an empty default bank at index `0` (`"default"`, `"Default"`).
    ///
    /// Per D17.33, the soundboard ships with an empty board (no bundled third-party sound packs).
    pub fn empty_default() -> Self {
        Self {
            schema: BANK_SCHEMA,
            id: "default".to_owned(),
            name: "Default".to_owned(),
            index: 0,
            pads: Vec::new(),
        }
    }

    /// Validates bank schema, metadata, pad limits, and uniqueness of pad IDs and slots.
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.schema, BANK_SCHEMA | BANK_SCHEMA_V2 | BANK_SCHEMA_V1) {
            return Err(SoundboardError::UnsupportedSchema {
                found: self.schema,
                expected: BANK_SCHEMA,
            });
        }
        validate_id("bank", &self.id)?;
        validate_name("bank", &self.name)?;
        if usize::from(self.index) >= MAX_BANKS {
            return Err(SoundboardError::InvalidIndex {
                kind: "bank",
                index: usize::from(self.index),
                max: MAX_BANKS,
            });
        }
        if self.pads.len() > MAX_PADS_PER_BANK {
            return Err(SoundboardError::TooManyPads {
                bank_id: self.id.clone(),
                count: self.pads.len(),
                max: MAX_PADS_PER_BANK,
            });
        }

        let mut seen_ids = HashSet::with_capacity(self.pads.len());
        let mut seen_slots = HashSet::with_capacity(self.pads.len());
        for pad in &self.pads {
            pad.validate()?;
            if !seen_ids.insert(pad.id.as_str()) {
                return Err(SoundboardError::DuplicatePadId {
                    bank_id: self.id.clone(),
                    pad_id: pad.id.clone(),
                });
            }
            if let Some(slot) = pad.slot
                && !seen_slots.insert(slot)
            {
                return Err(SoundboardError::DuplicatePadSlot {
                    bank_id: self.id.clone(),
                    slot,
                });
            }
        }
        Ok(())
    }

    /// True when any clip on the bank carries info that needs `schema = 2`.
    pub fn needs_schema_2(&self) -> bool {
        self.pads.iter().any(|p| p.clip.has_info())
    }

    /// True when the bank has a "Voice effect" pad, which needs `schema = 3`.
    pub fn needs_schema_3(&self) -> bool {
        self.pads.iter().any(Pad::is_voice_fx)
    }

    /// Validates and serializes this bank as pretty TOML. The file says `schema = 1` when no clip
    /// has info (older builds can still read it), `schema = 2` when one has, and `schema = 3`
    /// when a pad is a "Voice effect".
    pub fn to_toml(&self) -> Result<String> {
        self.validate()?;
        let on_disk = Bank {
            schema: if self.needs_schema_3() {
                BANK_SCHEMA
            } else if self.needs_schema_2() {
                BANK_SCHEMA_V2
            } else {
                BANK_SCHEMA_V1
            },
            ..self.clone()
        };
        toml::to_string_pretty(&on_disk).map_err(|e| SoundboardError::Parse(e.to_string()))
    }

    /// Parses and validates a `bank.toml` document.
    ///
    /// Checks `schema` before decoding fields so newer schemas report
    /// [`SoundboardError::UnsupportedSchema`]. A `schema = 1` file is read unchanged and migrated
    /// in memory to [`BANK_SCHEMA`] (its clips simply have no info).
    pub fn from_toml(text: &str) -> Result<Self> {
        let table: toml::Table =
            toml::from_str(text).map_err(|e| SoundboardError::Parse(e.message().to_owned()))?;
        match table.get("schema") {
            None => return Err(SoundboardError::Parse("missing `schema` field".to_owned())),
            Some(toml::Value::Integer(s))
                if *s == i64::from(BANK_SCHEMA)
                    || *s == i64::from(BANK_SCHEMA_V2)
                    || *s == i64::from(BANK_SCHEMA_V1) => {}
            Some(toml::Value::Integer(s)) => {
                return Err(SoundboardError::UnsupportedSchema {
                    found: u32::try_from(*s).unwrap_or(u32::MAX),
                    expected: BANK_SCHEMA,
                });
            }
            Some(_) => {
                return Err(SoundboardError::Parse(
                    "`schema` must be an integer".to_owned(),
                ));
            }
        }
        let found = table
            .get("schema")
            .and_then(toml::Value::as_integer)
            .unwrap_or(0);
        let mut bank: Bank = table
            .try_into()
            .map_err(|e: toml::de::Error| SoundboardError::Parse(e.message().to_owned()))?;
        if found < i64::from(BANK_SCHEMA) && bank.needs_schema_3() {
            return Err(SoundboardError::Parse(
                "a voice effect pad needs `schema = 3`".to_owned(),
            ));
        }
        bank.schema = BANK_SCHEMA;
        bank.validate()?;
        Ok(bank)
    }
}

/// Validates a collection of banks together (`<= MAX_BANKS`, unique IDs, unique indices).
pub fn validate_bank_set(banks: &[Bank]) -> Result<()> {
    if banks.len() > MAX_BANKS {
        return Err(SoundboardError::TooManyBanks {
            count: banks.len(),
            max: MAX_BANKS,
        });
    }
    let mut ids = HashSet::with_capacity(banks.len());
    let mut indices = HashSet::with_capacity(banks.len());
    for bank in banks {
        bank.validate()?;
        if !ids.insert(bank.id.as_str()) {
            return Err(SoundboardError::DuplicateBankId(bank.id.clone()));
        }
        if !indices.insert(bank.index) {
            return Err(SoundboardError::DuplicateBankIndex(bank.index));
        }
    }
    Ok(())
}

/// Validates a safe lowercase identifier (`[a-z0-9][a-z0-9_-]*`, 1..=64 bytes).
pub fn validate_id(kind: &'static str, id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(SoundboardError::InvalidId {
            kind,
            id: id.to_owned(),
            reason: "must not be empty",
        });
    }
    if id.len() > MAX_ID_LEN {
        return Err(SoundboardError::InvalidId {
            kind,
            id: id.to_owned(),
            reason: "exceeds 64 bytes",
        });
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(SoundboardError::InvalidId {
            kind,
            id: id.to_owned(),
            reason: "must start with a-z or 0-9",
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(SoundboardError::InvalidId {
            kind,
            id: id.to_owned(),
            reason: "only a-z, 0-9, '-', and '_' are allowed",
        });
    }
    Ok(())
}

/// Sanitizes an arbitrary display name or filename stem into a valid lowercase ID.
pub fn sanitize_id(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            prev_dash = false;
            ch.to_ascii_lowercase()
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_dash {
            prev_dash = true;
            if ch == '_' { '_' } else { '-' }
        } else {
            continue;
        };
        if out.len() + 1 > MAX_ID_LEN {
            break;
        }
        out.push(mapped);
    }
    while out.ends_with('-') || out.ends_with('_') {
        out.pop();
    }
    if validate_id("id", &out).is_ok() {
        out
    } else if validate_id("id", fallback).is_ok() {
        fallback.to_owned()
    } else {
        "item".to_owned()
    }
}

/// Validates a display name or pad label (trimmed non-empty, `<= 64` chars, no control characters).
pub fn validate_name(kind: &'static str, name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(SoundboardError::InvalidName {
            kind,
            reason: "must not be empty",
        });
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(SoundboardError::InvalidName {
            kind,
            reason: "exceeds 64 characters",
        });
    }
    if name.chars().any(char::is_control) {
        return Err(SoundboardError::InvalidName {
            kind,
            reason: "control characters are not allowed",
        });
    }
    Ok(())
}

/// Validates a single basename (`original_name`), forbidding separators, traversal, and control chars.
pub fn validate_safe_filename(pad_id: &str, name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: name.to_owned(),
            reason: "filename must not be empty, '.', or '..'",
        });
    }
    if name.len() > 255 {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: name.to_owned(),
            reason: "filename exceeds 255 bytes",
        });
    }
    if name.contains('/') || name.contains('\\') || name.chars().any(char::is_control) {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: name.to_owned(),
            reason: "filename must not contain path separators or control characters",
        });
    }
    Ok(())
}

fn validate_clip_path(pad_id: &str, path: &str, storage: ClipStorage) -> Result<()> {
    if path.is_empty() || path.len() > MAX_CLIP_PATH_LEN {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: path.to_owned(),
            reason: "path must be 1..=512 bytes",
        });
    }
    if path.contains('\\') || path.chars().any(char::is_control) {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: path.to_owned(),
            reason: "backslashes and control characters are not allowed",
        });
    }
    let p = Path::new(path);
    let mut saw_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            Component::RootDir if storage == ClipStorage::Linked => {}
            Component::RootDir => {
                return Err(SoundboardError::InvalidClipRef {
                    pad_id: pad_id.to_owned(),
                    path: path.to_owned(),
                    reason: "copied clip path must be relative",
                });
            }
            Component::ParentDir | Component::CurDir | Component::Prefix(_) => {
                return Err(SoundboardError::InvalidClipRef {
                    pad_id: pad_id.to_owned(),
                    path: path.to_owned(),
                    reason: "path traversal ('.' / '..') and prefixes are not allowed",
                });
            }
        }
    }
    if !saw_normal {
        return Err(SoundboardError::InvalidClipRef {
            pad_id: pad_id.to_owned(),
            path: path.to_owned(),
            reason: "path must name a file",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_gain_combines_auto_and_manual_when_normalize_enabled() {
        let mut pad = Pad::new("beep", "Beep", ClipRef::copied("clips/beep.wav"));
        pad.gain_db = -3.0;
        pad.loudness = Some(LoudnessMetadata {
            duration_ms: 1_200,
            integrated_lufs: Some(-25.0),
            max_momentary_lufs: Some(-24.0),
            true_peak_dbtp: Some(-10.0),
            basis: LoudnessBasis::Integrated,
            target_lufs: -18.0,
            ceiling_dbtp: -1.0,
            computed_gain_db: 7.0,
            gain_capped: false,
            ceiling_limited: false,
        });
        assert!((pad.effective_gain_db() - 4.0).abs() < 1e-6);
        assert!((pad.effective_linear_gain() - 10f32.powf(4.0 / 20.0)).abs() < 1e-5);

        pad.normalize = false;
        assert!((pad.effective_gain_db() - (-3.0)).abs() < 1e-6);
    }

    #[test]
    fn loudness_metadata_rejects_ceiling_violation() {
        let meta = LoudnessMetadata {
            duration_ms: 500,
            integrated_lufs: None,
            max_momentary_lufs: Some(-30.0),
            true_peak_dbtp: Some(-2.0),
            basis: LoudnessBasis::Momentary,
            target_lufs: -18.0,
            ceiling_dbtp: -1.0,
            computed_gain_db: 5.0, // -2 + 5 = +3 dBTP > -1 dBTP!
            gain_capped: false,
            ceiling_limited: false,
        };
        assert!(matches!(
            meta.validate("pad-1"),
            Err(SoundboardError::InvalidGain { .. })
        ));
    }

    #[test]
    fn mode_and_tint_ids_match_kebab_case() {
        assert_eq!(
            PlayMode::ALL.map(PlayMode::id),
            ["one-shot", "toggle", "hold", "loop"]
        );
        assert_eq!(
            PadTint::ALL.map(PadTint::id),
            ["neutral", "accent", "success", "warning", "danger", "muted"]
        );
    }
}
