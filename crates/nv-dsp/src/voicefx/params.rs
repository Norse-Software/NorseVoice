//! The voice effect's parameters and their metadata (research 08, section 5.7).
//!
//! The ids follow the strip's form, `"voice-fx.<key>"`. The voice effect is not a stage of the
//! [`Chain`](crate::Chain), so it has its own [`FxParamInfo`] (with no [`StageId`](crate::StageId))
//! and its own [`FxUnit`] (semitones and bits are new).
//!
//! "Off" ends of a range: `ring-mix`, `comb-feedback`, `drive`, `squash`, `echo-mix` and
//! `space-mix` at 0; `low-cut` at 20 Hz, `high-cut` at 20 kHz, `bits` at 24 and `rate` at 48 kHz
//! or more.

use crate::Scale;
use serde::{Deserialize, Serialize};

/// The unit of a voice effect parameter, for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FxUnit {
    /// Musical semitones (12 to the octave).
    Semitones,
    Hz,
    Ms,
    Percent,
    Db,
    /// Bit depth.
    Bits,
}

impl FxUnit {
    /// What follows the number.
    pub fn symbol(self) -> &'static str {
        match self {
            FxUnit::Semitones => "st",
            FxUnit::Hz => "Hz",
            FxUnit::Ms => "ms",
            FxUnit::Percent => "%",
            FxUnit::Db => "dB",
            FxUnit::Bits => "bits",
        }
    }
}

/// One tunable value of the voice effect.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct FxParamInfo {
    /// `"voice-fx.<key>"`, stable.
    pub id: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    /// The group in the Advanced view: Pitch, Character, Tone, Space or Output.
    pub group: &'static str,
    pub unit: FxUnit,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub default: f32,
    pub scale: Scale,
    /// Values snap to `min + k * step`.
    pub stepped: bool,
}

impl FxParamInfo {
    /// The value clamped to the range (and snapped, when `stepped`). NaN gives the default.
    pub fn clamp(&self, value: f32) -> f32 {
        if !value.is_finite() {
            return self.default;
        }
        let v = value.clamp(self.min, self.max);
        if self.stepped && self.step > 0.0 {
            let k = ((v - self.min) / self.step).round();
            (self.min + k * self.step).clamp(self.min, self.max)
        } else {
            v
        }
    }
}

/// Every value of the voice effect, in physical units. `Copy`, so it can be sent to the audio
/// thread. [`VoiceFxParams::default`] changes nothing (but still has the effect's latency).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceFxParams {
    /// Pitch shift, −12 to +12 semitones.
    pub pitch_st: f32,
    /// Formant shift, −6 to +6 semitones (0 keeps the voice's own formants).
    pub formant_st: f32,
    /// Pulls the pitch towards the speaker's average: 0 natural, 100 a monotone.
    pub flatten_pct: f32,
    /// Ring modulator frequency.
    pub ring_hz: f32,
    /// Ring modulator amount (0 is off).
    pub ring_mix_pct: f32,
    /// Comb delay.
    pub comb_ms: f32,
    /// Comb feedback (0 is off).
    pub comb_feedback_pct: f32,
    /// High-pass corner (20 Hz is off).
    pub low_cut_hz: f32,
    /// Low-pass corner (20 kHz is off).
    pub high_cut_hz: f32,
    /// Low shelf at 150 Hz.
    pub bass_db: f32,
    /// Centre of the resonance bell.
    pub mid_hz: f32,
    /// Gain of the resonance bell.
    pub mid_db: f32,
    /// Compression (0 is off).
    pub squash_pct: f32,
    /// Saturation (0 is off).
    pub drive_pct: f32,
    /// Bit depth (24 is off).
    pub bits: f32,
    /// Sample-and-hold rate (48 kHz or more is off).
    pub rate_hz: f32,
    /// Echo delay.
    pub echo_ms: f32,
    /// Echo feedback.
    pub echo_feedback_pct: f32,
    /// Echo level (0 is off).
    pub echo_mix_pct: f32,
    /// Reverb size: decay 0.4 s at 0 % to 4 s at 100 %.
    pub space_size_pct: f32,
    /// Reverb pre-delay.
    pub space_predelay_ms: f32,
    /// Reverb level (0 is off).
    pub space_mix_pct: f32,
    /// Dry/wet: 0 is the dry voice (delayed like the wet one), 100 only the effect.
    pub mix_pct: f32,
    /// Output trim, also the effect's loudness match.
    pub output_db: f32,
}

