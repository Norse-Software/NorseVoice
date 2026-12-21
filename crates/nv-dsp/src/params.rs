//! Parameter metadata for the UI and MCP (research 05, 5.1 and 8.3; D17.18).
//!
//! Every tunable value of the strip and of the mix limiter has a [`ParamInfo`]: a stable id
//! (`"<stage>.<key>"`, for example `"voice-eq.presence"`), a label, a unit, min, max, step and
//! default. Switches (`*.enabled`, `compressor.auto-makeup`) are 0 or 1 with step 1; the
//! high-pass slope is 12 or 24 with step 12. Both kinds are `stepped`: a value snaps to the
//! nearest step. Other values are only clamped.
//!
//! * [`params`] lists a stage's parameters, [`all_params`] all of them, [`param_info`] finds one.
//! * [`ChainSettings::get`] and [`ChainSettings::set`] read and write by id; `set` clamps and
//!   returns the value it stored. [`MixSettings`] does the same for `mix-limiter.*`.
//! * The defaults are those of [`ChainSettings::default`] and [`MixSettings::default`] (every
//!   strip stage off with its own default parameters; the mix limiter on at −1 dBFS).
//!
//! The MCP server (phase S18) adds its own limit on how far one call may move a value; `step`
//! is the unit for that. None of this allocates, so `set` is fine on the audio thread.

use crate::{ChainSettings, HighPassSlope, MixSettings, StageId};
use serde::Serialize;

/// The unit of a parameter, for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unit {
    /// A gain or level difference.
    Db,
    /// A level relative to digital full scale.
    Dbfs,
    Hz,
    Ms,
    Percent,
    /// A compressor ratio, shown as "3.0:1".
    Ratio,
    /// The width of a bell band.
    Q,
    DbPerOctave,
    /// On (1) or off (0).
    Switch,
}

impl Unit {
    /// What follows the number ("dB", "Hz", ":1"); empty for Q and switches.
    pub fn symbol(self) -> &'static str {
        match self {
            Unit::Db => "dB",
            Unit::Dbfs => "dBFS",
            Unit::Hz => "Hz",
            Unit::Ms => "ms",
            Unit::Percent => "%",
            Unit::Ratio => ":1",
            Unit::Q | Unit::Switch => "",
            Unit::DbPerOctave => "dB/oct",
        }
    }
}

/// How a slider maps to the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scale {
    Linear,
    /// Frequencies: equal distances are equal ratios.
    Log,
}

/// One tunable parameter.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ParamInfo {
    /// `"<stage>.<key>"`, stable.
    pub id: &'static str,
    pub stage: StageId,
    /// The part after the stage name, for `mixer_set(channel, stage, key, value)`.
    pub key: &'static str,
    pub label: &'static str,
    pub unit: Unit,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub default: f32,
    pub scale: Scale,
    /// Values snap to `min + k * step` (switches and the slope).
    pub stepped: bool,
    /// Shown in the Simple view (the rest only in Advanced).
    pub simple: bool,
}

impl ParamInfo {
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

    /// Whether this is an on/off switch.
    pub fn is_switch(&self) -> bool {
        self.unit == Unit::Switch
    }
}

/// Why a parameter could not be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamError {
    /// No parameter has this id (here).
    UnknownParam,
    /// The value is NaN or infinite.
    NotFinite,
}

impl std::fmt::Display for ParamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParamError::UnknownParam => f.write_str("unknown parameter"),
            ParamError::NotFinite => f.write_str("the value must be a finite number"),
        }
    }
}

impl std::error::Error for ParamError {}

#[allow(clippy::too_many_arguments)]
const fn p(
    id: &'static str,
    stage: StageId,
    key: &'static str,
    label: &'static str,
    unit: Unit,
    min: f32,
    max: f32,
    step: f32,
    default: f32,
) -> ParamInfo {
    ParamInfo {
        id,
        stage,
        key,
        label,
        unit,
        min,
        max,
        step,
        default,
        scale: Scale::Linear,
        stepped: false,
        simple: false,
    }
}

