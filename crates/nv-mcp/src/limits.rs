//! The extra limits for AI clients (D6), as pure functions.
//!
//! The service already refuses anything unsafe for every client (D3). These limits come on top, so
//! an AI assistant can only make small, slow changes that a person can follow and undo:
//!
//! * a number moves at most [`MAX_DB_STEP`] dB per call, or [`MAX_FRACTION_STEP`] of the range for
//!   other units ([`max_step`], [`check_step`]);
//! * at most [`MAX_WRITES`] writes per [`WRITE_WINDOW`] per process ([`RateLimiter`]);
//! * only settings the service reports as writable ([`check_writable`]);
//! * a profile may only be saved under a new name ([`check_new_profile_name`]);
//! * choice names are turned into indices ([`resolve_value`]).

use nv_core::{Capability, ParamKind, Unit, Value};
use nv_ipc::{MixerParam, MixerUnit, ParamState, ProfileSummary, VoicePresetSummary};
use std::collections::VecDeque;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

/// Maximum waveform bins returned per `get_waveform` call.
pub const MAX_WAVEFORM_POINTS: u32 = 2000;
/// Maximum operations allowed in one `edit_batch` call (D17.17).
pub const MAX_EDIT_BATCH_OPS: usize = 200;

/// The largest change of a decibel setting in one call.
pub const MAX_DB_STEP: f32 = 6.0;
/// The largest change of any other number in one call, as a share of its range.
pub const MAX_FRACTION_STEP: f32 = 0.10;
/// Writes allowed per [`WRITE_WINDOW`].
pub const MAX_WRITES: usize = 5;
/// The window for [`MAX_WRITES`].
pub const WRITE_WINDOW: Duration = Duration::from_secs(1);

/// Soundboard clip starts allowed per [`SOUNDBOARD_PLAY_WINDOW`] (D17.33).
pub const MAX_SOUNDBOARD_PLAYS: usize = 2;
/// The window for [`MAX_SOUNDBOARD_PLAYS`].
pub const SOUNDBOARD_PLAY_WINDOW: Duration = Duration::from_secs(1);
/// Maximum soundboard clip file size an assistant may import or configure (50 MiB).
pub const MAX_SOUNDBOARD_CLIP_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum soundboard clip duration an assistant may import or configure (15 minutes).
pub const MAX_SOUNDBOARD_CLIP_DURATION_MS: u64 = 15 * 60 * 1_000;

/// Rounding slack when comparing a step with the limit (values travel as `f32`).
const SLACK: f32 = 1e-3;

/// What the person is told when a profile already exists (D6).
pub const OVERWRITE_REFUSED: &str =
    "Overwriting a profile needs the person to confirm it in Norse Voice";

/// What the person is told when a voice preset already exists (D17).
pub const VOICE_PRESET_OVERWRITE_REFUSED: &str =
    "Overwriting a voice preset needs the person to confirm it in Norse Voice";

/// The largest change allowed in one call for a parameter of this kind, or `None` when the kind is
/// not a number (toggles and choices have no step limit).
pub fn max_step(kind: &ParamKind) -> Option<f32> {
    match *kind {
        ParamKind::Range {
            min,
            max,
            step,
            unit,
        } => {
            let limit = if unit == Unit::Db {
                MAX_DB_STEP
            } else {
                (max - min) * MAX_FRACTION_STEP
            };
            // Never smaller than one step of the control itself.
            Some(limit.max(step))
        }
        ParamKind::Toggle | ParamKind::Choice => None,
    }
}

/// Checks that moving `param` to `new` is a small enough step from its current value.
pub fn check_step(param: &ParamState, new: Value) -> Result<(), String> {
    let Some(limit) = max_step(&param.kind) else {
        return Ok(());
    };
    let unit = unit_of(&param.kind);
    let Value::Number(target) = new else {
        return Ok(()); // a value of the wrong kind is refused by the service with a better message
    };
    let current = match param.value {
        Some(Value::Number(n)) => n,
        Some(Value::Choice(c)) => f32::from(c),
        _ => {
            return Err(format!(
                "{} was not changed: its current value cannot be read, so Norse Voice cannot check \
                 that the change is a small step. Ask the person to change it in Norse Voice.",
                param.label
            ));
        }
    };
    if (target - current).abs() <= limit + SLACK {
        return Ok(());
    }
    let (lo, hi) = match param.kind {
        ParamKind::Range { min, max, .. } => {
            ((current - limit).max(min), (current + limit).min(max))
        }
        _ => (current - limit, current + limit),
    };
    Err(format!(
        "{label} was not changed: an AI assistant may move it at most {step} per call, and \
         {from} to {to} is a bigger step. Choose a value from {lo} to {hi} now, and take further \
         steps in later calls so the person can hear each change.",
        label = param.label,
        step = with_unit(limit, unit),
        from = with_unit(current, unit),
        to = with_unit(target, unit),
        lo = with_unit(lo, unit),
        hi = with_unit(hi, unit),
    ))
}

