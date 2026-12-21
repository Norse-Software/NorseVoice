//! EBU R128 loudness measurement and platform target evaluation
//! (research 05, sections 5.6, 8.2, and 10 S16).

use crate::audio::{slice_peak_db, slice_rms_db, validate_interleaved};
use crate::error::{CleanError, Result};
use crate::job::{CleanJobControl, CleanStage};
use crate::noise::estimate_noise_floor_db_with_control;
use ebur128::{EbuR128, Mode};
use serde::{Deserialize, Serialize};

const SILENCE_DB: f64 = nv_dsp::SILENCE_DB as f64;

/// Supported platform loudness targets (research 05, sections 5.6 and 8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlatformTarget {
    /// YouTube voice-over for a video editor: `-16 LUFS +/- 1.0`, `<= -1.0 dBTP` (D17.29).
    YoutubeVoice,
    /// YouTube finished audio: `-14 LUFS +/- 1.0`, `<= -1.0 dBTP` (D17.29).
    Youtube,
    /// Podcast: `-16 LUFS` stereo / `-19 LUFS` mono `+/- 1.0`, `<= -1.0 dBTP`.
    Podcast,
    /// Audiobook (ACX): RMS `-23..-18 dBFS`, peak `<= -3.0 dBFS`, noise floor `<= -60.0 dBFS`.
    Acx,
    /// Broadcast (EBU R128): `-23 LUFS +/- 0.5`, `<= -1.0 dBTP`.
    EbuR128,
}

impl PlatformTarget {
    /// All supported platform targets in display order.
    pub const ALL: [Self; 5] = [
        Self::YoutubeVoice,
        Self::Youtube,
        Self::Podcast,
        Self::Acx,
        Self::EbuR128,
    ];

    /// Stable kebab-case identifier used in CLI, IPC, and MCP (`check_target`).
    pub fn id(self) -> &'static str {
        match self {
            Self::YoutubeVoice => "youtube-voice",
            Self::Youtube => "youtube",
            Self::Podcast => "podcast",
            Self::Acx => "acx",
            Self::EbuR128 => "ebu-r128",
        }
    }

    /// Human-readable label for the Clean up UI.
    pub fn name(self) -> &'static str {
        match self {
            Self::YoutubeVoice => "YouTube voice",
            Self::Youtube => "YouTube",
            Self::Podcast => "Podcast",
            Self::Acx => "Audiobook (ACX)",
            Self::EbuR128 => "Broadcast (EBU R128)",
        }
    }

    /// Parses a platform target from its kebab-case id.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id)
    }

    /// Equivalent [`nv_dsp::LoudnessTarget`] representation.
    pub fn to_dsp_target(self) -> nv_dsp::LoudnessTarget {
        match self {
            Self::YoutubeVoice => nv_dsp::LoudnessTarget::Lufs {
                integrated_lufs: -16.0,
                mono_lufs: None,
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
            Self::Youtube => nv_dsp::LoudnessTarget::Lufs {
                integrated_lufs: -14.0,
                mono_lufs: None,
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
            Self::Podcast => nv_dsp::LoudnessTarget::Lufs {
                integrated_lufs: -16.0,
                mono_lufs: Some(-19.0),
                tolerance_lu: 1.0,
                true_peak_max_db: -1.0,
            },
            Self::Acx => nv_dsp::LoudnessTarget::Rms {
                rms_db: -20.0,
                rms_min_db: -23.0,
                rms_max_db: -18.0,
                peak_max_db: -3.0,
                noise_floor_max_db: -60.0,
            },
            Self::EbuR128 => nv_dsp::LoudnessTarget::Lufs {
                integrated_lufs: -23.0,
                mono_lufs: None,
                tolerance_lu: 0.5,
                true_peak_max_db: -1.0,
            },
        }
    }
}

/// Complete offline loudness and level measurement for an audio buffer.
///
/// All dB and LUFS quantities are finite and floored at [`nv_dsp::SILENCE_DB`] (`-120.0`) so
/// reports are safe to serialize as JSON.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoudnessMeasurement {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels.
    pub channels: u16,
    /// Duration in seconds.
    pub duration_s: f64,
    /// Gated integrated loudness in LUFS.
    pub integrated_lufs: f64,
    /// Maximum 3-second short-term loudness across the signal, in LUFS.
    pub short_term_max_lufs: f64,
    /// Maximum 400 ms momentary loudness across the signal, in LUFS.
    pub momentary_max_lufs: f64,
    /// Loudness range (LRA) in LU.
    pub lra_lu: f64,
    /// Maximum 4x-oversampled true peak across all channels, in dBTP.
    pub true_peak_dbtp: f64,
    /// Maximum sample peak across all channels, in dBFS.
    pub sample_peak_db: f64,
    /// Overall RMS level across all samples, in dBFS.
    pub rms_db: f64,
    /// Noise floor (10th percentile of inactive 500 ms windows), in dBFS.
    pub noise_floor_db: f64,
}