const fn log(mut i: ParamInfo) -> ParamInfo {
    i.scale = Scale::Log;
    i
}

const fn simple(mut i: ParamInfo) -> ParamInfo {
    i.simple = true;
    i
}

const fn switch(
    id: &'static str,
    stage: StageId,
    key: &'static str,
    label: &'static str,
    default: bool,
) -> ParamInfo {
    let mut i = p(
        id,
        stage,
        key,
        label,
        Unit::Switch,
        0.0,
        1.0,
        1.0,
        if default { 1.0 } else { 0.0 },
    );
    i.stepped = true;
    i
}

const fn enabled(id: &'static str, stage: StageId) -> ParamInfo {
    simple(switch(id, stage, "enabled", "On", false))
}

use StageId as S;
use Unit as U;

const TRIM: &[ParamInfo] = &[simple(p(
    "trim.gain",
    S::Trim,
    "gain",
    "Trim",
    U::Db,
    -24.0,
    24.0,
    0.5,
    0.0,
))];

const HIGH_PASS: &[ParamInfo] = &[
    enabled("high-pass.enabled", S::HighPass),
    log(p(
        "high-pass.freq",
        S::HighPass,
        "freq",
        "Frequency",
        U::Hz,
        40.0,
        200.0,
        1.0,
        80.0,
    )),
    {
        let mut i = p(
            "high-pass.slope",
            S::HighPass,
            "slope",
            "Slope",
            U::DbPerOctave,
            12.0,
            24.0,
            12.0,
            12.0,
        );
        i.stepped = true;
        i
    },
];

const POP_GUARD: &[ParamInfo] = &[
    enabled("pop-guard.enabled", S::PopGuard),
    p(
        "pop-guard.threshold",
        S::PopGuard,
        "threshold",
        "Threshold",
        U::Dbfs,
        -50.0,
        -10.0,
        1.0,
        -30.0,
    ),
    p(
        "pop-guard.freq",
        S::PopGuard,
        "freq",
        "Frequency",
        U::Hz,
        150.0,
        250.0,
        1.0,
        200.0,
    ),
    p(
        "pop-guard.hold",
        S::PopGuard,
        "hold",
        "Hold",
        U::Ms,
        30.0,
        80.0,
        1.0,
        50.0,
    ),
];

const NOISE_REDUCTION: &[ParamInfo] = &[
    enabled("noise-reduction.enabled", S::NoiseReduction),
    simple(p(
        "noise-reduction.amount",
        S::NoiseReduction,
        "amount",
        "Noise reduction",
        U::Percent,
        0.0,
        100.0,
        5.0,
        50.0,
    )),
];

const GATE: &[ParamInfo] = &[
    enabled("gate.enabled", S::Gate),
    p(
        "gate.threshold",
        S::Gate,
        "threshold",
        "Threshold",
        U::Dbfs,
        -80.0,
        -20.0,
        1.0,
        -50.0,
    ),
    p(
        "gate.range",
        S::Gate,
        "range",
        "Range",
        U::Db,
        0.0,
        40.0,
        1.0,
        10.0,
    ),
    p(
        "gate.hold",
        S::Gate,
        "hold",
        "Hold",
        U::Ms,
        0.0,
        500.0,
        10.0,
        100.0,
    ),
    p(
        "gate.hysteresis",
        S::Gate,
        "hysteresis",
        "Hysteresis",
        U::Db,
        0.0,
        10.0,
        0.5,
        6.0,
    ),
    p(
        "gate.attack",
        S::Gate,
        "attack",
        "Attack",
        U::Ms,
        0.1,
        20.0,
        0.1,
        1.0,
    ),
    p(
        "gate.release",
        S::Gate,
        "release",
        "Release",
        U::Ms,
        10.0,
        1000.0,
        10.0,
        150.0,
    ),
];

