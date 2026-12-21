//! Norse Voice: offline Clean up phases 1 & 2 (research 05, section 5.6 and phases S16, S19).
//!
//! Pure offline audio analysis and non-destructive edit planning. Never modifies raw files.
//!
//! * [`silence`] — Silence detection with automatic (`noise_floor + 6 dB`) or manual thresholds,
//!   hysteresis, edge padding, multi-track voice activity support, and "Tighten pauses" producing
//!   [`nv_record::edits::Op::Cut`] items.
//! * [`room_tone`] — Capturing clean room tone from a dedicated recording or from the quietest
//!   segment of a take, estimating its level profile, and filling gaps seamlessly with equal-power
//!   crossfades and crossfaded looping.
//! * [`loudness`] — EBU R128 loudness measurement (`I`, `S`, `M`, `LRA`, true peak, RMS, 500 ms
//!   10th-percentile noise floor) and pass/fail evaluation for YouTube, Podcast, ACX, and EBU R128.
//! * [`breath`] — Breath detection between active speech phrases and smooth gain attenuation
//!   planning / offline reduction ("Reduce breaths").
//! * [`plosive`] — Offline low-frequency plosive burst detection and localized zero-phase high-pass
//!   repair ("Fix pops").
//! * [`match_voice`] — Long-term 1/3-octave active-voice spectral matching producing both
//!   [`nv_dsp::VoiceEqParams`] suggestions and smooth offline corrective EQ ("Match voice").
//! * [`line_gaps`] — "Clean gaps between lines" (D17.47): the breath and key click between two
//!   teleprompter lines become a natural pause of room tone, as cuts and room tone silences.
//! * [`clicks`] — Short high-frequency mouth-click detection returning marker suggestions strictly
//!   as markers ("Find clicks", D17.29).
//! * [`job`] — Cancellable background job runner with progress reporting and single-undo-step
//!   [`nv_record::EditList`] application for every Phase 1 & Phase 2 Clean up tool.

#![deny(missing_docs)]

pub mod audio;
pub mod breath;
pub mod clicks;
mod dsp;
pub mod error;
pub mod job;
pub mod line_gaps;
pub mod loudness;
pub mod match_voice;
pub mod noise;
pub mod plosive;
pub mod room_tone;
pub mod silence;

pub use audio::AudioBuf;
pub use breath::{
    BreathCandidate, BreathConfig, BreathGainEdit, BreathPlan, DEFAULT_BREATH_FADE_MS,
    DEFAULT_BREATH_REDUCTION_DB, find_breaths, reduce_breaths,
};
pub use clicks::{
    ClickConfig, ClickMarker, ClickReport, DEFAULT_CLICK_HIGHPASS_HZ,
    DEFAULT_CLICK_MAX_DURATION_MS, find_clicks,
};
pub use error::{CleanError, Result};
pub use job::{
    CancelToken, CleanAudioInput, CleanDoneFn, CleanJob, CleanJobControl, CleanJobHandle,
    CleanJobOutcome, CleanOutcomeData, CleanProgress, CleanProgressFn, CleanStage, CleanTool,
    DEFAULT_PROGRESS_INTERVAL, RoomToneInput, active_clean_jobs, run_clean_job, spawn_clean_job,
    spawn_clean_job_with_done, spawn_clean_job_with_interval,
};
pub use line_gaps::{
    DEFAULT_LINE_GAP_PAUSE_MS, LINE_GAP_WHY, LineGap, LineGapConfig, LineGapKind, LineGapPlan,
    LineSpan, MAX_LINE_GAP_PAUSE_MS, MIN_LINE_GAP_PAUSE_MS, UnsureLineGap, plan_line_gaps,
};
pub use loudness::{
    CheckItem, LoudnessMeasurement, PlatformTarget, TargetEvaluation, check_dsp_target,
    check_target, check_target_id, evaluate_target, measure_loudness,
};
pub use match_voice::{
    BandDelta, CorrectiveBand, DEFAULT_MATCH_MAX_GAIN_DB, MatchVoiceConfig, MatchVoicePlan,
    analyze_match_voice, match_voice,
};
pub use noise::{
    NOISE_FLOOR_WINDOW_MS, NoiseFloorProfile, estimate_noise_floor_db,
    estimate_noise_floor_tracks_db, estimate_profile,
};
pub use plosive::{
    DEFAULT_POP_HIGHPASS_HZ, DEFAULT_POP_SOFTEN_DB, DEFAULT_POP_SPLIT_HZ, PopCandidate, PopConfig,
    PopPlan, find_pops, fix_pops,
};
pub use room_tone::{
    DEDICATED_CAPTURE_SECONDS, DEFAULT_CAPTURE_SECONDS, DEFAULT_CROSSFADE_MS, ROOM_TONE_FILE,
    RoomTone, RoomToneProfile, silence_ops_with_room_tone,
};
pub use silence::{
    AUTO_THRESHOLD_OFFSET_DB, DEFAULT_HYSTERESIS_DB, DEFAULT_SILENCE_HOP_MS,
    DEFAULT_SILENCE_WINDOW_MS, PauseEdit, SilenceConfig, SilenceRegion, SilenceReport,
    TightenPausesConfig, TightenPausesPlan, find_silences, find_silences_tracks,
    plan_tighten_pauses, plan_tighten_pauses_tracks, tighten_pauses_ops,
};
