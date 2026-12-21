// Copied from libDF, the Rust crate of DeepFilterNet: https://github.com/Rikorose/DeepFilterNet
// (commit 7b14b895fe7fc42cab72b4a4c1e49c982bd6404b, file `libDF/src/tract.rs`).
// Copyright (c) 2021 Hendrik Schröter. Licensed under MIT OR Apache-2.0; used here under the MIT
// licence, see `crates/nv-enhance/LICENSE-libDF`.
//
// Changes for Norse Voice:
// * ported from tract 0.21 to tract 0.23 (symbol scope, `with_outputs_by_name`, `into_runnable`);
// * mono only, so the mask reduction over channels is gone;
// * the graphs are prepared once (`Df3Graphs`) and every chunk gets a fresh `Df3Session` that
//   shares them, so chunks can run on several threads;
// * no `unsafe`: the spectra live in `Vec<Complex32>` and the tensors are built with
//   `Tensor::from_shape` instead of casting raw pointers;
// * `anyhow`, `ini` and `ndarray` are replaced by our error type, a tiny INI reader and slices;
// * the "attenuation limit of 0 dB" shortcut (which returned the input without the model delay)
//   is handled by the caller, and the post-filter (off by default in libDF) is left out.

//! DeepFilterNet3 inference with tract (libDF `DfTract`, see the header of this file).

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::Arc;

use num_complex::Complex32;
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::internal::*;
use tract_onnx::tract_hir::shapefactoid;
use tract_pulse::internal::PulsedModelExt;
use tract_pulse::model::PulsedModel;

use super::{DfState, calc_norm_alpha};
use crate::error::{Error, Result};
use crate::model::ModelFiles;

type Plan = Arc<TypedSimplePlan>;

/// Thresholds on the local SNR estimate (dB) that decide which stages run. These are the
/// defaults of libDF's `deep-filter` command (`enhance_wav.rs`).
const MIN_DB_THRESH: f32 = -15.;
const MAX_DB_ERB_THRESH: f32 = 35.;
const MAX_DB_DF_THRESH: f32 = 35.;

/// The numbers from the model's `config.ini` that the inference needs.
#[derive(Clone, Debug)]
pub(crate) struct Df3Params {
    pub(crate) sr: usize,
    pub(crate) fft_size: usize,
    pub(crate) hop_size: usize,
    pub(crate) nb_erb: usize,
    pub(crate) nb_df: usize,
    pub(crate) min_nb_erb_freqs: usize,
    pub(crate) df_order: usize,
    pub(crate) conv_lookahead: usize,
    pub(crate) lookahead: usize,
    pub(crate) conv_ch: usize,
    pub(crate) alpha: f32,
}

impl Df3Params {
    fn from_ini(text: &str) -> Result<Self> {
        let ini = Ini::parse(text);
        let model = ini
            .get("train", "model")
            .ok_or_else(|| bad("config.ini has no [train] model"))?;
        match model {
            "deepfilternet3" => {}
            "deepfilternet2" => return Err(bad("DeepFilterNet2 models are not supported")),
            other => return Err(bad(&format!("unsupported model type {other}"))),
        }
        let df = |key: &str| ini.get("df", key);
        let net = |key: &str| ini.get("deepfilternet", key);
        let num = |v: Option<&str>, key: &str| -> Result<usize> {
            v.ok_or_else(|| bad(&format!("config.ini has no {key}")))?
                .parse::<usize>()
                .map_err(|_| bad(&format!("config.ini: {key} is not a number")))
        };
        let sr = num(df("sr"), "sr")?;
        let hop_size = num(df("hop_size"), "hop_size")?;
        let fft_size = num(df("fft_size"), "fft_size")?;
        let min_nb_erb_freqs = num(df("min_nb_erb_freqs"), "min_nb_erb_freqs")?;
        let nb_erb = num(df("nb_erb"), "nb_erb")?;
        let nb_df = num(df("nb_df"), "nb_df")?;
        let df_order = num(df("df_order").or_else(|| net("df_order")), "df_order")?;
        let conv_lookahead = num(net("conv_lookahead"), "conv_lookahead")?;
        let df_lookahead = num(
            df("df_lookahead").or_else(|| net("df_lookahead")),
            "df_lookahead",
        )?;
        let conv_ch = num(net("conv_ch"), "conv_ch")?;
        let alpha = if let Some(a) = df("norm_alpha") {
            a.parse::<f32>()
                .map_err(|_| bad("config.ini: norm_alpha is not a number"))?
        } else {
            let tau = df("norm_tau")
                .ok_or_else(|| bad("config.ini has neither norm_alpha nor norm_tau"))?
                .parse::<f32>()
                .map_err(|_| bad("config.ini: norm_tau is not a number"))?;
            calc_norm_alpha(sr, hop_size, tau)
        };
        if hop_size == 0
            || fft_size < 2 * hop_size
            || nb_erb < 4
            || nb_df == 0
            || nb_df > fft_size / 2 + 1
            || df_order == 0
            || conv_ch == 0
        {
            return Err(bad("config.ini has unusable sizes"));
        }
        Ok(Df3Params {
            sr,
            fft_size,
            hop_size,
            nb_erb,
            nb_df,
            min_nb_erb_freqs,
            df_order,
            conv_lookahead,
            lookahead: conv_lookahead.max(df_lookahead),
            conv_ch,
            alpha,
        })
    }

