//! Did someone speak before the count-in was over?
//!
//! The count-in is recorded and then cut (`why = "handle"`), so an early start is never lost, only
//! hidden. This looks at the recorded audio of that cut and says where speech starts in it, so the
//! app and the assistant can offer to keep it ([`StudioEarlySpeech`]).
//!
//! It is careful: a question nobody needed is worse than none. Speech here means voiced sound (a
//! steady pitch between 75 and 400 Hz), well above the take's own quiet floor, for at least a fifth
//! of a second, half of it before the count-in ends. A mouse click is too short, and a breath or a
//! chair has no pitch. A pre-roll is cut the same way, but there the headphones play the take, so
//! only the cut at the very start of the take counts.

use nv_export::WavReader;
use nv_ipc::StudioEarlySpeech;
use nv_record::{EditList, Journal, SOUNDBOARD_TRACK_FILE};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The quiet floor is read from the count-in and this much after it.
const FLOOR_SECS: u64 = 30;
/// The pitch is looked for at about this rate.
const LOW_RATE: u32 = 8_000;
const HOP_MS: u32 = 10;
const FRAME_MS: u32 = 40;
/// Speech is this far above the quiet floor, and never below this level.
const ABOVE_FLOOR_DB: f32 = 12.0;
const MIN_LEVEL_DB: f32 = -50.0;
/// How alike two pitch periods are in a voiced sound (0 to 1).
const VOICED: f32 = 0.6;
/// Voiced hops within [`SPAN_HOPS`] that make it speech, and how many of them before the end.
const VOICED_HOPS: usize = 20;
const VOICED_BEFORE_END: usize = 10;
const SPAN_HOPS: usize = 80;
/// Answers kept (a take is read again after every edit, its audio does not change).
const KEPT: usize = 16;

#[derive(Clone, PartialEq)]
struct Key {
    wav: PathBuf,
    end: u64,
    frames: u64,
    changed: Option<SystemTime>,
}

static HEARD: Mutex<Vec<(Key, Option<u64>)>> = Mutex::new(Vec::new());

/// The speech in the count-in of the take in `dir`, while the count-in is still cut.
pub(crate) fn find(dir: &Path, journal: &Journal, edits: &EditList) -> Option<StudioEarlySpeech> {
    let cut = edits
        .state()
        .cuts
        .iter()
        .find(|c| c.why == "handle" && c.from == 0)?;
    // The microphones as recorded; the mix only when there is nothing else.
    let mut tracks: Vec<_> = journal
        .tracks
        .iter()
        .filter(|t| t.name != "Mix" && t.file != SOUNDBOARD_TRACK_FILE)
        .collect();
    if tracks.is_empty() {
        tracks = journal.tracks.iter().filter(|t| t.name == "Mix").collect();
    }
    tracks
        .into_iter()
        .filter_map(|t| Some((speech_in_file(&dir.join(&t.file), cut.to)?, &t.name)))
        .min_by_key(|(at, _)| *at)
        .map(|(speech_from, track)| StudioEarlySpeech {
            cut_id: cut.id.clone(),
            from: cut.from,
            to: cut.to,
            speech_from,
            track: track.clone(),
        })
}

fn speech_in_file(wav: &Path, end: u64) -> Option<u64> {
    let mut reader = WavReader::open(wav).ok()?;
    let rate = reader.sample_rate().max(1);
    let frames = reader.frames().min(end + FLOOR_SECS * u64::from(rate));
    let key = Key {
        wav: wav.to_owned(),
        end,
        frames,
        changed: std::fs::metadata(wav).and_then(|m| m.modified()).ok(),
    };
    let lock = || HEARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, known)) = lock().iter().find(|(k, _)| *k == key) {
        return *known;
    }
    let audio = reader.read_frames(0, frames, &mut |_| Ok(())).ok()?;
    let ch = usize::from(reader.channels().max(1));
    let mono: Vec<f32> = audio
        .samples
        .chunks_exact(ch)
        .map(|f| {
            f.iter()
                .map(|s| if s.is_finite() { *s } else { 0.0 })
                .sum::<f32>()
                / ch as f32
        })
        .collect();
    let found = speech_start(&mono, rate, end);
    let mut kept = lock();
    kept.retain(|(k, _)| k.wav != key.wav);
    if kept.len() >= KEPT {
        kept.remove(0);
    }
    kept.push((key, found));
    found
}

/// The frame where speech starts before `end`, in mono `audio` from the start of the take.
fn speech_start(audio: &[f32], rate: u32, end: u64) -> Option<u64> {
    let by = (rate / LOW_RATE).max(1) as usize;
    let low_rate = rate as f32 / by as f32;
    let low = lower(audio, by, low_rate);
    let hop = (low_rate as usize * HOP_MS as usize / 1000).max(1);
    let len = low_rate as usize * FRAME_MS as usize / 1000;
    let lags = (low_rate / 400.0) as usize..=(low_rate / 75.0) as usize;
    let room = len + lags.end();
    if low.len() < room {
        return None;
    }
    let frames: Vec<&[f32]> = (0..=low.len() - room)
        .step_by(hop)
        .map(|i| &low[i..i + room])
        .collect();
    let levels: Vec<f32> = frames.iter().map(|f| level_db(&f[..len])).collect();
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    let floor = sorted[sorted.len() / 10];
    let least = (floor + ABOVE_FLOOR_DB).max(MIN_LEVEL_DB);

    let end_hop = (end as usize / by).div_ceil(hop);
    let last = (end_hop + SPAN_HOPS).min(frames.len());
    let voiced: Vec<bool> = (0..last)
        .map(|i| levels[i] >= least && periodic(frames[i], len, lags.clone()) >= VOICED)
        .collect();
    let count = |from: usize, to: usize| {
        let to = to.min(voiced.len());
        voiced[from.min(to)..to].iter().filter(|v| **v).count()
    };
    (0..end_hop.min(last))
        .find(|&i| {
            voiced[i]
                && count(i, i + SPAN_HOPS) >= VOICED_HOPS
                && count(i, end_hop.min(i + SPAN_HOPS)) >= VOICED_BEFORE_END
        })
        .map(|i| (i * hop * by) as u64)
}