/// Checks that the service reports `param` as writable now.
pub fn check_writable(param: &ParamState, device_name: &str) -> Result<(), String> {
    if param.writable {
        return Ok(());
    }
    Err(format!(
        "{label} on {device_name} was not changed: the service reports it as not writable \
         (verification: {verification}). Norse Voice only writes settings that are verified \
         against its own USB captures, and only capabilities this device has. Call \
         get_device_state to see which settings can be changed.",
        label = param.label,
        verification = verification_name(param.verification),
    ))
}

/// Checks that `name` is not already used by a saved profile. Names are compared without case and
/// surrounding spaces, so "Podcast" and " podcast " count as the same profile.
pub fn check_new_profile_name(existing: &[ProfileSummary], name: &str) -> Result<(), String> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return Err(
            "The profile was not saved: it needs a name. Give a short name, for example \"Evening voice\"."
                .into(),
        );
    }
    if let Some(p) = existing
        .iter()
        .find(|p| p.name.trim().to_lowercase() == wanted.to_lowercase())
    {
        return Err(format!(
            "The profile was not saved: a profile called {:?} already exists. {OVERWRITE_REFUSED}. \
             Choose a new name instead, or ask the person to save over it in the app.",
            p.name
        ));
    }
    Ok(())
}

/// Turns a value from an AI client into the value the parameter takes. Toggles take `true`/`false`
/// (or "on"/"off"); numbers take a number (or a numeric string, unit allowed: "44 dB"); choices take
/// a choice name (any case) or its index.
pub fn resolve_value(param: &ParamState, raw: &serde_json::Value) -> Result<Value, String> {
    use serde_json::Value as J;
    let bad = |expected: &str| {
        format!(
            "{label} was not changed: {raw} is not a value it takes. It takes {expected}.",
            label = param.label
        )
    };
    match param.kind {
        ParamKind::Toggle => match raw {
            J::Bool(b) => Ok(Value::Bool(*b)),
            J::String(s) => match s.trim().to_lowercase().as_str() {
                "on" | "true" | "yes" => Ok(Value::Bool(true)),
                "off" | "false" | "no" => Ok(Value::Bool(false)),
                _ => Err(bad("true or false")),
            },
            _ => Err(bad("true or false")),
        },
        ParamKind::Range { min, max, unit, .. } => {
            let expected = format!(
                "a number from {} to {}",
                with_unit(min, unit),
                with_unit(max, unit)
            );
            let n = match raw {
                J::Number(n) => n.as_f64(),
                J::String(s) => s
                    .split_whitespace()
                    .next()
                    .map(|t| t.trim_end_matches(unit.suffix().trim()))
                    .and_then(|t| t.parse::<f64>().ok()),
                _ => None,
            };
            match n {
                Some(n) if n.is_finite() => Ok(Value::Number(n as f32)),
                _ => Err(bad(&expected)),
            }
        }
        ParamKind::Choice => {
            let expected = format!("one of {}", param.choices.join(", "));
            match raw {
                J::String(s) => param
                    .choices
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(s.trim()))
                    .and_then(|i| u8::try_from(i).ok())
                    .map(Value::Choice)
                    .ok_or_else(|| bad(&expected)),
                J::Number(n) => n
                    .as_u64()
                    .filter(|i| (*i as usize) < param.choices.len())
                    .and_then(|i| u8::try_from(i).ok())
                    .map(Value::Choice)
                    .ok_or_else(|| bad(&expected)),
                _ => Err(bad(&expected)),
            }
        }
    }
}

/// The mute setting of a device: its toggle with the [`Capability::Mute`] capability.
pub fn find_mute(params: &[ParamState]) -> Option<&ParamState> {
    params
        .iter()
        .find(|p| p.capability == Capability::Mute && p.kind == ParamKind::Toggle)
}

/// At most [`MAX_WRITES`] writes per [`WRITE_WINDOW`], counted over a sliding window.
#[derive(Debug)]
pub struct RateLimiter {
    max: usize,
    window: Duration,
    recent: VecDeque<Instant>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        RateLimiter::new(MAX_WRITES, WRITE_WINDOW)
    }
}

impl RateLimiter {
    /// A limiter for `max` writes per `window`.
    pub fn new(max: usize, window: Duration) -> Self {
        RateLimiter {
            max,
            window,
            recent: VecDeque::with_capacity(max),
        }
    }