/// One individual metric check inside a [`TargetEvaluation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckItem {
    /// Metric name (e.g., `"Integrated loudness"`, `"True peak"`, `"Noise floor"`).
    pub metric: String,
    /// Whether this check passed.
    pub passed: bool,
    /// Measured value in `unit`.
    pub measured: f64,
    /// Display unit (`"LUFS"`, `"dBTP"`, `"dBFS"`).
    pub unit: String,
    /// Target requirement description (e.g., `"-16.0 LUFS (±1.0)"`, `"<= -60.0 dBFS"`).
    pub requirement: String,
    /// Human-readable status line (e.g., `"Noise floor -55.0 dBFS: needs -60.0 dBFS or lower"`).
    pub message: String,
}

/// Pass/fail evaluation report for a [`PlatformTarget`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetEvaluation {
    /// Evaluated platform target.
    pub target: PlatformTarget,
    /// `true` when every check in [`Self::checks`] passed.
    pub passed: bool,
    /// Underlying measurements.
    pub measurement: LoudnessMeasurement,
    /// Per-requirement breakdown.
    pub checks: Vec<CheckItem>,
    /// Suggested gain adjustment in dB toward the target midpoint, or `None` for silence.
    pub suggested_gain_db: Option<f64>,
}

/// Measures LUFS (I, max S, max M, LRA), true peak, sample peak, RMS, and noise floor.
pub fn measure_loudness(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<LoudnessMeasurement> {
    measure_loudness_with_control(samples, channels, sample_rate, &mut CleanJobControl::none())
}

pub(crate) fn measure_loudness_with_control(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    ctl: &mut CleanJobControl,
) -> Result<LoudnessMeasurement> {
    let frames = validate_interleaved(samples, channels, sample_rate)?;
    let duration_s = frames as f64 / f64::from(sample_rate);
    ctl.check_cancelled()?;
    if frames == 0 {
        return Ok(LoudnessMeasurement {
            sample_rate,
            channels,
            duration_s: 0.0,
            integrated_lufs: SILENCE_DB,
            short_term_max_lufs: SILENCE_DB,
            momentary_max_lufs: SILENCE_DB,
            lra_lu: 0.0,
            true_peak_dbtp: SILENCE_DB,
            sample_peak_db: SILENCE_DB,
            rms_db: SILENCE_DB,
            noise_floor_db: SILENCE_DB,
        });
    }

    let mode = Mode::I | Mode::S | Mode::M | Mode::LRA | Mode::TRUE_PEAK;
    let mut ebu = EbuR128::new(u32::from(channels), sample_rate, mode)
        .map_err(|e| CleanError::Loudness(format!("{e}")))?;

    let ch = channels as usize;
    let block_frames = (sample_rate / 10).max(1) as usize; // 100 ms blocks
    let chunk_elems = block_frames * ch;
    let total_chunks = samples.len().div_ceil(chunk_elems).max(1);
    let mut short_term_max = SILENCE_DB;
    let mut momentary_max = SILENCE_DB;

    ctl.stage(
        CleanStage::Analyzing,
        0.0,
        0.80,
        "Measuring EBU R128 loudness",
    )?;
    for (idx, chunk) in samples.chunks(chunk_elems).enumerate() {
        ctl.step(idx as f32 / total_chunks as f32)?;
        ebu.add_frames_f32(chunk)
            .map_err(|e| CleanError::Loudness(format!("{e}")))?;
        if let Ok(m) = ebu.loudness_momentary()
            && m.is_finite()
        {
            momentary_max = momentary_max.max(m.max(SILENCE_DB));
        }
        if let Ok(s) = ebu.loudness_shortterm()
            && s.is_finite()
        {
            short_term_max = short_term_max.max(s.max(SILENCE_DB));
        }
    }

    ctl.check_cancelled()?;
    let integrated_lufs = match ebu.loudness_global() {
        Ok(v) if v.is_finite() => v.max(SILENCE_DB),
        Ok(_) => SILENCE_DB,
        Err(e) => return Err(CleanError::Loudness(format!("{e}"))),
    };
    let lra_lu = match ebu.loudness_range() {
        Ok(v) if v.is_finite() => v.max(0.0),
        _ => 0.0,
    };

    let mut tp_lin = 0.0f64;
    for c in 0..u32::from(channels) {
        let p = ebu
            .true_peak(c)
            .map_err(|e| CleanError::Loudness(format!("{e}")))?;
        tp_lin = tp_lin.max(p);
    }
    let true_peak_dbtp = if tp_lin > 0.0 {
        (20.0 * tp_lin.log10()).max(SILENCE_DB)
    } else {
        SILENCE_DB
    };

    ctl.stage(
        CleanStage::Analyzing,
        0.80,
        0.20,
        "Measuring peak, RMS, and noise floor",
    )?;
    let sample_peak_db = f64::from(slice_peak_db(samples));
    let rms_db = f64::from(slice_rms_db(samples));
    let noise_floor_db = f64::from(ctl.with_window(0.80, 0.20, |c| {
        estimate_noise_floor_db_with_control(samples, channels, sample_rate, c)
    })?);

    Ok(LoudnessMeasurement {
        sample_rate,
        channels,
        duration_s,
        integrated_lufs,
        short_term_max_lufs: short_term_max,
        momentary_max_lufs: momentary_max,
        lra_lu,
        true_peak_dbtp,
        sample_peak_db,
        rms_db,
        noise_floor_db,
    })
}

/// Evaluates an already-computed [`LoudnessMeasurement`] against `target`.
pub fn evaluate_target(
    measurement: &LoudnessMeasurement,
    target: PlatformTarget,
) -> TargetEvaluation {
    let (checks, suggested_gain_db) = match target {
        PlatformTarget::YoutubeVoice => eval_lufs(measurement, -16.0, 1.0, -1.0),
        PlatformTarget::Youtube => eval_lufs(measurement, -14.0, 1.0, -1.0),
        PlatformTarget::Podcast => {
            let goal = if measurement.channels == 1 {
                -19.0
            } else {
                -16.0
            };
            eval_lufs(measurement, goal, 1.0, -1.0)
        }
        PlatformTarget::EbuR128 => eval_lufs(measurement, -23.0, 0.5, -1.0),
        PlatformTarget::Acx => eval_acx(measurement),
    };
    let passed = checks.iter().all(|c| c.passed);
    TargetEvaluation {
        target,
        passed,
        measurement: *measurement,
        checks,
        suggested_gain_db,
    }
}

/// Evaluates an [`nv_dsp::LoudnessTarget`] against a [`LoudnessMeasurement`].
///
/// Returns an empty `Vec` for [`nv_dsp::LoudnessTarget::FollowExport`].
pub fn check_dsp_target(
    measurement: &LoudnessMeasurement,
    target: nv_dsp::LoudnessTarget,
) -> Vec<CheckItem> {
    match target {
        nv_dsp::LoudnessTarget::FollowExport => Vec::new(),
        nv_dsp::LoudnessTarget::Lufs {
            integrated_lufs,
            mono_lufs,
            tolerance_lu,
            true_peak_max_db,
        } => {
            let goal = if measurement.channels == 1 {
                f64::from(mono_lufs.unwrap_or(integrated_lufs))
            } else {
                f64::from(integrated_lufs)
            };
            eval_lufs(
                measurement,
                goal,
                f64::from(tolerance_lu),
                f64::from(true_peak_max_db),
            )
            .0
        }
        nv_dsp::LoudnessTarget::Rms {
            rms_min_db,
            rms_max_db,
            peak_max_db,
            noise_floor_max_db,
            ..
        } => eval_rms_target(
            measurement,
            f64::from(rms_min_db),
            f64::from(rms_max_db),
            f64::from(peak_max_db),
            f64::from(noise_floor_max_db),
        ),
    }
}

/// Measures audio and evaluates it against `target`.
pub fn check_target(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    target: PlatformTarget,
) -> Result<TargetEvaluation> {
    let measurement = measure_loudness(samples, channels, sample_rate)?;
    Ok(evaluate_target(&measurement, target))
}

/// Measures audio and evaluates it against a target identified by id (e.g., `"acx"`).
pub fn check_target_id(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    target_id: &str,
) -> Result<TargetEvaluation> {
    let target = PlatformTarget::from_id(target_id).ok_or_else(|| {
        CleanError::InvalidInput(format!("unknown loudness target {target_id:?}"))
    })?;
    check_target(samples, channels, sample_rate, target)
}

fn eval_lufs(
    m: &LoudnessMeasurement,
    target_lufs: f64,
    tolerance_lu: f64,
    max_true_peak_dbtp: f64,
) -> (Vec<CheckItem>, Option<f64>) {
    let has_signal = m.integrated_lufs > SILENCE_DB + 0.5;
    let lufs_ok = has_signal && (m.integrated_lufs - target_lufs).abs() <= tolerance_lu;
    let lufs_req = format!("{target_lufs:.1} LUFS (+/- {tolerance_lu:.1})");
    let lufs_msg = if !has_signal {
        format!("Integrated loudness is silent: needs {lufs_req}")
    } else if lufs_ok {
        format!(
            "Integrated loudness {:.1} LUFS: passes ({lufs_req})",
            m.integrated_lufs
        )
    } else {
        format!(
            "Integrated loudness {:.1} LUFS: needs {lufs_req}",
            m.integrated_lufs
        )
    };

    let tp_ok = m.true_peak_dbtp <= max_true_peak_dbtp + 1e-6;
    let tp_req = format!("<= {max_true_peak_dbtp:.1} dBTP");
    let tp_msg = if tp_ok {
        format!("True peak {:.1} dBTP: passes ({tp_req})", m.true_peak_dbtp)
    } else {
        format!(
            "True peak {:.1} dBTP: exceeds {max_true_peak_dbtp:.1} dBTP",
            m.true_peak_dbtp
        )
    };

    let suggested_gain = if has_signal {
        Some(target_lufs - m.integrated_lufs)
    } else {
        None
    };

    (
        vec![
            CheckItem {
                metric: "Integrated loudness".into(),
                passed: lufs_ok,
                measured: m.integrated_lufs,
                unit: "LUFS".into(),
                requirement: lufs_req,
                message: lufs_msg,
            },
            CheckItem {
                metric: "True peak".into(),
                passed: tp_ok,
                measured: m.true_peak_dbtp,
                unit: "dBTP".into(),
                requirement: tp_req,
                message: tp_msg,
            },
        ],
        suggested_gain,
    )
}

fn eval_acx(m: &LoudnessMeasurement) -> (Vec<CheckItem>, Option<f64>) {
    let checks = eval_rms_target(m, -23.0, -18.0, -3.0, -60.0);
    let suggested = if m.rms_db > SILENCE_DB + 0.5 {
        Some(-20.0 - m.rms_db)
    } else {
        None
    };
    (checks, suggested)
}

fn eval_rms_target(
    m: &LoudnessMeasurement,
    rms_min_db: f64,
    rms_max_db: f64,
    peak_max_db: f64,
    noise_floor_max_db: f64,
) -> Vec<CheckItem> {
    let rms_ok = m.rms_db >= rms_min_db - 1e-6 && m.rms_db <= rms_max_db + 1e-6;
    let rms_req = format!("{rms_min_db:.1} to {rms_max_db:.1} dBFS");
    let rms_msg = if rms_ok {
        format!("RMS level {:.1} dBFS: passes ({rms_req})", m.rms_db)
    } else {
        format!("RMS level {:.1} dBFS: needs {rms_req}", m.rms_db)
    };

    let peak_ok = m.sample_peak_db <= peak_max_db + 1e-6;
    let peak_req = format!("<= {peak_max_db:.1} dBFS");
    let peak_msg = if peak_ok {
        format!(
            "Peak level {:.1} dBFS: passes ({peak_req})",
            m.sample_peak_db
        )
    } else {
        format!(
            "Peak level {:.1} dBFS: exceeds {peak_max_db:.1} dBFS",
            m.sample_peak_db
        )
    };

    let nf_ok = m.noise_floor_db <= noise_floor_max_db + 1e-6;
    let nf_req = format!("<= {noise_floor_max_db:.1} dBFS");
    let nf_msg = if nf_ok {
        format!(
            "Noise floor {:.1} dBFS: passes ({nf_req})",
            m.noise_floor_db
        )
    } else {
        format!(
            "Noise floor {:.1} dBFS: needs {noise_floor_max_db:.1} dBFS or lower",
            m.noise_floor_db
        )
    };

    vec![
        CheckItem {
            metric: "RMS level".into(),
            passed: rms_ok,
            measured: m.rms_db,
            unit: "dBFS".into(),
            requirement: rms_req,
            message: rms_msg,
        },
        CheckItem {
            metric: "Peak level".into(),
            passed: peak_ok,
            measured: m.sample_peak_db,
            unit: "dBFS".into(),
            requirement: peak_req,
            message: peak_msg,
        },
        CheckItem {
            metric: "Noise floor".into(),
            passed: nf_ok,
            measured: m.noise_floor_db,
            unit: "dBFS".into(),
            requirement: nf_req,
            message: nf_msg,
        },
    ]
}