const COMPRESSOR: &[ParamInfo] = &[
    enabled("compressor.enabled", S::Compressor),
    p(
        "compressor.ratio",
        S::Compressor,
        "ratio",
        "Ratio",
        U::Ratio,
        1.0,
        8.0,
        0.1,
        3.0,
    ),
    p(
        "compressor.threshold",
        S::Compressor,
        "threshold",
        "Threshold",
        U::Dbfs,
        -40.0,
        0.0,
        0.5,
        -20.0,
    ),
    p(
        "compressor.attack",
        S::Compressor,
        "attack",
        "Attack",
        U::Ms,
        1.0,
        50.0,
        0.5,
        10.0,
    ),
    p(
        "compressor.release",
        S::Compressor,
        "release",
        "Release",
        U::Ms,
        20.0,
        500.0,
        5.0,
        120.0,
    ),
    p(
        "compressor.knee",
        S::Compressor,
        "knee",
        "Knee",
        U::Db,
        0.0,
        12.0,
        0.5,
        6.0,
    ),
    switch(
        "compressor.auto-makeup",
        S::Compressor,
        "auto-makeup",
        "Auto makeup",
        true,
    ),
    p(
        "compressor.makeup",
        S::Compressor,
        "makeup",
        "Makeup",
        U::Db,
        0.0,
        24.0,
        0.5,
        0.0,
    ),
];

const DE_ESSER: &[ParamInfo] = &[
    enabled("de-esser.enabled", S::DeEsser),
    log(p(
        "de-esser.freq",
        S::DeEsser,
        "freq",
        "Frequency",
        U::Hz,
        4000.0,
        10_000.0,
        100.0,
        6500.0,
    )),
    p(
        "de-esser.threshold",
        S::DeEsser,
        "threshold",
        "Threshold",
        U::Db,
        -30.0,
        0.0,
        0.5,
        -12.0,
    ),
    p(
        "de-esser.max-reduction",
        S::DeEsser,
        "max-reduction",
        "Max reduction",
        U::Db,
        0.0,
        12.0,
        0.5,
        6.0,
    ),
    p(
        "de-esser.attack",
        S::DeEsser,
        "attack",
        "Attack",
        U::Ms,
        0.1,
        10.0,
        0.1,
        1.0,
    ),
    p(
        "de-esser.release",
        S::DeEsser,
        "release",
        "Release",
        U::Ms,
        10.0,
        200.0,
        5.0,
        60.0,
    ),
];

const VOICE_EQ: &[ParamInfo] = &[
    enabled("voice-eq.enabled", S::VoiceEq),
    simple(p(
        "voice-eq.warmth",
        S::VoiceEq,
        "warmth",
        "Warmth",
        U::Db,
        -6.0,
        6.0,
        0.5,
        0.0,
    )),
    log(p(
        "voice-eq.warmth-freq",
        S::VoiceEq,
        "warmth-freq",
        "Warmth frequency",
        U::Hz,
        100.0,
        300.0,
        1.0,
        180.0,
    )),
    simple(p(
        "voice-eq.mud-cut",
        S::VoiceEq,
        "mud-cut",
        "Mud cut",
        U::Db,
        -9.0,
        0.0,
        0.5,
        0.0,
    )),
    log(p(
        "voice-eq.mud-cut-freq",
        S::VoiceEq,
        "mud-cut-freq",
        "Mud cut frequency",
        U::Hz,
        200.0,
        600.0,
        1.0,
        350.0,
    )),
    p(
        "voice-eq.mud-cut-q",
        S::VoiceEq,
        "mud-cut-q",
        "Mud cut Q",
        U::Q,
        0.5,
        3.0,
        0.05,
        1.2,
    ),
    simple(p(
        "voice-eq.presence",
        S::VoiceEq,
        "presence",
        "Presence",
        U::Db,
        -6.0,
        6.0,
        0.5,
        0.0,
    )),
    log(p(
        "voice-eq.presence-freq",
        S::VoiceEq,
        "presence-freq",
        "Presence frequency",
        U::Hz,
        2000.0,
        6000.0,
        10.0,
        3500.0,
    )),
    p(
        "voice-eq.presence-q",
        S::VoiceEq,
        "presence-q",
        "Presence Q",
        U::Q,
        0.5,
        3.0,
        0.05,
        1.0,
    ),
    simple(p(
        "voice-eq.air",
        S::VoiceEq,
        "air",
        "Air",
        U::Db,
        -6.0,
        6.0,
        0.5,
        0.0,
    )),
    log(p(
        "voice-eq.air-freq",
        S::VoiceEq,
        "air-freq",
        "Air frequency",
        U::Hz,
        8000.0,
        14_000.0,
        100.0,
        11_000.0,
    )),
];