    /// Takes one write at `now`, or says how long to wait before the next one is allowed.
    pub fn try_acquire(&mut self, now: Instant) -> Result<(), Duration> {
        while let Some(&t) = self.recent.front() {
            if now.saturating_duration_since(t) >= self.window {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self.recent.len() < self.max {
            self.recent.push_back(now);
            return Ok(());
        }
        let oldest = self.recent.front().copied().unwrap_or(now);
        Err(self
            .window
            .saturating_sub(now.saturating_duration_since(oldest)))
    }
}

/// The refusal for a write over the rate limit.
pub fn rate_limited_text(wait: Duration) -> String {
    // Round up to a tenth of a second, never "0.0".
    let tenths = wait.as_millis().div_ceil(100).max(1);
    format!(
        "Nothing was changed: an AI assistant may make at most {MAX_WRITES} changes per second in \
         Norse Voice, so the person can follow them. Try again in {}.{} seconds.",
        tenths / 10,
        tenths % 10
    )
}

/// Builds a rate limiter for soundboard playback starts ([`MAX_SOUNDBOARD_PLAYS`] per second).
pub fn new_soundboard_play_limiter() -> RateLimiter {
    RateLimiter::new(MAX_SOUNDBOARD_PLAYS, SOUNDBOARD_PLAY_WINDOW)
}

/// The refusal for a soundboard playback start over the rate limit.
pub fn soundboard_play_rate_limited_text(wait: Duration) -> String {
    let tenths = wait.as_millis().div_ceil(100).max(1);
    format!(
        "Soundboard playback was not started: an AI assistant may trigger at most \
         {MAX_SOUNDBOARD_PLAYS} soundboard clips per second. Try again in {}.{} seconds.",
        tenths / 10,
        tenths % 10
    )
}

/// Checks that moving a soundboard gain setting (`gain_db`) to `target_db` is within
/// `[min_db, max_db]` and at most [`MAX_DB_STEP`] dB from `current_db`.
pub fn check_soundboard_gain_step(
    label: &str,
    current_db: f32,
    target_db: f32,
    min_db: f32,
    max_db: f32,
) -> Result<(), String> {
    if !target_db.is_finite() {
        return Err(format!(
            "{label} was not changed: the target gain must be a finite number."
        ));
    }
    if target_db < min_db - SLACK || target_db > max_db + SLACK {
        return Err(format!(
            "{label} was not changed: {} is outside the allowed range ({} to {}).",
            with_unit(target_db, Unit::Db),
            with_unit(min_db, Unit::Db),
            with_unit(max_db, Unit::Db),
        ));
    }
    if !current_db.is_finite() {
        return Err(format!(
            "{label} was not changed: its current value is unknown, so Norse Voice cannot check \
             that the change is a small step. Ask the person to adjust it in Norse Voice."
        ));
    }
    if (target_db - current_db).abs() <= MAX_DB_STEP + SLACK {
        return Ok(());
    }
    let lo = (current_db - MAX_DB_STEP).max(min_db);
    let hi = (current_db + MAX_DB_STEP).min(max_db);
    Err(format!(
        "{label} was not changed: an AI assistant may move it at most {step} per call, and \
         {from} to {to} is a bigger step. Choose a value from {lo} to {hi} now, and take \
         further steps in later calls so the person can hear each change.",
        step = with_unit(MAX_DB_STEP, Unit::Db),
        from = with_unit(current_db, Unit::Db),
        to = with_unit(target_db, Unit::Db),
        lo = with_unit(lo, Unit::Db),
        hi = with_unit(hi, Unit::Db),
    ))
}

/// A number for people: at most two decimals, no trailing zeros.
pub fn fmt_num(n: f32) -> String {
    let s = format!("{:.2}", n);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// A number with its unit ("44 dB", "3:1").
pub fn with_unit(n: f32, unit: Unit) -> String {
    format!("{}{}", fmt_num(n), unit.suffix())
}

/// The unit of a range, else [`Unit::None`].
pub fn unit_of(kind: &ParamKind) -> Unit {
    match *kind {
        ParamKind::Range { unit, .. } => unit,
        _ => Unit::None,
    }
}

/// The verification status as the protocol spells it.
pub fn verification_name(v: nv_core::Verification) -> &'static str {
    match v {
        nv_core::Verification::Unverified => "unverified",
        nv_core::Verification::ReadVerified => "read-verified",
        nv_core::Verification::WriteVerified => "write-verified",
    }
}

/// Display symbol for a mixer parameter unit (`"dB"`, `"dBFS"`, `"Hz"`, `":1"`, etc.).
pub fn mixer_unit_symbol(unit: MixerUnit) -> &'static str {
    match unit {
        MixerUnit::Db => "dB",
        MixerUnit::Dbfs => "dBFS",
        MixerUnit::Hz => "Hz",
        MixerUnit::Ms => "ms",
        MixerUnit::Percent => "%",
        MixerUnit::Ratio => ":1",
        MixerUnit::Q | MixerUnit::Switch => "",
        MixerUnit::DbPerOctave => "dB/oct",
    }
}

/// Formats a mixer number with its unit (`"3 dB"`, `"-18 dBFS"`, `"3:1"`).
pub fn with_mixer_unit(n: f32, unit: MixerUnit) -> String {
    let s = fmt_num(n);
    match unit {
        MixerUnit::Ratio => format!("{s}:1"),
        MixerUnit::Q | MixerUnit::Switch => s,
        _ => format!("{s} {}", mixer_unit_symbol(unit)),
    }
}

/// Maximum change allowed per MCP call for a mixer parameter (`None` for switches).
///
/// Uses [`MixerParam::max_step_per_call`] when provided by the service, capped at [`MAX_DB_STEP`]
/// (6 dB for `dB`/`dBFS`) or [`MAX_FRACTION_STEP`] (10 % of the range for other units), and never
/// smaller than one `step` of the control itself.
pub fn mixer_max_step(param: &MixerParam) -> Option<f32> {
    if param.unit == MixerUnit::Switch {
        return None;
    }
    let computed = match param.unit {
        MixerUnit::Db | MixerUnit::Dbfs => MAX_DB_STEP.max(param.step),
        MixerUnit::Switch => return None,
        _ => ((param.max - param.min) * MAX_FRACTION_STEP).max(param.step),
    };
    let limit = match param.max_step_per_call {
        Some(v) if v.is_finite() && v > 0.0 => v.min(computed),
        _ => computed,
    };
    Some(limit)
}

/// Checks that a mixer channel and parameter may be written by the assistant right now.
pub fn check_mixer_writable(
    param: &MixerParam,
    channel: &str,
    software_allowed: bool,
) -> Result<(), String> {
    if channel != "mix" && !software_allowed {
        return Err(format!(
            "{label} ({id}) on {channel} was not changed: software channel-strip processing is \
             disabled on this device (PodMic USB uses hardware DSP per D17.6). Use set_setting \
             for the device's own hardware controls, or channel \"mix\" for the mix limiter.",
            label = param.label,
            id = param.id,
        ));
    }
    if !param.writable {
        return Err(format!(
            "{label} ({id}) on {channel} was not changed: the service reports it as not writable \
             right now. Call mixer_get to check which parameters can be changed.",
            label = param.label,
            id = param.id,
        ));
    }
    Ok(())
}

/// Checks that moving a mixer parameter to `target` respects its small-step limit.
/// Refuses when the current value is unknown (non-finite).
pub fn check_mixer_step(param: &MixerParam, target: f32) -> Result<(), String> {
    if !target.is_finite() {
        return Err(format!(
            "{} ({}) was not changed: the target value must be a finite number.",
            param.label, param.id
        ));
    }
    if !param.value.is_finite() {
        return Err(format!(
            "{} ({}) was not changed: its current value is unknown, so Norse Voice cannot check \
             that the change is a small step. Call mixer_get to check or ask the person to adjust \
             it in Norse Voice.",
            param.label, param.id
        ));
    }
    let Some(limit) = mixer_max_step(param) else {
        return Ok(());
    };
    if (target - param.value).abs() <= limit + SLACK {
        return Ok(());
    }
    let lo = (param.value - limit).max(param.min);
    let hi = (param.value + limit).min(param.max);
    Err(format!(
        "{label} ({id}) was not changed: an AI assistant may move it at most {step} per call, \
         and {from} to {to} is a bigger step. Choose a value from {lo} to {hi} now, and take \
         further steps in later calls so the person can hear each change.",
        label = param.label,
        id = param.id,
        step = with_mixer_unit(limit, param.unit),
        from = with_mixer_unit(param.value, param.unit),
        to = with_mixer_unit(target, param.unit),
        lo = with_mixer_unit(lo, param.unit),
        hi = with_mixer_unit(hi, param.unit),
    ))
}

/// Parses a JSON value into a clamped `f32` for a mixer parameter.
pub fn resolve_mixer_value(param: &MixerParam, raw: &serde_json::Value) -> Result<f32, String> {
    use serde_json::Value as J;
    let bad = |expected: &str| {
        format!(
            "{label} ({id}) was not changed: {raw} is not a value it takes. It takes {expected}.",
            label = param.label,
            id = param.id,
        )
    };
    if param.unit == MixerUnit::Switch {
        return match raw {
            J::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            J::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => Ok(1.0),
                "off" | "false" | "no" | "0" => Ok(0.0),
                _ => Err(bad("true or false (on/off)")),
            },
            J::Number(n) => match n.as_f64() {
                Some(v) if (v - 0.0).abs() <= f64::from(SLACK) => Ok(0.0),
                Some(v) if (v - 1.0).abs() <= f64::from(SLACK) => Ok(1.0),
                _ => Err(bad("true or false (on/off, or 0/1)")),
            },
            _ => Err(bad("true or false (on/off)")),
        };
    }