impl Default for VoiceFxParams {
    fn default() -> Self {
        let mut p = Self {
            pitch_st: 0.0,
            formant_st: 0.0,
            flatten_pct: 0.0,
            ring_hz: 0.0,
            ring_mix_pct: 0.0,
            comb_ms: 0.0,
            comb_feedback_pct: 0.0,
            low_cut_hz: 0.0,
            high_cut_hz: 0.0,
            bass_db: 0.0,
            mid_hz: 0.0,
            mid_db: 0.0,
            squash_pct: 0.0,
            drive_pct: 0.0,
            bits: 0.0,
            rate_hz: 0.0,
            echo_ms: 0.0,
            echo_feedback_pct: 0.0,
            echo_mix_pct: 0.0,
            space_size_pct: 0.0,
            space_predelay_ms: 0.0,
            space_mix_pct: 0.0,
            mix_pct: 0.0,
            output_db: 0.0,
        };
        for i in FX_PARAMS {
            p.set_raw(i.key, i.default);
        }
        p
    }
}

#[allow(clippy::too_many_arguments)]
const fn p(
    key: &'static str,
    id: &'static str,
    label: &'static str,
    group: &'static str,
    unit: FxUnit,
    range: (f32, f32),
    step: f32,
    default: f32,
) -> FxParamInfo {
    FxParamInfo {
        id,
        key,
        label,
        group,
        unit,
        min: range.0,
        max: range.1,
        step,
        default,
        scale: Scale::Linear,
        stepped: false,
    }
}

const fn log(mut i: FxParamInfo) -> FxParamInfo {
    i.scale = Scale::Log;
    i
}

const fn stepped(mut i: FxParamInfo) -> FxParamInfo {
    i.stepped = true;
    i
}

use FxUnit as U;

/// Every voice effect parameter, in the order of the Advanced view.
#[rustfmt::skip]
pub const FX_PARAMS: &[FxParamInfo] = &[
    p("pitch", "voice-fx.pitch", "Pitch", "Pitch", U::Semitones, (-12.0, 12.0), 0.5, 0.0),
    p("formant", "voice-fx.formant", "Formant", "Pitch", U::Semitones, (-6.0, 6.0), 0.5, 0.0),
    p("flatten", "voice-fx.flatten", "Flatten", "Pitch", U::Percent, (0.0, 100.0), 1.0, 0.0),
    log(p("ring-freq", "voice-fx.ring-freq", "Ring frequency", "Character", U::Hz, (20.0, 1000.0), 1.0, 50.0)),
    p("ring-mix", "voice-fx.ring-mix", "Ring amount", "Character", U::Percent, (0.0, 100.0), 1.0, 0.0),
    p("comb-time", "voice-fx.comb-time", "Comb time", "Character", U::Ms, (1.0, 30.0), 0.1, 5.0),
    p("comb-feedback", "voice-fx.comb-feedback", "Comb feedback", "Character", U::Percent, (0.0, 90.0), 1.0, 0.0),
    p("drive", "voice-fx.drive", "Drive", "Character", U::Percent, (0.0, 100.0), 1.0, 0.0),
    stepped(p("bits", "voice-fx.bits", "Bits", "Character", U::Bits, (4.0, 24.0), 1.0, 24.0)),
    log(p("rate", "voice-fx.rate", "Sample rate", "Character", U::Hz, (2000.0, 48000.0), 100.0, 48000.0)),
    log(p("low-cut", "voice-fx.low-cut", "Low cut", "Tone", U::Hz, (20.0, 2000.0), 1.0, 20.0)),
    log(p("high-cut", "voice-fx.high-cut", "High cut", "Tone", U::Hz, (1000.0, 20000.0), 10.0, 20000.0)),
    p("bass", "voice-fx.bass", "Bass", "Tone", U::Db, (-12.0, 12.0), 0.5, 0.0),
    log(p("mid-freq", "voice-fx.mid-freq", "Resonance", "Tone", U::Hz, (200.0, 8000.0), 10.0, 1500.0)),
    p("mid-gain", "voice-fx.mid-gain", "Resonance gain", "Tone", U::Db, (-12.0, 12.0), 0.5, 0.0),
    p("squash", "voice-fx.squash", "Squash", "Tone", U::Percent, (0.0, 100.0), 1.0, 0.0),
    p("echo-time", "voice-fx.echo-time", "Echo time", "Space", U::Ms, (50.0, 2000.0), 10.0, 350.0),
    p("echo-feedback", "voice-fx.echo-feedback", "Echo feedback", "Space", U::Percent, (0.0, 90.0), 1.0, 35.0),
    p("echo-mix", "voice-fx.echo-mix", "Echo level", "Space", U::Percent, (0.0, 100.0), 1.0, 0.0),
    p("space-size", "voice-fx.space-size", "Room size", "Space", U::Percent, (0.0, 100.0), 1.0, 50.0),
    p("space-predelay", "voice-fx.space-predelay", "Pre-delay", "Space", U::Ms, (0.0, 200.0), 1.0, 20.0),
    p("space-mix", "voice-fx.space-mix", "Room level", "Space", U::Percent, (0.0, 100.0), 1.0, 0.0),
    p("mix", "voice-fx.mix", "Mix", "Output", U::Percent, (0.0, 100.0), 1.0, 100.0),
    p("output", "voice-fx.output", "Output", "Output", U::Db, (-24.0, 12.0), 0.5, 0.0),
];