    /// Samples between an input sample and the output sample it becomes: the STFT delay plus the
    /// model lookahead (libDF `enhance_wav.rs`, `--compensate-delay`).
    pub(crate) fn delay(&self) -> usize {
        self.fft_size - self.hop_size + self.lookahead * self.hop_size
    }
}

fn bad(msg: &str) -> Error {
    Error::Model(msg.to_string())
}

fn tract_err(what: &str) -> impl Fn(TractError) -> Error + '_ {
    move |e| Error::Model(format!("{what}: {e:#}"))
}

/// The three optimised DF3 graphs, prepared once and shared by all sessions.
pub(crate) struct Df3Graphs {
    pub(crate) params: Df3Params,
    enc: Plan,
    erb_dec: Plan,
    df_dec: Plan,
    /// `Some(g)`: mix `g` of the noisy spectrum back in (libDF `atten_lim`).
    atten_lim: Option<f32>,
}

impl Df3Graphs {
    /// Loads and optimises the graphs. `atten_limit_db` of 100 or more means no limit.
    pub(crate) fn new(files: &ModelFiles, atten_limit_db: f32) -> Result<Self> {
        let params = Df3Params::from_ini(&files.config)?;
        let enc = init_encoder(&files.enc, &params).map_err(tract_err("encoder"))?;
        let erb_dec =
            init_erb_decoder(&files.erb_dec, &params).map_err(tract_err("ERB decoder"))?;
        let df_dec = init_df_decoder(&files.df_dec, &params).map_err(tract_err("DF decoder"))?;
        let lim = atten_limit_db.abs();
        let atten_lim = if lim >= 100. {
            None
        } else {
            Some(10f32.powf(-lim / 20.))
        };
        Ok(Df3Graphs {
            params,
            enc,
            erb_dec,
            df_dec,
            atten_lim,
        })
    }

    /// A fresh streaming state: zeroed buffers and the start values of the normalisation.
    pub(crate) fn session(&self) -> Result<Df3Session> {
        let p = &self.params;
        let n_freqs = p.fft_size / 2 + 1;
        let mut state = DfState::new(p.sr, p.fft_size, p.hop_size, p.nb_erb, p.min_nb_erb_freqs)?;
        state.init_norm_states(p.nb_df);
        let zero = vec![Complex32::default(); n_freqs];
        let rolling_y = (0..p.df_order + p.conv_lookahead)
            .map(|_| zero.clone())
            .collect();
        let rolling_x = (0..p.df_order.max(p.lookahead))
            .map(|_| zero.clone())
            .collect();
        Ok(Df3Session {
            enc: SimpleState::new(&self.enc).map_err(tract_err("encoder state"))?,
            erb_dec: SimpleState::new(&self.erb_dec).map_err(tract_err("ERB decoder state"))?,
            df_dec: SimpleState::new(&self.df_dec).map_err(tract_err("DF decoder state"))?,
            params: p.clone(),
            atten_lim: self.atten_lim,
            state,
            spec: zero.clone(),
            spec_enh: zero,
            erb_feat: vec![0.0; p.nb_erb],
            cplx_feat: vec![0.0; 2 * p.nb_df],
            rolling_y,
            rolling_x,
            skip_counter: 0,
        })
    }
}

/// The streaming state of one mono stream (libDF `DfTract` with one channel).
pub(crate) struct Df3Session {
    enc: TypedSimpleState,
    erb_dec: TypedSimpleState,
    df_dec: TypedSimpleState,
    params: Df3Params,
    atten_lim: Option<f32>,
    state: DfState,
    /// The spectrum of the newest frame.
    spec: Vec<Complex32>,
    /// The enhanced spectrum that is synthesised.
    spec_enh: Vec<Complex32>,
    erb_feat: Vec<f32>,
    cplx_feat: Vec<f32>,
    /// Stage-1 (gains) spectra, newest last.
    rolling_y: VecDeque<Vec<Complex32>>,
    /// Noisy spectra, newest last.
    rolling_x: VecDeque<Vec<Complex32>>,
    /// Counts quiet frames; after more than 5 the output is zero and the state is held.
    skip_counter: usize,
}