    let expected = format!(
        "a number from {} to {}",
        with_mixer_unit(param.min, param.unit),
        with_mixer_unit(param.max, param.unit)
    );
    let n = match raw {
        J::Number(n) => n.as_f64(),
        J::String(s) => {
            let trimmed = s.trim();
            let sym = mixer_unit_symbol(param.unit);
            let token = if !sym.is_empty() && trimmed.len() > sym.len() {
                let split = trimmed.len() - sym.len();
                if trimmed.is_char_boundary(split) && trimmed[split..].eq_ignore_ascii_case(sym) {
                    trimmed[..split].trim()
                } else {
                    trimmed
                }
            } else {
                trimmed
            };
            token.parse::<f64>().ok()
        }
        _ => None,
    };
    let Some(v) = n.filter(|x| x.is_finite()) else {
        return Err(bad(&expected));
    };
    let val = v as f32;
    if val < param.min - SLACK || val > param.max + SLACK {
        return Err(bad(&expected));
    }
    Ok(val.clamp(param.min, param.max))
}

/// Checks that `name` does not match any existing built-in or user voice preset (case-insensitive,
/// trimmed).
pub fn check_new_voice_preset_name(
    existing: &[VoicePresetSummary],
    name: &str,
) -> Result<(), String> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return Err(
            "The voice preset was not saved: it needs a name. Give a short name, for example \
             \"Warm narration\"."
                .into(),
        );
    }
    let wanted_lower = wanted.to_lowercase();
    if let Some(p) = existing
        .iter()
        .find(|p| p.name.trim().to_lowercase() == wanted_lower || p.id.eq_ignore_ascii_case(wanted))
    {
        return Err(format!(
            "The voice preset was not saved: a voice preset called {:?} already exists. \
             {VOICE_PRESET_OVERWRITE_REFUSED}. Choose a new name instead, or ask the person to \
             save over it in the app.",
            p.name
        ));
    }
    Ok(())
}

