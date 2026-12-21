//! Voice effects ("Voice effect" in the UI): pitch and formant, robot, radio, phone, megaphone,
//! cave, echo and Disguise, as one stage after Shine (research 08, chapter 5; D17.56).
//!
//! [`VoiceFx`] is not part of [`Chain`](crate::Chain) or [`AbChain`](crate::AbChain) and not of
//! any voice preset (D17.40 stands): the engine runs it after the A/B chain, one for the
//! recording and one for listening.
//!
//! # Signal flow
//!
//! ```text
//! in ─┬─► delay (latency) ───────────────────────────────────────────┬─► dry ─┐
//!     └─► PSOLA (pitch, formant, flatten) ─► ring mod ─► comb ─► low/high cut, bass, resonance
//!          ─► squash ─► drive (2× oversampled) ─► bits/rate ─► (cuts again) ─► + echo ─► + room
//!          ─► wet ─► dry/wet mix ─► output trim ─► bypass/switch fade ─► on/off fade ─► out
//! ```
//!
//! # Latency
//!
//! * **Off** ([`VoiceEffect::Off`]): latency 0, and the output is the input bit for bit.
//! * **On**: always [`VOICE_FX_LATENCY_MS`] (25 ms, 1200 samples at 48 kHz), whatever the effect,
//!   also when bypassed and while switching between effects. The dry voice is delayed just as
//!   much, so the voice never jumps in time and a "Sync offset" in OBS stays right (research 08,
//!   5.2). The latency only changes when the effect is turned fully on or off.
//! * Turning on: 10 ms fade from the undelayed to the delayed voice, then the effect fades in
//!   over 30 ms once the pitch tracker has warmed up (the latency plus 50 ms). Turning off is
//!   the same backwards. Switching effects dips to the delayed dry voice for 30 ms and back.
//!
//! # Real-time safety
//!
//! All memory is taken in [`VoiceFx::new`] (the echo's 2 s line, the reverb, the PSOLA rings).
//! [`VoiceFx::set_settings`] and `process` never allocate, never lock and never panic, for any
//! block size. The output does not depend on the block size. NaN or infinity in the input gives
//! silence and a [`Fault`] (`guarded_stage!`).

mod character;
mod effects;
mod params;
mod pitch;
mod psola;
mod space;

pub use effects::{LoadedVoiceEffect, VOICE_EFFECT_SCHEMA, VoiceEffect, VoiceEffectPreset};
pub use params::{FX_PARAMS, FxParamInfo, FxUnit, VoiceFxParams, fx_param};
pub use pitch::{PITCH_MAX_HZ, PITCH_MIN_HZ, PitchTracker};

use crate::biquad::Biquad;
use crate::{Compressor, CompressorParams, Fault, db_to_lin, guarded_stage};
use character::{Comb, Crusher, RingMod, SMOOTH_MS, Saturator, Smooth};
use psola::Psola;
use serde::{Deserialize, Serialize};
use space::{Echo, Reverb};

/// The voice effect's latency while it is on, for every effect.
pub const VOICE_FX_LATENCY_MS: f32 = 25.0;
/// Fade of the effect against the delayed dry voice (bypass, switching effects).
pub const VOICE_FX_FADE_MS: f32 = 30.0;
/// Fade between the undelayed and the delayed voice when the effect is turned on or off.
const POWER_FADE_MS: f32 = 10.0;
/// Warm-up of the pitch tracker after turning on, on top of the latency.
const WARMUP_MS: f32 = 50.0;
/// Corner of the bass shelf.
const BASS_HZ: f32 = 150.0;
/// Width of the resonance bell.
const MID_Q: f32 = 1.4;
const BUTTERWORTH_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// What the voice effect should do: `Copy`, so it can go to the audio thread in a ring.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxSettings {
    /// [`VoiceEffect::Off`] turns the stage off (latency 0, output = input).
    pub effect: VoiceEffect,
    /// On, but paused: the delayed dry voice, with the same latency.
    pub bypass: bool,
    /// The values (for a ready-made effect, its [`VoiceEffect::params_at`]).
    pub params: VoiceFxParams,
}

impl Default for VoiceFxSettings {
    fn default() -> Self {
        Self::off()
    }
}

impl VoiceFxSettings {
    pub fn off() -> Self {
        Self {
            effect: VoiceEffect::Off,
            bypass: false,
            params: VoiceFxParams::default(),
        }
    }

    /// A ready-made effect at its default macro (50 %).
    pub fn effect(effect: VoiceEffect) -> Self {
        Self::effect_at(effect, 50.0)
    }

    /// A ready-made effect with its macro at `amount_pct`.
    pub fn effect_at(effect: VoiceEffect, amount_pct: f32) -> Self {
        Self {
            effect,
            bypass: false,
            params: effect.params_at(amount_pct),
        }
    }