impl Df3Session {
    /// One hop of noisy input to one hop of enhanced output (delayed by `params.delay()`).
    /// Returns the local SNR estimate in dB.
    pub(crate) fn process(&mut self, noisy: &[f32], enh: &mut [f32]) -> Result<f32> {
        let p = &self.params;
        debug_assert_eq!(noisy.len(), p.hop_size);
        debug_assert_eq!(enh.len(), p.hop_size);
        let e: f32 = noisy.iter().map(|x| x * x).sum();
        let rms = e / noisy.len() as f32;
        if rms < 1e-7 {
            self.skip_counter += 1;
        } else {
            self.skip_counter = 0;
        }
        if self.skip_counter > 5 {
            enh.fill(0.);
            return Ok(-15.);
        }

        // Signal model: y = f(s + n) = f(x).
        self.state.analysis(noisy, &mut self.spec)?;
        let mut old_y = self.rolling_y.pop_front().unwrap_or_default();
        old_y.clear();
        old_y.extend_from_slice(&self.spec);
        self.rolling_y.push_back(old_y);
        let mut old_x = self.rolling_x.pop_front().unwrap_or_default();
        old_x.clear();
        old_x.extend_from_slice(&self.spec);
        self.rolling_x.push_back(old_x);

        let (lsnr, gains, coefs) = self.process_raw()?;
        let p = &self.params;

        // Stage 1: ERB gains on the frame that the lookahead has caught up with.
        let target = p.df_order - 1;
        if let Some(gains) = gains {
            let spec = &mut self.rolling_y[target];
            self.state.apply_mask(spec, &gains);
            self.skip_counter = 0;
        } else {
            // Skipped because of the local SNR.
            self.skip_counter += 1;
        }
        // The upper bins keep the stage-1 spectrum.
        self.spec_enh.copy_from_slice(&self.rolling_y[target]);
        // Stage 2: deep filtering of the lower `nb_df` bins.
        if let Some(coefs) = coefs {
            deep_filter(
                &self.rolling_x,
                &coefs,
                p.nb_df,
                p.df_order,
                &mut self.spec_enh,
            );
        }
        // Limit the attenuation by mixing some of the noisy spectrum back in.
        if let Some(lim) = self.atten_lim {
            let noisy_ix = p.lookahead.max(p.df_order) - p.lookahead - 1;
            let noisy = &self.rolling_x[noisy_ix];
            for (e, n) in self.spec_enh.iter_mut().zip(noisy) {
                *e = *e * (1. - lim) + *n * lim;
            }
        }
        self.state.synthesis(&mut self.spec_enh, enh)?;
        Ok(lsnr)
    }