/// Validates and caps the requested `get_waveform` point count (`1..=MAX_WAVEFORM_POINTS`).
/// Returns `(capped_points, was_capped)`.
pub fn cap_waveform_points(points: u64) -> Result<(u32, bool), String> {
    if points == 0 {
        return Err("The argument \"points\" must be at least 1.".into());
    }
    if points > u64::from(MAX_WAVEFORM_POINTS) {
        return Ok((MAX_WAVEFORM_POINTS, true));
    }
    Ok((points as u32, false))
}

/// Checks that `edit_batch` contains between `1` and [`MAX_EDIT_BATCH_OPS`] operations.
/// Must be checked before consuming a write rate-limit token or calling the service.
pub fn check_edit_batch_len(len: usize) -> Result<(), String> {
    if len == 0 {
        return Err("Nothing was changed: \"ops\" must contain at least 1 edit operation.".into());
    }
    if len > MAX_EDIT_BATCH_OPS {
        return Err(format!(
            "Nothing was changed: edit_batch accepts at most {MAX_EDIT_BATCH_OPS} operations per \
             call (got {len}), so each batch stays one reviewable undo step. Split the edits \
             into smaller batches."
        ));
    }
    Ok(())
}

/// Canonicalizes `path` as far as its deepest existing ancestor (using `symlink_metadata` so
/// broken symlinks are not skipped), re-appending remaining normal components. Rejects any `..`
/// parent traversal components and fails closed if canonicalization fails.
fn normalize_no_parent_traversal(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("Export folder path cannot be empty.".to_owned());
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => clean.push(p.as_os_str()),
            Component::RootDir => clean.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "Export folder {} was refused: path traversal (\"..\") is not allowed.",
                    path.display()
                ));
            }
            Component::Normal(seg) => clean.push(seg),
        }
    }

    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = clean.as_path();
    while fs::symlink_metadata(probe).is_err() {
        let Some(name) = probe.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }

    let mut resolved = fs::canonicalize(probe).map_err(|e| {
        format!(
            "Export folder {} was refused: could not resolve {}: {e}.",
            path.display(),
            probe.display()
        )
    })?;
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