const BODY: &[ParamInfo] = &[
    enabled("body.enabled", S::Body),
    p(
        "body.amount",
        S::Body,
        "amount",
        "Amount",
        U::Percent,
        0.0,
        100.0,
        1.0,
        20.0,
    ),
    log(p(
        "body.freq",
        S::Body,
        "freq",
        "Frequency",
        U::Hz,
        60.0,
        160.0,
        1.0,
        100.0,
    )),
];

const SHINE: &[ParamInfo] = &[
    enabled("shine.enabled", S::Shine),
    p(
        "shine.amount",
        S::Shine,
        "amount",
        "Amount",
        U::Percent,
        0.0,
        100.0,
        1.0,
        20.0,
    ),
    log(p(
        "shine.freq",
        S::Shine,
        "freq",
        "Frequency",
        U::Hz,
        3000.0,
        12_000.0,
        100.0,
        6000.0,
    )),
];

const MIX_LIMITER: &[ParamInfo] = &[
    simple(switch(
        "mix-limiter.enabled",
        S::MixLimiter,
        "enabled",
        "On",
        true,
    )),
    p(
        "mix-limiter.ceiling",
        S::MixLimiter,
        "ceiling",
        "Ceiling",
        U::Dbfs,
        -6.0,
        -0.5,
        0.1,
        -1.0,
    ),
    p(
        "mix-limiter.release",
        S::MixLimiter,
        "release",
        "Release",
        U::Ms,
        10.0,
        500.0,
        5.0,
        50.0,
    ),
];

/// The parameters of one stage, in display order.
pub fn params(stage: StageId) -> &'static [ParamInfo] {
    match stage {
        S::Trim => TRIM,
        S::HighPass => HIGH_PASS,
        S::PopGuard => POP_GUARD,
        S::NoiseReduction => NOISE_REDUCTION,
        S::Gate => GATE,
        S::Compressor => COMPRESSOR,
        S::DeEsser => DE_ESSER,
        S::VoiceEq => VOICE_EQ,
        S::Body => BODY,
        S::Shine => SHINE,
        S::MixLimiter => MIX_LIMITER,
    }
}

/// Every parameter, stage by stage in processing order, the mix limiter last.
pub fn all_params() -> impl Iterator<Item = &'static ParamInfo> {
    StageId::ALL.into_iter().flat_map(|s| params(s).iter())
}

/// The parameter with this id.
pub fn param_info(id: &str) -> Option<&'static ParamInfo> {
    all_params().find(|p| p.id == id)
}

/// The parameter with this stage and key (`mixer_set(channel, "voice-eq", "presence", 1.5)`).
pub fn find_param(stage: StageId, key: &str) -> Option<&'static ParamInfo> {
    params(stage).iter().find(|p| p.key == key)
}

