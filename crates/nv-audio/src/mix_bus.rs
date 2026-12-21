//! The mix bus shared by `Mix.wav` (the recorder) and the live "Norse Voice Mix" source
//! (D17.54): each device's processed channels placed by their strips (gain and pan, faded to
//! where they are set), the soundboard added, the mix fader, and the limiter on the mix
//! (−1 dBTP by default, D17.6). Both paths run this one piece of code, so what other programs
//! hear is what a take records.

use crate::recorder::DeviceMix;
use nv_dsp::{GainPan, Limiter, LimiterParams, Stage};

/// One panner per channel of a device, starting where its strips are now.
pub(crate) fn new_panners(rate: u32, mix: &DeviceMix, channels: usize) -> Vec<GainPan> {
    (0..channels)
        .map(|ch| {
            let (gain, pan) = mix.place(ch, channels, 0);
            GainPan::new(rate, gain, pan)
        })
        .collect()
}

/// The stereo mix bus: devices in, soundboard, fader and limiter out.
pub(crate) struct MixBus {
    limiter: Limiter,
    /// The mix fader's gain at the end of the last block (linear).
    gain: Option<f32>,
    mono: Vec<f32>,
}

impl MixBus {
    /// A bus at `rate` Hz with room for `frames` per block (more grows the scratch once).
    pub(crate) fn new(rate: u32, frames: usize) -> Self {
        Self {
            limiter: Limiter::new(rate, 2, LimiterParams::default()),
            gain: None,
            mono: vec![0.0; frames],
        }
    }

    /// Adds `frames` interleaved frames of one device's processed audio (`channels` wide) to the
    /// stereo `out`, each channel placed by its strip. A channel for which `skip` is true (a
    /// transmitter that dropped out) is left out.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_device(
        &mut self,
        out: &mut [f32],
        frames: usize,
        mix: &DeviceMix,
        channels: usize,
        src: &[f32],
        panners: &mut [GainPan],
        skip: impl Fn(usize) -> bool,
    ) {
        if self.mono.len() < frames {
            self.mono.resize(frames, 0.0);
        }
        let first = (0..channels).find(|c| !skip(*c)).unwrap_or(0);
        for ch in 0..channels {
            if skip(ch) {
                continue;
            }
            for (f, dst) in self.mono[..frames].iter_mut().enumerate() {
                *dst = src.get(f * channels + ch).copied().unwrap_or(0.0);
            }
            if let Some(pan) = panners.get_mut(ch) {
                // It fades to where it is set, so no change clicks.
                let (gain, at) = mix.place(ch, channels, first);
                pan.set(gain, at);
                pan.mix_into(&self.mono[..frames], &mut out[..frames * 2]);
            }
        }
    }

    /// Adds the soundboard (`frames * 2` stereo samples), applies the mix fader (ramped from the
    /// last block) and the limiter. Returns the limiter's gain reduction in dB (0 or less).
    pub(crate) fn finish(
        &mut self,
        out: &mut [f32],
        frames: usize,
        soundboard: Option<&[f32]>,
        fader_db: f32,
        limiter: LimiterParams,
    ) -> f32 {
        let need = frames * 2;
        let out = &mut out[..need];
        if let Some(sb) = soundboard {
            for (dst, &src) in out.iter_mut().zip(&sb[..need]) {
                *dst += src;
            }
        }
        let to = nv_dsp::db_to_lin(fader_db);
        let from = self.gain.replace(to).unwrap_or(to);
        if from != 1.0 || to != 1.0 {
            for (f, side) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let g = from + (to - from) * (f + 1) as f32 / frames as f32;
                *side = side.map(|s| s * g);
            }
        }
        self.limiter.set_params(limiter);
        self.limiter.process(out);
        self.limiter.reduction_db()
    }
}
