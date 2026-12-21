// Copied from libDF, the Rust crate of DeepFilterNet: https://github.com/Rikorose/DeepFilterNet
// (commit 7b14b895fe7fc42cab72b4a4c1e49c982bd6404b, file `libDF/src/lib.rs`).
// Copyright (c) 2021 Hendrik Schröter. Licensed under MIT OR Apache-2.0; used here under the MIT
// licence, see `crates/nv-enhance/LICENSE-libDF`.
//
// Changes for Norse Voice: only the parts the DF3 inference needs (STFT analysis and synthesis
// with the Vorbis window, the ERB filter bank, the ERB and complex feature normalisation and the
// ERB gain mask). Mono only. The FFT scratch buffers are kept in the state, so a frame does not
// allocate, and FFT errors are returned instead of panicking. Names follow Rust style.

//! DeepFilterNet signal processing, copied from libDF (see the header of this file).

pub(crate) mod tract;

use std::sync::Arc;

use num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use crate::error::{Error, Result};

/// Start values of the exponential mean normalisation of the ERB features, in dB (first and
/// last band; the bands in between are spread linearly).
pub(crate) const MEAN_NORM_INIT: [f32; 2] = [-60., -90.];
/// Start values of the unit normalisation of the complex features (first and last bin).
pub(crate) const UNIT_NORM_INIT: [f32; 2] = [0.001, 0.0001];

fn freq2erb(freq_hz: f32) -> f32 {
    9.265 * (freq_hz / (24.7 * 9.265)).ln_1p()
}

fn erb2freq(n_erb: f32) -> f32 {
    24.7 * 9.265 * ((n_erb / 9.265).exp() - 1.)
}

/// Widths (in FFT bins) of the `nb_bands` ERB bands. They add up to `fft_size / 2 + 1`.
pub(crate) fn erb_fb(
    sr: usize,
    fft_size: usize,
    nb_bands: usize,
    min_nb_freqs: usize,
) -> Vec<usize> {
    let nyq_freq = sr / 2;
    let freq_width = sr as f32 / fft_size as f32;
    let erb_low: f32 = freq2erb(0.);
    let erb_high: f32 = freq2erb(nyq_freq as f32);
    let mut erb = vec![0; nb_bands];
    let step = (erb_high - erb_low) / nb_bands as f32;
    let min_nb_freqs = min_nb_freqs as i32; // Minimum number of frequency bins per ERB band.
    let mut prev_freq = 0; // Last frequency bin of the previous ERB band.
    let mut freq_over = 0; // Bins already stored in previous ERB bands.
    for i in 1..nb_bands + 1 {
        let f = erb2freq(erb_low + i as f32 * step);
        let fb = (f / freq_width).round() as usize;
        let mut nb_freqs = fb as i32 - prev_freq as i32 - freq_over;
        if nb_freqs < min_nb_freqs {
            // Not enough bins in this band: enforce the minimum and remember the extra bins.
            freq_over = min_nb_freqs - nb_freqs;
            nb_freqs = min_nb_freqs;
        } else {
            freq_over = 0
        }
        erb[i - 1] = nb_freqs as usize;
        prev_freq = fb;
    }
    erb[nb_bands - 1] += 1; // There are fft_size / 2 + 1 bins.
    let total: usize = erb.iter().sum();
    let too_large = total.saturating_sub(fft_size / 2 + 1);
    if too_large > 0 {
        erb[nb_bands - 1] -= too_large;
    }
    debug_assert!(erb.iter().sum::<usize>() == fft_size / 2 + 1);
    erb
}

/// STFT state, ERB filter bank and feature normalisation for one mono stream (libDF `DFState`).
#[derive(Clone)]
pub(crate) struct DfState {
    pub(crate) frame_size: usize,  // hop size
    pub(crate) window_size: usize, // same as the FFT size
    pub(crate) freq_size: usize,   // fft_size / 2 + 1
    fft_forward: Arc<dyn RealToComplex<f32>>,
    fft_inverse: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    wnorm: f32,
    pub(crate) erb: Vec<usize>,
    analysis_mem: Vec<f32>,
    analysis_buf: Vec<f32>,
    analysis_scratch: Vec<Complex32>,
    synthesis_mem: Vec<f32>,
    synthesis_buf: Vec<f32>,
    synthesis_scratch: Vec<Complex32>,
    mean_norm_state: Vec<f32>,
    unit_norm_state: Vec<f32>,
}