    /// Runs the encoder and, depending on the local SNR, the decoders. Returns the local SNR,
    /// the ERB gains (`nb_erb`) and the DF coefficients (`nb_df * df_order` complex values,
    /// frequency-major).
    #[allow(clippy::type_complexity)]
    fn process_raw(&mut self) -> Result<(f32, Option<Vec<f32>>, Option<Vec<Complex32>>)> {
        let p = &self.params;
        self.state.feat_erb(&self.spec, p.alpha, &mut self.erb_feat);
        self.state
            .feat_cplx_t(&self.spec[..p.nb_df], p.alpha, &mut self.cplx_feat);

        let feat_erb = Tensor::from_shape(&[1, 1, 1, p.nb_erb], &self.erb_feat)
            .map_err(tract_err("ERB features"))?;
        let feat_spec = Tensor::from_shape(&[1, 2, 1, p.nb_df], &self.cplx_feat)
            .map_err(tract_err("complex features"))?;
        let mut enc_out = self
            .enc
            .run(tvec!(feat_erb.into_tvalue(), feat_spec.into_tvalue()))
            .map_err(tract_err("encoder"))?;
        if enc_out.len() != 7 {
            return Err(bad("the encoder must have 7 outputs"));
        }
        // Outputs: e0, e1, e2, e3, emb, c0, lsnr.
        let lsnr = *enc_out[6]
            .try_as_plain_ram()
            .and_then(|v| v.to_scalar::<f32>())
            .map_err(tract_err("lsnr"))?;
        let c0 = enc_out.remove(5);
        let emb = enc_out.remove(4);
        let e3 = enc_out.remove(3);
        let e2 = enc_out.remove(2);
        let e1 = enc_out.remove(1);
        let e0 = enc_out.remove(0);

        let (apply_gains, apply_gain_zeros, apply_df) = apply_stages(lsnr);

        let gains = if apply_gains {
            let out = self
                .erb_dec
                .run(tvec!(emb.clone(), e3, e2, e1, e0))
                .map_err(tract_err("ERB decoder"))?;
            let m = out
                .first()
                .ok_or_else(|| bad("the ERB decoder has no output"))?;
            let v = m
                .try_as_plain_ram()
                .and_then(|v| v.as_slice::<f32>())
                .map_err(tract_err("ERB gains"))?;
            if v.len() != p.nb_erb {
                return Err(bad("the ERB decoder gave the wrong number of gains"));
            }
            Some(v.to_vec())
        } else if apply_gain_zeros {
            Some(vec![0.0; p.nb_erb])
        } else {
            None
        };

        let coefs = if apply_df {
            let out = self
                .df_dec
                .run(tvec!(emb, c0))
                .map_err(tract_err("DF decoder"))?;
            let c = out
                .first()
                .ok_or_else(|| bad("the DF decoder has no output"))?;
            let v = c
                .try_as_plain_ram()
                .and_then(|v| v.as_slice::<f32>())
                .map_err(tract_err("DF coefficients"))?;
            if v.len() != p.nb_df * p.df_order * 2 {
                return Err(bad("the DF decoder gave the wrong number of coefficients"));
            }
            Some(
                v.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[re, im]| Complex32::new(re, im))
                    .collect(),
            )
        } else {
            None
        };
        Ok((lsnr, gains, coefs))
    }
}

/// Which stages to run for a local SNR estimate: (gains, zero gains, deep filter).
fn apply_stages(lsnr: f32) -> (bool, bool, bool) {
    if lsnr < MIN_DB_THRESH {
        // Only noise: a zero mask.
        (false, true, false)
    } else if lsnr > MAX_DB_ERB_THRESH {
        // Clean speech: no processing.
        (false, false, false)
    } else if lsnr > MAX_DB_DF_THRESH {
        // A little noise: stage 1 only.
        (true, false, false)
    } else {
        // Noisy speech: both stages.
        (true, false, true)
    }
}

/// Deep filtering: `out[f] = sum_t spec[t][f] * coefs[f][t]` for the lower `nb_df` bins, over the
/// oldest `df_order` frames of `spec`.
fn deep_filter(
    spec: &VecDeque<Vec<Complex32>>,
    coefs: &[Complex32],
    nb_df: usize,
    df_order: usize,
    out: &mut [Complex32],
) {
    out[..nb_df].fill(Complex32::default());
    for (t, frame) in spec.iter().take(df_order).enumerate() {
        for (f, (o, s)) in out[..nb_df].iter_mut().zip(&frame[..nb_df]).enumerate() {
            *o += *s * coefs[f * df_order + t];
        }
    }
}

fn load(bytes: &[u8]) -> TractResult<InferenceModel> {
    tract_onnx::onnx()
        .with_ignore_output_shapes(true)
        .model_for_read(&mut Cursor::new(bytes))
}

fn pulse(model: InferenceModel, s: Symbol) -> TractResult<Plan> {
    let mut m = model.into_typed()?;
    m.declutter()?;
    let pulsed = PulsedModel::new(&m, s, &1.to_dim())?;
    pulsed.into_typed()?.into_optimized()?.into_runnable()
}

fn init_encoder(bytes: &[u8], p: &Df3Params) -> TractResult<Plan> {
    let mut m = load(bytes)?;
    let s = m.symbols.sym("S");
    let (nb_erb, nb_df) = (p.nb_erb, p.nb_df);
    let feat_erb = InferenceFact::dt_shape(f32::datum_type(), shapefactoid!(1, 1, s, nb_erb));
    let feat_spec = InferenceFact::dt_shape(f32::datum_type(), shapefactoid!(1, 2, s, nb_df));
    m = m
        .with_input_fact(0, feat_erb)?
        .with_input_fact(1, feat_spec)?
        .with_input_names(["feat_erb", "feat_spec"])?
        .with_outputs_by_name(["e0", "e1", "e2", "e3", "emb", "c0", "lsnr"])?;
    m.analyse(true)?;
    pulse(m, s)
}

