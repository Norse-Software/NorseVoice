//! The channel strip of one mono channel, in the fixed order of research 05, section 5.1:
//!
//! ```text
//! Trim -> High-pass -> Pop guard -> Noise reduction -> Gate -> Compressor -> De-esser
//!      -> Voice EQ -> Body -> Shine
//! ```
//!
//! Fader and pan come after, per channel, in [`crate::GainPan`]. The limiter sits on the mix,
//! not on each channel (D17.18): it is one [`crate::Limiter`] with two channels, set from
//! [`MixSettings`]. A [`Chain`] therefore has no limiter.
//!
//! # Listen to what is removed & Compare
//!
//! The de-esser, noise reduction and Pop guard can be heard alone: [`Chain::set_listen`] picks
//! one, and [`Chain::process_listen`] then writes what that stage takes away to a second buffer.
//! Compare ([`Chain::set_compare`]) writes the unprocessed input (latency-aligned) to that same
//! monitor buffer so you can compare processed vs unprocessed while recording. Neither Listen nor
//! Compare ever alters what is recorded:
//!
//! * the main buffer always gets the normal processed signal, the same with or without Listen
//!   or Compare (`process_listen` and `process` give identical main output, tests check it);
//! * the engine mixes and records the main buffer as always, and only the monitor (headphone)
//!   bus takes the Listen/Compare buffer in place of this channel;
//! * Listen and Compare are not part of [`ChainSettings`], so they are never saved, never in a
//!   preset, never in A/B slots and never in an undo step;
//! * Listen turns itself off after [`LISTEN_TIMEOUT_S`] seconds of audio (research 05, 5.5), so it
//!   cannot be left on by mistake.

use crate::ab::Delay;
use crate::{
    Body, BodyParams, Compressor, CompressorParams, DeEsser, DeEsserParams, Fault, Gain, Gate,
    GateParams, HighPass, HighPassParams, LimiterParams, NoiseSuppressor, PopGuard, PopGuardParams,
    Shine, ShineParams, Stage, VoiceEq, VoiceEqParams,
};
use serde::{Deserialize, Serialize};

/// The stages of the strip, in processing order, and the mix limiter after the mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StageId {
    Trim,
    HighPass,
    PopGuard,
    NoiseReduction,
    Gate,
    Compressor,
    DeEsser,
    VoiceEq,
    Body,
    Shine,
    /// Not in a [`Chain`]: it runs once on the mix bus ([`MixSettings`]). Listed here so its
    /// parameters have ids like the others.
    MixLimiter,
}

impl StageId {
    /// The stages of a [`Chain`], in processing order.
    pub const CHAIN: [StageId; 10] = [
        StageId::Trim,
        StageId::HighPass,
        StageId::PopGuard,
        StageId::NoiseReduction,
        StageId::Gate,
        StageId::Compressor,
        StageId::DeEsser,
        StageId::VoiceEq,
        StageId::Body,
        StageId::Shine,
    ];

    /// Every stage, the chain's then the mix limiter.
    pub const ALL: [StageId; 11] = [
        StageId::Trim,
        StageId::HighPass,
        StageId::PopGuard,
        StageId::NoiseReduction,
        StageId::Gate,
        StageId::Compressor,
        StageId::DeEsser,
        StageId::VoiceEq,
        StageId::Body,
        StageId::Shine,
        StageId::MixLimiter,
    ];

    /// A stable name (for logs, IPC, MCP and RustGuard function names).
    pub fn name(self) -> &'static str {
        match self {
            StageId::Trim => "trim",
            StageId::HighPass => "high-pass",
            StageId::PopGuard => "pop-guard",
            StageId::NoiseReduction => "noise-reduction",
            StageId::Gate => "gate",
            StageId::Compressor => "compressor",
            StageId::DeEsser => "de-esser",
            StageId::VoiceEq => "voice-eq",
            StageId::Body => "body",
            StageId::Shine => "shine",
            StageId::MixLimiter => "mix-limiter",
        }
    }

    /// The name on the card in the UI.
    pub fn label(self) -> &'static str {
        match self {
            StageId::Trim => "Trim",
            StageId::HighPass => "High-pass",
            StageId::PopGuard => "Pop guard",
            StageId::NoiseReduction => "Noise reduction",
            StageId::Gate => "Gate",
            StageId::Compressor => "Compressor",
            StageId::DeEsser => "De-esser",
            StageId::VoiceEq => "Voice EQ",
            StageId::Body => "Body",
            StageId::Shine => "Shine",
            StageId::MixLimiter => "Mix limiter",
        }
    }

    /// The stage with this [`StageId::name`].
    pub fn from_name(name: &str) -> Option<StageId> {
        StageId::ALL.into_iter().find(|s| s.name() == name)
    }

    /// Whether the stage can be turned off (Trim cannot; it is set to 0 dB instead).
    pub fn can_disable(self) -> bool {
        self != StageId::Trim
    }
}

