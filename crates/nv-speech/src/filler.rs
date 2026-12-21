//! Hesitations: filler words and voiced gaps (research 06, 4.5).
//!
//! * **Filler words** come from per-language lists. A word is lower-cased, stripped of
//!   punctuation and repeated letters are folded ("Ehhh..." becomes "eh"), then looked up.
//!   Norwegian "er" (is) and "å" are real words and never fillers; English "er" is.
//! * **Voiced gaps:** Whisper often drops hesitations. A stretch of at least [`MIN_GAP_S`] between
//!   two words where the signal is loud enough and periodic (a pitch between 60 and 400 Hz, found
//!   by normalised autocorrelation) becomes a [`GapKind::PossibleFiller`]. Breath and other noise
//!   are not periodic and are left alone (breaths have their own tool, D17.24).

use crate::energy::Envelope;
use crate::transcript::{Gap, GapKind, Word, round_ms};

/// Norwegian fillers (bokmål and nynorsk), already folded.
pub const FILLERS_NB: &[&str] = &["eh", "ehm", "øh", "øhm", "æh", "æhm", "hm", "m"];
/// English fillers, already folded.
pub const FILLERS_EN: &[&str] = &["uh", "um", "uhm", "er", "erm", "hm", "m"];
/// Shortest voiced gap that counts, in seconds.
pub const MIN_GAP_S: f64 = 0.150;
/// Analysis frame and hop for voicing, in seconds.
const FRAME_S: f64 = 0.040;
const STEP_S: f64 = 0.010;
/// Distance kept from the words on each side, in seconds.
const EDGE_S: f64 = 0.020;
/// Normalised autocorrelation that counts as periodic.
const VOICED_R: f32 = 0.6;
/// Level above the noise floor (dB) and absolute minimum (dBFS) for voice.
const ABOVE_FLOOR_DB: f32 = 12.0;
const MIN_LEVEL_DB: f32 = -60.0;
/// Pitch range in Hz.
const F0_MIN: f64 = 60.0;
const F0_MAX: f64 = 400.0;

/// Lower case, letters and digits only, repeated letters folded.
pub fn fold(text: &str) -> String {
    let mut out = String::new();
    let mut last: Option<char> = None;
    for c in text.chars().flat_map(char::to_lowercase) {
        if !c.is_alphanumeric() {
            continue;
        }
        if last != Some(c) {
            out.push(c);
        }
        last = Some(c);
    }
    out
}

/// True when `text` is a filler word in `language` (`nb`, `nn`, `no`, `en`; anything else uses
/// both lists without the words that are real words in one of the languages).
pub fn is_filler(text: &str, language: &str) -> bool {
    let f = fold(text);
    if f.is_empty() {
        return false;
    }
    match language {
        "nb" | "nn" | "no" => FILLERS_NB.contains(&f.as_str()),
        "en" => FILLERS_EN.contains(&f.as_str()),
        _ => {
            const AMBIGUOUS: &[&str] = &["er"];
            !AMBIGUOUS.contains(&f.as_str())
                && (FILLERS_NB.contains(&f.as_str()) || FILLERS_EN.contains(&f.as_str()))
        }
    }
}

/// Sets `filler` on every word that is in the list for `language`.
pub fn mark_fillers(words: &mut [Word], language: &str) {
    for w in words {
        w.filler = is_filler(&w.text, language);
    }
}

fn frame_db(x: &[f32]) -> f32 {
    if x.is_empty() {
        return crate::energy::SILENCE_DB;
    }
    let ms: f64 = x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len() as f64;
    if ms <= 1e-12 {
        crate::energy::SILENCE_DB
    } else {
        (10.0 * ms.log10()) as f32
    }
}

/// Highest normalised autocorrelation for lags in `lags`, after removing the mean.
fn periodicity(x: &[f32], lags: std::ops::RangeInclusive<usize>) -> f32 {
    let mean = x.iter().sum::<f32>() / x.len().max(1) as f32;
    let y: Vec<f32> = x.iter().map(|v| v - mean).collect();
    let mut best = 0.0f32;
    for lag in lags {
        if lag >= y.len() {
            break;
        }
        let (a, b) = (&y[..y.len() - lag], &y[lag..]);
        let mut xy = 0.0f64;
        let mut xx = 0.0f64;
        let mut yy = 0.0f64;
        for (p, q) in a.iter().zip(b) {
            xy += f64::from(*p) * f64::from(*q);
            xx += f64::from(*p) * f64::from(*p);
            yy += f64::from(*q) * f64::from(*q);
        }
        if xx > 0.0 && yy > 0.0 {
            best = best.max((xy / (xx * yy).sqrt()) as f32);
        }
    }
    best
}

/// Voiced gaps between the (snapped) words. `audio` is the mono signal at `rate` the words were
/// found in; `env` its envelope (for the noise floor). Only the gaps are analysed, so this is
/// cheap even for long takes.
pub fn find_voiced_gaps(words: &[Word], audio: &[f32], rate: u32, env: &Envelope) -> Vec<Gap> {
    let rate_f = f64::from(rate.max(1));
    let threshold = (env.noise_floor_db() + ABOVE_FLOOR_DB).max(MIN_LEVEL_DB);
    let frame = (FRAME_S * rate_f).round() as usize;
    let lag_lo = (rate_f / F0_MAX).floor() as usize;
    let lag_hi = (rate_f / F0_MIN).ceil() as usize;
    let mut gaps = Vec::new();
    for pair in words.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let lo = a.end + EDGE_S;
        let hi = b.start - EDGE_S;
        if hi - lo < MIN_GAP_S {
            continue;
        }
        // Frame centres every STEP_S that keep the whole frame inside [lo, hi].
        let first = lo + FRAME_S / 2.0;
        let mut flags: Vec<(f64, bool)> = Vec::new();
        let mut c = first;
        while c + FRAME_S / 2.0 <= hi + 1e-9 {
            let s = ((c - FRAME_S / 2.0) * rate_f).round().max(0.0) as usize;
            let e = (s + frame).min(audio.len());
            let voiced = e > s
                && frame_db(&audio[s..e]) >= threshold
                && periodicity(&audio[s..e], lag_lo..=lag_hi) >= VOICED_R;
            flags.push((c, voiced));
            c += STEP_S;
        }
        // Bridge single unvoiced frames inside a voiced run.
        for k in 1..flags.len().saturating_sub(1) {
            if !flags[k].1 && flags[k - 1].1 && flags[k + 1].1 {
                flags[k].1 = true;
            }
        }
        let mut best: Option<(f64, f64)> = None;
        let mut k = 0;
        while k < flags.len() {
            if !flags[k].1 {
                k += 1;
                continue;
            }
            let start = k;
            while k < flags.len() && flags[k].1 {
                k += 1;
            }
            // The run covers the frames from the first one's start to the last one's end.
            let t0 = (flags[start].0 - FRAME_S / 2.0).max(lo);
            let t1 = (flags[k - 1].0 + FRAME_S / 2.0).min(hi);
            if best.is_none_or(|(b0, b1)| t1 - t0 > b1 - b0) {
                best = Some((t0, t1));
            }
        }
        if let Some((t0, t1)) = best
            && t1 - t0 >= MIN_GAP_S - 1e-9
        {
            gaps.push(Gap {
                id: gaps.len() as u32,
                start: round_ms(t0),
                end: round_ms(t1),
                after: a.id,
                kind: GapKind::PossibleFiller,
            });
        }
    }
    gaps
}
