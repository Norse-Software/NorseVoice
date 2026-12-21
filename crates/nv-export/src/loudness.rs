//! EBU R128 loudness measurement and normalisation.
//!
//! Steps (plan section 7.2): measure integrated loudness and true peak, compute the
//! gain to the target, run a look-ahead limiter if the peaks would pass the ceiling,
//! measure again, and correct once more if the result is more than 0.5 LU off.

use ebur128::{EbuR128, Mode};

use crate::audio::Audio;
use crate::error::ExportError;

/// How close the normalisation aims, in LU: it corrects once more when it is further off.
/// Whether the result "meets the target" is judged with the target's own
/// [`LoudnessTarget::tolerance_lu`].
pub const TOLERANCE_LU: f64 = 0.5;

/// A loudness target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessTarget {
    /// Integrated loudness for stereo (and more channels), in LUFS.
    pub lufs_stereo: f64,
    /// Integrated loudness for mono output, in LUFS.
    pub lufs_mono: f64,
    /// True-peak ceiling in dBTP.
    pub ceiling_dbtp: f64,
    /// Allowed distance from the target, in LU, for "meets the target".
    pub tolerance_lu: f64,
}

impl LoudnessTarget {
    /// Podcast: -16 LUFS stereo, -19 LUFS mono, at most -1 dBTP, within 1 LU.
    pub const PODCAST: Self = Self {
        lufs_stereo: -16.0,
        lufs_mono: -19.0,
        ceiling_dbtp: -1.0,
        tolerance_lu: 1.0,
    };
    /// Broadcast (EBU R128): -23 LUFS, at most -1 dBTP, within 0.5 LU.
    pub const BROADCAST: Self = Self {
        lufs_stereo: -23.0,
        lufs_mono: -23.0,
        ceiling_dbtp: -1.0,
        tolerance_lu: 0.5,
    };
    /// YouTube voice for video editing: -16 LUFS, at most -1 dBTP.
    pub const YOUTUBE_VOICE: Self = Self {
        lufs_stereo: -16.0,
        lufs_mono: -16.0,
        ceiling_dbtp: -1.0,
        tolerance_lu: 1.0,
    };
    /// YouTube finished audio: -14 LUFS, at most -1 dBTP.
    pub const YOUTUBE_FINISHED: Self = Self {
        lufs_stereo: -14.0,
        lufs_mono: -14.0,
        ceiling_dbtp: -1.0,
        tolerance_lu: 1.0,
    };

    /// The target loudness for a given channel count.
    pub fn lufs_for(&self, channels: u16) -> f64 {
        if channels == 1 {
            self.lufs_mono
        } else {
            self.lufs_stereo
        }
    }
}

/// Result of measuring a signal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measurement {
    /// Integrated loudness (gated), in LUFS. `-inf` for silence.
    pub lufs: f64,
    /// Highest true peak over all channels, in dBTP. `-inf` for silence.
    pub true_peak_dbtp: f64,
}

/// The "measured / target / change" report for the export window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessReport {
    /// Measured integrated loudness before the change, in LUFS.
    pub measured_lufs: f64,
    /// Measured true peak before the change, in dBTP.
    pub measured_true_peak_dbtp: f64,
    /// Target loudness in LUFS.
    pub target_lufs: f64,
    /// True-peak ceiling in dBTP.
    pub ceiling_dbtp: f64,
    /// Plain gain change applied, in dB (`target - measured`).
    pub change_db: f64,
    /// True once the limiter had to reduce peaks.
    pub limited: bool,
    /// Loudness after the change, in LUFS (measured again).
    pub result_lufs: f64,
    /// True peak after the change, in dBTP.
    pub result_true_peak_dbtp: f64,
    /// True when the result is within 0.5 LU of the target and under the ceiling.
    pub meets_target: bool,
}

/// Measure integrated loudness and true peak.
pub fn measure(audio: &Audio) -> Result<Measurement, ExportError> {
    let mut m = EbuR128::new(
        audio.channels as u32,
        audio.sample_rate,
        Mode::I | Mode::TRUE_PEAK,
    )
    .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))?;
    // Feed in blocks so very long buffers don't allocate large internal copies.
    for chunk in audio.samples.chunks(audio.channels as usize * 48_000) {
        m.add_frames_f32(chunk)
            .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))?;
    }
    let lufs = m
        .loudness_global()
        .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))?;
    let mut peak = 0.0f64;
    for c in 0..audio.channels as u32 {
        peak = peak.max(
            m.true_peak(c)
                .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))?,
        );
    }
    let tp = if peak > 0.0 {
        20.0 * peak.log10()
    } else {
        f64::NEG_INFINITY
    };
    Ok(Measurement {
        lufs,
        true_peak_dbtp: tp,
    })
}