impl DfState {
    /// `hop_size * 2` must not be larger than `fft_size`.
    pub(crate) fn new(
        sr: usize,
        fft_size: usize,
        hop_size: usize,
        nb_bands: usize,
        min_nb_freqs: usize,
    ) -> Result<Self> {
        if hop_size == 0 || hop_size * 2 > fft_size || nb_bands < 2 {
            return Err(Error::Model(format!(
                "unusable STFT sizes: fft {fft_size}, hop {hop_size}, {nb_bands} bands"
            )));
        }
        let mut planner = RealFftPlanner::<f32>::new();
        let frame_size = hop_size;
        let window_size = fft_size;
        let window_size_h = fft_size / 2;
        let freq_size = fft_size / 2 + 1;
        let forward = planner.plan_fft_forward(fft_size);
        let backward = planner.plan_fft_inverse(fft_size);
        let analysis_scratch = forward.make_scratch_vec();
        let synthesis_scratch = backward.make_scratch_vec();
        let analysis_buf = forward.make_input_vec();
        let synthesis_buf = backward.make_output_vec();

        let erb = erb_fb(sr, fft_size, nb_bands, min_nb_freqs);

        let pi = std::f64::consts::PI;
        // The Vorbis window: sin(pi/2 * sin^2(pi * n / N)).
        let mut window = vec![0.0; fft_size];
        for (i, w) in window.iter_mut().enumerate() {
            let sin = (0.5 * pi * (i as f64 + 0.5) / window_size_h as f64).sin();
            *w = (0.5 * pi * sin * sin).sin() as f32;
        }
        let wnorm = 1. / (window_size.pow(2) as f32 / (2 * frame_size) as f32);

        Ok(DfState {
            frame_size,
            window_size,
            freq_size,
            fft_forward: forward,
            fft_inverse: backward,
            erb,
            analysis_mem: vec![0.; fft_size - frame_size],
            analysis_buf,
            analysis_scratch,
            synthesis_mem: vec![0.; fft_size - frame_size],
            synthesis_buf,
            synthesis_scratch,
            window,
            wnorm,
            mean_norm_state: Vec::new(),
            unit_norm_state: Vec::new(),
        })
    }

    pub(crate) fn init_norm_states(&mut self, nb_df_freqs: usize) {
        let [min, max] = MEAN_NORM_INIT;
        let nb_erb = self.erb.len();
        let step = (max - min) / (nb_erb - 1) as f32;
        self.mean_norm_state = (0..nb_erb).map(|i| min + i as f32 * step).collect();

        let [min, max] = UNIT_NORM_INIT;
        let step = (max - min) / (nb_df_freqs.max(2) - 1) as f32;
        self.unit_norm_state = (0..nb_df_freqs).map(|i| min + i as f32 * step).collect();
    }

    /// One hop of input (`frame_size` samples) to one spectrum (`freq_size` bins).
    pub(crate) fn analysis(&mut self, input: &[f32], output: &mut [Complex32]) -> Result<()> {
        debug_assert_eq!(input.len(), self.frame_size);
        debug_assert_eq!(output.len(), self.freq_size);
        let split = self.window_size - self.frame_size;
        let (buf_first, buf_second) = self.analysis_buf.split_at_mut(split);
        let (window_first, window_second) = self.window.split_at(split);
        // First part of the window on the previous input.
        for ((x, &y), &w) in buf_first
            .iter_mut()
            .zip(&self.analysis_mem)
            .zip(window_first)
        {
            *x = y * w;
        }
        // Second part of the window on the new input.
        for ((x, &y), &w) in buf_second.iter_mut().zip(input).zip(window_second) {
            *x = y * w;
        }
        // Keep the newest input for the next frame.
        let analysis_split = self.analysis_mem.len() - self.frame_size;
        if analysis_split > 0 {
            self.analysis_mem.rotate_left(self.frame_size);
        }
        self.analysis_mem[analysis_split..].copy_from_slice(input);
        self.fft_forward
            .process_with_scratch(&mut self.analysis_buf, output, &mut self.analysis_scratch)
            .map_err(|e| Error::Model(format!("forward FFT failed: {e}")))?;
        // The normalisation is applied in the analysis only.
        let norm = self.wnorm;
        for x in output.iter_mut() {
            *x *= norm;
        }
        Ok(())
    }

    /// One spectrum back to one hop of output, with overlap-add. `input` is used as scratch.
    pub(crate) fn synthesis(&mut self, input: &mut [Complex32], output: &mut [f32]) -> Result<()> {
        debug_assert_eq!(input.len(), self.freq_size);
        debug_assert_eq!(output.len(), self.frame_size);
        match self.fft_inverse.process_with_scratch(
            input,
            &mut self.synthesis_buf,
            &mut self.synthesis_scratch,
        ) {
            // A non-zero imaginary part in the DC or Nyquist bin is ignored, as in libDF.
            Ok(()) | Err(realfft::FftError::InputValues(_, _)) => {}
            Err(e) => return Err(Error::Model(format!("inverse FFT failed: {e}"))),
        }
        for (x, &w) in self.synthesis_buf.iter_mut().zip(&self.window) {
            *x *= w;
        }
        let (x_first, x_second) = self.synthesis_buf.split_at(self.frame_size);
        for ((out, &xi), &mem) in output.iter_mut().zip(x_first).zip(&self.synthesis_mem) {
            *out = xi + mem;
        }
        let split = self.synthesis_mem.len() - self.frame_size;
        if split > 0 {
            self.synthesis_mem.rotate_left(self.frame_size);
        }
        let (s_first, s_second) = self.synthesis_mem.split_at_mut(split);
        let (xs_first, xs_second) = x_second.split_at(split);
        for (mem, &xi) in s_first.iter_mut().zip(xs_first) {
            *mem += xi; // Overlap-add for the next frame.
        }
        for (mem, &xi) in s_second.iter_mut().zip(xs_second) {
            *mem = xi; // Overwrite the shifted part.
        }
        Ok(())
    }