/// One stage on or off, with its parameters. In TOML the parameters sit next to `enabled`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(bound(deserialize = "P: Deserialize<'de> + Default"))]
pub struct StageSetting<P> {
    #[serde(default)]
    pub enabled: bool,
    #[serde(flatten)]
    pub params: P,
}

impl<P: Default> StageSetting<P> {
    pub fn on() -> Self {
        Self {
            enabled: true,
            params: P::default(),
        }
    }

    pub fn off() -> Self {
        Self {
            enabled: false,
            params: P::default(),
        }
    }

    pub fn with(enabled: bool, params: P) -> Self {
        Self { enabled, params }
    }
}

impl<P: Default> Default for StageSetting<P> {
    fn default() -> Self {
        Self::off()
    }
}

/// Parameters for the noise reduction stage ([`NoiseSuppressor`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoiseReductionParams {
    /// 0 to 100 %.
    pub amount_pct: f32,
}

impl Default for NoiseReductionParams {
    fn default() -> Self {
        Self { amount_pct: 50.0 }
    }
}

/// Everything a [`Chain`] can be set to. Plain data, `Copy`. The field names are the TOML
/// names and stay stable.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChainSettings {
    /// Trim (input gain) in dB. Always applied (0 dB passes the signal unchanged).
    pub trim_db: f32,
    pub high_pass: StageSetting<HighPassParams>,
    pub pop_guard: StageSetting<PopGuardParams>,
    pub noise_reduction: StageSetting<NoiseReductionParams>,
    pub gate: StageSetting<GateParams>,
    pub compressor: StageSetting<CompressorParams>,
    pub de_esser: StageSetting<DeEsserParams>,
    pub voice_eq: StageSetting<VoiceEqParams>,
    pub body: StageSetting<BodyParams>,
    pub shine: StageSetting<ShineParams>,
}

impl ChainSettings {
    /// Every stage off and the trim at 0 dB: the input passes unchanged, no latency. The stages
    /// keep their default parameters, so turning one on starts from its defaults.
    pub fn bypass_all() -> Self {
        Self {
            trim_db: 0.0,
            high_pass: StageSetting::off(),
            pop_guard: StageSetting::off(),
            noise_reduction: StageSetting::off(),
            gate: StageSetting::off(),
            compressor: StageSetting::off(),
            de_esser: StageSetting::off(),
            voice_eq: StageSetting::off(),
            body: StageSetting::off(),
            shine: StageSetting::off(),
        }
    }

    /// The settings of a built-in preset (same as `preset.settings()`).
    pub fn preset(preset: crate::Preset) -> Self {
        preset.settings()
    }

    pub fn is_enabled(&self, id: StageId) -> bool {
        match id {
            StageId::Trim => true,
            StageId::HighPass => self.high_pass.enabled,
            StageId::PopGuard => self.pop_guard.enabled,
            StageId::NoiseReduction => self.noise_reduction.enabled,
            StageId::Gate => self.gate.enabled,
            StageId::Compressor => self.compressor.enabled,
            StageId::DeEsser => self.de_esser.enabled,
            StageId::VoiceEq => self.voice_eq.enabled,
            StageId::Body => self.body.enabled,
            StageId::Shine => self.shine.enabled,
            StageId::MixLimiter => false,
        }
    }

    /// Turns one stage on or off (the breaker uses this to turn a faulty stage off).
    /// The trim cannot be turned off; it is set to 0 dB instead. The mix limiter is not here
    /// (see [`MixSettings`]).
    pub fn set_enabled(&mut self, id: StageId, on: bool) {
        match id {
            StageId::Trim => {
                if !on {
                    self.trim_db = 0.0;
                }
            }
            StageId::HighPass => self.high_pass.enabled = on,
            StageId::PopGuard => self.pop_guard.enabled = on,
            StageId::NoiseReduction => self.noise_reduction.enabled = on,
            StageId::Gate => self.gate.enabled = on,
            StageId::Compressor => self.compressor.enabled = on,
            StageId::DeEsser => self.de_esser.enabled = on,
            StageId::VoiceEq => self.voice_eq.enabled = on,
            StageId::Body => self.body.enabled = on,
            StageId::Shine => self.shine.enabled = on,
            StageId::MixLimiter => {}
        }
    }
}