fn db_to_lin(db: f64) -> f32 {
    10f64.powf(db / 20.0) as f32
}

/// Work out what normalisation would do, without keeping the result. Use this
/// for the live "measured / target / change" line in the export window.
pub fn plan(
    audio: &Audio,
    target: &LoudnessTarget,
    check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
) -> Result<LoudnessReport, ExportError> {
    let mut copy = audio.clone();
    normalise(&mut copy, target, check)
}

/// Normalise `audio` in place to `target` and report what happened.
///
/// The gain is raised or lowered to the target loudness. If the peaks would pass the
/// ceiling, a look-ahead limiter pulls them down, then the loudness is checked again
/// and corrected once if it moved more than 0.5 LU. Silence is left alone.
pub fn normalise(
    audio: &mut Audio,
    target: &LoudnessTarget,
    check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
) -> Result<LoudnessReport, ExportError> {
    let target_lufs = target.lufs_for(audio.channels);
    let before = measure(audio)?;
    check(0.2)?;
    let mut report = LoudnessReport {
        measured_lufs: before.lufs,
        measured_true_peak_dbtp: before.true_peak_dbtp,
        target_lufs,
        ceiling_dbtp: target.ceiling_dbtp,
        change_db: 0.0,
        limited: false,
        result_lufs: before.lufs,
        result_true_peak_dbtp: before.true_peak_dbtp,
        meets_target: false,
    };
    if !before.lufs.is_finite() {
        return Ok(report);
    }
    let original = audio.samples.clone();
    let gain_db = target_lufs - before.lufs;
    report.change_db = gain_db;

    let mut extra_db = 0.0; // second-pass correction
    let mut after = before;
    for pass in 0..2 {
        apply_gain(audio, &original, gain_db + extra_db);
        after = measure(audio)?;
        check(0.4 + 0.2 * pass as f32)?;
        if after.true_peak_dbtp > target.ceiling_dbtp {
            report.limited = true;
            // Aim a little under the ceiling and tighten if the true peak still passes.
            let mut margin = 0.3;
            for _ in 0..5 {
                apply_gain(audio, &original, gain_db + extra_db);
                limit(audio, db_to_lin(target.ceiling_dbtp - margin), check)?;
                after = measure(audio)?;
                let over = after.true_peak_dbtp - target.ceiling_dbtp;
                if over <= 0.0 {
                    break;
                }
                margin += over + 0.1;
            }
        }
        let off = target_lufs - after.lufs;
        if off.abs() <= TOLERANCE_LU || pass == 1 {
            break;
        }
        // The limiter took loudness away; ask for more gain before limiting.
        extra_db += off;
    }
    report.result_lufs = after.lufs;
    report.result_true_peak_dbtp = after.true_peak_dbtp;
    report.meets_target = meets(after, target_lufs, target);
    Ok(report)
}

/// The result is within the target's own tolerance and its peaks are under the ceiling.
fn meets(after: Measurement, target_lufs: f64, target: &LoudnessTarget) -> bool {
    (after.lufs - target_lufs).abs() <= target.tolerance_lu + 1e-9
        && after.true_peak_dbtp <= target.ceiling_dbtp + 0.01
}

/// Measures several pieces as one programme, so they can share one gain.
pub(crate) struct Programme(EbuR128);

impl Programme {
    pub(crate) fn new(like: &Audio) -> Result<Self, ExportError> {
        EbuR128::new(u32::from(like.channels), like.sample_rate, Mode::I)
            .map(Self)
            .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))
    }

    pub(crate) fn add(&mut self, piece: &Audio) -> Result<(), ExportError> {
        for chunk in piece.samples.chunks(piece.channels as usize * 48_000) {
            self.0
                .add_frames_f32(chunk)
                .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))?;
        }
        Ok(())
    }

    /// Integrated loudness of everything added (`-inf` for silence).
    pub(crate) fn lufs(&self) -> Result<f64, ExportError> {
        self.0
            .loudness_global()
            .map_err(|e| ExportError::Codec(format!("ebur128: {e}")))
    }
}