/// Validates an assistant export destination against D17.29 bounds: only the take's own `Export/`
/// folder or a directory previously approved/used by the person in the app (`known_dirs`, exact
/// match: subfolders and hidden folders are not covered) is permitted. Never allows `..` traversal, symlink escapes, or arbitrary paths.
pub fn check_export_folder(
    folder: &Path,
    take_export_dir: &Path,
    known_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    if folder
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "Export folder {} was refused: path traversal (\"..\") is not allowed. Use the \
             take's Export/ folder or a folder previously chosen in Norse Voice.",
            folder.display()
        ));
    }

    let take_parent = take_export_dir.parent().ok_or_else(|| {
        format!(
            "Export folder {} was refused: invalid take Export/ directory {}.",
            folder.display(),
            take_export_dir.display()
        )
    })?;
    let canon_take_dir = fs::canonicalize(take_parent).map_err(|e| {
        format!(
            "Export folder {} was refused: could not resolve take directory {}: {e}.",
            folder.display(),
            take_parent.display()
        )
    })?;
    let expected_default = canon_take_dir.join("Export");
    let norm_default = normalize_no_parent_traversal(take_export_dir)?;

    let candidate = if folder.is_absolute() {
        folder.to_path_buf()
    } else if folder == Path::new("Export") {
        take_export_dir.to_path_buf()
    } else {
        return Err(format!(
            "Export folder {} was refused: the folder must be an absolute path (or omit \
             \"folder\" to use the take's Export/ folder {}).",
            folder.display(),
            take_export_dir.display()
        ));
    };

    let norm_candidate = normalize_no_parent_traversal(&candidate)?;
    if norm_default == expected_default && norm_candidate == norm_default {
        return Ok(norm_candidate);
    }

    for known in known_dirs {
        if let Ok(norm_known) = normalize_no_parent_traversal(known)
            && norm_candidate == norm_known
        {
            return Ok(norm_candidate);
        }
    }

    Err(format!(
        "Export folder {} was refused (D17.29): the assistant may only export to the take's \
         Export/ folder ({}) or a directory already used or approved by the person in Norse Voice.",
        folder.display(),
        take_export_dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_core::Verification;
    use serde_json::json;

    fn range(label: &str, min: f32, max: f32, step: f32, unit: Unit, value: f32) -> ParamState {
        ParamState {
            id: "x".into(),
            capability: Capability::InputGain,
            label: label.into(),
            kind: ParamKind::Range {
                min,
                max,
                step,
                unit,
            },
            choices: vec![],
            verification: Verification::Unverified,
            value: Some(Value::Number(value)),
            writable: true,
            absent: None,
        }
    }

    fn gain(value: f32) -> ParamState {
        range("Gain", 22.0, 63.0, 0.5, Unit::Db, value)
    }

    fn routing() -> ParamState {
        ParamState {
            id: "routing".into(),
            capability: Capability::ChannelRouting,
            label: "Channels".into(),
            kind: ParamKind::Choice,
            choices: vec!["Merged".into(), "Split".into()],
            verification: Verification::Unverified,
            value: Some(Value::Choice(0)),
            writable: true,
            absent: None,
        }
    }

    #[test]
    fn decibels_move_at_most_six_per_call() {
        let p = gain(40.0);
        assert_eq!(max_step(&p.kind), Some(6.0));
        assert!(check_step(&p, Value::Number(46.0)).is_ok());
        assert!(check_step(&p, Value::Number(34.0)).is_ok());
        let err = check_step(&p, Value::Number(46.5)).unwrap_err();
        assert!(err.contains("at most 6 dB"), "{err}");
        assert!(err.contains("34 dB to 46 dB"), "{err}");
        // The suggested window is clipped to the range.
        let err = check_step(&gain(60.0), Value::Number(22.0)).unwrap_err();
        assert!(err.contains("54 dB to 63 dB"), "{err}");
    }

    #[test]
    fn other_units_move_at_most_a_tenth_of_the_range() {
        let pct = range("Amount", 0.0, 100.0, 1.0, Unit::Percent, 30.0);
        assert_eq!(max_step(&pct.kind), Some(10.0));
        assert!(check_step(&pct, Value::Number(40.0)).is_ok());
        assert!(check_step(&pct, Value::Number(40.5)).is_err());
        let hz = range("Tune", 600.0, 5000.0, 10.0, Unit::Hz, 2500.0);
        assert_eq!(max_step(&hz.kind), Some(440.0));
        // A tenth of the range is never smaller than one step of the control.
        let tiny = range("Tiny", 0.0, 1.0, 0.5, Unit::None, 0.0);
        assert_eq!(max_step(&tiny.kind), Some(0.5));
    }

    #[test]
    fn toggles_and_choices_have_no_step_limit_but_unknown_values_are_refused() {
        assert_eq!(max_step(&ParamKind::Toggle), None);
        assert!(check_step(&routing(), Value::Choice(1)).is_ok());
        let mut p = gain(40.0);
        p.value = None;
        assert!(
            check_step(&p, Value::Number(41.0))
                .unwrap_err()
                .contains("cannot be read")
        );
    }

    #[test]
    fn five_writes_per_second_then_a_wait() {
        let mut r = RateLimiter::default();
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(r.try_acquire(t0 + Duration::from_millis(i * 10)).is_ok());
        }
        let wait = r.try_acquire(t0 + Duration::from_millis(100)).unwrap_err();
        assert_eq!(wait, Duration::from_millis(900));
        assert!(rate_limited_text(wait).contains("Try again in 0.9 seconds"));
        // One second after the first write, one more is allowed, and only one.
        assert!(r.try_acquire(t0 + Duration::from_millis(1000)).is_ok());
        assert!(r.try_acquire(t0 + Duration::from_millis(1001)).is_err());
        assert!(rate_limited_text(Duration::ZERO).contains("0.1 seconds"));
    }

    #[test]
    fn only_writable_parameters() {
        let mut p = gain(40.0);
        assert!(check_writable(&p, "PodMic USB").is_ok());
        p.writable = false;
        let err = check_writable(&p, "PodMic USB").unwrap_err();
        assert!(
            err.contains("not writable") && err.contains("unverified"),
            "{err}"
        );
    }

    #[test]
    fn profiles_are_only_saved_under_new_names() {
        let existing = vec![ProfileSummary {
            name: "Podcast".into(),
            device: "podmic-usb".into(),
            default: false,
        }];
        assert!(check_new_profile_name(&existing, "Evening").is_ok());
        for taken in ["Podcast", " podcast ", "PODCAST"] {
            let err = check_new_profile_name(&existing, taken).unwrap_err();
            assert!(err.contains(OVERWRITE_REFUSED), "{err}");
        }
        assert!(check_new_profile_name(&existing, "  ").is_err());
    }

    #[test]
    fn choice_names_become_indices() {
        let p = routing();
        assert_eq!(resolve_value(&p, &json!("Split")), Ok(Value::Choice(1)));
        assert_eq!(resolve_value(&p, &json!("merged")), Ok(Value::Choice(0)));
        assert_eq!(resolve_value(&p, &json!(1)), Ok(Value::Choice(1)));
        assert!(
            resolve_value(&p, &json!(2))
                .unwrap_err()
                .contains("Merged, Split")
        );
        assert!(resolve_value(&p, &json!("Stereo")).is_err());
    }

    #[test]
    fn toggles_and_numbers_are_read_leniently_but_not_guessed() {
        let mut t = gain(40.0);
        t.kind = ParamKind::Toggle;
        assert_eq!(resolve_value(&t, &json!(true)), Ok(Value::Bool(true)));
        assert_eq!(resolve_value(&t, &json!("off")), Ok(Value::Bool(false)));
        assert!(resolve_value(&t, &json!(1)).is_err());
        let g = gain(40.0);
        assert_eq!(resolve_value(&g, &json!(44)), Ok(Value::Number(44.0)));
        assert_eq!(
            resolve_value(&g, &json!("44.5 dB")),
            Ok(Value::Number(44.5))
        );
        assert_eq!(resolve_value(&g, &json!("44dB")), Ok(Value::Number(44.0)));
        assert!(resolve_value(&g, &json!("loud")).is_err());
        assert!(resolve_value(&g, &json!(null)).is_err());
    }

    #[test]
    fn numbers_print_without_noise() {
        assert_eq!(fmt_num(44.0), "44");
        assert_eq!(fmt_num(0.994), "0.99");
        assert_eq!(fmt_num(-0.001), "0");
        assert_eq!(with_unit(2.5, Unit::Ratio), "2.5:1");
    }

    fn mixer_param(
        id: &str,
        unit: MixerUnit,
        min: f32,
        max: f32,
        step: f32,
        value: f32,
    ) -> MixerParam {
        MixerParam {
            id: id.into(),
            stage: nv_ipc::MixerStage::VoiceEq,
            key: id.split('.').nth(1).unwrap_or(id).into(),
            label: id.into(),
            unit,
            min,
            max,
            step,
            default: value,
            scale: nv_ipc::MixerScale::Linear,
            stepped: unit == MixerUnit::Switch,
            simple: true,
            value,
            writable: true,
            max_step_per_call: None,
        }
    }

    #[test]
    fn mixer_step_limits_honor_metadata_and_refuse_unknown_current_value() {
        let trim = mixer_param("trim.gain", MixerUnit::Db, -24.0, 24.0, 0.5, 0.0);
        assert_eq!(mixer_max_step(&trim), Some(6.0));
        assert!(check_mixer_step(&trim, 6.0).is_ok());
        assert!(check_mixer_step(&trim, -6.0).is_ok());
        let err = check_mixer_step(&trim, 6.5).unwrap_err();
        assert!(err.contains("at most 6 dB"), "{err}");

        // Explicit tighter max_step_per_call from daemon metadata is respected.
        let mut tighter = trim.clone();
        tighter.max_step_per_call = Some(2.0);
        assert_eq!(mixer_max_step(&tighter), Some(2.0));
        assert!(check_mixer_step(&tighter, 2.0).is_ok());
        assert!(check_mixer_step(&tighter, 3.0).is_err());

        // Non-dB parameter uses 10 % of range, or at least one step.
        let freq = mixer_param("high-pass.freq", MixerUnit::Hz, 40.0, 200.0, 1.0, 80.0);
        assert_eq!(mixer_max_step(&freq), Some(16.0));
        assert!(check_mixer_step(&freq, 96.0).is_ok());
        assert!(check_mixer_step(&freq, 97.0).is_err());

        let slope = mixer_param(
            "high-pass.slope",
            MixerUnit::DbPerOctave,
            12.0,
            24.0,
            12.0,
            12.0,
        );
        assert_eq!(mixer_max_step(&slope), Some(12.0));
        assert!(check_mixer_step(&slope, 24.0).is_ok());

        // Unknown (non-finite) current value must be refused.
        let unknown = mixer_param("trim.gain", MixerUnit::Db, -24.0, 24.0, 0.5, f32::NAN);
        let err = check_mixer_step(&unknown, 1.0).unwrap_err();
        assert!(err.contains("unknown"), "{err}");

        // Switches have no step limit and resolve booleans/strings.
        let sw = mixer_param("voice-eq.enabled", MixerUnit::Switch, 0.0, 1.0, 1.0, 0.0);
        assert_eq!(mixer_max_step(&sw), None);
        assert_eq!(resolve_mixer_value(&sw, &json!(true)).unwrap(), 1.0);
        assert_eq!(resolve_mixer_value(&sw, &json!("off")).unwrap(), 0.0);
        assert_eq!(resolve_mixer_value(&trim, &json!("3.5 dB")).unwrap(), 3.5);
        assert!(resolve_mixer_value(&trim, &json!(50.0)).is_err());
    }

    #[test]
    fn mixer_writable_blocks_podmic_software_strip() {
        let mut p = mixer_param("voice-eq.presence", MixerUnit::Db, -6.0, 6.0, 0.5, 0.0);
        p.writable = false;
        let err = check_mixer_writable(&p, "sim-podmic-usb", false).unwrap_err();
        assert!(err.contains("D17.6") && err.contains("PodMic"), "{err}");
        assert!(check_mixer_writable(&p, "mix", true).is_err());
        p.writable = true;
        assert!(check_mixer_writable(&p, "mix", false).is_ok());
    }

    #[test]
    fn voice_preset_save_refuses_collisions() {
        let existing = vec![VoicePresetSummary {
            id: "youtube-narration".into(),
            name: "YouTube narration".into(),
            style: "Clear narration".into(),
            builtin: true,
            target: nv_ipc::StudioLoudnessTarget::FollowExport,
            params: vec![],
        }];
        assert!(check_new_voice_preset_name(&existing, "Warm Studio").is_ok());
        for taken in [
            "YouTube narration",
            " youtube narration ",
            "youtube-narration",
        ] {
            let err = check_new_voice_preset_name(&existing, taken).unwrap_err();
            assert!(err.contains(VOICE_PRESET_OVERWRITE_REFUSED), "{err}");
        }
        assert!(check_new_voice_preset_name(&existing, "  ").is_err());
    }

    #[test]
    fn waveform_points_and_edit_batch_limits_are_enforced() {
        assert!(cap_waveform_points(0).is_err());
        assert_eq!(cap_waveform_points(1).unwrap(), (1, false));
        assert_eq!(cap_waveform_points(2000).unwrap(), (2000, false));
        assert_eq!(cap_waveform_points(5000).unwrap(), (2000, true));

        assert!(check_edit_batch_len(0).is_err());
        assert!(check_edit_batch_len(1).is_ok());
        assert!(check_edit_batch_len(200).is_ok());
        let err = check_edit_batch_len(201).unwrap_err();
        assert!(err.contains("at most 200") && err.contains("201"), "{err}");
    }

    #[test]
    fn export_folder_bounds_allow_default_and_known_dirs_and_reject_arbitrary_or_traversal() {
        let base =
            std::env::temp_dir().join(format!("nv-mcp-export-bounds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let take_dir = base.join("recordings").join("take-1");
        let take_export = take_dir.join("Export");
        let approved = base.join("approved-exports");
        let outside = base.join("outside");
        fs::create_dir_all(&take_dir).unwrap();
        fs::create_dir_all(&approved).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let known = vec![approved.clone()];

        // Take's Export/ folder (absolute or "Export/") is allowed even before it exists.
        assert_eq!(
            check_export_folder(&take_export, &take_export, &known).unwrap(),
            fs::canonicalize(&take_dir).unwrap().join("Export")
        );
        assert_eq!(
            check_export_folder(Path::new("Export/"), &take_export, &known).unwrap(),
            fs::canonicalize(&take_dir).unwrap().join("Export")
        );

        // A user-approved directory is allowed; a subdirectory of it is not (exact match only).
        assert_eq!(
            check_export_folder(&approved, &take_export, &known).unwrap(),
            fs::canonicalize(&approved).unwrap()
        );
        assert!(check_export_folder(&approved.join("ep1"), &take_export, &known).is_err());
        assert!(check_export_folder(&approved.join(".hidden"), &take_export, &known).is_err());

        // Arbitrary folders, relative folders, and `..` traversal are refused.
        let err = check_export_folder(&outside, &take_export, &known).unwrap_err();
        assert!(err.contains("D17.29") && err.contains("Export/"), "{err}");

        let err =
            check_export_folder(&approved.join("../outside"), &take_export, &known).unwrap_err();
        assert!(err.contains(".."), "{err}");

        assert!(check_export_folder(Path::new("../escape"), &take_export, &known).is_err());
        assert!(check_export_folder(Path::new("relative/dir"), &take_export, &known).is_err());

        // Prefix sibling directory must never match.
        let sibling_prefix = base.join("approved-exports-evil");
        fs::create_dir_all(&sibling_prefix).unwrap();
        assert!(check_export_folder(&sibling_prefix, &take_export, &known).is_err());

        #[cfg(unix)]
        {
            // Symlink inside approved dir escaping outside must be refused.
            let escape_link = approved.join("escape");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            assert!(check_export_folder(&escape_link, &take_export, &known).is_err());
            assert!(
                check_export_folder(&escape_link.join("nested"), &take_export, &known).is_err()
            );

            // Dangling symlink pointing outside must also be refused (not skipped by !exists()).
            let dangling = approved.join("dangling");
            std::os::unix::fs::symlink(outside.join("missing"), &dangling).unwrap();
            assert!(check_export_folder(&dangling, &take_export, &known).is_err());

            // Symlinked take Export/ escaping outside take_dir must be refused.
            std::os::unix::fs::symlink(&outside, &take_export).unwrap();
            assert!(check_export_folder(&take_export, &take_export, &known).is_err());
            assert!(check_export_folder(Path::new("Export"), &take_export, &known).is_err());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn soundboard_two_starts_per_second_and_gain_step_limits() {
        let mut r = new_soundboard_play_limiter();
        let t0 = Instant::now();
        assert!(r.try_acquire(t0).is_ok());
        assert!(r.try_acquire(t0 + Duration::from_millis(50)).is_ok());
        let wait = r.try_acquire(t0 + Duration::from_millis(100)).unwrap_err();
        assert_eq!(wait, Duration::from_millis(900));
        let msg = soundboard_play_rate_limited_text(wait);
        assert!(
            msg.contains("at most 2 soundboard clips per second"),
            "{msg}"
        );
        assert!(msg.contains("Try again in 0.9 seconds"), "{msg}");
        assert!(r.try_acquire(t0 + Duration::from_millis(1000)).is_ok());

        assert!(
            check_soundboard_gain_step("Soundboard master gain", 0.0, -6.0, -60.0, 12.0).is_ok()
        );
        assert!(
            check_soundboard_gain_step("Soundboard master gain", 0.0, 6.0, -60.0, 12.0).is_ok()
        );
        let err = check_soundboard_gain_step("Soundboard master gain", 0.0, -6.5, -60.0, 12.0)
            .unwrap_err();
        assert!(
            err.contains("at most 6 dB") && err.contains("-6 dB to 6 dB"),
            "{err}"
        );
        let err = check_soundboard_gain_step("Pad gain", 0.0, 15.0, -24.0, 12.0).unwrap_err();
        assert!(err.contains("outside the allowed range"), "{err}");
    }
}