/// `audio` at a `by` times lower rate, without rumble.
fn lower(audio: &[f32], by: usize, low_rate: f32) -> Vec<f32> {
    let keep = (-2.0 * std::f32::consts::PI * 80.0 / low_rate).exp();
    let (mut before, mut out) = (0.0f32, 0.0f32);
    audio
        .chunks_exact(by)
        .map(|c| {
            let x = c.iter().sum::<f32>() / by as f32;
            out = keep * (out + x - before);
            before = x;
            out
        })
        .collect()
}

fn level_db(x: &[f32]) -> f32 {
    let power = x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32;
    (10.0 * power.max(1e-9).log10()).max(-90.0)
}

/// How well `x` repeats itself after the best of `lags` samples, over `len` samples.
fn periodic(x: &[f32], len: usize, lags: std::ops::RangeInclusive<usize>) -> f32 {
    let energy = |s: &[f32]| s.iter().map(|v| v * v).sum::<f32>();
    let head = &x[..len];
    let e0 = energy(head);
    lags.map(|lag| {
        let shifted = &x[lag..lag + len];
        let both: f32 = head.iter().zip(shifted).map(|(a, b)| a * b).sum();
        both / (e0 * energy(shifted)).sqrt().max(1e-9)
    })
    .fold(0.0, f32::max)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RATE: usize = 48_000;

    /// A quiet room: noise at about -65 dBFS.
    pub(crate) fn room(secs: f32) -> Vec<f32> {
        let mut seed = 0x1234_5678u32;
        (0..(secs * RATE as f32) as usize)
            .map(|_| 0.001 * noise(&mut seed))
            .collect()
    }

    fn noise(seed: &mut u32) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    }

    /// Syllables (200 ms of a falling voice with overtones, 60 ms apart) over `from..to` seconds.
    pub(crate) fn speak(audio: &mut [f32], from: f32, to: f32, level: f32) {
        let mut phase = 0.0f32;
        let (a, b) = ((from * RATE as f32) as usize, (to * RATE as f32) as usize);
        for (i, s) in audio[a..b].iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            let at = t % 0.26;
            phase += (140.0 - 25.0 * t.min(1.0)) / RATE as f32;
            if at >= 0.2 {
                continue;
            }
            let envelope = (at / 0.2 * std::f32::consts::PI).sin();
            let voice: f32 = (1..=20)
                .map(|k| (phase * k as f32 * std::f32::consts::TAU).sin() / k as f32)
                .sum();
            *s += level * envelope * voice;
        }
    }

    fn found(audio: &[f32]) -> Option<f32> {
        speech_start(audio, RATE as u32, 3 * RATE as u64).map(|f| f as f32 / RATE as f32)
    }

    #[test]
    fn silence_and_speech_after_the_count_in_are_not_early() {
        let mut a = room(8.0);
        assert_eq!(found(&a), None, "a quiet room");
        speak(&mut a, 3.05, 7.0, 0.1);
        assert_eq!(found(&a), None, "started on time");
        assert_eq!(found(&vec![0.0; 8 * RATE]), None, "digital silence");
        assert_eq!(found(&[]), None);
    }

    #[test]
    fn clicks_breaths_and_a_steady_hum_are_not_speech() {
        let mut a = room(8.0);
        speak(&mut a, 3.2, 7.0, 0.1);
        let mut seed = 99u32;
        // Mouse clicks: 4 ms, loud, two and two.
        for at in [0.5f32, 0.6, 1.4, 1.5, 2.7, 2.8] {
            let i = (at * RATE as f32) as usize;
            for s in &mut a[i..i + RATE / 250] {
                *s += 0.6 * noise(&mut seed);
            }
        }
        assert_eq!(found(&a), None, "clicks");
        // A breath: half a second of soft noise.
        let i = 2 * RATE;
        for (k, s) in a[i..i + RATE / 2].iter_mut().enumerate() {
            let envelope = (k as f32 / (RATE / 2) as f32 * std::f32::consts::PI).sin();
            *s += 0.04 * envelope * noise(&mut seed);
        }
        assert_eq!(found(&a), None, "a breath");
        // Mains hum and its overtones, all the time.
        for (k, s) in a.iter_mut().enumerate() {
            let t = k as f32 / RATE as f32 * std::f32::consts::TAU;
            *s += 0.01 * (t * 100.0).sin() + 0.005 * (t * 200.0).sin();
        }
        assert_eq!(found(&a), None, "hum");
    }

    #[test]
    fn speech_in_the_count_in_is_found_where_it_starts() {
        for (from, to, level) in [(1.0f32, 2.0f32, 0.1f32), (0.2, 6.0, 0.02), (2.7, 7.0, 0.1)] {
            let mut a = room(8.0);
            speak(&mut a, from, to, level);
            let at = found(&a).unwrap_or_else(|| panic!("nothing found from {from}"));
            assert!((at - from).abs() < 0.12, "{from}: found at {at}");
        }
    }

    #[test]
    fn a_take_stopped_in_the_count_in_is_heard_too() {
        let mut a = room(1.6);
        speak(&mut a, 0.6, 1.5, 0.1);
        let at = speech_start(&a, RATE as u32, a.len() as u64).expect("speech");
        assert!((at as f32 / RATE as f32 - 0.6).abs() < 0.12);
    }
}