fn init_erb_decoder(bytes: &[u8], p: &Df3Params) -> TractResult<Plan> {
    let mut m = load(bytes)?;
    let s = m.symbols.sym("S");
    let (ch, nb_erb) = (p.conv_ch, p.nb_erb);
    let (e3f, e1f) = (nb_erb / 4, nb_erb / 2);
    let n_hidden = ch * nb_erb / 4;
    let f32t = f32::datum_type();
    let emb = InferenceFact::dt_shape(f32t, shapefactoid!(1, s, n_hidden));
    let e3 = InferenceFact::dt_shape(f32t, shapefactoid!(1, ch, s, e3f));
    let e2 = InferenceFact::dt_shape(f32t, shapefactoid!(1, ch, s, e3f));
    let e1 = InferenceFact::dt_shape(f32t, shapefactoid!(1, ch, s, e1f));
    let e0 = InferenceFact::dt_shape(f32t, shapefactoid!(1, ch, s, nb_erb));
    m = m
        .with_input_fact(0, emb)?
        .with_input_fact(1, e3)?
        .with_input_fact(2, e2)?
        .with_input_fact(3, e1)?
        .with_input_fact(4, e0)?
        .with_input_names(["emb", "e3", "e2", "e1", "e0"])?
        .with_outputs_by_name(["m"])?;
    m.analyse(true)?;
    pulse(m, s)
}

fn init_df_decoder(bytes: &[u8], p: &Df3Params) -> TractResult<Plan> {
    let mut m = load(bytes)?;
    let s = m.symbols.sym("S");
    let (ch, nb_df) = (p.conv_ch, p.nb_df);
    let n_hidden = ch * p.nb_erb / 4;
    let f32t = f32::datum_type();
    let emb = InferenceFact::dt_shape(f32t, shapefactoid!(1, s, n_hidden));
    let c0 = InferenceFact::dt_shape(f32t, shapefactoid!(1, ch, s, nb_df));
    m = m
        .with_input_fact(0, emb)?
        .with_input_fact(1, c0)?
        .with_input_names(["emb", "c0"])?
        .with_outputs_by_name(["coefs"])?;
    m.analyse(true)?;
    pulse(m, s)
}

/// A minimal INI reader: `[section]` headers and `key = value` lines; `#` and `;` start
/// comments. Enough for the model's `config.ini` (libDF uses the `rust-ini` crate).
struct Ini {
    values: HashMap<(String, String), String>,
}

impl Ini {
    fn parse(text: &str) -> Self {
        let mut values = HashMap::new();
        let mut section = String::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_string();
            } else if let Some((k, v)) = line.split_once('=') {
                values.insert(
                    (section.clone(), k.trim().to_string()),
                    v.trim().to_string(),
                );
            }
        }
        Ini { values }
    }

    fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.values
            .get(&(section.to_string(), key.to_string()))
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "[train]\nmodel = deepfilternet3\n\n[df]\nsr = 48000\nfft_size = 960\n\
        hop_size = 480\nnb_erb = 32\nnb_df = 96\nnorm_tau = 1\nmin_nb_erb_freqs = 2\n\
        df_order = 5\ndf_lookahead = 2\n\n[deepfilternet]\nconv_lookahead = 2\nconv_ch = 64\n";

    #[test]
    fn reads_the_df3_config() {
        let p = Df3Params::from_ini(CONFIG).unwrap();
        assert_eq!(p.sr, 48_000);
        assert_eq!(p.hop_size, 480);
        assert_eq!(p.lookahead, 2);
        assert_eq!(p.alpha, 0.99);
        // 480 samples of STFT delay plus 2 hops of lookahead: 30 ms.
        assert_eq!(p.delay(), 1440);
    }

    #[test]
    fn refuses_other_models() {
        let cfg = CONFIG.replace("deepfilternet3", "deepfilternet2");
        assert!(Df3Params::from_ini(&cfg).is_err());
        assert!(Df3Params::from_ini("[df]\nsr = 48000\n").is_err());
    }

    #[test]
    fn deep_filter_sums_over_the_oldest_frames() {
        let nb_df = 2;
        let order = 2;
        let spec: VecDeque<Vec<Complex32>> = vec![
            vec![Complex32::new(1., 0.); 3],
            vec![Complex32::new(0., 1.); 3],
            vec![Complex32::new(5., 5.); 3],
        ]
        .into();
        let coefs = vec![Complex32::new(2., 0.); nb_df * order];
        let mut out = vec![Complex32::new(9., 9.); 3];
        deep_filter(&spec, &coefs, nb_df, order, &mut out);
        assert_eq!(out[0], Complex32::new(2., 2.));
        assert_eq!(out[1], Complex32::new(2., 2.));
        // Bins above nb_df are left alone.
        assert_eq!(out[2], Complex32::new(9., 9.));
    }
}