    /// ERB features: band power in dB, exponential mean normalisation, scaled by 1/40.
    pub(crate) fn feat_erb(&mut self, input: &[Complex32], alpha: f32, output: &mut [f32]) {
        compute_band_corr(output, input, &self.erb);
        for o in output.iter_mut() {
            *o = (*o + 1e-10).log10() * 10.;
        }
        for (x, s) in output.iter_mut().zip(self.mean_norm_state.iter_mut()) {
            *s = *x * (1. - alpha) + *s * alpha;
            *x -= *s;
            *x /= 40.;
        }
    }

    /// Complex features for the deep filter, unit normalised, written as all real parts followed
    /// by all imaginary parts (the encoder's `[1, 2, 1, nb_df]` input layout).
    pub(crate) fn feat_cplx_t(&mut self, input: &[Complex32], alpha: f32, output: &mut [f32]) {
        debug_assert_eq!(input.len(), self.unit_norm_state.len());
        debug_assert_eq!(output.len(), 2 * input.len());
        let (o_re, o_im) = output.split_at_mut(input.len());
        for (((x, s), re), im) in input
            .iter()
            .zip(self.unit_norm_state.iter_mut())
            .zip(o_re.iter_mut())
            .zip(o_im.iter_mut())
        {
            *s = x.norm() * (1. - alpha) + *s * alpha;
            let d = s.sqrt();
            *re = x.re / d;
            *im = x.im / d;
        }
    }

    /// Multiplies every bin by the gain of its ERB band.
    pub(crate) fn apply_mask(&self, spec: &mut [Complex32], gains: &[f32]) {
        let mut start = 0;
        for (&band_size, &g) in self.erb.iter().zip(gains) {
            for x in &mut spec[start..start + band_size] {
                *x *= g;
            }
            start += band_size;
        }
    }

    /// Mean power per ERB band (used by the fake model too).
    pub(crate) fn band_power(&self, spec: &[Complex32], out: &mut [f32]) {
        compute_band_corr(out, spec, &self.erb);
    }
}

fn compute_band_corr(out: &mut [f32], x: &[Complex32], erb_fb: &[usize]) {
    debug_assert_eq!(erb_fb.len(), out.len());
    let mut start = 0;
    for (&band_size, out_b) in erb_fb.iter().zip(out.iter_mut()) {
        let k = 1. / band_size as f32;
        let mut acc = 0.0;
        for v in &x[start..start + band_size] {
            acc += (v.re * v.re + v.im * v.im) * k;
        }
        *out_b = acc;
        start += band_size;
    }
}

/// libDF `calc_norm_alpha`: the smoothing factor for a time constant `tau` in seconds, rounded
/// to the first precision that is below 1.
pub(crate) fn calc_norm_alpha(sr: usize, hop_size: usize, tau: f32) -> f32 {
    let dt = hop_size as f32 / sr as f32;
    let alpha = f32::exp(-dt / tau);
    let mut a = 1.0;
    let mut precision = 3;
    while a >= 1.0 && precision < 10 {
        a = (alpha * 10i32.pow(precision) as f32).round() / 10i32.pow(precision) as f32;
        precision += 1;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erb_bands_cover_all_bins() {
        let erb = erb_fb(48_000, 960, 32, 2);
        assert_eq!(erb.len(), 32);
        assert_eq!(erb.iter().sum::<usize>(), 481);
        assert!(erb.iter().all(|&w| w >= 2));
    }

    #[test]
    fn stft_reconstructs_the_input_after_one_window() {
        let mut st = DfState::new(48_000, 960, 480, 32, 2).unwrap();
        let x: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 0.013).sin() * 0.5 + (i as f32 * 0.0007).cos() * 0.2)
            .collect();
        let mut y = vec![0.0f32; x.len()];
        let mut spec = vec![Complex32::default(); 481];
        for (xi, yo) in x
            .as_chunks::<480>()
            .0
            .iter()
            .zip(y.as_chunks_mut::<480>().0.iter_mut())
        {
            st.analysis(xi, &mut spec).unwrap();
            st.synthesis(&mut spec, yo).unwrap();
        }
        // The STFT delay is fft_size - hop_size = 480 samples.
        let err = x[..x.len() - 480]
            .iter()
            .zip(&y[480..])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 1e-4, "max error {err}");
    }

    #[test]
    fn norm_alpha_matches_libdf_for_df3() {
        // DF3: sr 48000, hop 480, norm_tau 1.
        assert_eq!(calc_norm_alpha(48_000, 480, 1.0), 0.99);
    }
}