/// The metadata of one voice effect parameter, by id (`"voice-fx.pitch"`) or key (`"pitch"`).
pub fn fx_param(id_or_key: &str) -> Option<&'static FxParamInfo> {
    FX_PARAMS
        .iter()
        .find(|i| i.id == id_or_key || i.key == id_or_key)
}

impl VoiceFxParams {
    fn slot(&mut self, key: &str) -> Option<&mut f32> {
        Some(match key {
            "pitch" => &mut self.pitch_st,
            "formant" => &mut self.formant_st,
            "flatten" => &mut self.flatten_pct,
            "ring-freq" => &mut self.ring_hz,
            "ring-mix" => &mut self.ring_mix_pct,
            "comb-time" => &mut self.comb_ms,
            "comb-feedback" => &mut self.comb_feedback_pct,
            "drive" => &mut self.drive_pct,
            "bits" => &mut self.bits,
            "rate" => &mut self.rate_hz,
            "low-cut" => &mut self.low_cut_hz,
            "high-cut" => &mut self.high_cut_hz,
            "bass" => &mut self.bass_db,
            "mid-freq" => &mut self.mid_hz,
            "mid-gain" => &mut self.mid_db,
            "squash" => &mut self.squash_pct,
            "echo-time" => &mut self.echo_ms,
            "echo-feedback" => &mut self.echo_feedback_pct,
            "echo-mix" => &mut self.echo_mix_pct,
            "space-size" => &mut self.space_size_pct,
            "space-predelay" => &mut self.space_predelay_ms,
            "space-mix" => &mut self.space_mix_pct,
            "mix" => &mut self.mix_pct,
            "output" => &mut self.output_db,
            _ => return None,
        })
    }

    fn set_raw(&mut self, key: &str, v: f32) {
        if let Some(s) = self.slot(key) {
            *s = v;
        }
    }

    /// A value by id or key.
    pub fn get(&self, id_or_key: &str) -> Option<f32> {
        let info = fx_param(id_or_key)?;
        let mut copy = *self;
        copy.slot(info.key).map(|v| *v)
    }

    /// Sets a value by id or key, clamped; returns what was stored. Never allocates.
    pub fn set(&mut self, id_or_key: &str, value: f32) -> Result<f32, crate::ParamError> {
        let info = fx_param(id_or_key).ok_or(crate::ParamError::UnknownParam)?;
        if !value.is_finite() {
            return Err(crate::ParamError::NotFinite);
        }
        let v = info.clamp(value);
        self.set_raw(info.key, v);
        Ok(v)
    }

    /// Clamps every value to its range; returns the ids that changed.
    pub fn clamp_all_report(&mut self) -> Vec<&'static str> {
        let mut changed = Vec::new();
        for i in FX_PARAMS {
            if let Some(s) = self.slot(i.key) {
                let c = i.clamp(*s);
                if c.to_bits() != s.to_bits() {
                    *s = c;
                    changed.push(i.id);
                }
            }
        }
        changed
    }

    /// Clamps every value to its range. Never allocates.
    pub fn clamp_all(&mut self) {
        for i in FX_PARAMS {
            if let Some(s) = self.slot(i.key) {
                *s = i.clamp(*s);
            }
        }
    }

    /// Whether the pitch shifter is needed (pitch, formant or flatten set).
    pub fn uses_pitch(&self) -> bool {
        self.pitch_st != 0.0 || self.formant_st != 0.0 || self.flatten_pct > 0.0
    }
}