/// A mutable view of one stored value.
enum Field<'a> {
    F32(&'a mut f32),
    Bool(&'a mut bool),
    Slope(&'a mut HighPassSlope),
}

impl Field<'_> {
    fn get(&self) -> f32 {
        match self {
            Field::F32(v) => **v,
            Field::Bool(b) => {
                if **b {
                    1.0
                } else {
                    0.0
                }
            }
            Field::Slope(s) => f32::from(s.db_per_octave()),
        }
    }

    fn set(&mut self, v: f32) {
        match self {
            Field::F32(x) => **x = v,
            Field::Bool(b) => **b = v >= 0.5,
            Field::Slope(s) => **s = HighPassSlope::from_db_per_octave(f64::from(v)),
        }
    }
}

fn chain_field<'a>(s: &'a mut ChainSettings, id: &str) -> Option<Field<'a>> {
    use Field::{Bool, F32};
    Some(match id {
        "trim.gain" => F32(&mut s.trim_db),
        "high-pass.enabled" => Bool(&mut s.high_pass.enabled),
        "high-pass.freq" => F32(&mut s.high_pass.params.freq_hz),
        "high-pass.slope" => Field::Slope(&mut s.high_pass.params.slope),
        "pop-guard.enabled" => Bool(&mut s.pop_guard.enabled),
        "pop-guard.threshold" => F32(&mut s.pop_guard.params.threshold_db),
        "pop-guard.freq" => F32(&mut s.pop_guard.params.freq_hz),
        "pop-guard.hold" => F32(&mut s.pop_guard.params.hold_ms),
        "noise-reduction.enabled" => Bool(&mut s.noise_reduction.enabled),
        "noise-reduction.amount" => F32(&mut s.noise_reduction.params.amount_pct),
        "gate.enabled" => Bool(&mut s.gate.enabled),
        "gate.threshold" => F32(&mut s.gate.params.threshold_db),
        "gate.range" => F32(&mut s.gate.params.range_db),
        "gate.hold" => F32(&mut s.gate.params.hold_ms),
        "gate.hysteresis" => F32(&mut s.gate.params.hysteresis_db),
        "gate.attack" => F32(&mut s.gate.params.attack_ms),
        "gate.release" => F32(&mut s.gate.params.release_ms),
        "compressor.enabled" => Bool(&mut s.compressor.enabled),
        "compressor.ratio" => F32(&mut s.compressor.params.ratio),
        "compressor.threshold" => F32(&mut s.compressor.params.threshold_db),
        "compressor.attack" => F32(&mut s.compressor.params.attack_ms),
        "compressor.release" => F32(&mut s.compressor.params.release_ms),
        "compressor.knee" => F32(&mut s.compressor.params.knee_db),
        "compressor.auto-makeup" => Bool(&mut s.compressor.params.auto_makeup),
        "compressor.makeup" => F32(&mut s.compressor.params.makeup_db),
        "de-esser.enabled" => Bool(&mut s.de_esser.enabled),
        "de-esser.freq" => F32(&mut s.de_esser.params.freq_hz),
        "de-esser.threshold" => F32(&mut s.de_esser.params.threshold_db),
        "de-esser.max-reduction" => F32(&mut s.de_esser.params.max_reduction_db),
        "de-esser.attack" => F32(&mut s.de_esser.params.attack_ms),
        "de-esser.release" => F32(&mut s.de_esser.params.release_ms),
        "voice-eq.enabled" => Bool(&mut s.voice_eq.enabled),
        "voice-eq.warmth" => F32(&mut s.voice_eq.params.warmth_db),
        "voice-eq.warmth-freq" => F32(&mut s.voice_eq.params.warmth_hz),
        "voice-eq.mud-cut" => F32(&mut s.voice_eq.params.mud_cut_db),
        "voice-eq.mud-cut-freq" => F32(&mut s.voice_eq.params.mud_cut_hz),
        "voice-eq.mud-cut-q" => F32(&mut s.voice_eq.params.mud_cut_q),
        "voice-eq.presence" => F32(&mut s.voice_eq.params.presence_db),
        "voice-eq.presence-freq" => F32(&mut s.voice_eq.params.presence_hz),
        "voice-eq.presence-q" => F32(&mut s.voice_eq.params.presence_q),
        "voice-eq.air" => F32(&mut s.voice_eq.params.air_db),
        "voice-eq.air-freq" => F32(&mut s.voice_eq.params.air_hz),
        "body.enabled" => Bool(&mut s.body.enabled),
        "body.amount" => F32(&mut s.body.params.amount_pct),
        "body.freq" => F32(&mut s.body.params.freq_hz),
        "shine.enabled" => Bool(&mut s.shine.enabled),
        "shine.amount" => F32(&mut s.shine.params.amount_pct),
        "shine.freq" => F32(&mut s.shine.params.freq_hz),
        _ => return None,
    })
}