impl Default for ChainSettings {
    /// [`ChainSettings::bypass_all`]: no processing until a preset or a stage is chosen.
    fn default() -> Self {
        Self::bypass_all()
    }
}

/// The settings of the mix bus: the one limiter after the mix (D17.6, D17.18). A
/// [`crate::Limiter`] with two channels runs it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixSettings {
    pub limiter: StageSetting<LimiterParams>,
}

impl Default for MixSettings {
    /// "Limit at −1 dB", on.
    fn default() -> Self {
        Self {
            limiter: StageSetting::on(),
        }
    }
}

impl MixSettings {
    /// The mix limiter on, with the ceiling of a loudness target.
    pub fn for_target(target: &crate::LoudnessTarget) -> Self {
        Self {
            limiter: StageSetting::with(true, target.mix_limiter()),
        }
    }
}

/// A stage that can be heard alone ("Listen to what is removed").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ListenStage {
    PopGuard,
    NoiseReduction,
    DeEsser,
}

impl ListenStage {
    pub fn stage(self) -> StageId {
        match self {
            ListenStage::PopGuard => StageId::PopGuard,
            ListenStage::NoiseReduction => StageId::NoiseReduction,
            ListenStage::DeEsser => StageId::DeEsser,
        }
    }
}

/// Listen turns itself off after this much audio.
pub const LISTEN_TIMEOUT_S: u32 = 30;

/// Gain reduction of the dynamic stages in dB (0 or negative), for the small meters of
/// research 05, section 5.4.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GainReduction {
    pub pop_guard_db: f32,
    pub gate_db: f32,
    pub compressor_db: f32,
    pub de_esser_db: f32,
}

impl GainReduction {
    /// What the Simple view shows: compressor and de-esser together.
    pub fn simple_db(&self) -> f32 {
        self.compressor_db + self.de_esser_db
    }
}

/// The strip for one mono channel. Every stage is built in [`Chain::new`]; turning stages on
/// and off with [`Chain::apply`] never allocates.
#[derive(Debug)]
pub struct Chain {
    sample_rate: u32,
    low_delay: bool,
    settings: ChainSettings,
    trim: Gain,
    high_pass: HighPass,
    pop_guard: PopGuard,
    /// `None` when the sample rate is not 48 kHz or in low-delay monitor mode.
    noise: Option<NoiseSuppressor>,
    gate: Gate,
    compressor: Compressor,
    de_esser: DeEsser,
    voice_eq: VoiceEq,
    body: Body,
    shine: Shine,
    listen: Option<ListenStage>,
    listen_left: u64,
    compare: bool,
    compare_delay: Delay,
}

impl Chain {
    pub fn new(sample_rate: u32, settings: &ChainSettings) -> Self {
        Self::build(sample_rate, settings, false)
    }

    /// Low-delay monitor branch (`latency() == 0`): uses zero-lookahead [`PopGuard`] and skips
    /// noise reduction (`NoiseSuppressor`), while keeping Trim, High-pass, Gate, Compressor,
    /// De-esser, Voice EQ, Body, and Shine active.
    pub fn new_low_delay(sample_rate: u32, settings: &ChainSettings) -> Self {
        Self::build(sample_rate, settings, true)
    }

    fn build(sample_rate: u32, settings: &ChainSettings, low_delay: bool) -> Self {
        let s = settings;
        let pop_guard = if low_delay {
            PopGuard::new_zero_lookahead(sample_rate, s.pop_guard.params)
        } else {
            PopGuard::new(sample_rate, s.pop_guard.params)
        };
        let noise = if low_delay {
            None
        } else {
            NoiseSuppressor::new(sample_rate, s.noise_reduction.params.amount_pct).ok()
        };
        let max_lat = pop_guard.latency() + noise.as_ref().map_or(0, Stage::latency);
        let mut chain = Self {
            sample_rate,
            low_delay,
            settings: *s,
            trim: Gain::new(sample_rate, s.trim_db),
            high_pass: HighPass::new(sample_rate, s.high_pass.params),
            pop_guard,
            noise,
            gate: Gate::new(sample_rate, s.gate.params),
            compressor: Compressor::new(sample_rate, s.compressor.params),
            de_esser: DeEsser::new(sample_rate, s.de_esser.params),
            voice_eq: VoiceEq::new(sample_rate, s.voice_eq.params),
            body: Body::new(sample_rate, s.body.params),
            shine: Shine::new(sample_rate, s.shine.params),
            listen: None,
            listen_left: 0,
            compare: false,
            compare_delay: Delay::new(max_lat + 1),
        };
        let lat = chain.latency();
        chain.compare_delay.set_len(lat);
        chain
    }

