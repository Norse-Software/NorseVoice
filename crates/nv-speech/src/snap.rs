//! Snaps word boundaries to the lowest energy nearby (research 06, 4.5).
//!
//! Whisper's word times are typically 20–100 ms off, too rough to cut on. Each boundary moves to
//! the quietest point of the [`crate::Envelope`] within ±[`SNAP_WINDOW_S`] of the recogniser's time.
//! Points within [`TIE_DB`] of the minimum count as equally quiet, and the one nearest the
//! recogniser's time wins, so a boundary that already sits in a pause stays put.
//!
//! * Two words closer than two windows share **one** boundary, searched in the union of their
//!   windows: the end of one word is the start of the next, so a cut between them leaves no sliver.
//! * A boundary never moves past the middle of the recogniser's span of either word, and the
//!   boundaries stay in order. A cut on snapped boundaries therefore never lands inside a word.

use crate::energy::{Envelope, GRID_PER_S};
use crate::transcript::{Word, round_ms};

/// How far a boundary may move, in seconds.
pub const SNAP_WINDOW_S: f64 = 0.080;
/// Levels this close to the minimum (dB) count as equally quiet.
pub const TIE_DB: f32 = 2.0;

/// The quietest grid point in `[lo, hi]` nearest to `target`, never before `floor`.
fn place(env: &Envelope, lo: f64, hi: f64, target: f64, floor: f64) -> f64 {
    let lo = lo.max(floor);
    let fallback = || round_ms(target.clamp(lo, hi.max(lo))).max(floor);
    if env.is_empty() || hi < lo {
        return fallback();
    }
    let last = env.len() - 1;
    let ilo = ((lo * GRID_PER_S) - 1e-9).ceil().max(0.0) as usize;
    let ihi = (((hi * GRID_PER_S) + 1e-9).floor().max(0.0) as usize).min(last);
    if ilo > ihi {
        return fallback();
    }
    let span = &env.db[ilo..=ihi];
    let min = span.iter().copied().fold(f32::INFINITY, f32::min);
    let it = (target * GRID_PER_S).round();
    let mut best: Option<(f64, usize)> = None;
    for (k, &db) in span.iter().enumerate() {
        if db > min + TIE_DB {
            continue;
        }
        let i = ilo + k;
        let d = (i as f64 - it).abs();
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, i));
        }
    }
    match best {
        Some((_, i)) => env.time_of(i).max(floor),
        None => fallback(),
    }
}

/// Sets `start`/`end` of every word from `raw_start`/`raw_end` and the envelope. The words must
/// be in time order (as [`crate::words_from_segments`] gives them).
pub fn snap_words(words: &mut [Word], env: &Envelope) {
    let n = words.len();
    if n == 0 {
        return;
    }
    let w = SNAP_WINDOW_S;
    let duration = if env.is_empty() {
        f64::INFINITY
    } else {
        env.time_of(env.len() - 1)
    };
    let raw: Vec<(f64, f64)> = words.iter().map(|x| (x.raw_start, x.raw_end)).collect();
    let mid = |i: usize| (raw[i].0 + raw[i].1) / 2.0;

    let (s0, _) = raw[0];
    let mut floor = 0.0f64;
    let start0 = place(env, s0 - w, (s0 + w).min(mid(0)), s0, floor);
    words[0].start = start0;
    floor = start0;

    for i in 1..n {
        let (_, e_prev) = raw[i - 1];
        let (s, _) = raw[i];
        if s - e_prev < 2.0 * w {
            // One shared boundary between the two words.
            let lo = (e_prev.min(s) - w).max(mid(i - 1));
            let hi = (e_prev.max(s) + w).min(mid(i));
            let target = (e_prev + s) / 2.0;
            let p = place(env, lo, hi, target, floor);
            words[i - 1].end = p;
            words[i].start = p;
            floor = p;
        } else {
            let p = place(env, (e_prev - w).max(mid(i - 1)), e_prev + w, e_prev, floor);
            words[i - 1].end = p;
            floor = p;
            let q = place(env, s - w, (s + w).min(mid(i)), s, floor);
            words[i].start = q;
            floor = q;
        }
    }

    let (_, e_last) = raw[n - 1];
    let p = place(
        env,
        (e_last - w).max(mid(n - 1)),
        (e_last + w).min(duration),
        e_last.min(duration),
        floor,
    );
    words[n - 1].end = p;
}