fn mix_field<'a>(s: &'a mut MixSettings, id: &str) -> Option<Field<'a>> {
    Some(match id {
        "mix-limiter.enabled" => Field::Bool(&mut s.limiter.enabled),
        "mix-limiter.ceiling" => Field::F32(&mut s.limiter.params.ceiling_db),
        "mix-limiter.release" => Field::F32(&mut s.limiter.params.release_ms),
        _ => return None,
    })
}

/// Shared by [`ChainSettings`] and [`MixSettings`]: set one value, clamped.
fn set_field(field: Option<Field<'_>>, id: &str, value: f32) -> Result<f32, ParamError> {
    let (Some(mut field), Some(info)) = (field, param_info(id)) else {
        return Err(ParamError::UnknownParam);
    };
    if !value.is_finite() {
        return Err(ParamError::NotFinite);
    }
    field.set(info.clamp(value));
    Ok(field.get())
}

/// Clamps every value in `infos` through `field`; calls `changed` for each id that moved.
fn clamp_fields<T>(
    target: &mut T,
    infos: impl Iterator<Item = &'static ParamInfo>,
    field: impl for<'a> Fn(&'a mut T, &str) -> Option<Field<'a>>,
    mut changed: impl FnMut(&'static str),
) {
    for info in infos {
        if let Some(mut f) = field(target, info.id) {
            let v = f.get();
            let c = info.clamp(v);
            if c.to_bits() != v.to_bits() {
                f.set(c);
                changed(info.id);
            }
        }
    }
}

fn strip_params() -> impl Iterator<Item = &'static ParamInfo> {
    StageId::CHAIN.into_iter().flat_map(|s| params(s).iter())
}

impl ChainSettings {
    /// The value of a parameter by id (`"voice-eq.presence"`). Switches read 0 or 1.
    pub fn get(&self, id: &str) -> Option<f32> {
        let mut copy = *self;
        chain_field(&mut copy, id).map(|f| f.get())
    }

    /// Sets a parameter by id, clamped to its range; returns the value stored. Never allocates.
    pub fn set(&mut self, id: &str, value: f32) -> Result<f32, ParamError> {
        set_field(chain_field(self, id), id, value)
    }

    /// Sets a parameter by stage and key (`set_stage_param(StageId::VoiceEq, "presence", 1.5)`).
    pub fn set_stage_param(
        &mut self,
        stage: StageId,
        key: &str,
        value: f32,
    ) -> Result<f32, ParamError> {
        let info = find_param(stage, key).ok_or(ParamError::UnknownParam)?;
        self.set(info.id, value)
    }

    /// Clamps every value to its range (NaN becomes the default). Returns how many changed.
    /// Never allocates.
    pub fn clamp_all(&mut self) -> usize {
        let mut n = 0;
        clamp_fields(self, strip_params(), chain_field, |_| n += 1);
        n
    }

    /// Like [`ChainSettings::clamp_all`], and lists the ids that changed (allocates).
    pub fn clamp_all_report(&mut self) -> Vec<&'static str> {
        let mut ids = Vec::new();
        clamp_fields(self, strip_params(), chain_field, |id| ids.push(id));
        ids
    }
}

impl MixSettings {
    /// The value of a `mix-limiter.*` parameter.
    pub fn get(&self, id: &str) -> Option<f32> {
        let mut copy = *self;
        mix_field(&mut copy, id).map(|f| f.get())
    }

    /// Sets a `mix-limiter.*` parameter, clamped; returns the value stored.
    pub fn set(&mut self, id: &str, value: f32) -> Result<f32, ParamError> {
        set_field(mix_field(self, id), id, value)
    }

    /// Clamps every value to its range. Returns how many changed.
    pub fn clamp_all(&mut self) -> usize {
        let mut n = 0;
        clamp_fields(self, MIX_LIMITER.iter(), mix_field, |_| n += 1);
        n
    }
}