/// Changes `audio` by `gain_db`, the gain that brings the programme it belongs to to `target`, and
/// keeps its peaks under the ceiling. The report's loudness is this piece's own, which is meant to
/// differ from the target; `meets_target` then says the peaks are under the ceiling.
pub(crate) fn apply_shared(
    audio: &mut Audio,
    target: &LoudnessTarget,
    gain_db: f64,
    check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
) -> Result<LoudnessReport, ExportError> {
    let before = measure(audio)?;
    check(0.3)?;
    let original = audio.samples.clone();
    apply_gain(audio, &original, gain_db);
    let mut after = measure(audio)?;
    let limited = after.true_peak_dbtp > target.ceiling_dbtp;
    let mut margin = 0.3;
    for _ in 0..5 {
        let over = after.true_peak_dbtp - target.ceiling_dbtp;
        if over <= 0.0 {
            break;
        }
        apply_gain(audio, &original, gain_db);
        limit(audio, db_to_lin(target.ceiling_dbtp - margin), check)?;
        after = measure(audio)?;
        margin += (after.true_peak_dbtp - target.ceiling_dbtp).max(0.0) + 0.1;
    }
    Ok(LoudnessReport {
        measured_lufs: before.lufs,
        measured_true_peak_dbtp: before.true_peak_dbtp,
        target_lufs: target.lufs_for(audio.channels),
        ceiling_dbtp: target.ceiling_dbtp,
        change_db: gain_db,
        limited,
        result_lufs: after.lufs,
        result_true_peak_dbtp: after.true_peak_dbtp,
        meets_target: after.true_peak_dbtp <= target.ceiling_dbtp + 0.01,
    })
}

fn apply_gain(audio: &mut Audio, original: &[f32], db: f64) {
    let g = db_to_lin(db);
    for (o, s) in audio.samples.iter_mut().zip(original) {
        *o = s * g;
    }
}

/// Offline look-ahead peak limiter. The gain at each frame is the smoothed minimum
/// of the gain needed within +/- 5 ms, so no frame ever needs more reduction than it
/// gets, and the gain moves without clicks. Channels are linked.
fn limit(
    audio: &mut Audio,
    threshold: f32,
    check: &mut dyn FnMut(f32) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    let ch = audio.channels as usize;
    let frames = audio.frames();
    if frames == 0 {
        return Ok(());
    }
    let look = ((audio.sample_rate as f64 * 0.005).round() as usize).max(1);
    let need: Vec<f32> = audio
        .samples
        .chunks_exact(ch)
        .map(|f| {
            let p = f.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            if p > threshold { threshold / p } else { 1.0 }
        })
        .collect();
    check(0.8)?;
    // Sliding minimum over [i - look, i + look] with a monotonic deque.
    let mut mins = vec![1.0f32; frames];
    let mut dq: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in 0..frames + look {
        if i < frames {
            while dq.back().is_some_and(|&b| need[b] >= need[i]) {
                dq.pop_back();
            }
            dq.push_back(i);
        }
        if i >= look {
            let centre = i - look;
            while dq.front().is_some_and(|&f| f + look < centre) {
                dq.pop_front();
            }
            mins[centre] = need[*dq.front().expect("window is never empty")];
        }
    }
    // Moving average of the same width via a running sum. Past the ends the first and
    // last values are repeated, so a click on the very first frame is still covered.
    let width = 2 * look + 1;
    let mut prefix = vec![0.0f64; frames + 1];
    for i in 0..frames {
        prefix[i + 1] = prefix[i] + mins[i] as f64;
    }
    for i in 0..frames {
        let a = i.saturating_sub(look);
        let b = (i + look).min(frames - 1);
        let inside = prefix[b + 1] - prefix[a];
        let left = (look - (i - a)) as f64 * mins[0] as f64;
        let right = (look - (b - i)) as f64 * mins[frames - 1] as f64;
        let g = ((inside + left + right) / width as f64) as f32;
        for s in &mut audio.samples[i * ch..(i + 1) * ch] {
            *s *= g;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_targets_own_tolerance_judges_the_result() {
        // -14.7 LUFS against -14: inside 1 LU (YouTube), outside 0.5 LU (broadcast-strict).
        let after = Measurement {
            lufs: -14.7,
            true_peak_dbtp: -1.2,
        };
        let youtube = LoudnessTarget::YOUTUBE_FINISHED;
        assert!(meets(after, -14.0, &youtube));
        let strict = LoudnessTarget {
            tolerance_lu: 0.5,
            ..youtube
        };
        assert!(!meets(after, -14.0, &strict));
        // Peaks over the ceiling never meet the target.
        let hot = Measurement {
            lufs: -14.0,
            true_peak_dbtp: -0.5,
        };
        assert!(!meets(hot, -14.0, &youtube));
    }

    #[test]
    fn silence_is_left_alone() {
        let mut a = Audio::new(48000, 1, vec![0.0; 48000]).unwrap();
        let r = normalise(&mut a, &LoudnessTarget::PODCAST, &mut |_| Ok(())).unwrap();
        assert!(!r.meets_target);
        assert!(a.samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn cancel_is_honoured() {
        let mut a = Audio::new(48000, 1, vec![0.1; 48000]).unwrap();
        let r = normalise(&mut a, &LoudnessTarget::PODCAST, &mut |_| {
            Err(ExportError::Cancelled)
        });
        assert!(matches!(r, Err(ExportError::Cancelled)));
    }
}