    /// The user's own values.
    pub fn custom(params: VoiceFxParams) -> Self {
        Self {
            effect: VoiceEffect::Custom,
            bypass: false,
            params,
        }
    }

    /// Whether the stage runs (anything but Off).
    pub fn is_on(&self) -> bool {
        self.effect != VoiceEffect::Off
    }
}

/// The voice effect for one mono channel. See the module docs.
#[derive(Debug, Clone)]
pub struct VoiceFx {
    sample_rate: f32,
    latency: usize,
    /// The last settings asked for.
    settings: VoiceFxSettings,
    /// The values and effect that are playing.
    live: VoiceFxParams,
    live_effect: VoiceEffect,
    /// `settings` waits for the wet signal to dip to 0.
    pending: bool,
    /// The stage runs (it is on, or still fading out).
    powered: bool,
    power: f32,
    power_target: f32,
    power_step: f32,
    wet: f32,
    wet_step: f32,
    /// The wet chain has been cleared since the wet signal reached 0.
    wet_cleared: bool,
    warmup: usize,
    warmup_len: usize,
    dry: Vec<f32>,
    dry_mask: usize,
    dry_pos: usize,
    psola: Psola,
    pitch_mix: Smooth,
    ratio: Smooth,
    beta: Smooth,
    flatten: Smooth,
    ring: RingMod,
    comb: Comb,
    low_cut: Option<Biquad>,
    high_cut: Option<Biquad>,
    post_low_cut: Option<Biquad>,
    post_high_cut: Option<Biquad>,
    bass: Option<Biquad>,
    mid: Option<Biquad>,
    squash: Compressor,
    squash_on: bool,
    drive: Saturator,
    crush: Crusher,
    echo: Echo,
    echo_mix: Smooth,
    /// The echo line holds sound (it is cleared when its mix has faded to 0, so old speech
    /// never comes back when it is turned up again).
    echo_used: bool,
    reverb: Reverb,
    space_mix: Smooth,
    /// As `echo_used`, for the reverb.
    space_used: bool,
    mix: Smooth,
    output: Smooth,
    fault: Option<Fault>,
}

impl VoiceFx {
    /// The latency in samples while the effect is on, at a sample rate.
    pub fn latency_for(sample_rate: u32) -> usize {
        (VOICE_FX_LATENCY_MS * 0.001 * sample_rate.max(8_000) as f32).round() as usize
    }