    /// True when constructed with [`Chain::new_low_delay`] (`latency() == 0`).
    pub fn is_low_delay(&self) -> bool {
        self.low_delay
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn settings(&self) -> &ChainSettings {
        &self.settings
    }

    /// Noise reduction needs 48 kHz. At other rates the stage is skipped even when enabled.
    pub fn noise_reduction_available(&self) -> bool {
        self.noise.is_some()
    }

    /// New settings. A stage that is turned on starts from a clean state. Never allocates.
    pub fn apply(&mut self, settings: &ChainSettings) {
        let old = self.settings;
        let new = *settings;
        self.trim.set_gain_db(new.trim_db);
        self.high_pass.set_params(new.high_pass.params);
        self.pop_guard.set_params(new.pop_guard.params);
        if let Some(n) = &mut self.noise {
            n.set_amount_pct(new.noise_reduction.params.amount_pct);
        }
        self.gate.set_params(new.gate.params);
        self.compressor.set_params(new.compressor.params);
        self.de_esser.set_params(new.de_esser.params);
        self.voice_eq.set_params(new.voice_eq.params);
        self.body.set_params(new.body.params);
        self.shine.set_params(new.shine.params);
        self.settings = new;
        for id in StageId::CHAIN {
            if new.is_enabled(id) && !old.is_enabled(id) {
                self.with_stage(id, |s| s.reset());
            }
        }
        let lat = self.latency();
        self.compare_delay.set_len(lat);
    }

    /// Loads a built-in preset (same as `apply(&preset.settings())`).
    pub fn apply_preset(&mut self, preset: crate::Preset) {
        self.apply(&preset.settings());
    }

    /// Whether the stage actually runs (enabled and, for noise reduction, available).
    pub fn is_active(&self, id: StageId) -> bool {
        self.settings.is_enabled(id) && (id != StageId::NoiseReduction || self.noise.is_some())
    }

    /// Picks the stage to hear alone, or `None` to stop. Lasts [`LISTEN_TIMEOUT_S`] seconds of
    /// audio. Only [`Chain::process_listen`] uses it.
    pub fn set_listen(&mut self, stage: Option<ListenStage>) {
        self.listen = stage;
        self.listen_left = u64::from(LISTEN_TIMEOUT_S) * u64::from(self.sample_rate);
    }

    /// The stage being heard alone, `None` when Listen is off or has timed out.
    pub fn listen(&self) -> Option<ListenStage> {
        self.listen
    }

    /// Enables or disables Compare (monitor the unprocessed input, latency-aligned). Only
    /// [`Chain::process_listen`] uses it; [`Chain::process`] and the main output buffer are never
    /// changed.
    pub fn set_compare(&mut self, on: bool) {
        self.compare = on;
    }

    /// Whether Compare is active.
    pub fn compare(&self) -> bool {
        self.compare
    }

    /// Processes one mono block in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        if crate::all_finite(buf) {
            self.compare_delay.feed_only(buf);
        } else {
            self.compare_delay.reset();
        }
        for id in StageId::CHAIN {
            if self.is_active(id) {
                self.with_stage(id, |s| s.process(buf));
            }
        }
    }

    /// Like [`Chain::process`] (the same output in `buf`), and writes the monitor signal to
    /// `listen`: when Compare is active, the unprocessed input aligned to [`Chain::latency`];
    /// otherwise what the Listen stage removes (or zero when Listen is off, has timed out or the
    /// stage is off). `listen` should be as long as `buf`; extra samples on either side are
    /// skipped.
    pub fn process_listen(&mut self, buf: &mut [f32], listen: &mut [f32]) {
        let n = buf.len().min(listen.len());
        if !crate::all_finite(buf) {
            self.compare_delay.reset();
            listen[..n].fill(0.0);
        } else if self.compare {
            listen[..n].copy_from_slice(&buf[..n]);
            self.compare_delay.run(&mut listen[..n]);
            self.compare_delay.feed_only(&buf[n..]);
        } else {
            self.compare_delay.feed_only(buf);
            listen[..n].fill(0.0);
        }
        let target = if self.compare {
            None
        } else {
            self.listen.map(ListenStage::stage)
        };
        for id in StageId::CHAIN {
            if !self.is_active(id) {
                continue;
            }
            match (id, target) {
                (StageId::PopGuard, Some(StageId::PopGuard)) => {
                    self.pop_guard.process_split(buf, &mut listen[..n]);
                }
                (StageId::NoiseReduction, Some(StageId::NoiseReduction)) => {
                    if let Some(noise) = &mut self.noise {
                        noise.process_split(buf, &mut listen[..n]);
                    }
                }
                (StageId::DeEsser, Some(StageId::DeEsser)) => {
                    self.de_esser.process_split(buf, &mut listen[..n]);
                }
                _ => self.with_stage(id, |s| s.process(buf)),
            }
        }
        if self.listen.is_some() {
            self.listen_left = self.listen_left.saturating_sub(buf.len() as u64);
            if self.listen_left == 0 {
                self.listen = None;
            }
        }
    }

    /// Total latency of the active stages, in samples.
    pub fn latency(&self) -> usize {
        StageId::CHAIN
            .iter()
            .filter(|&&id| self.is_active(id))
            .map(|&id| self.stage(id).map_or(0, |s| s.latency()))
            .sum()
    }

    /// Total latency in milliseconds, for the "adds 11 ms" line.
    pub fn latency_ms(&self) -> f32 {
        self.latency() as f32 * 1000.0 / self.sample_rate.max(1) as f32
    }

    /// The most latency these settings can ever have at this rate (every stage on).
    pub fn max_latency(&self) -> usize {
        StageId::CHAIN
            .iter()
            .map(|&id| self.stage(id).map_or(0, |s| s.latency()))
            .sum()
    }

    /// The fault of one stage, if it has one.
    pub fn fault(&self, id: StageId) -> Option<Fault> {
        self.stage(id).and_then(|s| s.fault())
    }

    /// The first stage (in order) with a fault.
    pub fn first_fault(&self) -> Option<(StageId, Fault)> {
        StageId::CHAIN
            .iter()
            .find_map(|&id| self.fault(id).map(|f| (id, f)))
    }

    pub fn clear_fault(&mut self, id: StageId) {
        self.with_stage(id, |s| s.clear_fault());
    }

    /// Clears all state of all stages.
    pub fn reset(&mut self) {
        for id in StageId::CHAIN {
            self.with_stage(id, |s| s.reset());
        }
        self.compare_delay.reset();
    }

    /// Direct access to the noise suppressor, for example for [`NoiseSuppressor::rebuild`].
    pub fn noise_suppressor_mut(&mut self) -> Option<&mut NoiseSuppressor> {
        self.noise.as_mut()
    }

    /// The raw Voice EQ bands, for the Advanced view.
    pub fn voice_eq_bands(&self) -> [crate::EqBand; 4] {
        self.voice_eq.bands()
    }

    /// How many pops the Pop guard has caught since the chain was made or reset.
    pub fn pops(&self) -> u32 {
        self.pop_guard.pops()
    }

    /// Gain reduction of the dynamic stages (0 for a stage that is off).
    pub fn reduction(&self) -> GainReduction {
        let on = |id| self.is_active(id);
        GainReduction {
            pop_guard_db: if on(StageId::PopGuard) {
                self.pop_guard.reduction_db()
            } else {
                0.0
            },
            gate_db: if on(StageId::Gate) {
                self.gate.reduction_db()
            } else {
                0.0
            },
            compressor_db: if on(StageId::Compressor) {
                self.compressor.reduction_db()
            } else {
                0.0
            },
            de_esser_db: if on(StageId::DeEsser) {
                self.de_esser.reduction_db()
            } else {
                0.0
            },
        }
    }

    fn stage(&self, id: StageId) -> Option<&dyn Stage> {
        Some(match id {
            StageId::Trim => &self.trim,
            StageId::HighPass => &self.high_pass,
            StageId::PopGuard => &self.pop_guard,
            StageId::NoiseReduction => return self.noise.as_ref().map(|n| n as &dyn Stage),
            StageId::Gate => &self.gate,
            StageId::Compressor => &self.compressor,
            StageId::DeEsser => &self.de_esser,
            StageId::VoiceEq => &self.voice_eq,
            StageId::Body => &self.body,
            StageId::Shine => &self.shine,
            StageId::MixLimiter => return None,
        })
    }

    fn with_stage(&mut self, id: StageId, f: impl FnOnce(&mut dyn Stage)) {
        match id {
            StageId::Trim => f(&mut self.trim),
            StageId::HighPass => f(&mut self.high_pass),
            StageId::PopGuard => f(&mut self.pop_guard),
            StageId::NoiseReduction => {
                if let Some(n) = &mut self.noise {
                    f(n);
                }
            }
            StageId::Gate => f(&mut self.gate),
            StageId::Compressor => f(&mut self.compressor),
            StageId::DeEsser => f(&mut self.de_esser),
            StageId::VoiceEq => f(&mut self.voice_eq),
            StageId::Body => f(&mut self.body),
            StageId::Shine => f(&mut self.shine),
            StageId::MixLimiter => {}
        }
    }
}