    pub fn new(sample_rate: u32, settings: VoiceFxSettings) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let latency = Self::latency_for(sample_rate);
        let dry = (latency + 1).next_power_of_two();
        let ms = |ms: f32| (ms * 0.001 * sr).round().max(1.0);
        let mut fx = Self {
            sample_rate: sr,
            latency,
            settings: VoiceFxSettings::off(),
            live: VoiceFxParams::default(),
            live_effect: VoiceEffect::Off,
            pending: false,
            powered: false,
            power: 0.0,
            power_target: 0.0,
            power_step: 1.0 / ms(POWER_FADE_MS),
            wet: 0.0,
            wet_step: 1.0 / ms(VOICE_FX_FADE_MS),
            wet_cleared: true,
            warmup: 0,
            warmup_len: latency + ms(WARMUP_MS) as usize,
            dry: vec![0.0; dry],
            dry_mask: dry - 1,
            dry_pos: 0,
            psola: Psola::new(sample_rate, latency),
            pitch_mix: Smooth::new(0.0, VOICE_FX_FADE_MS, sr),
            ratio: Smooth::new(1.0, SMOOTH_MS, sr),
            beta: Smooth::new(1.0, SMOOTH_MS, sr),
            flatten: Smooth::new(0.0, SMOOTH_MS, sr),
            ring: RingMod::new(sr),
            comb: Comb::new(sr),
            low_cut: None,
            high_cut: None,
            post_low_cut: None,
            post_high_cut: None,
            bass: None,
            mid: None,
            squash: Compressor::new(sample_rate, CompressorParams::default()),
            squash_on: false,
            drive: Saturator::new(sr),
            crush: Crusher::new(),
            echo: Echo::new(sr),
            echo_mix: Smooth::new(0.0, SMOOTH_MS, sr),
            echo_used: false,
            reverb: Reverb::new(sr),
            space_mix: Smooth::new(0.0, SMOOTH_MS, sr),
            space_used: false,
            mix: Smooth::new(1.0, SMOOTH_MS, sr),
            output: Smooth::new(1.0, SMOOTH_MS, sr),
            fault: None,
        };
        fx.set_settings(settings);
        fx
    }

    /// The settings last asked for.
    pub fn settings(&self) -> VoiceFxSettings {
        self.settings
    }

    /// Whether the stage is running (on, or still fading out). When false, the output is the
    /// input bit for bit and the latency is 0.
    pub fn is_running(&self) -> bool {
        self.powered
    }

    /// The pitch the tracker hears right now, if the voice is voiced and the stage runs.
    pub fn pitch_hz(&self) -> Option<f32> {
        if self.powered {
            self.psola.tracker().pitch_hz()
        } else {
            None
        }
    }

    /// Changes what the effect does. Never allocates; values are clamped.
    ///
    /// The same effect with new values glides to them; another effect dips to the dry voice
    /// and back; Off fades out and then stops the stage.
    pub fn set_settings(&mut self, settings: VoiceFxSettings) {
        let mut s = settings;
        s.params.clamp_all();
        self.settings = s;
        if !s.is_on() {
            self.power_target = 0.0;
            return;
        }
        self.power_target = 1.0;
        if !self.powered {
            self.reset_processing();
            self.apply(s.params, s.effect, true);
            self.powered = true;
            self.power = 0.0;
            self.wet = 0.0;
            self.warmup = self.warmup_len;
            self.pending = false;
        } else if s.effect != self.live_effect {
            self.pending = true;
        } else {
            self.pending = false;
            if s.params != self.live {
                self.apply(s.params, s.effect, false);
            }
        }
    }

    fn apply(&mut self, p: VoiceFxParams, effect: VoiceEffect, settle: bool) {
        let sr = self.sample_rate;
        self.live = p;
        self.live_effect = effect;
        self.pitch_mix.target = if p.uses_pitch() { 1.0 } else { 0.0 };
        self.ratio.target = 2f32.powf(p.pitch_st / 12.0);
        self.beta.target = 2f32.powf(p.formant_st / 12.0);
        self.flatten.target = p.flatten_pct / 100.0;
        self.ring.freq.target = p.ring_hz;
        self.ring.mix.target = p.ring_mix_pct / 100.0;
        self.comb.delay.target = p.comb_ms * 0.001 * sr;
        self.comb.feedback.target = p.comb_feedback_pct / 100.0;
        let set = |slot: &mut Option<Biquad>, on: bool, make: &dyn Fn() -> Biquad| {
            if !on {
                *slot = None;
            } else if let Some(b) = slot {
                b.set_coefs(&make());
            } else {
                *slot = Some(make());
            }
        };
        let low = p.low_cut_hz > 20.5;
        let high = p.high_cut_hz < 19_999.0;
        let hp = || Biquad::highpass(p.low_cut_hz, BUTTERWORTH_Q, sr);
        let lp = || Biquad::lowpass(p.high_cut_hz, BUTTERWORTH_Q, sr);
        set(&mut self.low_cut, low, &hp);
        set(&mut self.post_low_cut, low, &hp);
        set(&mut self.high_cut, high, &lp);
        set(&mut self.post_high_cut, high, &lp);
        set(&mut self.bass, p.bass_db.abs() > 0.01, &|| {
            Biquad::low_shelf(BASS_HZ, p.bass_db, sr)
        });
        set(&mut self.mid, p.mid_db.abs() > 0.01, &|| {
            Biquad::peaking(p.mid_hz, MID_Q, p.mid_db, sr)
        });
        self.squash_on = p.squash_pct > 0.0;
        let s = p.squash_pct / 100.0;
        self.squash.set_params(CompressorParams {
            threshold_db: -12.0 - 18.0 * s,
            ratio: 1.0 + 7.0 * s,
            knee_db: 6.0,
            attack_ms: 5.0,
            release_ms: 80.0,
            auto_makeup: false,
            makeup_db: 9.0 * s,
        });
        self.drive.drive.target = p.drive_pct / 100.0;
        self.crush.steps = if p.bits < 23.5 {
            2f32.powf(p.bits.round() - 1.0)
        } else {
            0.0
        };
        self.crush.rate = if p.rate_hz < sr - 1.0 {
            p.rate_hz / sr
        } else {
            1.0
        };
        self.echo.delay.target = p.echo_ms * 0.001 * sr;
        self.echo.feedback.target = p.echo_feedback_pct / 100.0;
        self.echo_mix.target = p.echo_mix_pct / 100.0;
        self.reverb
            .set(p.space_size_pct / 100.0, p.space_predelay_ms);
        self.space_mix.target = p.space_mix_pct / 100.0;
        self.mix.target = p.mix_pct / 100.0;
        self.output.target = db_to_lin(p.output_db);
        if settle {
            for s in [
                &mut self.pitch_mix,
                &mut self.ratio,
                &mut self.beta,
                &mut self.flatten,
                &mut self.echo_mix,
                &mut self.space_mix,
                &mut self.mix,
                &mut self.output,
                &mut self.drive.drive,
                &mut self.echo.delay,
                &mut self.echo.feedback,
            ] {
                s.settle();
            }
            self.ring.reset();
            self.comb.reset();
        }
    }

    /// Clears the wet chain's memory (tails, filters), not the pitch shifter.
    fn clear_wet(&mut self) {
        self.ring.reset();
        self.comb.reset();
        for b in [
            &mut self.low_cut,
            &mut self.high_cut,
            &mut self.post_low_cut,
            &mut self.post_high_cut,
            &mut self.bass,
            &mut self.mid,
        ]
        .into_iter()
        .flatten()
        {
            b.reset();
        }
        crate::Stage::reset(&mut self.squash);
        self.drive.reset();
        self.crush.reset();
        self.echo.reset();
        self.echo_used = false;
        self.reverb.reset();
        self.space_used = false;
        self.wet_cleared = true;
    }

    fn reset_processing(&mut self) {
        self.psola.reset();
        self.clear_wet();
    }

    #[inline]
    fn wet_chain(&mut self, input: f32, dry: f32) -> f32 {
        let ps = self.psola.tick(
            input,
            self.ratio.next(),
            self.beta.next(),
            self.flatten.next(),
        );
        let pm = self.pitch_mix.next();
        let mut v = dry + pm * (ps - dry);
        v = self.ring.tick(v);
        v = self.comb.tick(v);
        for b in [
            &mut self.low_cut,
            &mut self.high_cut,
            &mut self.bass,
            &mut self.mid,
        ]
        .into_iter()
        .flatten()
        {
            v = b.tick(v);
        }
        if self.squash_on {
            crate::Stage::process(&mut self.squash, std::slice::from_mut(&mut v));
        }
        let shaped = !self.drive.drive.is_zero() || self.crush.active();
        v = self.drive.tick(v);
        if self.crush.active() {
            v = self.crush.tick(v);
        }
        if shaped {
            for b in [&mut self.post_low_cut, &mut self.post_high_cut]
                .into_iter()
                .flatten()
            {
                v = b.tick(v);
            }
        }
        if !self.echo_mix.is_zero() {
            self.echo_used = true;
            v += self.echo_mix.next() * self.echo.tick(v);
        } else if self.echo_used {
            self.echo.reset();
            self.echo_used = false;
        }
        if !self.space_mix.is_zero() {
            self.space_used = true;
            v += self.space_mix.next() * self.reverb.tick(v);
        } else if self.space_used {
            self.reverb.reset();
            self.space_used = false;
        }
        let m = self.mix.next();
        (dry + m * (v - dry)) * self.output.next()
    }

    fn run(&mut self, buf: &mut [f32]) {
        if !self.powered {
            // Off: keep the last moments, so turning on can fade to the delayed voice at once.
            for &x in buf.iter() {
                self.dry[self.dry_pos] = x;
                self.dry_pos = (self.dry_pos + 1) & self.dry_mask;
            }
            return;
        }
        for x in buf.iter_mut() {
            let input = *x;
            self.dry[self.dry_pos] = input;
            let dry = self.dry[(self.dry_pos + self.dry.len() - self.latency) & self.dry_mask];
            self.dry_pos = (self.dry_pos + 1) & self.dry_mask;
            if self.warmup > 0 {
                self.warmup -= 1;
            }
            let target = !(self.pending
                || self.settings.bypass
                || self.warmup > 0
                || self.power_target == 0.0);
            if target {
                self.wet = (self.wet + self.wet_step).min(1.0);
            } else {
                self.wet = (self.wet - self.wet_step).max(0.0);
            }
            if self.wet == 0.0 && self.pending {
                self.apply(self.settings.params, self.settings.effect, true);
                self.clear_wet();
                self.pending = false;
            }
            let y = if self.wet > 0.0 {
                self.wet_cleared = false;
                let w = self.wet_chain(input, dry);
                dry + self.wet * (w - dry)
            } else {
                // Keep the pitch shifter in step, so the effect can come back at once.
                self.psola.tick(input, 1.0, 1.0, 0.0);
                if !self.wet_cleared {
                    self.clear_wet();
                }
                dry
            };
            self.power = if self.power_target > 0.0 {
                (self.power + self.power_step).min(1.0)
            } else {
                (self.power - self.power_step).max(0.0)
            };
            *x = if self.power >= 1.0 {
                y
            } else {
                input + self.power * (y - input)
            };
        }
        if self.power_target == 0.0 && self.power == 0.0 {
            // Fully off: the output is the input from here on, bit for bit.
            self.powered = false;
            self.reset_processing();
        }
    }

    fn reset_state(&mut self) {
        self.reset_processing();
        self.dry.fill(0.0);
        self.dry_pos = 0;
        self.wet = 0.0;
        if self.powered {
            self.warmup = self.warmup_len;
        }
    }

    fn latency_samples(&self) -> usize {
        if self.powered { self.latency } else { 0 }
    }
}

guarded_stage!(VoiceFx);
